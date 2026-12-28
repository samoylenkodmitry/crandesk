//! Hardware low-latency H.264/HEVC encoder wrappers (`cranvr-vt` on macOS, VA-API/NVENC on Linux).

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::CapturedFrame;
#[cfg(target_os = "macos")]
use crate::{EncodedVideoMeta, EncodedVideoUnit, LtrTracker, RecoveryRequest};
use crate::{VideoEncoder, VideoOutputSink, VideoProfile};
use crandesk_proto::message::WireVideoCodec;
#[cfg(target_os = "macos")]
use parking_lot::Mutex;
#[cfg(target_os = "macos")]
use std::sync::Arc;

/// Attempts to create a hardware low-latency encoder for `codec` and `profile`.
/// When `sink` is provided, macOS `VtEncoder` and Linux `LavcHwEncoder` deliver finished frames
/// asynchronously from their completion/worker thread (pipelined zero-stall encoding).
/// Returns `None` if no hardware encoder is available on this machine (tiles mode still works).
#[allow(clippy::too_many_arguments)]
pub fn open_video_encoder(
    codec: WireVideoCodec,
    in_width: u32,
    in_height: u32,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u64,
    profile: VideoProfile,
    allow_max_qp_cap: bool,
    sink: Option<VideoOutputSink>,
    #[cfg(target_os = "macos")] ltr_tracker: Option<Arc<Mutex<LtrTracker>>>,
    #[cfg(not(target_os = "macos"))] _ltr_tracker: Option<()>,
) -> Option<Box<dyn VideoEncoder>> {
    #[cfg(target_os = "macos")]
    {
        let _ = (in_width, in_height);
        return match macos_vt::VtEncoder::open(
            codec,
            width,
            height,
            fps,
            bitrate_bps,
            profile,
            allow_max_qp_cap,
            sink,
            ltr_tracker,
        ) {
            Ok(e) => {
                log::info!(
                    "VideoToolbox {codec:?} {profile:?} encoder opened ({width}x{height}@{fps}, {:.1} Mbps, max_qp={}, ltr={})",
                    bitrate_bps as f64 / 1_000_000.0,
                    allow_max_qp_cap,
                    e.ltr_enabled()
                );
                Some(Box::new(e) as Box<dyn VideoEncoder>)
            }
            Err(err) => {
                log::warn!("VideoToolbox {codec:?} {profile:?} encoder unavailable: {err}");
                None
            }
        };
    }
    #[cfg(target_os = "linux")]
    {
        let _ = allow_max_qp_cap;
        if std::env::var("CRANDESK_FORCE_FFMPEG_CLI").ok().as_deref() != Some("1") {
            match crate::lavc_enc::LavcHwEncoder::open(
                codec,
                in_width,
                in_height,
                width,
                height,
                fps,
                bitrate_bps,
                profile,
                sink.clone(),
            ) {
                Ok(e) => return Some(Box::new(e) as Box<dyn VideoEncoder>),
                Err(err) => {
                    log::info!(
                        "In-process Linux HW encoder unavailable ({err}); falling back to ffmpeg CLI"
                    );
                }
            }
        }
        return match linux_ffmpeg::FfmpegHwEncoder::open(
            codec,
            in_width,
            in_height,
            width,
            height,
            fps,
            bitrate_bps,
        ) {
            Ok(e) => Some(Box::new(e) as Box<dyn VideoEncoder>),
            Err(err) => {
                log::warn!("Linux HW {codec:?} encoder unavailable: {err}");
                None
            }
        };
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (
            codec,
            in_width,
            in_height,
            width,
            height,
            fps,
            bitrate_bps,
            profile,
            allow_max_qp_cap,
            sink,
        );
        None
    }
}

/// Resolution-scaled maximum bitrate ceiling relative to 4K UHD so 720p/1080p streams do not
/// receive unconstrained 60 Mbps budgets that inflate single IDRs over Wi-Fi, while still
/// allowing congested ABR budgets below 10 Mbps to pass through untouched.
pub fn pixel_bitrate_ceiling(max_requested_bps: u64, width: u32, height: u32) -> u64 {
    let pixels = u64::from(width.max(16)) * u64::from(height.max(16));
    const UHD_PIXELS: u64 = 3840 * 2160;
    let clamped_req = max_requested_bps.clamp(1_000_000, 160_000_000);
    if clamped_req < 10_000_000 {
        return clamped_req;
    }
    let scaled = ((clamped_req as u128 * pixels as u128) / UHD_PIXELS as u128) as u64;
    scaled.clamp(10_000_000, clamped_req)
}

#[cfg(target_os = "macos")]
mod macos_vt {
    use super::*;
    use crandesk_proto::now_ns;
    use cranvr_vt::adaptive_qp::AdaptiveQp;
    use cranvr_vt::{
        BitDepth, ChromaLocation, EncodeOptions, EncodedFrame, Encoder, EncoderConfig, PixelBuffer,
        Scaler,
    };

    /// Desktop text quantizer cap: crisp 4:4:4 chroma fidelity while keeping Wi-Fi keyframe
    /// bursts compact for reliable zero-drop delivery.
    const DEFAULT_CRANDESK_MAX_QP: u8 = 20;

    /// Scales target bitrate cleanly by encoded pixel area relative to 4K UHD while honoring
    /// low congested ABR targets down to 1 Mbps.
    pub(super) fn effective_bitrate_bps(requested_bps: u64, width: u32, height: u32) -> u64 {
        super::pixel_bitrate_ceiling(requested_bps, width, height)
    }

    /// Advances the encoder's presentation timeline by at most `2` frame periods per frame so
    /// idle desktop pauses cannot accumulate multi-megabyte VideoToolbox token buckets that turn
    /// the next recovery IDR into a Wi-Fi-saturating burst.
    pub(super) fn advance_presentation(
        last_pres: Option<Duration>,
        last_wall: Duration,
        elapsed: Duration,
        fps: u32,
    ) -> Duration {
        let max_step = Duration::from_secs_f64(2.0 / fps.clamp(1, 240) as f64);
        match last_pres {
            None => Duration::ZERO,
            Some(last) => {
                let delta = elapsed.saturating_sub(last_wall);
                last + delta.clamp(Duration::from_micros(1), max_step)
            }
        }
    }
    use parking_lot::Mutex;
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::sync::Arc;
    use std::sync::mpsc::{self, Receiver};
    use std::time::{Duration, Instant};

    const K_CV_PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241;

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferCreateWithBytes(
            allocator: *const c_void,
            width: usize,
            height: usize,
            pixel_format_type: u32,
            base_address: *mut c_void,
            bytes_per_row: usize,
            release_callback: *const c_void,
            release_ref_con: *mut c_void,
            pixel_buffer_attributes: *const c_void,
            pixel_buffer_out: *mut *mut c_void,
        ) -> i32;
    }

    struct CallbackShared {
        meta_queue: Mutex<VecDeque<(u64, EncodedVideoMeta)>>,
        adaptive_qp: Mutex<AdaptiveQp>,
        sink: Option<VideoOutputSink>,
        sync_tx: Option<mpsc::Sender<EncodedFrame>>,
    }

    pub struct VtEncoder {
        codec: WireVideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u64,
        max_qp_value: Option<u8>,
        allow_max_qp_cap: bool,
        bit_depth: BitDepth,
        strict_rate: bool,
        enc: Encoder,
        scaler: Option<Scaler>,
        ltr_tracker: Option<Arc<Mutex<LtrTracker>>>,
        shared: Arc<CallbackShared>,
        sync_rx: Option<Receiver<EncodedFrame>>,
        staging: Vec<u8>,
        started: Instant,
        last_wall: Duration,
        last_pres: Option<Duration>,
        next_submit_id: u64,
    }

    #[allow(clippy::too_many_arguments)]
    fn build_session(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u64,
        max_qp: Option<u8>,
        bit_depth: BitDepth,
        strict_rate: bool,
        shared: Arc<CallbackShared>,
    ) -> Result<Encoder, String> {
        let cfg = EncoderConfig {
            width: width.max(16),
            height: height.max(16),
            fps: fps.clamp(1, 240) as f32,
            bitrate_bps: bitrate_bps.clamp(500_000, 160_000_000),
            full_range: true,
            strict_rate,
            // Pure on-demand IDR: zero periodic 2 s bitrate/latency spikes.
            // Receivers request an IDR (or LTR refresh) immediately on packet loss or session start.
            key_every: None,
            max_qp,
            real_time: true,
            chroma_location: ChromaLocation::Left,
            bit_depth,
        };
        Encoder::with_ltr_output(&cfg, move |encoded| {
            shared
                .adaptive_qp
                .lock()
                .record_frame(encoded.data.len(), encoded.is_idr, Instant::now());
            if let Some(ref sink) = shared.sink {
                let meta = {
                    let mut q = shared.meta_queue.lock();
                    if let Some(pos) = q.iter().position(|(id, _)| *id == encoded.timestamp_ns) {
                        q.remove(pos).map(|(_, m)| m)
                    } else {
                        q.pop_front().map(|(_, m)| m)
                    }
                };
                if let Some(meta) = meta {
                    let t_encode_ns = now_ns();
                    // Zero-copy move of P-frame NALs; prepend VPS/SPS/PPS only on IDR frames.
                    let au = if let Some(mut cfg_nals) = encoded.config_nals {
                        cfg_nals.reserve(encoded.data.len());
                        cfg_nals.extend_from_slice(&encoded.data);
                        cfg_nals
                    } else {
                        encoded.data
                    };
                    sink(EncodedVideoUnit {
                        au,
                        is_key: encoded.is_idr,
                        is_ltr_refresh: encoded.is_ltr_refresh,
                        ltr_token: encoded.ltr_token,
                        t_encode_ns,
                        meta,
                    });
                }
            } else if let Some(ref tx) = shared.sync_tx {
                let _ = tx.send(encoded);
            }
        })
        .map_err(|e| format!("VideoToolbox encoder init: {e}"))
    }

    impl VtEncoder {
        pub fn ltr_enabled(&self) -> bool {
            self.enc.ltr_enabled()
        }

        #[allow(clippy::too_many_arguments)]
        pub fn open(
            codec: WireVideoCodec,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u64,
            profile: VideoProfile,
            allow_max_qp_cap: bool,
            sink: Option<VideoOutputSink>,
            ltr_tracker: Option<Arc<Mutex<LtrTracker>>>,
        ) -> Result<Self, String> {
            // `cranvr-vt` encodes HEVC Main / Main10 / Main444 with VideoToolbox low-latency tuning.
            if codec != WireVideoCodec::Hevc {
                return Err("macOS cranvr-vt encoder is HEVC-only".into());
            }
            if let Some(ref ltr) = ltr_tracker {
                ltr.lock().reset();
            }
            let max_qp_value = match std::env::var("CRANDESK_MAX_QP")
                .ok()
                .and_then(|v| v.parse::<u8>().ok())
            {
                Some(0) => None,
                Some(v) => Some(v.clamp(10, 42)),
                None => Some(DEFAULT_CRANDESK_MAX_QP),
            };
            let bit_depth = match profile {
                VideoProfile::Yuv444_8 => BitDepth::Eight444,
                VideoProfile::Yuv420_10 => BitDepth::Ten,
                VideoProfile::Yuv420_8 => BitDepth::Eight,
            };
            // Default `strict_rate = false`: benchmarked faster and lower p95 tail latency at 4K
            // on Apple Silicon. Opt-in via `CRANDESK_VT_STRICT_RATE=1` to enable hardware LTR.
            let strict_rate = std::env::var("CRANDESK_VT_STRICT_RATE").is_ok_and(|v| v == "1");
            let (sync_tx, sync_rx) = if sink.is_none() {
                let (tx, rx) = mpsc::channel();
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };
            let effective_bps = effective_bitrate_bps(bitrate_bps, width, height);
            let mut adaptive_qp = AdaptiveQp::new(effective_bps);
            if !allow_max_qp_cap {
                adaptive_qp.commit_cap(false, Instant::now());
            }
            let shared = Arc::new(CallbackShared {
                meta_queue: Mutex::new(VecDeque::with_capacity(8)),
                adaptive_qp: Mutex::new(adaptive_qp),
                sink,
                sync_tx,
            });
            let initial_qp = allow_max_qp_cap.then_some(max_qp_value).flatten();
            let enc = build_session(
                width,
                height,
                fps,
                effective_bps,
                initial_qp,
                bit_depth,
                strict_rate,
                shared.clone(),
            )?;
            Ok(Self {
                codec,
                width,
                height,
                fps,
                bitrate_bps: effective_bps,
                max_qp_value,
                allow_max_qp_cap,
                bit_depth,
                strict_rate,
                enc,
                scaler: None,
                ltr_tracker,
                shared,
                sync_rx,
                staging: Vec::new(),
                started: Instant::now(),
                last_wall: Duration::ZERO,
                last_pres: None,
                next_submit_id: 1,
            })
        }

        fn maybe_adapt_qp_cap(&mut self) -> bool {
            if !self.allow_max_qp_cap {
                return false;
            }
            let Some(qp_val) = self.max_qp_value else {
                return false;
            };
            let now = Instant::now();
            let Some((want_cap, last_second)) = self.shared.adaptive_qp.lock().desired_change(now)
            else {
                return false;
            };
            let next_qp = want_cap.then_some(qp_val);
            match build_session(
                self.width,
                self.height,
                self.fps,
                self.bitrate_bps,
                next_qp,
                self.bit_depth,
                self.strict_rate,
                self.shared.clone(),
            ) {
                Ok(new_enc) => {
                    log::info!(
                        "VideoToolbox adaptive QP cap -> {} (1s bytes={:.1} MB)",
                        if want_cap { "ON" } else { "OFF" },
                        last_second as f64 / (1024.0 * 1024.0)
                    );
                    self.enc = new_enc;
                    self.shared.adaptive_qp.lock().commit_cap(want_cap, now);
                    self.shared.meta_queue.lock().clear();
                    if let Some(ref ltr) = self.ltr_tracker {
                        ltr.lock().reset();
                    }
                    true
                }
                Err(e) => {
                    log::warn!("VideoToolbox adaptive QP swap failed: {e}");
                    false
                }
            }
        }

        fn next_presentation(&mut self) -> Duration {
            let elapsed = self.started.elapsed();
            let pres = advance_presentation(self.last_pres, self.last_wall, elapsed, self.fps);
            self.last_wall = elapsed;
            self.last_pres = Some(pres);
            pres
        }

        fn prepare_pixel_buffer(
            &mut self,
            frame: &CapturedFrame,
        ) -> Result<PixelBuffer, String> {
            if let Some(ref pb) = frame.native_pb {
                if pb.width() as u32 == self.width && pb.height() as u32 == self.height {
                    return Ok(pb.clone());
                }
                // Downscale using VTPixelTransferSession (kVTDownsamplingMode_Average): keeps
                // ~81% 12pt text contrast vs ScreenCaptureKit's blurry 23%.
                if self.scaler.is_none() {
                    self.scaler = Some(Scaler::new()?);
                }
                let dst = self
                    .enc
                    .pixel_buffer()
                    .ok_or_else(|| "VideoToolbox encoder has no pixel buffer pool".to_string())?;
                self.scaler.as_ref().unwrap().scale(pb, &dst)?;
                return Ok(dst);
            }
            if frame.width != self.width || frame.height != self.height {
                return Err("frame size changed".into());
            }
            let row_bytes = frame.width as usize * 4;
            let needed = row_bytes * frame.height as usize;
            self.staging.resize(needed, 0);
            for y in 0..frame.height as usize {
                let s = y * frame.stride;
                let d = y * row_bytes;
                self.staging[d..d + row_bytes].copy_from_slice(&frame.pixels[s..s + row_bytes]);
            }
            let mut pb_raw: *mut c_void = std::ptr::null_mut();
            let status = unsafe {
                CVPixelBufferCreateWithBytes(
                    std::ptr::null(),
                    frame.width as usize,
                    frame.height as usize,
                    K_CV_PIXEL_FORMAT_32BGRA,
                    self.staging.as_mut_ptr() as *mut c_void,
                    row_bytes,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    &mut pb_raw,
                )
            };
            if status != 0 || pb_raw.is_null() {
                return Err(format!("CVPixelBufferCreateWithBytes failed: {status}"));
            }
            Ok(unsafe { PixelBuffer::adopt_raw(pb_raw as _) })
        }
    }

    impl VideoEncoder for VtEncoder {
        fn codec(&self) -> WireVideoCodec {
            self.codec
        }

        fn in_flight(&self) -> usize {
            self.enc.in_flight()
        }

        fn set_bitrate(&mut self, bitrate_bps: u64) {
            let target = bitrate_bps.clamp(1_000_000, 160_000_000);
            let diff = target.abs_diff(self.bitrate_bps);
            // Skip tiny <5% jitter updates to avoid unnecessary VTSessionSetProperty churn.
            if diff.saturating_mul(20) < self.bitrate_bps.max(1) {
                return;
            }
            self.bitrate_bps = target;
            self.enc.set_bitrate(target);
        }

        fn set_max_qp_enabled(&mut self, enabled: bool) -> bool {
            if self.allow_max_qp_cap == enabled {
                return false;
            }
            self.allow_max_qp_cap = enabled;
            let Some(qp_val) = self.max_qp_value else {
                return false;
            };
            let next_qp = enabled.then_some(qp_val);
            match build_session(
                self.width,
                self.height,
                self.fps,
                self.bitrate_bps,
                next_qp,
                self.bit_depth,
                self.strict_rate,
                self.shared.clone(),
            ) {
                Ok(new_enc) => {
                    log::info!(
                        "VideoToolbox ABR max_qp -> {} (bitrate={:.1} Mbps)",
                        if enabled { "ON" } else { "OFF" },
                        self.bitrate_bps as f64 / 1_000_000.0
                    );
                    self.enc = new_enc;
                    let mut aqp = AdaptiveQp::new(self.bitrate_bps);
                    aqp.commit_cap(enabled, Instant::now());
                    *self.shared.adaptive_qp.lock() = aqp;
                    self.shared.meta_queue.lock().clear();
                    if let Some(ref ltr) = self.ltr_tracker {
                        ltr.lock().reset();
                    }
                    true
                }
                Err(e) => {
                    log::warn!("VideoToolbox ABR max_qp swap failed: {e}");
                    false
                }
            }
        }

        fn submit_async(
            &mut self,
            frame: &mut CapturedFrame,
            recovery: RecoveryRequest,
            meta: EncodedVideoMeta,
            _sink: &VideoOutputSink,
        ) -> Result<bool, String> {
            let (tw, th) = frame.stream_size();
            if tw != self.width || th != self.height {
                return Err("frame size changed".into());
            }
            let is_recovery = !matches!(recovery, RecoveryRequest::None);
            // Allow up to 2 frames overlapping in VideoToolbox for lower per-frame encode time
            // without ever letting an encoder queue build up.
            if !is_recovery && self.enc.in_flight() >= 2 {
                return Ok(false);
            }
            let swapped = self.maybe_adapt_qp_cap();
            let (ack_tokens, use_ltr_refresh) = if let Some(ref ltr) = self.ltr_tracker {
                let mut guard = ltr.lock();
                if swapped || matches!(recovery, RecoveryRequest::ForceIdr) {
                    guard.reset();
                    (Vec::new(), false)
                } else {
                    let acks = guard.take_acknowledged();
                    let refresh = self.enc.ltr_enabled()
                        && matches!(recovery, RecoveryRequest::LtrOrIdr)
                        && matches!(
                            guard.request_recovery_ns(now_ns()),
                            crate::Recovery::LtrRefresh
                        );
                    (acks, refresh)
                }
            } else {
                (Vec::new(), false)
            };
            let force_idr = swapped
                || matches!(recovery, RecoveryRequest::ForceIdr)
                || (matches!(recovery, RecoveryRequest::LtrOrIdr) && !use_ltr_refresh);
            let pb = self.prepare_pixel_buffer(frame)?;
            let pres = self.next_presentation();
            let submit_id = self.next_submit_id;
            self.next_submit_id = self.next_submit_id.wrapping_add(1).max(1);
            {
                let mut q = self.shared.meta_queue.lock();
                if q.len() >= 16 {
                    q.pop_front();
                }
                q.push_back((submit_id, meta));
            }
            let opts = EncodeOptions {
                force_idr,
                force_ltr_refresh: use_ltr_refresh,
                acknowledged_ltr_tokens: &ack_tokens,
            };
            if let Err(e) = self.enc.encode_with(&pb, pres, submit_id, opts) {
                let mut q = self.shared.meta_queue.lock();
                if let Some(pos) = q.iter().position(|(id, _)| *id == submit_id) {
                    q.remove(pos);
                }
                return Err(format!("VT encode: {e}"));
            }
            Ok(true)
        }

        fn encode(
            &mut self,
            frame: &CapturedFrame,
            force_keyframe: bool,
        ) -> Result<Option<(Vec<u8>, bool)>, String> {
            let (tw, th) = frame.stream_size();
            if tw != self.width || th != self.height {
                return Err("frame size changed".into());
            }
            let swapped = self.maybe_adapt_qp_cap();
            let key = force_keyframe || swapped;
            let pb = self.prepare_pixel_buffer(frame)?;
            let pres = self.next_presentation();
            let submit_id = self.next_submit_id;
            self.next_submit_id = self.next_submit_id.wrapping_add(1).max(1);
            self.enc
                .encode(&pb, pres, submit_id, key)
                .map_err(|e| format!("VT encode: {e}"))?;

            let Some(ref rx) = self.sync_rx else {
                return Ok(None);
            };
            let encoded = match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(e) => e,
                Err(_) => return Ok(None),
            };
            let annex_b = if let Some(mut cfg) = encoded.config_nals {
                cfg.reserve(encoded.data.len());
                cfg.extend_from_slice(&encoded.data);
                cfg
            } else {
                encoded.data
            };
            Ok(Some((annex_b, encoded.is_idr)))
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_ffmpeg {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::io::AsRawFd;
    use std::path::Path;
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::mpsc::{self, Receiver};
    use std::thread;
    use std::time::{Duration, Instant};

    /// Zero-latency hardware encoder subprocess auto-selecting NVENC (NVIDIA) or VA-API (Intel/AMD),
    /// using GPU color conversion (`scale_vaapi`) + AUD-delimited Access Unit framing.
    pub struct FfmpegHwEncoder {
        backend: &'static str,
        codec: WireVideoCodec,
        in_width: u32,
        in_height: u32,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u64,
        child: Child,
        stdin: ChildStdin,
        rx: Receiver<Vec<u8>>,
        pending: Vec<u8>,
        frames_sent: u64,
    }

    impl FfmpegHwEncoder {
        pub fn open(
            codec: WireVideoCodec,
            in_width: u32,
            in_height: u32,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u64,
        ) -> Result<Self, String> {
            let mut candidates: Vec<&'static str> = Vec::with_capacity(3);
            // Only attempt NVENC when an NVIDIA GPU device node is actually present; otherwise
            // ffmpeg stays alive until frame 1 and then dies with Broken pipe on Intel/AMD hosts.
            if Path::new("/dev/nvidia0").exists() {
                candidates.push("nvenc");
            }
            if Path::new("/dev/dri/renderD128").exists() {
                candidates.push("vaapi_lp");
                candidates.push("vaapi");
            }
            let mut last_err = String::from("no hardware encoder device found");
            for backend in candidates {
                match spawn_ffmpeg(
                    backend,
                    codec,
                    in_width,
                    in_height,
                    width,
                    height,
                    fps,
                    bitrate_bps,
                ) {
                    Ok(enc) => {
                        log::info!(
                            "hardware encoder started: {backend} ({codec:?} {in_width}x{in_height}->{width}x{height}@{fps})"
                        );
                        return Ok(enc);
                    }
                    Err(e) => {
                        log::warn!("Linux HW encoder candidate {backend} failed: {e}");
                        last_err = format!("{backend}: {e}");
                    }
                }
            }
            Err(last_err)
        }

        fn reopen_for_keyframe(&mut self) -> Result<(), String> {
            let fresh = spawn_ffmpeg(
                self.backend,
                self.codec,
                self.in_width,
                self.in_height,
                self.width,
                self.height,
                self.fps,
                self.bitrate_bps,
            )?;
            // Replacing `*self` cleanly invokes `Drop` on the old child process.
            *self = fresh;
            Ok(())
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_ffmpeg(
        backend: &'static str,
        codec: WireVideoCodec,
        in_width: u32,
        in_height: u32,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u64,
    ) -> Result<FfmpegHwEncoder, String> {
        let size = format!("{in_width}x{in_height}");
        let needs_scale = in_width != width || in_height != height;
        // Always upload and convert `bgr0 -> nv12` (4:2:0 Main profile, full-range BT.709) on the
        // GPU: without `scale_cuda=format=nv12`, `hevc_nvenc` encodes raw 4:4:4 RGB (`bgr0`),
        // which Apple VideoToolbox rejects with `-12909` (`kVTVideoDecoderBadDataErr`).
        let nvenc_vf = if needs_scale {
            format!(
                "format=bgr0,hwupload_cuda,scale_cuda=w={width}:h={height}:format=nv12:out_range=full:out_color_matrix=bt709"
            )
        } else {
            "format=bgr0,hwupload_cuda,scale_cuda=format=nv12:out_range=full:out_color_matrix=bt709"
                .to_owned()
        };
        let vaapi_vf = if needs_scale {
            format!(
                "format=bgr0,hwupload,scale_vaapi=w={width}:h={height}:format=nv12:out_range=full:out_color_matrix=bt709"
            )
        } else {
            "format=bgr0,hwupload,scale_vaapi=format=nv12:out_range=full:out_color_matrix=bt709"
                .to_owned()
        };
        let fps_s = fps.max(1).to_string();
        let br_s = format!("{}k", (bitrate_bps / 1000).clamp(500, 120_000));
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-probesize",
            "32",
            "-analyzeduration",
            "0",
            "-fflags",
            "+nobuffer+genpts",
            "-flags",
            "low_delay",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgr0",
            "-s",
            &size,
            "-framerate",
            &fps_s,
            "-i",
            "pipe:0",
            "-fps_mode",
            "passthrough",
        ]);
        // NOTE: Do NOT pass `-aud 1` to Intel VA-API HEVC: iHD/FFmpeg writes a corrupted
        // `00 00 03 00 01 46` emulation-prevention byte sequence before P-frame AUDs!
        match (backend, codec) {
            ("nvenc", WireVideoCodec::H264) => {
                cmd.args([
                    "-vf", &nvenc_vf,
                    "-c:v", "h264_nvenc", "-preset", "p1", "-tune", "ull",
                    "-zerolatency", "1", "-delay", "0", "-bf", "0", "-g", "600",
                    "-rc", "vbr", "-cq", "20", "-b:v", &br_s,
                    "-fflags", "+flush_packets", "-flush_packets", "1", "-f", "h264", "pipe:1",
                ]);
            }
            ("nvenc", WireVideoCodec::Hevc) => {
                cmd.args([
                    "-vf", &nvenc_vf,
                    "-c:v", "hevc_nvenc", "-preset", "p1", "-tune", "ull",
                    "-zerolatency", "1", "-delay", "0", "-bf", "0", "-g", "600",
                    "-rc", "vbr", "-cq", "20", "-b:v", &br_s,
                    "-fflags", "+flush_packets", "-flush_packets", "1", "-f", "hevc", "pipe:1",
                ]);
            }
            ("vaapi_lp", WireVideoCodec::H264) => {
                cmd.args([
                    "-vaapi_device", "/dev/dri/renderD128",
                    "-vf", &vaapi_vf,
                    "-c:v", "h264_vaapi", "-low_power", "1", "-compression_level", "7",
                    "-async_depth", "1", "-rc_mode", "CQP", "-qp", "20", "-bf", "0", "-g", "600",
                    "-fflags", "+flush_packets", "-flush_packets", "1", "-f", "h264", "pipe:1",
                ]);
            }
            ("vaapi_lp", WireVideoCodec::Hevc) => {
                cmd.args([
                    "-vaapi_device", "/dev/dri/renderD128",
                    "-vf", &vaapi_vf,
                    "-c:v", "hevc_vaapi", "-low_power", "1", "-compression_level", "7",
                    "-async_depth", "1", "-rc_mode", "CQP", "-qp", "20", "-bf", "0", "-g", "600",
                    "-fflags", "+flush_packets", "-flush_packets", "1", "-f", "hevc", "pipe:1",
                ]);
            }
            ("vaapi", WireVideoCodec::H264) => {
                cmd.args([
                    "-vaapi_device", "/dev/dri/renderD128",
                    "-vf", &vaapi_vf,
                    "-c:v", "h264_vaapi", "-compression_level", "7",
                    "-async_depth", "1", "-rc_mode", "CQP", "-qp", "20", "-bf", "0", "-g", "600",
                    "-fflags", "+flush_packets", "-flush_packets", "1", "-f", "h264", "pipe:1",
                ]);
            }
            ("vaapi", WireVideoCodec::Hevc) => {
                cmd.args([
                    "-vaapi_device", "/dev/dri/renderD128",
                    "-vf", &vaapi_vf,
                    "-c:v", "hevc_vaapi", "-compression_level", "7",
                    "-async_depth", "1", "-rc_mode", "CQP", "-qp", "20", "-bf", "0", "-g", "600",
                    "-fflags", "+flush_packets", "-flush_packets", "1", "-f", "hevc", "pipe:1",
                ]);
            }
            _ => return Err("unsupported backend".into()),
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn ffmpeg: {e}"))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let mut stdout = child.stdout.take().ok_or("no stdout")?;
        // Best-effort enlarge pipe buffers (1 MiB in, 256 KiB out) to slash raw-frame write
        // context switches and prevent large IDR packets from splitting across tiny pipe reads.
        unsafe {
            let _ = libc::fcntl(stdin.as_raw_fd(), libc::F_SETPIPE_SZ, 1024 * 1024);
            let _ = libc::fcntl(stdout.as_raw_fd(), libc::F_SETPIPE_SZ, 256 * 1024);
        }
        if let Some(stderr) = child.stderr.take() {
            let _ = thread::Builder::new()
                .name("crandesk-ffmpeg-err".into())
                .spawn(move || {
                    for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                        if !line.trim().is_empty() {
                            log::warn!("ffmpeg({backend}): {line}");
                        }
                    }
                });
        }
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        thread::Builder::new()
            .name("crandesk-ffmpeg-rx".into())
            .spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                while let Ok(n) = stdout.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("spawn reader: {e}"))?;

        thread::sleep(Duration::from_millis(50));
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("ffmpeg exited early: {status}"));
        }

        Ok(FfmpegHwEncoder {
            backend,
            codec,
            in_width,
            in_height,
            width,
            height,
            fps,
            bitrate_bps,
            child,
            stdin,
            rx,
            pending: Vec::with_capacity(128 * 1024),
            frames_sent: 0,
        })
    }

    impl Drop for FfmpegHwEncoder {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl FfmpegHwEncoder {
        fn write_frame(&mut self, frame: &CapturedFrame) -> Result<(), String> {
            let row_bytes = frame.width as usize * 4;
            if frame.stride == row_bytes {
                self.stdin
                    .write_all(&frame.pixels[..row_bytes * frame.height as usize])
                    .map_err(|e| format!("ffmpeg write: {e}"))?;
            } else {
                for y in 0..frame.height as usize {
                    let s = y * frame.stride;
                    self.stdin
                        .write_all(&frame.pixels[s..s + row_bytes])
                        .map_err(|e| format!("ffmpeg write: {e}"))?;
                }
            }
            self.stdin.flush().map_err(|e| format!("ffmpeg flush: {e}"))
        }
    }

    impl VideoEncoder for FfmpegHwEncoder {
        fn codec(&self) -> WireVideoCodec {
            self.codec
        }

        fn encode(
            &mut self,
            frame: &CapturedFrame,
            force_keyframe: bool,
        ) -> Result<Option<(Vec<u8>, bool)>, String> {
            let (tw, th) = frame.stream_size();
            if frame.width != self.in_width
                || frame.height != self.in_height
                || tw != self.width
                || th != self.height
            {
                return Err("frame size changed".into());
            }
            if force_keyframe && self.frames_sent > 0 {
                self.reopen_for_keyframe()?;
            }
            self.write_frame(frame)?;

            // First frame after spawn pays CUDA/VA-API pipeline init (~150-500 ms) before emitting
            // the full IDR; steady-state frames finish in 3-60 ms (including ultrawide pipe write).
            let first_wait = if self.frames_sent == 0 {
                Duration::from_millis(650)
            } else {
                Duration::from_millis(180)
            };
            if self.pending.is_empty() {
                let first_chunk = match self.rx.recv_timeout(first_wait) {
                    Ok(chunk) => Some(chunk),
                    Err(_) if self.frames_sent == 0 => {
                        // Fallback prime in case a driver's filtergraph buffers 1 frame on cold start.
                        self.write_frame(frame)?;
                        self.rx.recv_timeout(Duration::from_millis(500)).ok()
                    }
                    Err(_) => None,
                };
                let Some(chunk) = first_chunk else {
                    return Ok(None);
                };
                self.pending.extend_from_slice(&chunk);
            }
            // Drain pipe chunks until we have a complete Access Unit (at least one VCL slice NAL,
            // never stopping after a prefix-only SEI/VPS/SPS write), and split deterministically
            // if a second AU has already started so two frames are NEVER glued into one packet.
            let mut last_len = self.pending.len();
            let drain_deadline = Instant::now() + Duration::from_millis(120);
            loop {
                if let Some((au, keyframe)) =
                    super::split_first_access_unit(&mut self.pending, self.codec, false)
                {
                    self.frames_sent += 1;
                    return Ok(Some((au, keyframe)));
                }
                let has_vcl = super::has_vcl_nal(&self.pending, self.codec);
                let gap = if !has_vcl {
                    Duration::from_millis(25)
                } else if last_len >= 16 * 1024 || self.frames_sent == 0 {
                    Duration::from_millis(8)
                } else {
                    Duration::from_millis(2)
                };
                if Instant::now() >= drain_deadline {
                    break;
                }
                match self.rx.recv_timeout(gap) {
                    Ok(more) => {
                        last_len = more.len();
                        self.pending.extend_from_slice(&more);
                    }
                    Err(_) if has_vcl => break,
                    Err(_) => break,
                }
            }
            if let Some((au, keyframe)) =
                super::split_first_access_unit(&mut self.pending, self.codec, true)
            {
                self.frames_sent += 1;
                return Ok(Some((au, keyframe)));
            }
            Ok(None)
        }
    }
}

/// Returns true if `data` contains at least one Annex-B VCL slice NAL unit for `codec`.
#[allow(dead_code)]
pub(crate) fn has_vcl_nal(data: &[u8], codec: WireVideoCodec) -> bool {
    for (_, hdr) in annex_b_nals(data) {
        if is_vcl_nal(data, hdr, codec) {
            return true;
        }
    }
    false
}

/// Extracts the first complete Annex-B Access Unit from `buf`, leaving any subsequent AU intact.
///
/// - When `flush_tail` is `false`, only splits when a clear boundary to a SECOND AU is present.
/// - When `flush_tail` is `true` (e.g. pipe went idle after draining), emits the buffered AU
///   as long as it contains at least one VCL slice NAL.
#[allow(dead_code)]
pub(crate) fn split_first_access_unit(
    buf: &mut Vec<u8>,
    codec: WireVideoCodec,
    flush_tail: bool,
) -> Option<(Vec<u8>, bool)> {
    let nals = annex_b_nals(buf);
    let mut seen_vcl = false;
    let mut has_key = false;
    for &(sc_off, hdr) in &nals {
        let vcl = is_vcl_nal(buf, hdr, codec);
        let prefix = is_prefix_delim_nal(buf, hdr, codec);
        let first_slice = vcl && is_first_slice_in_pic(buf, hdr, codec);
        if seen_vcl && (prefix || first_slice) {
            let au: Vec<u8> = buf.drain(..sc_off).collect();
            return Some((au, has_key));
        }
        if vcl {
            seen_vcl = true;
        }
        if is_key_nal(buf, hdr, codec) {
            has_key = true;
        }
    }
    if flush_tail && seen_vcl {
        let au = std::mem::take(buf);
        return Some((au, has_key));
    }
    None
}

fn annex_b_nals(data: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                let hdr = i + 3;
                if hdr < data.len() {
                    out.push((i, hdr));
                }
                i = hdr + 1;
                continue;
            }
            if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                let hdr = i + 4;
                if hdr < data.len() {
                    out.push((i, hdr));
                }
                i = hdr + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn is_vcl_nal(data: &[u8], hdr: usize, codec: WireVideoCodec) -> bool {
    match codec {
        WireVideoCodec::H264 => matches!(data[hdr] & 0x1f, 1..=5),
        WireVideoCodec::Hevc => ((data[hdr] >> 1) & 0x3f) <= 31,
    }
}

fn is_key_nal(data: &[u8], hdr: usize, codec: WireVideoCodec) -> bool {
    match codec {
        WireVideoCodec::H264 => matches!(data[hdr] & 0x1f, 5 | 7),
        WireVideoCodec::Hevc => {
            let nt = (data[hdr] >> 1) & 0x3f;
            (16..=21).contains(&nt) || nt == 32
        }
    }
}

fn is_prefix_delim_nal(data: &[u8], hdr: usize, codec: WireVideoCodec) -> bool {
    match codec {
        WireVideoCodec::H264 => matches!(data[hdr] & 0x1f, 6..=9),
        WireVideoCodec::Hevc => matches!((data[hdr] >> 1) & 0x3f, 32..=35 | 39),
    }
}

fn is_first_slice_in_pic(data: &[u8], hdr: usize, codec: WireVideoCodec) -> bool {
    match codec {
        // H.264 slice_header starts with ue(v) `first_mb_in_slice`; value 0 has leading bit 1.
        WireVideoCodec::H264 => hdr + 1 < data.len() && (data[hdr + 1] & 0x80) != 0,
        // HEVC slice_segment_header starts with 1-bit `first_slice_segment_in_pic_flag` after 2B header.
        WireVideoCodec::Hevc => hdr + 2 < data.len() && (data[hdr + 2] & 0x80) != 0,
    }
}

#[cfg(test)]
mod annex_b_tests {
    use super::*;

    #[test]
    fn splits_nvenc_hevc_idr_and_sei_prefixed_pframes_without_gluing_or_chopping() {
        // Prefix-only chunk (SEI without VCL slice) must NOT be emitted early.
        let mut buf = vec![0, 0, 0, 1, 0x4e, 0x01, 0x01, 0x03];
        assert!(!has_vcl_nal(&buf, WireVideoCodec::Hevc));
        assert_eq!(split_first_access_unit(&mut buf, WireVideoCodec::Hevc, true), None);

        // Two glued NVENC HEVC AUs: [VPS, SPS, PPS, SEI, IDR] + [SEI, TRAIL_R] + [TRAIL_R]
        let au0: Vec<u8> = [
            &[0u8, 0, 0, 1, 0x40, 0x01, 0x0c][..], // VPS (32)
            &[0, 0, 0, 1, 0x42, 0x01, 0x01],       // SPS (33)
            &[0, 0, 0, 1, 0x44, 0x01, 0xc0],       // PPS (34)
            &[0, 0, 0, 1, 0x4e, 0x01, 0x01],       // PREFIX_SEI (39)
            &[0, 0, 0, 1, 0x26, 0x01, 0xaf, 0x17], // IDR_W_RADL (19), first_slice=1
        ]
        .concat();
        let au1: Vec<u8> = [
            &[0u8, 0, 0, 1, 0x4e, 0x01, 0x02][..], // PREFIX_SEI (39)
            &[0, 0, 0, 1, 0x02, 0x01, 0xd0, 0x08], // TRAIL_R (1), first_slice=1
        ]
        .concat();
        let au2: Vec<u8> = vec![0, 0, 0, 1, 0x02, 0x01, 0xd0, 0x10]; // VA-API style TRAIL_R without SEI

        let mut combined = [au0.as_slice(), au1.as_slice(), au2.as_slice()].concat();
        assert_eq!(
            split_first_access_unit(&mut combined, WireVideoCodec::Hevc, false),
            Some((au0, true))
        );
        assert_eq!(
            split_first_access_unit(&mut combined, WireVideoCodec::Hevc, false),
            Some((au1, false))
        );
        // Only au2 remains: non-flushing waits, flushing emits it cleanly.
        assert_eq!(split_first_access_unit(&mut combined, WireVideoCodec::Hevc, false), None);
        assert_eq!(
            split_first_access_unit(&mut combined, WireVideoCodec::Hevc, true),
            Some((au2, false))
        );
        assert!(combined.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn effective_bitrate_scales_by_resolution_and_presentation_caps_idle_gaps() {
        use super::macos_vt::{advance_presentation, effective_bitrate_bps};
        use std::time::Duration;

        // 720p scales down to the 10 Mbps floor instead of keeping a 60 Mbps 4K budget.
        assert_eq!(effective_bitrate_bps(60_000_000, 1280, 720), 10_000_000);
        // 3200x1800 is ~69.4% of 4K pixel area (~41.6 Mbps).
        let qhd_plus = effective_bitrate_bps(60_000_000, 3200, 1800);
        assert!(
            (40_000_000..=43_000_000).contains(&qhd_plus),
            "expected ~41.7 Mbps for 3200x1800, got {qhd_plus}"
        );
        // 4K keeps full 60 Mbps budget.
        assert_eq!(effective_bitrate_bps(60_000_000, 3840, 2160), 60_000_000);

        // First frame starts at t=0; active 60 fps delta is preserved; 2 s idle pause is capped
        // at 2 frame periods (~33.3 ms) so VideoToolbox never accrues a multi-MB burst budget.
        let p0 = advance_presentation(None, Duration::ZERO, Duration::from_millis(5), 60);
        assert_eq!(p0, Duration::ZERO);
        let p1 = advance_presentation(
            Some(p0),
            Duration::from_millis(5),
            Duration::from_millis(21),
            60,
        );
        assert_eq!(p1, Duration::from_millis(16));
        let p2 = advance_presentation(
            Some(p1),
            Duration::from_millis(21),
            Duration::from_millis(2021),
            60,
        );
        let delta = p2 - p1;
        assert!(
            delta >= Duration::from_millis(32) && delta <= Duration::from_millis(35),
            "expected capped ~33.3 ms step after 2s pause, got {delta:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn in_place_bitrate_drop_preserves_still_region_and_progressive_p_frames_refine() {
        use cranvr_vt::{BitDepth, ChromaLocation, Decoder, Encoder, EncoderConfig, PixelBuffer};
        use std::sync::mpsc;
        use std::time::Duration;

        let w = 640usize;
        let h = 360usize;
        let make_frame = |phase: usize| -> (PixelBuffer, Vec<u8>) {
            let mut pb = PixelBuffer::new_bgra(w, h).unwrap();
            let mut ref_y = vec![0u8; w * h];
            pb.with_bgra_mut(|data, stride| {
                for y in 0..h {
                    let row = &mut data[y * stride..y * stride + w * 4];
                    for x in 0..w {
                        let moving = x >= (w * 65 / 100);
                        let (r, g, b) = if !moving {
                            let line = (y % 20) < 10;
                            let stroke = ((x % 8) == 1 || (y % 20) == 2) && ((x % 8) < 6);
                            if line && stroke {
                                (235u8, 238u8, 244u8)
                            } else {
                                (26u8, 28u8, 34u8)
                            }
                        } else {
                            let sy = y.wrapping_add(phase * 17);
                            let line = (sy % 20) < 10;
                            let stroke = ((x % 8) == 1 || (sy % 20) == 2) && ((x % 8) < 6);
                            if line && stroke {
                                (245u8, 200u8, 100u8)
                            } else {
                                (32u8, 36u8, 46u8)
                            }
                        };
                        let o = x * 4;
                        row[o] = b;
                        row[o + 1] = g;
                        row[o + 2] = r;
                        row[o + 3] = 255;
                        let yf = 0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32;
                        ref_y[y * w + x] = yf.round().clamp(0.0, 255.0) as u8;
                    }
                }
            });
            (pb, ref_y)
        };
        let psnr_region = |a: &[u8], b: &[u8], x0: usize, x1: usize| -> f64 {
            let mut sum = 0.0f64;
            let mut cnt = 0u64;
            for y in 0..h {
                for x in x0..x1 {
                    let d = a[y * w + x] as f64 - b[y * w + x] as f64;
                    sum += d * d;
                    cnt += 1;
                }
            }
            let mse = sum / cnt.max(1) as f64;
            if mse <= 1e-9 {
                99.0
            } else {
                10.0 * (255.0 * 255.0 / mse).log10()
            }
        };

        let frames: Vec<(PixelBuffer, Vec<u8>)> = (0..8).map(make_frame).collect();
        let cfg = EncoderConfig {
            width: w as u32,
            height: h as u32,
            fps: 30.0,
            bitrate_bps: 3_000_000,
            full_range: true,
            strict_rate: false,
            key_every: None,
            max_qp: None,
            real_time: true,
            chroma_location: ChromaLocation::Left,
            bit_depth: BitDepth::Eight444,
        };
        let (tx, rx) = mpsc::channel();
        let enc = Encoder::new(&cfg, tx).unwrap();
        let (dtx, drx) = mpsc::channel();
        let mut dec: Option<Decoder> = None;

        let mut run_one = |i: usize, phase: usize, key: bool| -> (f64, f64) {
            let (ref pb, ref ref_y) = frames[phase];
            enc.encode(
                pb,
                Duration::from_micros(i as u64 * 33_333),
                i as u64 + 1,
                key,
            )
            .unwrap();
            let ef = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if dec.is_none() {
                dec = Some(
                    Decoder::with_luma(ef.config_nals.as_ref().unwrap(), dtx.clone()).unwrap(),
                );
            }
            dec.as_mut()
                .unwrap()
                .decode(ef.timestamp_ns, &ef.data)
                .unwrap();
            let df = drx.recv_timeout(Duration::from_secs(5)).unwrap();
            (
                psnr_region(ref_y, &df.luma, 0, w * 65 / 100),
                psnr_region(ref_y, &df.luma, w * 65 / 100, w),
            )
        };

        let (still_idr, _) = run_one(0, 0, true);
        enc.set_bitrate(10_000_000);
        let mut still_refined = still_idr;
        for i in 1..=6 {
            let (sp, _) = run_one(i, 0, false);
            still_refined = sp;
        }
        assert!(
            still_refined >= still_idr,
            "progressive P-frames must improve or preserve still PSNR ({still_idr:.1} -> {still_refined:.1} dB)"
        );

        // Drop bitrate IN-PLACE to 600 kbps while the right 35% scrolls: the still left 65% must
        // NEVER blur!
        enc.set_bitrate(600_000);
        let mut still_min = 99.0f64;
        let mut move_during = 0.0f64;
        for i in 7..=16 {
            let (sp, mp) = run_one(i, (i - 6) % 8, false);
            still_min = still_min.min(sp);
            move_during = mp;
        }
        assert!(
            still_min >= still_refined - 0.5,
            "still desktop regions must not blur during in-place motion throttle ({still_refined:.1} -> min {still_min:.1} dB)"
        );

        // Once motion stops, lifting bitrate in-place with P-frames (NO IDR) refines the moved area.
        enc.set_bitrate(10_000_000);
        let mut move_refined = move_during;
        for i in 17..=22 {
            let (_, mp) = run_one(i, 2, false);
            move_refined = mp;
        }
        assert!(
            move_refined >= 38.0,
            "post-motion progressive P-frames must converge to >=38 dB, got {move_refined:.1} dB"
        );
    }
}
