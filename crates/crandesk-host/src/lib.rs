//! Platform host backends and low-latency streaming server for CranDesk.

pub mod clipboard;
pub mod server;
pub mod synthetic;
pub mod video_enc;

#[cfg(target_os = "android")]
pub mod android;
#[cfg(target_os = "ios")]
pub mod ios;
#[cfg(target_os = "linux")]
pub mod lavc_enc;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;

/// Negotiated hardware video chroma/bit-depth profile for a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VideoProfile {
    /// 8-bit 4:2:0 (`HEVC Main` / `H.264 High`): universal baseline compatibility.
    #[default]
    Yuv420_8,
    /// 10-bit 4:2:0 (`HEVC Main10` / `P010` / `xf20`): 4x precision, eliminates banding.
    Yuv420_10,
    /// 8-bit 4:4:4 (`HEVC Main444` / `444f` / `rext`): full-resolution chroma for crisp colored text.
    Yuv444_8,
}

use crandesk_proto::message::{DisplayInfo, InputAction, Key, WireVideoCodec, mods};
use crandesk_proto::wire::CursorPos;
use std::time::Duration;

/// Pre-encoded Annex-B hardware video access unit produced directly by an OS zero-copy
/// capture->encode pipeline (e.g. Android `VirtualDisplay -> Surface -> MediaCodec` or iOS
/// ReplayKit `RPBroadcastSampleHandler -> VideoToolbox`).
pub struct PreEncodedVideo {
    pub codec: WireVideoCodec,
    pub is_key: bool,
    pub annex_b: Vec<u8>,
}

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
    /// Pre-encoded Annex-B access unit bypassing host software/subprocess encoding.
    pub pre_encoded: Option<PreEncodedVideo>,
    /// Optional OS-reported dirty rectangles `(x, y, w, h)` (e.g. XDamage).
    pub damage_rects: Option<Vec<(u32, u32, u32, u32)>>,
    /// True when the OS cursor is already composited into `pixels`.
    pub cursor_baked: bool,
    pub t_capture_ns: u64,
    /// Rolling `1..=7` tag identifying the active crop region for this captured frame (`0` = unset).
    pub region_tag: u8,
    /// True when this frame is the first capture after a region/display reconfiguration and must
    /// be encoded as a full IDR keyframe so viewers cleanly synchronize.
    pub force_idr: bool,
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
            const K_444F: u32 = 0x3434_3466;
            #[link(name = "CoreVideo", kind = "framework")]
            unsafe extern "C" {
                fn CVPixelBufferGetPixelFormatType(buf: *mut std::ffi::c_void) -> u32;
            }
            let fmt = unsafe { CVPixelBufferGetPixelFormatType(pb.raw() as *mut std::ffi::c_void) };
            if fmt == K_420F || fmt == K_444F {
                let is_444 = fmt == K_444F;
                let (w, h) = (self.width as usize, self.height as usize);
                if let Some(bgra) = pb.with_planes(|y_plane, y_stride, uv_plane, uv_stride| {
                    let mut out = vec![0u8; w * h * 4];
                    for row in 0..h {
                        let yr = &y_plane[row * y_stride..];
                        let uv_row = if is_444 { row } else { row / 2 };
                        let uvr = &uv_plane[uv_row * uv_stride..];
                        let dst = &mut out[row * w * 4..(row + 1) * w * 4];
                        for col in 0..w {
                            let y = yr[col] as i32;
                            let uv_idx = if is_444 { col * 2 } else { col & !1 };
                            let cb = uvr[uv_idx] as i32 - 128;
                            let cr = uvr[uv_idx + 1] as i32 - 128;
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

pub use cranvr_proto::ltr::{LtrTracker, Recovery};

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
    pub region_tag: u8,
    pub encoder_gen: u64,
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
    /// Selects the preferred hardware video chroma/bit-depth profile for zero-copy capture.
    fn set_video_profile(&mut self, _profile: VideoProfile) {}
    /// Crops capture & encoding to a normalized region `[0.0, 1.0]` in full-display space.
    fn set_region(&mut self, _x: f32, _y: f32, _w: f32, _h: f32) {}
    /// Crops capture & encoding to a normalized region and stamps resulting frames with `tag`
    /// (`1..=7`) so viewers can drop GPU zoom-preview transforms on the exact VSync frame.
    fn set_region_tagged(&mut self, x: f32, y: f32, w: f32, h: f32, _tag: u8) {
        self.set_region(x, y, w, h);
    }
    /// Informs the capturer of the viewer's physical viewport pixels so zoomed crops stay sharp
    /// at 1:1 native viewer resolution without wasting encoder/decoder budget.
    fn set_client_viewport(&mut self, _width_px: u32, _height_px: u32) {}
    /// Current target encoded output dimensions `(stream_w, stream_h)` when known.
    fn current_stream_size(&self) -> Option<(u32, u32)> {
        None
    }
    /// Requests the capturer to emit a fresh frame immediately even if the desktop is static
    /// (used by recovery IDR requests on X11 when `XDamage` has no pending dirty regions).
    fn request_static_capture(&mut self) {}
    /// Requests an immediate hardware IDR keyframe from capturers that produce pre-encoded
    /// hardware video streams (e.g. Android `MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME` or
    /// iOS ReplayKit `VideoToolbox`).
    fn request_keyframe(&mut self) {}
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
        frame: &mut CapturedFrame,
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
    /// Adjusts target bitrate dynamically in-place (zero session reopen when supported).
    fn set_bitrate(&mut self, _bitrate_bps: u64) {}
    /// Enables or disables the desktop crispness `max_qp` ceiling; returns `true` when the
    /// encoder reopened its session (so the caller should force an IDR).
    fn set_max_qp_enabled(&mut self, _enabled: bool) -> bool {
        false
    }
    /// Waits up to `timeout` until the encoder worker is idle so poll-based capturers (Linux X11
    /// `XShmGetImage`) capture fresh pixels right when the encoder is ready rather than queuing
    /// stale frames in a mailbox or contending on PCIe/GPU bandwidth.
    fn wait_idle(&self, _timeout: Duration) {}
}

/// Creates the best native capturer, cursor tracker, and input injector for this OS.
pub fn open_native_backend(
    synthetic: bool,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<(Box<dyn ScreenCapturer>, Box<dyn InputInjector>, Box<dyn CursorCapturer>), String> {
    open_native_backend_with_profile(synthetic, width, height, fps, true, VideoProfile::Yuv420_8)
}

/// Creates the best native capturer, cursor tracker, and input injector pre-configured for the
/// negotiated `prefer_yuv` and `video_profile` (avoiding an extra async stream reconfiguration
/// round-trip at session startup on macOS ScreenCaptureKit).
pub fn open_native_backend_with_profile(
    synthetic: bool,
    width: u32,
    height: u32,
    fps: u32,
    prefer_yuv: bool,
    video_profile: VideoProfile,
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
        let cap = macos::MacCapturer::new_with_profile(None, fps, prefer_yuv, video_profile)?;
        return Ok((
            Box::new(cap),
            Box::new(macos::MacInput::new()),
            Box::new(macos::MacCursor::new()),
        ));
    }

    #[cfg(not(target_os = "macos"))]
    let _ = (prefer_yuv, video_profile);

    #[cfg(target_os = "linux")]
    {
        let cap = linux::X11Capturer::new(0)?;
        let inj = linux::X11Input::new()?;
        let cur = linux::X11Cursor::new()?;
        return Ok((Box::new(cap), Box::new(inj), Box::new(cur)));
    }

    #[cfg(target_os = "android")]
    {
        return android::open_backend();
    }

    #[cfg(target_os = "ios")]
    {
        return ios::open_backend();
    }

    #[cfg(not(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "android",
        target_os = "ios"
    )))]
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

/// Maps a platform-independent [`Key`] to an Android `KeyEvent.KEYCODE_*` constant.
pub fn map_key_to_android_keycode(key: Key) -> Option<i32> {
    Some(match key {
        Key::Char(b) => match b.to_ascii_lowercase() {
            b'0' => 7,
            b'1' => 8,
            b'2' => 9,
            b'3' => 10,
            b'4' => 11,
            b'5' => 12,
            b'6' => 13,
            b'7' => 14,
            b'8' => 15,
            b'9' => 16,
            b'a'..=b'z' => 29 + (b.to_ascii_lowercase() - b'a') as i32,
            b',' => 55,
            b'.' => 56,
            b' ' => 62,
            b'`' => 68,
            b'-' => 69,
            b'=' => 70,
            b'[' => 71,
            b']' => 72,
            b'\\' => 73,
            b';' => 74,
            b'\'' => 75,
            b'/' => 76,
            _ => return None,
        },
        Key::Enter => 66,
        Key::Escape => 111,
        Key::Backspace => 67,
        Key::Tab => 61,
        Key::Space => 62,
        Key::Delete => 112,
        Key::Home => 122,
        Key::End => 123,
        Key::PageUp => 92,
        Key::PageDown => 93,
        Key::Left => 21,
        Key::Right => 22,
        Key::Up => 19,
        Key::Down => 20,
        Key::ShiftLeft => 59,
        Key::ShiftRight => 60,
        Key::ControlLeft => 113,
        Key::ControlRight => 114,
        Key::AltLeft => 57,
        Key::AltRight => 58,
        Key::MetaLeft => 117,
        Key::MetaRight => 118,
        Key::CapsLock => 115,
        Key::F1 => 131,
        Key::F2 => 132,
        Key::F3 => 133,
        Key::F4 => 134,
        Key::F5 => 135,
        Key::F6 => 136,
        Key::F7 => 137,
        Key::F8 => 138,
        Key::F9 => 139,
        Key::F10 => 140,
        Key::F11 => 141,
        Key::F12 => 142,
        Key::Raw(code) => code as i32,
    })
}

/// Maps CranDesk modifier bits (`mods::*`) to Android `KeyEvent.META_*` flags.
pub fn map_mods_to_android_meta(modifiers: u8) -> i32 {
    let mut meta = 0i32;
    if modifiers & mods::SHIFT != 0 {
        meta |= 0x0000_0001 | 0x0000_0040; // META_SHIFT_ON | META_SHIFT_LEFT_ON
    }
    if modifiers & mods::ALT != 0 {
        meta |= 0x0000_0002 | 0x0000_0010; // META_ALT_ON | META_ALT_LEFT_ON
    }
    if modifiers & mods::CTRL != 0 {
        meta |= 0x0000_1000 | 0x0000_2000; // META_CTRL_ON | META_CTRL_LEFT_ON
    }
    if modifiers & mods::META != 0 {
        meta |= 0x0001_0000 | 0x0002_0000; // META_META_ON | META_META_LEFT_ON
    }
    meta
}

/// Computes optimal GPU-scaled output dimensions `(out_w, out_h)` for a Linux X11 crop of
/// `(crop_w, crop_h)` given optional `client_viewport_px`.
///
/// Caps ultrawide / multi-monitor desktops (e.g. `5760x2160`) to 4K HEVC Level 5.1 limits
/// (`<= 4096` per axis and `<= 3840x2160` total pixels) AND scales down to exact 1:1 visible
/// viewer pixels (e.g. phone screens) without ever upscaling past the captured source pixels.
pub fn compute_linux_stream_size(
    crop_w: u32,
    crop_h: u32,
    client_viewport_px: Option<(u32, u32)>,
) -> (u32, u32) {
    const MAX_DIM: f64 = 4096.0;
    const MAX_PIXELS: f64 = (3840 * 2160) as f64;
    let cw = crop_w.max(160) as f64;
    let ch = crop_h.max(120) as f64;
    let mut scale = (MAX_DIM / cw).min(MAX_DIM / ch).min(1.0);
    let area = (cw * scale) * (ch * scale);
    if area > MAX_PIXELS {
        scale *= (MAX_PIXELS / area).sqrt();
    }
    if let Some((vw, vh)) = client_viewport_px
        && vw >= 180
        && vh >= 180
    {
        let fit = (vw as f64 / cw).min(vh as f64 / ch);
        if fit < scale {
            scale = fit.max(160.0 / cw).max(120.0 / ch);
        }
    }
    if scale >= 0.999 {
        return ((crop_w & !1).max(160), (crop_h & !1).max(120));
    }
    let out_w = (((cw * scale).round() as u32) & !1).clamp(160, crop_w.max(160));
    let out_h = (((ch * scale).round() as u32) & !1).clamp(120, crop_h.max(120));
    (out_w, out_h)
}

#[cfg(test)]
mod tests {
    use super::compute_linux_stream_size;

    #[test]
    fn linux_stream_size_caps_ultrawide_5760x2160_and_adapts_to_phone_viewport() {
        // Without viewport hint, 5760x2160 (12.4 MP) scales down inside 4K Level 5.1 budget.
        let (w_desk, h_desk) = compute_linux_stream_size(5760, 2160, None);
        assert!(w_desk <= 4096 && h_desk <= 2160, "got {w_desk}x{h_desk}");
        assert!((w_desk as u64) * (h_desk as u64) <= 3840 * 2160 + 8192);
        assert_eq!(w_desk % 2, 0);
        assert_eq!(h_desk % 2, 0);

        // Unzoomed iPhone viewport (1320x2868) fits 5760x2160 width to 1320x494!
        let (w_ph, h_ph) = compute_linux_stream_size(5760, 2160, Some((1320, 2868)));
        assert_eq!((w_ph, h_ph), (1320, 494));

        // 1080p host (1920x1080) with 4K desktop viewport never upscales past native 1920x1080.
        assert_eq!(
            compute_linux_stream_size(1920, 1080, Some((3840, 2160))),
            (1920, 1080)
        );
        // 1080p host with portrait iPhone (1320x2868) scales cleanly to 1320x742.
        assert_eq!(
            compute_linux_stream_size(1920, 1080, Some((1320, 2868))),
            (1320, 742)
        );
    }

    #[test]
    fn android_keycode_and_modifier_mapping_covers_typing_and_navigation() {
        use super::{map_key_to_android_keycode, map_mods_to_android_meta};
        use crandesk_proto::message::{Key, mods};

        assert_eq!(map_key_to_android_keycode(Key::Char(b'a')), Some(29));
        assert_eq!(map_key_to_android_keycode(Key::Char(b'Z')), Some(54));
        assert_eq!(map_key_to_android_keycode(Key::Enter), Some(66));
        assert_eq!(map_key_to_android_keycode(Key::Backspace), Some(67));
        assert_eq!(map_key_to_android_keycode(Key::Escape), Some(111));
        assert_eq!(map_key_to_android_keycode(Key::Home), Some(122));
        let meta = map_mods_to_android_meta(mods::SHIFT | mods::CTRL);
        assert_ne!(meta & 0x0000_0001, 0);
        assert_ne!(meta & 0x0000_1000, 0);
    }
}
