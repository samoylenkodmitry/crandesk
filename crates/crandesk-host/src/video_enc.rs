//! Hardware low-latency H.264/HEVC encoder wrappers (`cranvr-vt` on macOS, VA-API/NVENC on Linux).

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::CapturedFrame;
#[cfg(target_os = "macos")]
use crate::{EncodedVideoMeta, EncodedVideoUnit, LtrTracker, RecoveryRequest};
use crate::{VideoEncoder, VideoOutputSink};
use crandesk_proto::message::WireVideoCodec;
#[cfg(target_os = "macos")]
use parking_lot::Mutex;
#[cfg(target_os = "macos")]
use std::sync::Arc;

/// Attempts to create a hardware low-latency encoder for `codec`.
/// When `sink` is provided, macOS `VtEncoder` delivers finished frames directly from VideoToolbox's
/// hardware completion thread (pipelined async encode with zero main-thread blocking wait).
/// Returns `None` if no hardware encoder is available on this machine (tiles mode still works).
pub fn open_video_encoder(
    codec: WireVideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u64,
    sink: Option<VideoOutputSink>,
    #[cfg(target_os = "macos")] ltr_tracker: Option<Arc<Mutex<LtrTracker>>>,
    #[cfg(not(target_os = "macos"))] _ltr_tracker: Option<()>,
) -> Option<Box<dyn VideoEncoder>> {
    #[cfg(target_os = "macos")]
    {
        return match macos_vt::VtEncoder::open(
            codec,
            width,
            height,
            fps,
            bitrate_bps,
            sink,
            ltr_tracker,
        ) {
            Ok(e) => {
                log::info!(
                    "VideoToolbox {codec:?} encoder opened ({width}x{height}@{fps}, ltr={})",
                    e.ltr_enabled()
                );
                Some(Box::new(e) as Box<dyn VideoEncoder>)
            }
            Err(err) => {
                log::warn!("VideoToolbox {codec:?} encoder unavailable: {err}");
                None
            }
        };
    }
    #[cfg(target_os = "linux")]
    {
        let _ = sink;
        return match linux_ffmpeg::FfmpegHwEncoder::open(codec, width, height, fps, bitrate_bps) {
            Ok(e) => Some(Box::new(e) as Box<dyn VideoEncoder>),
            Err(err) => {
                log::warn!("Linux HW {codec:?} encoder unavailable: {err}");
                None
            }
        };
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (codec, width, height, fps, bitrate_bps, sink);
        None
    }
}

#[cfg(target_os = "macos")]
mod macos_vt {
    use super::*;
    use crandesk_proto::now_ns;
    use cranvr_vt::{
        BitDepth, ChromaLocation, EncodeOptions, EncodedFrame, Encoder, EncoderConfig, PixelBuffer,
        Scaler,
    };
    use parking_lot::Mutex;
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::sync::Arc;
    use std::sync::mpsc::{self, Receiver};
    use std::time::{Duration, Instant};

    const K_CV_PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241;
    /// Proven desktop text crispness floor (~39 dB text quality, matching cranvr desktop.rs).
    const DEFAULT_MAX_QP: u8 = 18;
    const RATE_WINDOW: Duration = Duration::from_secs(1);
    /// Drop max_qp cap when 1-second non-IDR output exceeds 2.5x target bitrate (e.g. full-screen video).
    const CAP_OFF_HALVES: u64 = 5;
    /// Re-enable max_qp cap once 1-second output settles below bitrate / 8.
    const CAP_BACK_DIV: u64 = 8;
    const SWAP_GAP: Duration = Duration::from_secs(1);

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
        rate_window: Mutex<VecDeque<(Instant, u64)>>,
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
        ten_bit: bool,
        strict_rate: bool,
        capped: bool,
        cap_changed: Option<Instant>,
        enc: Encoder,
        scaler: Option<Scaler>,
        ltr_tracker: Option<Arc<Mutex<LtrTracker>>>,
        shared: Arc<CallbackShared>,
        sync_rx: Option<Receiver<EncodedFrame>>,
        staging: Vec<u8>,
        started: Instant,
        last_pres: Option<Duration>,
        next_submit_id: u64,
    }

    fn build_session(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u64,
        max_qp: Option<u8>,
        ten_bit: bool,
        strict_rate: bool,
        shared: Arc<CallbackShared>,
    ) -> Result<Encoder, String> {
        let cfg = EncoderConfig {
            width: width.max(16),
            height: height.max(16),
            fps: fps.clamp(1, 240) as f32,
            bitrate_bps: bitrate_bps.clamp(500_000, 120_000_000),
            full_range: true,
            strict_rate,
            // Pure on-demand IDR: zero periodic 2 s bitrate/latency spikes.
            // Receivers request an IDR (or LTR refresh) immediately on packet loss or session start.
            key_every: None,
            max_qp,
            real_time: true,
            chroma_location: ChromaLocation::Left,
            bit_depth: if ten_bit {
                BitDepth::Ten
            } else {
                BitDepth::Eight
            },
        };
        Encoder::with_ltr_output(&cfg, move |encoded| {
            let now = Instant::now();
            if !encoded.is_idr {
                let mut rw = shared.rate_window.lock();
                rw.push_back((now, encoded.data.len() as u64));
                while rw
                    .front()
                    .is_some_and(|(at, _)| now.duration_since(*at) > RATE_WINDOW)
                {
                    rw.pop_front();
                }
            }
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

        pub fn open(
            codec: WireVideoCodec,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u64,
            sink: Option<VideoOutputSink>,
            ltr_tracker: Option<Arc<Mutex<LtrTracker>>>,
        ) -> Result<Self, String> {
            // `cranvr-vt` encodes HEVC Main/Main10 with VideoToolbox low-latency tuning.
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
                None => Some(DEFAULT_MAX_QP),
            };
            let ten_bit = std::env::var("CRANDESK_HEVC_10BIT").is_ok_and(|v| v == "1");
            // Default `strict_rate = false`: benchmarked 6.2 ms faster at 4K (10.5 vs 16.7 ms) and
            // 1.6 ms faster at 1080p (3.0 vs 4.6 ms) on Apple Silicon. Opt-in via
            // `CRANDESK_VT_STRICT_RATE=1` to enable hardware LTR on lossy links.
            let strict_rate = std::env::var("CRANDESK_VT_STRICT_RATE").is_ok_and(|v| v == "1");
            let (sync_tx, sync_rx) = if sink.is_none() {
                let (tx, rx) = mpsc::channel();
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };
            let shared = Arc::new(CallbackShared {
                meta_queue: Mutex::new(VecDeque::with_capacity(8)),
                rate_window: Mutex::new(VecDeque::with_capacity(128)),
                sink,
                sync_tx,
            });
            let capped = max_qp_value.is_some();
            let enc = build_session(
                width,
                height,
                fps,
                bitrate_bps,
                max_qp_value,
                ten_bit,
                strict_rate,
                shared.clone(),
            )?;
            Ok(Self {
                codec,
                width,
                height,
                fps,
                bitrate_bps,
                max_qp_value,
                ten_bit,
                strict_rate,
                capped,
                cap_changed: None,
                enc,
                scaler: None,
                ltr_tracker,
                shared,
                sync_rx,
                staging: Vec::new(),
                started: Instant::now(),
                last_pres: None,
                next_submit_id: 1,
            })
        }

        fn maybe_adapt_qp_cap(&mut self) -> bool {
            let Some(qp_val) = self.max_qp_value else {
                return false;
            };
            let now = Instant::now();
            if self
                .cap_changed
                .is_some_and(|at| now.duration_since(at) < SWAP_GAP)
            {
                return false;
            }
            let last_second: u64 = {
                let mut rw = self.shared.rate_window.lock();
                while rw
                    .front()
                    .is_some_and(|(at, _)| now.duration_since(*at) > RATE_WINDOW)
                {
                    rw.pop_front();
                }
                rw.iter().map(|(_, b)| *b).sum()
            };
            let budget = self.bitrate_bps / 8;
            let want_cap = if self.capped {
                last_second <= budget.saturating_mul(CAP_OFF_HALVES) / 2
            } else {
                last_second < budget / CAP_BACK_DIV
            };
            if want_cap == self.capped {
                return false;
            }
            let next_qp = want_cap.then_some(qp_val);
            match build_session(
                self.width,
                self.height,
                self.fps,
                self.bitrate_bps,
                next_qp,
                self.ten_bit,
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
                    self.capped = want_cap;
                    self.cap_changed = Some(now);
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
            let pres = self
                .last_pres
                .map_or(elapsed, |last| elapsed.max(last + Duration::from_micros(1)));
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

        fn submit_async(
            &mut self,
            frame: &CapturedFrame,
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
                    let acks = guard.take_pending_acks();
                    let refresh = self.enc.ltr_enabled()
                        && matches!(recovery, RecoveryRequest::LtrOrIdr)
                        && guard.try_use_ltr_refresh();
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
    use std::time::Duration;

    /// Zero-latency hardware encoder subprocess auto-selecting NVENC (NVIDIA) or VA-API (Intel/AMD),
    /// using GPU color conversion (`scale_vaapi`) + AUD-delimited Access Unit framing.
    pub struct FfmpegHwEncoder {
        backend: &'static str,
        codec: WireVideoCodec,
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
                match spawn_ffmpeg(backend, codec, width, height, fps, bitrate_bps) {
                    Ok(enc) => {
                        log::info!(
                            "hardware encoder started: {backend} ({codec:?} {width}x{height}@{fps})"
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

    fn spawn_ffmpeg(
        backend: &'static str,
        codec: WireVideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u64,
    ) -> Result<FfmpegHwEncoder, String> {
        let size = format!("{width}x{height}");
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
                    "-c:v", "h264_nvenc", "-preset", "p1", "-tune", "ull",
                    "-zerolatency", "1", "-delay", "0", "-bf", "0", "-g", "600",
                    "-rc", "vbr", "-cq", "20", "-b:v", &br_s,
                    "-fflags", "+flush_packets", "-flush_packets", "1", "-f", "h264", "pipe:1",
                ]);
            }
            ("nvenc", WireVideoCodec::Hevc) => {
                cmd.args([
                    "-c:v", "hevc_nvenc", "-preset", "p1", "-tune", "ull",
                    "-zerolatency", "1", "-delay", "0", "-bf", "0", "-g", "600",
                    "-rc", "vbr", "-cq", "20", "-b:v", &br_s,
                    "-fflags", "+flush_packets", "-flush_packets", "1", "-f", "hevc", "pipe:1",
                ]);
            }
            ("vaapi_lp", WireVideoCodec::H264) => {
                cmd.args([
                    "-vaapi_device", "/dev/dri/renderD128",
                    "-vf", "format=bgr0,hwupload,scale_vaapi=format=nv12:out_range=full:out_color_matrix=bt709",
                    "-c:v", "h264_vaapi", "-low_power", "1", "-compression_level", "7",
                    "-async_depth", "1", "-rc_mode", "CQP", "-qp", "20", "-bf", "0", "-g", "600",
                    "-fflags", "+flush_packets", "-flush_packets", "1", "-f", "h264", "pipe:1",
                ]);
            }
            ("vaapi_lp", WireVideoCodec::Hevc) => {
                cmd.args([
                    "-vaapi_device", "/dev/dri/renderD128",
                    "-vf", "format=bgr0,hwupload,scale_vaapi=format=nv12:out_range=full:out_color_matrix=bt709",
                    "-c:v", "hevc_vaapi", "-low_power", "1", "-compression_level", "7",
                    "-async_depth", "1", "-rc_mode", "CQP", "-qp", "20", "-bf", "0", "-g", "600",
                    "-fflags", "+flush_packets", "-flush_packets", "1", "-f", "hevc", "pipe:1",
                ]);
            }
            ("vaapi", WireVideoCodec::H264) => {
                cmd.args([
                    "-vaapi_device", "/dev/dri/renderD128",
                    "-vf", "format=bgr0,hwupload,scale_vaapi=format=nv12:out_range=full:out_color_matrix=bt709",
                    "-c:v", "h264_vaapi", "-compression_level", "7",
                    "-async_depth", "1", "-rc_mode", "CQP", "-qp", "20", "-bf", "0", "-g", "600",
                    "-fflags", "+flush_packets", "-flush_packets", "1", "-f", "h264", "pipe:1",
                ]);
            }
            ("vaapi", WireVideoCodec::Hevc) => {
                cmd.args([
                    "-vaapi_device", "/dev/dri/renderD128",
                    "-vf", "format=bgr0,hwupload,scale_vaapi=format=nv12:out_range=full:out_color_matrix=bt709",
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
            if frame.width != self.width || frame.height != self.height {
                return Err("frame size changed".into());
            }
            if force_keyframe && self.frames_sent > 0 {
                self.reopen_for_keyframe()?;
            }
            self.write_frame(frame)?;

            // First frame after spawn pays VA-API pipeline init (~80-180 ms) before emitting
            // the full IDR; steady-state frames finish in 3-20 ms.
            let first_wait = if self.frames_sent == 0 {
                Duration::from_millis(350)
            } else {
                Duration::from_millis(45)
            };
            let first_chunk = match self.rx.recv_timeout(first_wait) {
                Ok(chunk) => Some(chunk),
                Err(_) if self.frames_sent == 0 => {
                    // Fallback prime in case a driver's filtergraph buffers 1 frame on cold start.
                    self.write_frame(frame)?;
                    self.rx.recv_timeout(Duration::from_millis(200)).ok()
                }
                Err(_) => None,
            };
            let Some(chunk) = first_chunk else {
                return Ok(None);
            };
            let mut last_len = chunk.len();
            self.pending.extend_from_slice(&chunk);
            // With `-fflags +flush_packets`, FFmpeg flushes each packet in contiguous 32 KiB
            // writes (or a single short write for small P-frames). Keep draining while full
            // pipe chunks arrive so large desktop IDRs are never split mid-NALU.
            loop {
                let gap = if last_len >= 16 * 1024 || self.frames_sent == 0 {
                    Duration::from_millis(6)
                } else {
                    Duration::from_micros(250)
                };
                match self.rx.recv_timeout(gap) {
                    Ok(more) => {
                        last_len = more.len();
                        self.pending.extend_from_slice(&more);
                    }
                    Err(_) => break,
                }
            }
            if self.pending.is_empty() {
                return Ok(None);
            }
            let au = std::mem::take(&mut self.pending);
            self.frames_sent += 1;
            let keyframe = contains_key_nal(&au, self.codec);
            Ok(Some((au, keyframe)))
        }
    }

    fn contains_key_nal(data: &[u8], codec: WireVideoCodec) -> bool {
        let mut i = 0usize;
        while i + 4 < data.len() {
            let start = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                i + 3
            } else if i + 5 < data.len()
                && data[i] == 0
                && data[i + 1] == 0
                && data[i + 2] == 0
                && data[i + 3] == 1
            {
                i + 4
            } else {
                i += 1;
                continue;
            };
            if start < data.len() {
                match codec {
                    WireVideoCodec::H264 => {
                        let nal = data[start] & 0x1f;
                        if nal == 5 || nal == 7 {
                            return true;
                        }
                    }
                    WireVideoCodec::Hevc => {
                        let nal = (data[start] >> 1) & 0x3f;
                        if (16..=21).contains(&nal) || nal == 32 {
                            return true;
                        }
                    }
                }
            }
            i = start + 1;
        }
        false
    }
}
