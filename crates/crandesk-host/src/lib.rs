//! Platform host backends and low-latency streaming server for CranDesk.

pub mod clipboard;
pub mod server;
pub mod synthetic;
pub mod video_enc;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;

use crandesk_proto::message::{DisplayInfo, InputAction, WireVideoCodec};
use crandesk_proto::wire::CursorPos;
use std::time::Duration;

/// One captured display frame ready for dirty-tile or hardware video encoding.
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    /// Desired encoded output dimensions (equals `width`/`height` unless hardware downscaling via
    /// `VTPixelTransferSession` is requested to avoid blurry ScreenCaptureKit scaling).
    pub target_width: u32,
    pub target_height: u32,
    pub stride: usize,
    pub is_bgra: bool,
    pub pixels: Vec<u8>,
    /// Native zero-copy GPU pixel buffer on macOS (`IOSurface` from ScreenCaptureKit).
    #[cfg(target_os = "macos")]
    pub native_pb: Option<cranvr_vt::PixelBuffer>,
    /// Optional OS-reported dirty rectangles `(x, y, w, h)` (e.g. XDamage).
    pub damage_rects: Option<Vec<(u32, u32, u32, u32)>>,
    /// True when the OS cursor is already composited into `pixels`.
    pub cursor_baked: bool,
    pub t_capture_ns: u64,
}

impl CapturedFrame {
    /// Effective encoded output dimensions for this frame.
    pub fn stream_size(&self) -> (u32, u32) {
        let tw = if self.target_width > 0 { self.target_width } else { self.width };
        let th = if self.target_height > 0 { self.target_height } else { self.height };
        (tw, th)
    }

    /// Returns true when this frame carries a zero-copy native GPU buffer for hardware encoding.
    pub fn has_native_pb(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.native_pb.is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Materializes CPU `pixels` from the native GPU buffer on demand (only needed for Tile mode).
    /// Handles both `32BGRA` and transitional `420f` (NV12 full-range) ScreenCaptureKit frames.
    pub fn ensure_pixels(&mut self) {
        #[cfg(target_os = "macos")]
        if self.pixels.is_empty()
            && let Some(ref pb) = self.native_pb
        {
            const K_420F: u32 = 0x3432_3066;
            #[link(name = "CoreVideo", kind = "framework")]
            unsafe extern "C" {
                fn CVPixelBufferGetPixelFormatType(buf: *mut std::ffi::c_void) -> u32;
            }
            let fmt = unsafe { CVPixelBufferGetPixelFormatType(pb.raw() as *mut std::ffi::c_void) };
            if fmt == K_420F {
                let (w, h) = (self.width as usize, self.height as usize);
                if let Some(bgra) = pb.with_planes(|y_plane, y_stride, uv_plane, uv_stride| {
                    let mut out = vec![0u8; w * h * 4];
                    for row in 0..h {
                        let yr = &y_plane[row * y_stride..];
                        let uvr = &uv_plane[(row / 2) * uv_stride..];
                        let dst = &mut out[row * w * 4..(row + 1) * w * 4];
                        for col in 0..w {
                            let y = yr[col] as i32;
                            let cb = uvr[col & !1] as i32 - 128;
                            let cr = uvr[(col & !1) + 1] as i32 - 128;
                            // Full-range BT.709 integer approximation.
                            let r = (y + ((403 * cr) >> 8)).clamp(0, 255) as u8;
                            let g = (y - ((48 * cb + 120 * cr) >> 8)).clamp(0, 255) as u8;
                            let b = (y + ((475 * cb) >> 8)).clamp(0, 255) as u8;
                            let di = col * 4;
                            dst[di] = b;
                            dst[di + 1] = g;
                            dst[di + 2] = r;
                            dst[di + 3] = 255;
                        }
                    }
                    out
                }) {
                    self.stride = w * 4;
                    self.is_bgra = true;
                    self.pixels = bgra;
                }
            } else if let Some(copied) = pb.with_pixels(|data, stride| (stride, data.to_vec())) {
                self.stride = copied.0;
                self.is_bgra = true;
                self.pixels = copied.1;
            }
        }
    }
}

/// Tracks VideoToolbox Long-Term Reference (LTR) tokens across async encode callbacks,
/// UDP feedback ACKs, and frame submission so packet loss recovers via a ~15 KB LTR P-frame
/// instead of a 250 KB IDR spike. If a second loss happens within 500 ms before post-refresh
/// confirmation, automatically escalates to a full IDR so the decoder can never stay stuck.
#[derive(Default)]
pub struct LtrTracker {
    sent: std::collections::VecDeque<(u32, i64, u64)>,
    pending_acks: Vec<i64>,
    has_confirmed: bool,
    last_refresh_ns: Option<u64>,
}

const LTR_IDR_ESCALATION_NS: u64 = 500_000_000;

impl LtrTracker {
    pub fn record_sent(&mut self, frame_seq: u32, token: i64) {
        if self.sent.len() >= 24 {
            self.sent.pop_front();
        }
        self.sent
            .push_back((frame_seq, token, crandesk_proto::now_ns()));
    }

    /// Marks any LTR frame with `seq <= frame_seq` as received by the client.
    pub fn ack_frame(&mut self, frame_seq: u32) {
        while let Some(&(seq, tok, sent_ns)) = self.sent.front() {
            if seq <= frame_seq {
                self.sent.pop_front();
                if !self.pending_acks.contains(&tok) {
                    self.pending_acks.push(tok);
                }
                self.has_confirmed = true;
                if self.last_refresh_ns.is_some_and(|at| sent_ns >= at) {
                    self.last_refresh_ns = None;
                }
            } else {
                break;
            }
        }
    }

    pub fn take_pending_acks(&mut self) -> Vec<i64> {
        std::mem::take(&mut self.pending_acks)
    }

    /// Returns `true` if a lightweight LTR refresh P-frame can be used for this loss event;
    /// returns `false` (and resets state) when escalating to a full IDR.
    pub fn try_use_ltr_refresh(&mut self) -> bool {
        let now = crandesk_proto::now_ns();
        let ok = self.has_confirmed
            && self
                .last_refresh_ns
                .is_none_or(|at| now.saturating_sub(at) >= LTR_IDR_ESCALATION_NS);
        if ok {
            self.last_refresh_ns = Some(now);
            true
        } else {
            self.reset();
            false
        }
    }

    pub fn reset(&mut self) {
        self.sent.clear();
        self.pending_acks.clear();
        self.has_confirmed = false;
        self.last_refresh_ns = None;
    }
}

/// Recovery hint passed into [`VideoEncoder::submit_async`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryRequest {
    None,
    /// Packet loss recovery: use a tiny LTR-referenced P-frame when an acknowledged LTR
    /// exists, otherwise fall back to a full IDR keyframe.
    LtrOrIdr,
    /// Hard decoder reset / session start / resolution change: must emit a full IDR + VPS/SPS/PPS.
    ForceIdr,
}

/// Metadata carried through an asynchronous hardware video encoder for each submitted frame.
#[derive(Clone, Copy, Debug)]
pub struct EncodedVideoMeta {
    pub width: u16,
    pub height: u16,
    pub codec: WireVideoCodec,
    pub cursor_baked: bool,
    pub ack_input_seq: u32,
    pub t_capture_ns: u64,
}

/// One completed Annex-B access unit delivered asynchronously from a hardware encoder.
pub struct EncodedVideoUnit {
    pub au: Vec<u8>,
    pub is_key: bool,
    pub is_ltr_refresh: bool,
    pub ltr_token: Option<i64>,
    pub t_encode_ns: u64,
    pub meta: EncodedVideoMeta,
}

/// Callback invoked immediately on encoder completion (e.g. VideoToolbox callback thread).
pub type VideoOutputSink = std::sync::Arc<dyn Fn(EncodedVideoUnit) + Send + Sync>;

/// Newly discovered cursor bitmap referenced by `CursorPos::cursor_id`.
#[derive(Clone, Debug)]
pub struct CursorBitmapData {
    pub id: u64,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: i16,
    pub hotspot_y: i16,
    pub rgba: Vec<u8>,
}

/// Screen capture backend trait.
pub trait ScreenCapturer: Send {
    fn displays(&self) -> Vec<DisplayInfo>;
    fn select_display(&mut self, index: u8) -> Result<(), String>;
    fn set_prefer_yuv(&mut self, _yuv: bool) {}
    /// Crops capture & encoding to a normalized region `[0.0, 1.0]` in full-display space.
    fn set_region(&mut self, _x: f32, _y: f32, _w: f32, _h: f32) {}
    /// Informs the capturer of the viewer's physical viewport pixels so zoomed crops stay sharp
    /// at 1:1 native viewer resolution without wasting encoder/decoder budget.
    fn set_client_viewport(&mut self, _width_px: u32, _height_px: u32) {}
    fn capture(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, String>;
}

/// Input injection backend trait.
pub trait InputInjector: Send {
    fn inject(&mut self, action: &InputAction, display: &DisplayInfo);
}

/// Independent cursor tracking backend trait.
pub trait CursorCapturer: Send {
    fn poll(&mut self, display: &DisplayInfo) -> Option<(CursorPos, Option<CursorBitmapData>)>;
}

/// Hardware or fast video encoder trait.
pub trait VideoEncoder: Send {
    fn codec(&self) -> WireVideoCodec;
    /// Synchronous encode fallback (used by tests or encoders without async callbacks).
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_keyframe: bool,
    ) -> Result<Option<(Vec<u8>, bool)>, String>;
    /// Submits a frame for asynchronous pipelined encoding when the backend supports a
    /// completion callback; returns `Ok(true)` if submitted, `Ok(false)` if dropped due to
    /// backpressure (encoder already busy), or `Err` on fatal encoder error.
    fn submit_async(
        &mut self,
        frame: &CapturedFrame,
        recovery: RecoveryRequest,
        meta: EncodedVideoMeta,
        sink: &VideoOutputSink,
    ) -> Result<bool, String> {
        let force_keyframe = !matches!(recovery, RecoveryRequest::None);
        if let Some((au, is_key)) = self.encode(frame, force_keyframe)? {
            sink(EncodedVideoUnit {
                au,
                is_key,
                is_ltr_refresh: false,
                ltr_token: None,
                t_encode_ns: crandesk_proto::now_ns(),
                meta,
            });
            Ok(true)
        } else {
            Ok(false)
        }
    }
    /// Number of frames currently in flight inside the hardware encoder.
    fn in_flight(&self) -> usize {
        0
    }
}

/// Creates the best native capturer, cursor tracker, and input injector for this OS.
pub fn open_native_backend(
    synthetic: bool,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<(Box<dyn ScreenCapturer>, Box<dyn InputInjector>, Box<dyn CursorCapturer>), String> {
    if synthetic {
        let cap = synthetic::SyntheticCapturer::new(width, height, fps);
        let shared = cap.shared_cursor();
        return Ok((
            Box::new(cap),
            Box::new(synthetic::SyntheticInput::new(shared.clone())),
            Box::new(synthetic::SyntheticCursor::new(shared)),
        ));
    }

    #[cfg(target_os = "macos")]
    {
        let cap = macos::MacCapturer::new(None, fps)?;
        return Ok((
            Box::new(cap),
            Box::new(macos::MacInput::new()),
            Box::new(macos::MacCursor::new()),
        ));
    }

    #[cfg(target_os = "linux")]
    {
        let cap = linux::X11Capturer::new(0)?;
        let inj = linux::X11Input::new()?;
        let cur = linux::X11Cursor::new()?;
        return Ok((Box::new(cap), Box::new(inj), Box::new(cur)));
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let cap = synthetic::SyntheticCapturer::new(width, height, fps);
        let shared = cap.shared_cursor();
        Ok((
            Box::new(cap),
            Box::new(synthetic::SyntheticInput::new(shared.clone())),
            Box::new(synthetic::SyntheticCursor::new(shared)),
        ))
    }
}
