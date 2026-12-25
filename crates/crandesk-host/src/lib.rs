//! Platform host backends and low-latency streaming server for CranDesk.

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
    pub fn ensure_pixels(&mut self) {
        #[cfg(target_os = "macos")]
        if self.pixels.is_empty()
            && let Some(ref pb) = self.native_pb
            && let Some(copied) = pb.with_pixels(|data, stride| (stride, data.to_vec()))
        {
            self.stride = copied.0;
            self.pixels = copied.1;
        }
    }
}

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
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_keyframe: bool,
    ) -> Result<Option<(Vec<u8>, bool)>, String>;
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
