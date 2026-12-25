//! Hardware low-latency H.264/HEVC encoder wrappers (`cranvr-vt` on macOS, VA-API/NVENC on Linux).

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::CapturedFrame;
use crate::VideoEncoder;
use crandesk_proto::message::WireVideoCodec;

/// Attempts to create a hardware low-latency encoder for `codec`.
/// Returns `None` if no hardware encoder is available on this machine (tiles mode still works).
pub fn open_video_encoder(
    codec: WireVideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u64,
) -> Option<Box<dyn VideoEncoder>> {
    #[cfg(target_os = "macos")]
    {
        return match macos_vt::VtEncoder::open(codec, width, height, fps, bitrate_bps) {
            Ok(e) => {
                log::info!("VideoToolbox {codec:?} encoder opened ({width}x{height}@{fps})");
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
        let _ = (codec, width, height, fps, bitrate_bps);
        None
    }
}

#[cfg(target_os = "macos")]
mod macos_vt {
    use super::*;
    use cranvr_vt::{BitDepth, ChromaLocation, EncodedFrame, Encoder, EncoderConfig, PixelBuffer};
    use std::ffi::c_void;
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

    pub struct VtEncoder {
        codec: WireVideoCodec,
        width: u32,
        height: u32,
        enc: Encoder,
        rx: Receiver<EncodedFrame>,
        staging: Vec<u8>,
        started: Instant,
    }

    impl VtEncoder {
        pub fn open(
            codec: WireVideoCodec,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u64,
        ) -> Result<Self, String> {
            // `cranvr-vt` encodes HEVC Main/Main10 with VideoToolbox low-latency tuning.
            if codec != WireVideoCodec::Hevc {
                return Err("macOS cranvr-vt encoder is HEVC-only".into());
            }
            let (tx, rx) = mpsc::channel();
            let cfg = EncoderConfig {
                width: width.max(16),
                height: height.max(16),
                fps: fps.clamp(1, 240) as f32,
                bitrate_bps: bitrate_bps.clamp(500_000, 120_000_000),
                full_range: true,
                strict_rate: false,
                key_every: Some(Duration::from_secs(2)),
                max_qp: Some(24),
                real_time: true,
                chroma_location: ChromaLocation::Left,
                bit_depth: BitDepth::Eight,
            };
            let enc = Encoder::new(&cfg, tx)
                .map_err(|e| format!("VideoToolbox encoder init: {e}"))?;
            Ok(Self {
                codec,
                width,
                height,
                enc,
                rx,
                staging: Vec::new(),
                started: Instant::now(),
            })
        }
    }

    impl VideoEncoder for VtEncoder {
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
            let pres = self.started.elapsed();
            if let Some(ref pb) = frame.native_pb {
                // Zero-copy IOSurface -> VideoToolbox hardware encode (skips ~30 MB/frame CPU memcpy).
                self.enc
                    .encode(pb, pres, frame.t_capture_ns, force_keyframe)
                    .map_err(|e| format!("VT encode: {e}"))?;
            } else {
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
                let pb = unsafe { PixelBuffer::adopt_raw(pb_raw as _) };
                self.enc
                    .encode(&pb, pres, frame.t_capture_ns, force_keyframe)
                    .map_err(|e| format!("VT encode: {e}"))?;
            }

            let encoded = match self.rx.recv_timeout(Duration::from_millis(25)) {
                Ok(e) => e,
                Err(_) => return Ok(None),
            };
            let mut annex_b = Vec::with_capacity(
                encoded.config_nals.as_ref().map_or(0, Vec::len) + encoded.data.len(),
            );
            if let Some(cfg) = encoded.config_nals {
                annex_b.extend_from_slice(&cfg);
            }
            annex_b.extend_from_slice(&encoded.data);
            Ok(Some((annex_b, encoded.is_idr)))
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_ffmpeg {
    use super::*;
    use std::io::{Read, Write};
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::mpsc::{self, Receiver};
    use std::thread;
    use std::time::{Duration, Instant};

    /// Zero-latency hardware encoder subprocess auto-selecting NVENC (NVIDIA) or VA-API (Intel/AMD).
    pub struct FfmpegHwEncoder {
        codec: WireVideoCodec,
        child: Child,
        stdin: ChildStdin,
        rx: Receiver<Vec<u8>>,
        pending: Vec<u8>,
    }

    impl FfmpegHwEncoder {
        pub fn open(
            codec: WireVideoCodec,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u64,
        ) -> Result<Self, String> {
            let candidates: &[&str] = match codec {
                WireVideoCodec::H264 => &["nvenc", "vaapi"],
                WireVideoCodec::Hevc => &["nvenc", "vaapi"],
            };
            let mut last_err = String::from("no hardware encoder available");
            for backend in candidates {
                match spawn_ffmpeg(*backend, codec, width, height, fps, bitrate_bps) {
                    Ok(enc) => {
                        log::info!("hardware encoder started: {backend} ({codec:?} {width}x{height}@{fps})");
                        return Ok(enc);
                    }
                    Err(e) => {
                        last_err = format!("{backend}: {e}");
                    }
                }
            }
            Err(last_err)
        }
    }

    fn spawn_ffmpeg(
        backend: &str,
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
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgr0",
            "-s",
            &size,
            "-r",
            &fps_s,
            "-i",
            "pipe:0",
        ]);
        match (backend, codec) {
            ("nvenc", WireVideoCodec::H264) => {
                cmd.args([
                    "-c:v", "h264_nvenc", "-preset", "p1", "-tune", "ull",
                    "-zerolatency", "1", "-delay", "0", "-bf", "0", "-g", "120",
                    "-rc", "cbr", "-b:v", &br_s, "-f", "h264", "pipe:1",
                ]);
            }
            ("nvenc", WireVideoCodec::Hevc) => {
                cmd.args([
                    "-c:v", "hevc_nvenc", "-preset", "p1", "-tune", "ull",
                    "-zerolatency", "1", "-delay", "0", "-bf", "0", "-g", "120",
                    "-rc", "cbr", "-b:v", &br_s, "-f", "hevc", "pipe:1",
                ]);
            }
            ("vaapi", WireVideoCodec::H264) => {
                cmd.args([
                    "-vaapi_device", "/dev/dri/renderD128",
                    "-vf", "format=nv12,hwupload",
                    "-c:v", "h264_vaapi", "-bf", "0", "-g", "120",
                    "-low_power", "1", "-b:v", &br_s, "-f", "h264", "pipe:1",
                ]);
            }
            ("vaapi", WireVideoCodec::Hevc) => {
                cmd.args([
                    "-vaapi_device", "/dev/dri/renderD128",
                    "-vf", "format=nv12,hwupload",
                    "-c:v", "hevc_vaapi", "-bf", "0", "-g", "120",
                    "-low_power", "1", "-b:v", &br_s, "-f", "hevc", "pipe:1",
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

        // Wait briefly to detect immediate init failure (e.g. no NVIDIA GPU on Intel host).
        thread::sleep(Duration::from_millis(80));
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("ffmpeg exited early: {status}"));
        }

        Ok(FfmpegHwEncoder {
            codec,
            child,
            stdin,
            rx,
            pending: Vec::new(),
        })
    }

    impl Drop for FfmpegHwEncoder {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl VideoEncoder for FfmpegHwEncoder {
        fn codec(&self) -> WireVideoCodec {
            self.codec
        }

        fn encode(
            &mut self,
            frame: &CapturedFrame,
            _force_keyframe: bool,
        ) -> Result<Option<(Vec<u8>, bool)>, String> {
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
            let _ = self.stdin.flush();

            self.pending.clear();
            match self.rx.recv_timeout(Duration::from_millis(25)) {
                Ok(chunk) => self.pending.extend_from_slice(&chunk),
                Err(_) => return Ok(None),
            }
            while let Ok(more) = self.rx.try_recv() {
                self.pending.extend_from_slice(&more);
            }
            if self.pending.is_empty() {
                return Ok(None);
            }
            let keyframe = contains_key_nal(&self.pending, self.codec);
            Ok(Some((self.pending.clone(), keyframe)))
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
