//! macOS ultra-low-latency host backend:
//! - ScreenCaptureKit live display capture (reusing the exact pattern from `cranvr/host`)
//! - `CGEventPost` direct mouse/scroll/keyboard injection
//! - Independent cursor position polling via `CGEventGetLocation`

use crate::{CapturedFrame, CursorBitmapData, CursorCapturer, InputInjector, ScreenCapturer};
use block2::RcBlock;
use crandesk_proto::message::{DisplayInfo, InputAction, Key, MouseButton, mods};
use crandesk_proto::now_ns;
use crandesk_proto::wire::CursorPos;
use cranvr_vt::PixelBuffer;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_graphics::kCGColorSpaceSRGB;
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::kCVImageBufferYCbCrMatrix_ITU_R_709_2;
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamFrameInfoContentScale, SCStreamFrameInfoDirtyRects, SCStreamOutput, SCStreamOutputType,
};
use parking_lot::{Condvar, Mutex};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
const K_CG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;

const K_CV_PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241;
const K_CV_PIXEL_FORMAT_420_FULL: u32 = 0x3432_3066;
const K_CV_PIXEL_FORMAT_420_10BIT_FULL: u32 = 0x7866_3230; // 'xf20'

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGPoint,
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetImageBuffer(sample: *const c_void) -> *mut c_void;
    fn CMSampleBufferGetSampleAttachmentsArray(
        sample: *const c_void,
        create_if_necessary: u8,
    ) -> *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(num: *const c_void, num_type: isize, value_ptr: *mut c_void) -> u8;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferGetBytesPerRow(buf: *mut c_void) -> usize;
    fn CVPixelBufferGetWidth(buf: *mut c_void) -> usize;
    fn CVPixelBufferGetHeight(buf: *mut c_void) -> usize;
    fn CFRetain(cf: *const c_void) -> *const c_void;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayCopyDisplayMode(display: u32) -> *const c_void;
    fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: *const c_void) -> usize;
    fn CGDisplayModeGetRefreshRate(mode: *const c_void) -> f64;
    fn CGRectMakeWithDictionaryRepresentation(dict: *const c_void, rect: *mut CGRect) -> bool;
    fn CGEventSourceCreate(state_id: i32) -> *mut c_void;
    fn CGEventCreate(source: *const c_void) -> *mut c_void;
    fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
    fn CGEventCreateMouseEvent(
        source: *const c_void,
        kind: u32,
        point: CGPoint,
        button: u32,
    ) -> *mut c_void;
    fn CGEventCreateScrollWheelEvent2(
        source: *const c_void,
        units: u32,
        count: u32,
        w1: i32,
        w2: i32,
        w3: i32,
    ) -> *mut c_void;
    fn CGEventCreateKeyboardEvent(
        source: *const c_void,
        virtual_key: u16,
        key_down: bool,
    ) -> *mut c_void;
    fn CGEventKeyboardSetUnicodeString(event: *mut c_void, length: usize, chars: *const u16);
    fn CGEventSetType(event: *mut c_void, kind: u32);
    fn CGEventSetFlags(event: *mut c_void, flags: u64);
    fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: *mut c_void);
    fn CFRelease(cf: *const c_void);
}

struct SendBox<T>(T);
unsafe impl<T> Send for SendBox<T> {}

#[derive(Default)]
struct FrameSlot {
    seq: u64,
    buf: Option<(u64, PixelBuffer, Option<Vec<(u32, u32, u32, u32)>>)>,
}

struct OutputState {
    slot: Arc<(Mutex<FrameSlot>, Condvar)>,
    want_dirty_rects: Arc<AtomicBool>,
}

/// Extracts OS-reported `SCStreamFrameInfoDirtyRects` from a ScreenCaptureKit `CMSampleBuffer`
/// (in pixel coordinates of the captured buffer) so lossless `TileEncoder` only scans changed
/// regions (~0.15 ms instead of scanning 33 MB on 4K displays).
unsafe fn extract_dirty_rects(
    sample: *const c_void,
    w: u32,
    h: u32,
) -> Option<Vec<(u32, u32, u32, u32)>> {
    const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;
    let attachments = unsafe { CMSampleBufferGetSampleAttachmentsArray(sample, 0) };
    if attachments.is_null() || unsafe { CFArrayGetCount(attachments) } <= 0 {
        return None;
    }
    let dict = unsafe { CFArrayGetValueAtIndex(attachments, 0) };
    if dict.is_null() {
        return None;
    }
    let dirty_key = unsafe { SCStreamFrameInfoDirtyRects } as *const _ as *const c_void;
    let dirty_arr = unsafe { CFDictionaryGetValue(dict, dirty_key) };
    if dirty_arr.is_null() {
        return None;
    }
    let count = unsafe { CFArrayGetCount(dirty_arr) };
    if count <= 0 || count > 256 {
        return None;
    }
    let mut scale = 1.0f64;
    let scale_key = unsafe { SCStreamFrameInfoContentScale } as *const _ as *const c_void;
    let scale_num = unsafe { CFDictionaryGetValue(dict, scale_key) };
    if !scale_num.is_null() {
        let mut s = 1.0f64;
        if unsafe { CFNumberGetValue(scale_num, K_CF_NUMBER_FLOAT64_TYPE, &mut s as *mut _ as *mut c_void) } != 0
            && s.is_finite()
            && s > 0.1
        {
            scale = s;
        }
    }
    let mut rects = Vec::with_capacity(count as usize);
    for i in 0..count {
        let rdict = unsafe { CFArrayGetValueAtIndex(dirty_arr, i) };
        if rdict.is_null() {
            continue;
        }
        let mut r = CGRect::default();
        if unsafe { CGRectMakeWithDictionaryRepresentation(rdict, &mut r) }
            && r.size.x > 0.0
            && r.size.y > 0.0
        {
            let x0 = (r.origin.x * scale).floor().clamp(0.0, w as f64) as u32;
            let y0 = (r.origin.y * scale).floor().clamp(0.0, h as f64) as u32;
            let x1 = ((r.origin.x + r.size.x) * scale).ceil().clamp(0.0, w as f64) as u32;
            let y1 = ((r.origin.y + r.size.y) * scale).ceil().clamp(0.0, h as f64) as u32;
            if x1 > x0 && y1 > y0 {
                rects.push((x0, y0, x1 - x0, y1 - y0));
            }
        }
    }
    (!rects.is_empty()).then_some(rects)
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "CranDeskScreenOutput"]
    #[ivars = OutputState]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            let sample_ptr = sample as *const CMSampleBuffer as *const c_void;
            let image = unsafe { CMSampleBufferGetImageBuffer(sample_ptr) };
            if image.is_null() {
                return;
            }
            let dirty = if self.ivars().want_dirty_rects.load(Ordering::Relaxed) {
                let (w, h) = unsafe {
                    (
                        CVPixelBufferGetWidth(image) as u32,
                        CVPixelBufferGetHeight(image) as u32,
                    )
                };
                if w > 0 && h > 0 {
                    let rects = unsafe { extract_dirty_rects(sample_ptr, w, h) };
                    log::trace!("SCStream dirty_rects={rects:?} ({w}x{h})");
                    rects
                } else {
                    None
                }
            } else {
                None
            };
            unsafe {
                CFRetain(image);
            }
            let pb = unsafe { PixelBuffer::adopt_raw(image as _) };
            let (lock, cv) = &*self.ivars().slot;
            let mut guard = lock.lock();
            guard.seq += 1;
            let seq = guard.seq;
            guard.buf = Some((seq, pb, dirty));
            cv.notify_one();
        }
    }
);

impl Output {
    fn new(slot: Arc<(Mutex<FrameSlot>, Condvar)>, want_dirty_rects: Arc<AtomicBool>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputState {
            slot,
            want_dirty_rects,
        });
        unsafe { msg_send![super(this), init] }
    }
}

fn describe_error(err: *mut NSError) -> String {
    unsafe {
        err.as_ref()
            .map(|e| e.localizedDescription().to_string())
            .unwrap_or_else(|| "unknown ScreenCaptureKit error".into())
    }
}

fn find_display(id: Option<u32>) -> Result<(Retained<SCDisplay>, u32), String> {
    let (tx, rx) = mpsc::channel();
    let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let res = match unsafe { Retained::retain(content) } {
            Some(c) => Ok(SendBox(c)),
            None => Err(describe_error(error)),
        };
        let _ = tx.send(res);
    });
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
    let content = rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "ScreenCaptureKit timed out".to_string())?
        .map_err(|e| format!("Screen Recording permission needed ({e})"))?
        .0;
    let displays = unsafe { content.displays() };
    let chosen = match id {
        Some(target) => displays.iter().find(|d| unsafe { d.displayID() } == target),
        None => {
            let main_id = unsafe { CGMainDisplayID() };
            displays
                .iter()
                .find(|d| unsafe { d.displayID() } == main_id)
                .or_else(|| displays.firstObject())
        }
    }
    .ok_or_else(|| "no capturable display found".to_string())?;
    let disp_id = unsafe { chosen.displayID() };
    Ok((chosen, disp_id))
}

pub struct MacCapturer {
    display_info: DisplayInfo,
    disp_pts_w: f64,
    disp_pts_h: f64,
    phys_w: u32,
    phys_h: u32,
    max_w: u32,
    capture_6k: bool,
    ten_bit: bool,
    cap_w: u32,
    cap_h: u32,
    stream_w: u32,
    stream_h: u32,
    fps: u32,
    prefer_yuv: bool,
    want_dirty_rects: Arc<AtomicBool>,
    region: (f32, f32, f32, f32),
    pending_region: Option<(f32, f32, f32, f32)>,
    client_viewport_px: Option<(u32, u32)>,
    last_reconfig: Instant,
    stream: Retained<SCStream>,
    _output: Retained<Output>,
    slot: Arc<(Mutex<FrameSlot>, Condvar)>,
    last_seq: u64,
}

unsafe impl Send for MacCapturer {}

fn display_mode_metrics(disp_id: u32, pts_w: u32, pts_h: u32) -> (u32, u32, u32) {
    unsafe {
        let mode = CGDisplayCopyDisplayMode(disp_id);
        if !mode.is_null() {
            let pw = CGDisplayModeGetPixelWidth(mode) as u32;
            let ph = CGDisplayModeGetPixelHeight(mode) as u32;
            let hz = CGDisplayModeGetRefreshRate(mode);
            CFRelease(mode);
            let refresh = if hz.is_finite() && hz >= 24.0 {
                (hz.round() as u32).clamp(30, 240)
            } else {
                60
            };
            if pw >= pts_w && ph >= pts_h {
                return (pw, ph, refresh);
            }
            return (pts_w.max(1), pts_h.max(1), refresh);
        }
    }
    (pts_w.max(1), pts_h.max(1), 60)
}

/// Maximum encoded pixel area for HEVC Level 5.1 / 4K hardware codecs (`3840 × 2160 = 8.29 MP`).
/// Prevents zoomed square/portrait crops on 6K Retina displays from exploding to `3840 × 3552` (13.6 MP).
const MAX_STREAM_PIXELS: f64 = (3840 * 2160) as f64;

/// Computes `(capture_size, stream_size)` for a display of `(phys_w, phys_h)` physical pixels and
/// `(pts_w, pts_h)` logical points under normalized `region`, stream cap `max_w`, and optional
/// `client_viewport_px`.
///
/// Avoids ScreenCaptureKit's blurry fractional downscaler (which drops 12pt text contrast to 23%):
/// - Captures native physical pixels whenever the crop fits within `4096px` AND `8.3 MP`
///   (e.g. 4K UHD `3840x2160` or zoomed crops on a 6K Retina display).
/// - If `stream_size < capture_size` (e.g. explicit lower `CRANDESK_MAX_WIDTH`, area cap, or a
///   phone viewport on a 6K Retina crop), the hardware encoder downscales via `cranvr_vt::Scaler`
///   (`VTPixelTransferSession` with `kVTDownsamplingMode_Average`), preserving ~81% text contrast.
/// - For unzoomed 5K/6K Retina displays (`crop_phys > 4096`), uses exact logical UI points
///   (exact 2:1 integer divisor of physical Retina pixels) unless `capture_6k` is enabled.
fn compute_capture_and_stream_sizes(
    phys_w: u32,
    phys_h: u32,
    pts_w: u32,
    pts_h: u32,
    max_w: u32,
    capture_6k: bool,
    region: (f32, f32, f32, f32),
    client_viewport_px: Option<(u32, u32)>,
) -> ((u32, u32), (u32, u32)) {
    let full_screen =
        region.0 <= 0.001 && region.1 <= 0.001 && region.2 >= 0.999 && region.3 >= 0.999;
    let align = |v: f64, min_v: u32| -> u32 {
        let rounded = (v.round() as u32).max(min_v);
        if full_screen {
            (rounded & !1).max(min_v)
        } else {
            // Multiple of 16 while panning a zoomed crop keeps VideoToolbox dims constant.
            (((rounded + 8) & !15).max(min_v)) & !1
        }
    };

    let crop_phys_w = (region.2 as f64 * phys_w as f64).max(320.0);
    let crop_phys_h = (region.3 as f64 * phys_h as f64).max(180.0);
    let crop_pts_w = (region.2 as f64 * pts_w as f64).max(320.0);
    let crop_pts_h = (region.3 as f64 * pts_h as f64).max(180.0);

    // Choose crisp capture dimensions (never fractional ScreenCaptureKit downscale).
    let (cap_w, cap_h) = if crop_phys_w <= 4096.0
        && crop_phys_h <= 4096.0
        && (capture_6k || crop_phys_w * crop_phys_h <= MAX_STREAM_PIXELS * 1.05)
    {
        (align(crop_phys_w, 320), align(crop_phys_h, 180))
    } else if capture_6k {
        (align(crop_phys_w, 320), align(crop_phys_h, 180))
    } else if crop_pts_w <= 4096.0 && crop_pts_h <= 4096.0 {
        // Exact integer 2:1 logical points on 5K/6K Retina displays (e.g. 6400x3600 -> 3200x1800,
        // or a large 60% zoomed crop -> 1920x1780 instead of a 13.6 MP 3840x3552 monster).
        (align(crop_pts_w, 320), align(crop_pts_h, 180))
    } else {
        let s = (4096.0 / crop_phys_w)
            .min(4096.0 / crop_phys_h)
            .min((MAX_STREAM_PIXELS / (crop_phys_w * crop_phys_h)).sqrt())
            .min(1.0);
        (align(crop_phys_w * s, 320), align(crop_phys_h * s, 180))
    };

    // Cap encoded stream dimensions to `max_w` on both axes AND `MAX_STREAM_PIXELS` total area.
    let mut stream_scale = (max_w as f64 / cap_w as f64)
        .min(max_w as f64 / cap_h as f64)
        .min(1.0);
    let area = (cap_w as f64 * stream_scale) * (cap_h as f64 * stream_scale);
    if area > MAX_STREAM_PIXELS {
        stream_scale *= (MAX_STREAM_PIXELS / area).sqrt();
    }
    // Adapt encoded stream dimensions to the viewer's physical viewport so mobile devices get
    // crisp native/supersampled pixels at 3-5x smaller IDRs and 3x faster encode/decode without
    // losing any detail on 4K/5K desktop viewers or zoomed crops:
    // - Zoomed crops (`!full_screen`): cap to 1.15x physical viewport (exact 1:1 native detail).
    // - Full-screen (`full_screen`): cap to 1.5x fitted viewport box with a crisp 1600px width
    //   floor (so 960x2142 portrait phones get 1600x900 supersampled instead of wasted 4K,
    //   while 2560x1440+ desktops and 2800x1752 tablets keep full native 4K).
    if let Some((vw, vh)) = client_viewport_px
        && vw >= 320
        && vh >= 320
    {
        if !full_screen {
            let target_w = (vw as f64 * 1.15).min(max_w as f64);
            let target_h = (vh as f64 * 1.15).min(max_w as f64);
            let fit_s = (target_w / cap_w as f64).min(target_h / cap_h as f64);
            if fit_s < stream_scale {
                stream_scale = fit_s.max(320.0 / cap_w as f64).max(180.0 / cap_h as f64);
            }
        } else {
            let fit_box_scale = (vw as f64 / cap_w as f64).min(vh as f64 / cap_h as f64);
            let fit_w = cap_w as f64 * fit_box_scale;
            let fit_h = cap_h as f64 * fit_box_scale;
            let target_w = (fit_w * 1.5).max(1600.0).min(max_w as f64);
            let target_h = (fit_h * 1.5).max(900.0).min(max_w as f64);
            let full_s = (target_w / cap_w as f64).min(target_h / cap_h as f64);
            if full_s < stream_scale {
                stream_scale = full_s.max(320.0 / cap_w as f64).max(180.0 / cap_h as f64);
            }
        }
    }

    let (stream_w, stream_h) = if stream_scale >= 0.999 {
        (cap_w, cap_h)
    } else {
        (
            align(cap_w as f64 * stream_scale, 320),
            align(cap_h as f64 * stream_scale, 180),
        )
    };
    ((cap_w, cap_h), (stream_w, stream_h))
}

impl MacCapturer {
    fn make_config(
        disp_pts_w: f64,
        disp_pts_h: f64,
        region: (f32, f32, f32, f32),
        cap_w: u32,
        cap_h: u32,
        fps: u32,
        prefer_yuv: bool,
        ten_bit: bool,
    ) -> Retained<SCStreamConfiguration> {
        let cfg = unsafe { SCStreamConfiguration::new() };
        unsafe {
            cfg.setWidth(cap_w as usize);
            cfg.setHeight(cap_h as usize);
            if region.2 < 0.999 || region.3 < 0.999 || region.0 > 0.001 || region.1 > 0.001 {
                let rect = objc2_core_foundation::CGRect::new(
                    objc2_core_foundation::CGPoint::new(
                        region.0 as f64 * disp_pts_w,
                        region.1 as f64 * disp_pts_h,
                    ),
                    objc2_core_foundation::CGSize::new(
                        region.2 as f64 * disp_pts_w,
                        region.3 as f64 * disp_pts_h,
                    ),
                );
                cfg.setSourceRect(rect);
            }
            cfg.setPixelFormat(if prefer_yuv {
                if ten_bit {
                    K_CV_PIXEL_FORMAT_420_10BIT_FULL
                } else {
                    K_CV_PIXEL_FORMAT_420_FULL
                }
            } else {
                K_CV_PIXEL_FORMAT_32BGRA
            });
            // Match VideoToolbox's BT.709 VUI + sRGB primaries so SCStream produces exact
            // full-range BT.709 YCbCr with zero implicit color-matrix conversion inside VT.
            cfg.setColorSpaceName(kCGColorSpaceSRGB);
            if prefer_yuv {
                cfg.setColorMatrix(kCVImageBufferYCbCrMatrix_ITU_R_709_2);
            }
            cfg.setQueueDepth(3);
            cfg.setShowsCursor(false);
            let frame_time = CMTime {
                value: 1,
                timescale: fps.clamp(1, 240) as i32,
                flags: CMTimeFlags::Valid,
                epoch: 0,
            };
            cfg.setMinimumFrameInterval(frame_time);
        }
        cfg
    }

    fn apply_config(&mut self) {
        let ((cw, ch), (sw, sh)) = compute_capture_and_stream_sizes(
            self.phys_w,
            self.phys_h,
            self.disp_pts_w.round() as u32,
            self.disp_pts_h.round() as u32,
            self.max_w,
            self.capture_6k,
            self.region,
            self.client_viewport_px,
        );
        self.cap_w = cw;
        self.cap_h = ch;
        self.stream_w = sw;
        self.stream_h = sh;
        self.want_dirty_rects
            .store(!self.prefer_yuv, Ordering::Relaxed);
        let cfg = Self::make_config(
            self.disp_pts_w,
            self.disp_pts_h,
            self.region,
            self.cap_w,
            self.cap_h,
            self.fps,
            self.prefer_yuv,
            self.ten_bit,
        );
        let handler = RcBlock::new(|_err: *mut NSError| {});
        unsafe {
            self.stream
                .updateConfiguration_completionHandler(&cfg, Some(&handler));
        }
        self.last_reconfig = Instant::now();
    }

    pub fn new(display_id: Option<u32>, fps: u32) -> Result<Self, String> {
        let (sc_disp, disp_id) = find_display(display_id)?;
        let sc_w = unsafe { sc_disp.width() } as u32;
        let sc_h = unsafe { sc_disp.height() } as u32;
        let bounds = unsafe { CGDisplayBounds(disp_id) };
        let disp_pts_w = bounds.size.x.max(sc_w as f64);
        let disp_pts_h = bounds.size.y.max(sc_h as f64);
        let (phys_w, phys_h, real_refresh_hz) = display_mode_metrics(
            disp_id,
            disp_pts_w.round() as u32,
            disp_pts_h.round() as u32,
        );
        let effective_fps = fps.min(real_refresh_hz).clamp(30, 240);
        let scale_milli = if disp_pts_w > 0.0 {
            ((phys_w as f64 / disp_pts_w) * 1000.0).round() as u32
        } else {
            1000
        };

        // Default to native 4K UHD (3840) so 4K & 3200x1800 displays stream 1:1 with zero
        // ScreenCaptureKit downscale blur. Override with CRANDESK_MAX_WIDTH if desired.
        let max_w = std::env::var("CRANDESK_MAX_WIDTH")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&v| v >= 640)
            .unwrap_or(3840);
        let capture_6k = std::env::var("CRANDESK_CAPTURE_6K").is_ok_and(|v| v == "1");
        let ten_bit = std::env::var("CRANDESK_HEVC_10BIT").is_ok_and(|v| v == "1");
        let region = (0.0f32, 0.0f32, 1.0f32, 1.0f32);
        let ((cap_w, cap_h), (stream_w, stream_h)) = compute_capture_and_stream_sizes(
            phys_w,
            phys_h,
            disp_pts_w.round() as u32,
            disp_pts_h.round() as u32,
            max_w,
            capture_6k,
            region,
            None,
        );
        let prefer_yuv = true;
        log::info!(
            "MacCapturer display pts={}x{} phys={}x{}@{}Hz -> cap={}x{} stream={}x{} (scale={}x, 10bit={ten_bit})",
            disp_pts_w.round() as u32,
            disp_pts_h.round() as u32,
            phys_w,
            phys_h,
            real_refresh_hz,
            cap_w,
            cap_h,
            stream_w,
            stream_h,
            scale_milli as f32 / 1000.0
        );

        let empty: Retained<NSArray<objc2_screen_capture_kit::SCWindow>> = NSArray::new();
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &sc_disp,
                &empty,
            )
        };
        let cfg = Self::make_config(
            disp_pts_w,
            disp_pts_h,
            region,
            cap_w,
            cap_h,
            effective_fps,
            prefer_yuv,
            ten_bit,
        );

        let slot = Arc::new((Mutex::new(FrameSlot::default()), Condvar::new()));
        let want_dirty_rects = Arc::new(AtomicBool::new(!prefer_yuv));
        let output = Output::new(slot.clone(), want_dirty_rects.clone());
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &cfg, None)
        };
        let queue = DispatchQueue::new("dev.crandesk.capture", None);
        let proto = ProtocolObject::from_ref(&*output);
        unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    proto,
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|e| format!("addStreamOutput: {}", e.localizedDescription()))?;
        }
        let (tx, rx) = mpsc::channel();
        let started = RcBlock::new(move |err: *mut NSError| {
            let res = if err.is_null() {
                Ok(())
            } else {
                Err(describe_error(err))
            };
            let _ = tx.send(res);
        });
        unsafe { stream.startCaptureWithCompletionHandler(Some(&started)) };
        rx.recv_timeout(Duration::from_secs(10))
            .map_err(|_| "capture start timed out".to_string())?
            .map_err(|e| format!("capture start failed: {e}"))?;

        Ok(Self {
            display_info: DisplayInfo {
                index: 0,
                name: format!("Mac Display {stream_w}x{stream_h}"),
                width: stream_w,
                height: stream_h,
                refresh_hz: real_refresh_hz,
                scale_milli,
                primary: true,
            },
            disp_pts_w,
            disp_pts_h,
            phys_w,
            phys_h,
            max_w,
            capture_6k,
            ten_bit,
            cap_w,
            cap_h,
            stream_w,
            stream_h,
            fps: effective_fps,
            prefer_yuv,
            want_dirty_rects,
            region,
            pending_region: None,
            client_viewport_px: None,
            last_reconfig: Instant::now() - Duration::from_secs(1),
            stream,
            _output: output,
            slot,
            last_seq: 0,
        })
    }
}

impl Drop for MacCapturer {
    fn drop(&mut self) {
        let handler = RcBlock::new(|_err: *mut NSError| {});
        unsafe {
            self.stream.stopCaptureWithCompletionHandler(Some(&handler));
        }
    }
}

impl ScreenCapturer for MacCapturer {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![self.display_info.clone()]
    }

    fn select_display(&mut self, _index: u8) -> Result<(), String> {
        Ok(())
    }

    fn set_prefer_yuv(&mut self, yuv: bool) {
        if self.prefer_yuv == yuv {
            return;
        }
        self.prefer_yuv = yuv;
        self.apply_config();
    }

    fn set_client_viewport(&mut self, width_px: u32, height_px: u32) {
        let next = (width_px >= 320 && height_px >= 320).then_some((width_px, height_px));
        if self.client_viewport_px == next {
            return;
        }
        self.client_viewport_px = next;
        let ((cw, ch), (sw, sh)) = compute_capture_and_stream_sizes(
            self.phys_w,
            self.phys_h,
            self.disp_pts_w.round() as u32,
            self.disp_pts_h.round() as u32,
            self.max_w,
            self.capture_6k,
            self.region,
            self.client_viewport_px,
        );
        if (cw, ch) != (self.cap_w, self.cap_h) || (sw, sh) != (self.stream_w, self.stream_h) {
            log::info!(
                "MacCapturer viewport {}x{} -> cap={}x{} stream={}x{}",
                width_px,
                height_px,
                cw,
                ch,
                sw,
                sh
            );
            self.apply_config();
        }
    }

    fn set_region(&mut self, x: f32, y: f32, w: f32, h: f32) {
        let clamped = crandesk_proto::message::sanitize_region(x, y, w, h);
        if (clamped.0 - self.region.0).abs() < 0.001
            && (clamped.1 - self.region.1).abs() < 0.001
            && (clamped.2 - self.region.2).abs() < 0.001
            && (clamped.3 - self.region.3).abs() < 0.001
        {
            self.pending_region = None;
            return;
        }
        // Pure panning (same output dimensions) never tears down VideoToolbox -> update at 60Hz (16ms).
        // Dimension changes debounce to 140ms as a server-side guard against rapid zoom button taps.
        let ((_, _), (sw, sh)) = compute_capture_and_stream_sizes(
            self.phys_w,
            self.phys_h,
            self.disp_pts_w.round() as u32,
            self.disp_pts_h.round() as u32,
            self.max_w,
            self.capture_6k,
            clamped,
            self.client_viewport_px,
        );
        let debounce = if sw == self.stream_w && sh == self.stream_h {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(140)
        };
        if self.last_reconfig.elapsed() >= debounce {
            self.region = clamped;
            self.pending_region = None;
            self.apply_config();
        } else {
            self.pending_region = Some(clamped);
        }
    }

    fn capture(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, String> {
        if let Some(pending) = self.pending_region {
            let ((_, _), (sw, sh)) = compute_capture_and_stream_sizes(
                self.phys_w,
                self.phys_h,
                self.disp_pts_w.round() as u32,
                self.disp_pts_h.round() as u32,
                self.max_w,
                self.capture_6k,
                pending,
                self.client_viewport_px,
            );
            let debounce = if sw == self.stream_w && sh == self.stream_h {
                Duration::from_millis(16)
            } else {
                Duration::from_millis(140)
            };
            if self.last_reconfig.elapsed() >= debounce {
                self.region = pending;
                self.pending_region = None;
                self.apply_config();
            }
        }
        let (lock, cv) = &*self.slot;
        let mut guard = lock.lock();
        if guard.seq == self.last_seq {
            let _ = cv.wait_for(&mut guard, timeout);
        }
        if guard.seq == self.last_seq {
            return Ok(None);
        }
        let Some((seq, pb, dirty)) = guard.buf.take() else {
            return Ok(None);
        };
        self.last_seq = seq;
        drop(guard);

        let t_capture_ns = now_ns();
        let raw = pb.raw() as *mut c_void;
        let (stride, w, h) = unsafe {
            (
                CVPixelBufferGetBytesPerRow(raw),
                CVPixelBufferGetWidth(raw) as u32,
                CVPixelBufferGetHeight(raw) as u32,
            )
        };
        if w == 0 || h == 0 {
            return Ok(None);
        }
        // Drop stale in-flight SCStream frames still arriving from before an async
        // updateConfiguration() so VideoToolbox and client decoders never spuriously tear down
        // and reopen for an obsolete resolution during zoom/viewport transitions.
        if (w, h) != (self.cap_w, self.cap_h) && self.last_reconfig.elapsed() < Duration::from_millis(250) {
            return Ok(None);
        }
        // Zero-copy IOSurface handoff: VideoToolbox encodes directly from `native_pb`
        // (and scales via `VTPixelTransferSession` if `target_width/height != width/height`).
        // CPU `pixels` are only materialized lazily when lossless Tile mode is selected.
        let (tw, th) = if w == self.cap_w && h == self.cap_h {
            (self.stream_w, self.stream_h)
        } else {
            (w, h)
        };
        Ok(Some(CapturedFrame {
            width: w,
            height: h,
            target_width: tw,
            target_height: th,
            stride,
            is_bgra: true,
            pixels: Vec::new(),
            native_pb: Some(pb),
            damage_rects: dirty,
            cursor_baked: false,
            t_capture_ns,
        }))
    }
}

const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
const K_CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
/// Apple's documented maximum UTF-16 code units for one `CGEventKeyboardSetUnicodeString` call.
const MAX_CG_UNICODE_UNITS: usize = 20;
const MAX_TEXT_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
enum PlannedMacText {
    Unicode(Vec<u16>),
    VirtualKey(u16),
}

/// Splits UTF-8 text into `CGEvent`-safe chunks (`<= 20` UTF-16 code units, never splitting a
/// surrogate pair) and converts line breaks / tabs into explicit macOS Return (`36`) / Tab (`48`)
/// virtual key events.
fn plan_macos_text(text: &str) -> Vec<PlannedMacText> {
    let mut end = text.len().min(MAX_TEXT_BYTES);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = Vec::new();
    let mut units = Vec::new();
    let mut chars = text[..end].chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if !units.is_empty() {
                    out.push(PlannedMacText::Unicode(std::mem::take(&mut units)));
                }
                out.push(PlannedMacText::VirtualKey(36)); // Return
            }
            '\n' => {
                if !units.is_empty() {
                    out.push(PlannedMacText::Unicode(std::mem::take(&mut units)));
                }
                out.push(PlannedMacText::VirtualKey(36)); // Return
            }
            '\t' => {
                if !units.is_empty() {
                    out.push(PlannedMacText::Unicode(std::mem::take(&mut units)));
                }
                out.push(PlannedMacText::VirtualKey(48)); // Tab
            }
            other => {
                let mut enc = [0u16; 2];
                let slice = other.encode_utf16(&mut enc);
                if units.len() + slice.len() > MAX_CG_UNICODE_UNITS {
                    out.push(PlannedMacText::Unicode(std::mem::take(&mut units)));
                }
                units.extend_from_slice(slice);
            }
        }
    }
    if !units.is_empty() {
        out.push(PlannedMacText::Unicode(units));
    }
    out
}

fn cg_flags(mask: u8) -> u64 {
    let mut flags = 0u64;
    if mask & mods::SHIFT != 0 {
        flags |= 1 << 17;
    }
    if mask & mods::CTRL != 0 {
        flags |= 1 << 18;
    }
    if mask & mods::ALT != 0 {
        flags |= 1 << 19;
    }
    if mask & mods::META != 0 {
        flags |= 1 << 20;
    }
    flags
}

fn modifier_bit(key: Key) -> Option<u8> {
    Some(match key {
        Key::ShiftLeft | Key::ShiftRight => mods::SHIFT,
        Key::ControlLeft | Key::ControlRight => mods::CTRL,
        Key::AltLeft | Key::AltRight => mods::ALT,
        Key::MetaLeft | Key::MetaRight => mods::META,
        _ => return None,
    })
}

/// Clears any latched global modifier state in macOS WindowServer so Command/Option/Shift/Ctrl
/// cannot remain stuck across restarts or disconnects.
pub fn reset_stuck_modifiers() {
    unsafe {
        for vk in [54u16, 55, 56, 58, 59, 60, 61, 62] {
            let up = CGEventCreateKeyboardEvent(std::ptr::null(), vk, false);
            if !up.is_null() {
                CGEventSetFlags(up, 0);
                CGEventPost(0, up);
                CFRelease(up);
            }
            let fc = CGEventCreateKeyboardEvent(std::ptr::null(), vk, false);
            if !fc.is_null() {
                CGEventSetType(fc, K_CG_EVENT_FLAGS_CHANGED);
                CGEventSetFlags(fc, 0);
                CGEventPost(0, fc);
                CFRelease(fc);
            }
        }
    }
}

pub struct MacInput {
    source: *mut c_void,
    pressed_mask: u8,
    held_mods: u8,
    click_state: i64,
    last_pt: Option<CGPoint>,
    last_click: Option<(MouseButton, CGPoint, Instant)>,
    cached_bounds: (CGRect, Instant),
}

// SAFETY: `source` is an opaque CoreFoundation `CGEventSourceRef` created once and owned
// exclusively by this `MacInput` instance (moved onto the single host UDP/input thread).
unsafe impl Send for MacInput {}

impl MacInput {
    pub fn new() -> Self {
        let source = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE) };
        let bounds = unsafe { CGDisplayBounds(CGMainDisplayID()) };
        let mut inp = Self {
            source,
            pressed_mask: 0,
            held_mods: 0,
            click_state: 1,
            last_pt: None,
            last_click: None,
            cached_bounds: (bounds, Instant::now()),
        };
        inp.reset_all_modifiers();
        inp
    }

    fn display_bounds(&mut self) -> CGRect {
        if self.cached_bounds.1.elapsed() >= Duration::from_millis(250) {
            self.cached_bounds = (unsafe { CGDisplayBounds(CGMainDisplayID()) }, Instant::now());
        }
        self.cached_bounds.0
    }

    fn reset_all_modifiers(&mut self) {
        self.held_mods = 0;
        reset_stuck_modifiers();
    }

    fn post_modifier_flags_changed(&self, vk: u16, pressed: bool) {
        unsafe {
            let ev = CGEventCreateKeyboardEvent(self.source, vk, pressed);
            if !ev.is_null() {
                CGEventSetType(ev, K_CG_EVENT_FLAGS_CHANGED);
                CGEventSetFlags(ev, cg_flags(self.held_mods));
                CGEventPost(0, ev);
                CFRelease(ev);
            }
        }
    }

    fn move_event_kind(&self) -> (u32, u32) {
        if self.pressed_mask & 1 != 0 {
            (6, 0) // kCGEventLeftMouseDragged
        } else if self.pressed_mask & 2 != 0 {
            (7, 1) // kCGEventRightMouseDragged
        } else if self.pressed_mask & 4 != 0 {
            (27, 2) // kCGEventOtherMouseDragged
        } else {
            (5, 0) // kCGEventMouseMoved
        }
    }

    fn next_click_state(&mut self, button: MouseButton, pt: CGPoint) -> i64 {
        let now = Instant::now();
        let next = match self.last_click {
            Some((prev_btn, prev_pt, prev_at))
                if prev_btn == button
                    && now.duration_since(prev_at) <= Duration::from_millis(450)
                    && (pt.x - prev_pt.x).abs() <= 6.0
                    && (pt.y - prev_pt.y).abs() <= 6.0 =>
            {
                (self.click_state + 1).min(3)
            }
            _ => 1,
        };
        self.click_state = next;
        self.last_click = Some((button, pt, now));
        next
    }
}

impl Drop for MacInput {
    fn drop(&mut self) {
        self.reset_all_modifiers();
        if self.pressed_mask != 0 {
            let pt = current_cursor_pt();
            unsafe {
                for (bit, kind, btn) in [(1u8, 2u32, 0u32), (2, 4, 1), (4, 26, 2)] {
                    if self.pressed_mask & bit != 0 {
                        let ev = CGEventCreateMouseEvent(self.source, kind, pt, btn);
                        if !ev.is_null() {
                            CGEventSetFlags(ev, 0);
                            CGEventPost(0, ev);
                            CFRelease(ev);
                        }
                    }
                }
            }
            self.pressed_mask = 0;
        }
        if !self.source.is_null() {
            unsafe {
                CFRelease(self.source);
            }
            self.source = std::ptr::null_mut();
        }
    }
}

impl Default for MacInput {
    fn default() -> Self {
        Self::new()
    }
}

impl InputInjector for MacInput {
    fn inject(&mut self, action: &InputAction, _display: &DisplayInfo) {
        let bounds = self.display_bounds();
        let w = (bounds.size.x - 1.0).max(0.0);
        let h = (bounds.size.y - 1.0).max(0.0);
        let to_pt = |nx: f32, ny: f32| CGPoint {
            x: bounds.origin.x + nx.clamp(0.0, 1.0) as f64 * w,
            y: bounds.origin.y + ny.clamp(0.0, 1.0) as f64 * h,
        };
        let active_flags = cg_flags(self.held_mods);
        unsafe {
            match action {
                InputAction::PointerMoveAbs { x, y } => {
                    let (kind, btn) = self.move_event_kind();
                    let pt = to_pt(*x, *y);
                    let (dx_i, dy_i) = self.last_pt.map_or((0i64, 0i64), |prev| {
                        ((pt.x - prev.x).round() as i64, (pt.y - prev.y).round() as i64)
                    });
                    self.last_pt = Some(pt);
                    let ev = CGEventCreateMouseEvent(self.source, kind, pt, btn);
                    if !ev.is_null() {
                        CGEventSetFlags(ev, active_flags);
                        CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_X, dx_i);
                        CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_Y, dy_i);
                        if self.pressed_mask != 0 {
                            CGEventSetIntegerValueField(
                                ev,
                                K_CG_MOUSE_EVENT_BUTTON_NUMBER,
                                btn as i64,
                            );
                            CGEventSetIntegerValueField(
                                ev,
                                K_CG_MOUSE_EVENT_CLICK_STATE,
                                self.click_state.max(1),
                            );
                        }
                        CGEventPost(0, ev);
                        CFRelease(ev);
                    }
                }
                InputAction::PointerMoveRel { dx, dy } => {
                    let (kind, btn) = self.move_event_kind();
                    let cur = current_cursor_pt();
                    let pt = CGPoint {
                        x: (cur.x + *dx as f64).clamp(bounds.origin.x, bounds.origin.x + w),
                        y: (cur.y + *dy as f64).clamp(bounds.origin.y, bounds.origin.y + h),
                    };
                    self.last_pt = Some(pt);
                    let ev = CGEventCreateMouseEvent(self.source, kind, pt, btn);
                    if !ev.is_null() {
                        CGEventSetFlags(ev, active_flags);
                        CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_X, *dx as i64);
                        CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_Y, *dy as i64);
                        if self.pressed_mask != 0 {
                            CGEventSetIntegerValueField(
                                ev,
                                K_CG_MOUSE_EVENT_BUTTON_NUMBER,
                                btn as i64,
                            );
                            CGEventSetIntegerValueField(
                                ev,
                                K_CG_MOUSE_EVENT_CLICK_STATE,
                                self.click_state.max(1),
                            );
                        }
                        CGEventPost(0, ev);
                        CFRelease(ev);
                    }
                }
                InputAction::PointerButton {
                    button,
                    pressed,
                    x,
                    y,
                } => {
                    let pt = to_pt(*x, *y);
                    self.last_pt = Some(pt);
                    let bit = match button {
                        MouseButton::Left => 1u8,
                        MouseButton::Right => 2u8,
                        _ => 4u8,
                    };
                    if *pressed {
                        self.pressed_mask |= bit;
                    } else {
                        self.pressed_mask &= !bit;
                    }
                    let click_state = if *pressed {
                        self.next_click_state(*button, pt)
                    } else {
                        self.click_state.max(1)
                    };
                    let (kind, btn) = match (button, pressed) {
                        (MouseButton::Left, true) => (1, 0),
                        (MouseButton::Left, false) => (2, 0),
                        (MouseButton::Right, true) => (3, 1),
                        (MouseButton::Right, false) => (4, 1),
                        (MouseButton::Middle, true) => (25, 2),
                        (MouseButton::Middle, false) => (26, 2),
                        (MouseButton::Back, true) => (25, 3),
                        (MouseButton::Back, false) => (26, 3),
                        (MouseButton::Forward, true) => (25, 4),
                        (MouseButton::Forward, false) => (26, 4),
                    };
                    let ev = CGEventCreateMouseEvent(self.source, kind, pt, btn);
                    if !ev.is_null() {
                        CGEventSetFlags(ev, active_flags);
                        CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_BUTTON_NUMBER, btn as i64);
                        CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_CLICK_STATE, click_state);
                        CGEventPost(0, ev);
                        CFRelease(ev);
                    }
                }
                InputAction::PointerDragStart { button, x, y } => {
                    let pt = to_pt(*x, *y);
                    self.last_pt = Some(pt);
                    // Force clickState = 1 so macOS window titlebars begin dragging instead of
                    // interpreting a mobile tap + tap-hold + drag as a double-click (clickState = 2).
                    self.click_state = 1;
                    self.last_click = None;
                    let bit = match button {
                        MouseButton::Left => 1u8,
                        MouseButton::Right => 2u8,
                        _ => 4u8,
                    };
                    self.pressed_mask |= bit;
                    let (kind, btn) = match button {
                        MouseButton::Left => (1, 0),
                        MouseButton::Right => (3, 1),
                        MouseButton::Middle => (25, 2),
                        MouseButton::Back => (25, 3),
                        MouseButton::Forward => (25, 4),
                    };
                    let ev = CGEventCreateMouseEvent(self.source, kind, pt, btn);
                    if !ev.is_null() {
                        CGEventSetFlags(ev, active_flags);
                        CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_BUTTON_NUMBER, btn as i64);
                        CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_CLICK_STATE, 1);
                        CGEventPost(0, ev);
                        CFRelease(ev);
                    }
                }
                InputAction::Scroll { dx, dy } => {
                    // kCGScrollEventUnitPixel = 0
                    let ev = CGEventCreateScrollWheelEvent2(
                        self.source,
                        0,
                        2,
                        *dy as i32,
                        *dx as i32,
                        0,
                    );
                    if !ev.is_null() {
                        CGEventSetFlags(ev, active_flags);
                        CGEventPost(0, ev);
                        CFRelease(ev);
                    }
                }
                InputAction::Key {
                    key,
                    pressed,
                    modifiers,
                } => {
                    if let Some(vk) = key_to_macos_vk(*key) {
                        if let Some(bit) = modifier_bit(*key) {
                            if *pressed {
                                self.held_mods |= bit;
                            } else {
                                self.held_mods &= !bit;
                            }
                            self.post_modifier_flags_changed(vk, *pressed);
                        } else {
                            // Reconcile any stale held modifier not present in client's authoritative bitmask.
                            let stale = self.held_mods & !*modifiers;
                            if stale != 0 {
                                self.held_mods &= *modifiers;
                                for (mbit, mvk) in [
                                    (mods::SHIFT, 56u16),
                                    (mods::CTRL, 59),
                                    (mods::ALT, 58),
                                    (mods::META, 55),
                                ] {
                                    if stale & mbit != 0 {
                                        self.post_modifier_flags_changed(mvk, false);
                                    }
                                }
                            }
                            let ev = CGEventCreateKeyboardEvent(self.source, vk, *pressed);
                            if !ev.is_null() {
                                CGEventSetFlags(ev, cg_flags(*modifiers));
                                CGEventPost(0, ev);
                                CFRelease(ev);
                            }
                        }
                    }
                }
                InputAction::Text { text } => {
                    for step in plan_macos_text(text) {
                        match step {
                            PlannedMacText::Unicode(chunk) => {
                                let down = CGEventCreateKeyboardEvent(self.source, 0, true);
                                if !down.is_null() {
                                    CGEventSetFlags(down, 0);
                                    CGEventKeyboardSetUnicodeString(
                                        down,
                                        chunk.len(),
                                        chunk.as_ptr(),
                                    );
                                    CGEventPost(0, down);
                                    CFRelease(down);
                                }
                                let up = CGEventCreateKeyboardEvent(self.source, 0, false);
                                if !up.is_null() {
                                    CGEventSetFlags(up, 0);
                                    CGEventKeyboardSetUnicodeString(
                                        up,
                                        chunk.len(),
                                        chunk.as_ptr(),
                                    );
                                    CGEventPost(0, up);
                                    CFRelease(up);
                                }
                            }
                            PlannedMacText::VirtualKey(vk) => {
                                let down = CGEventCreateKeyboardEvent(self.source, vk, true);
                                if !down.is_null() {
                                    CGEventSetFlags(down, 0);
                                    CGEventPost(0, down);
                                    CFRelease(down);
                                }
                                let up = CGEventCreateKeyboardEvent(self.source, vk, false);
                                if !up.is_null() {
                                    CGEventSetFlags(up, 0);
                                    CGEventPost(0, up);
                                    CFRelease(up);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn current_cursor_pt() -> CGPoint {
    unsafe {
        let ev = CGEventCreate(std::ptr::null());
        if ev.is_null() {
            return CGPoint::default();
        }
        let pt = CGEventGetLocation(ev);
        CFRelease(ev);
        pt
    }
}

fn key_to_macos_vk(key: Key) -> Option<u16> {
    Some(match key {
        Key::Char(b'a' | b'A') => 0,
        Key::Char(b's' | b'S') => 1,
        Key::Char(b'd' | b'D') => 2,
        Key::Char(b'f' | b'F') => 3,
        Key::Char(b'h' | b'H') => 4,
        Key::Char(b'g' | b'G') => 5,
        Key::Char(b'z' | b'Z') => 6,
        Key::Char(b'x' | b'X') => 7,
        Key::Char(b'c' | b'C') => 8,
        Key::Char(b'v' | b'V') => 9,
        Key::Char(b'b' | b'B') => 11,
        Key::Char(b'q' | b'Q') => 12,
        Key::Char(b'w' | b'W') => 13,
        Key::Char(b'e' | b'E') => 14,
        Key::Char(b'r' | b'R') => 15,
        Key::Char(b'y' | b'Y') => 16,
        Key::Char(b't' | b'T') => 17,
        Key::Char(b'1') => 18,
        Key::Char(b'2') => 19,
        Key::Char(b'3') => 20,
        Key::Char(b'4') => 21,
        Key::Char(b'6') => 22,
        Key::Char(b'5') => 23,
        Key::Char(b'=') => 24,
        Key::Char(b'9') => 25,
        Key::Char(b'7') => 26,
        Key::Char(b'-') => 27,
        Key::Char(b'8') => 28,
        Key::Char(b'0') => 29,
        Key::Char(b']') => 30,
        Key::Char(b'o' | b'O') => 31,
        Key::Char(b'u' | b'U') => 32,
        Key::Char(b'[') => 33,
        Key::Char(b'i' | b'I') => 34,
        Key::Char(b'p' | b'P') => 35,
        Key::Enter => 36,
        Key::Char(b'l' | b'L') => 37,
        Key::Char(b'j' | b'J') => 38,
        Key::Char(b'\'') => 39,
        Key::Char(b'k' | b'K') => 40,
        Key::Char(b';') => 41,
        Key::Char(b'\\') => 42,
        Key::Char(b',') => 43,
        Key::Char(b'/') => 44,
        Key::Char(b'n' | b'N') => 45,
        Key::Char(b'm' | b'M') => 46,
        Key::Char(b'.') => 47,
        Key::Tab => 48,
        Key::Space => 49,
        Key::Char(b'`') => 50,
        Key::Backspace => 51,
        Key::Escape => 53,
        Key::MetaLeft => 55,
        Key::MetaRight => 54,
        Key::ShiftLeft => 56,
        Key::ShiftRight => 60,
        Key::CapsLock => 57,
        Key::AltLeft => 58,
        Key::AltRight => 61,
        Key::ControlLeft => 59,
        Key::ControlRight => 62,
        Key::Delete => 117,
        Key::Home => 115,
        Key::End => 119,
        Key::PageUp => 116,
        Key::PageDown => 121,
        Key::Left => 123,
        Key::Right => 124,
        Key::Down => 125,
        Key::Up => 126,
        Key::F1 => 122,
        Key::F2 => 120,
        Key::F3 => 99,
        Key::F4 => 118,
        Key::F5 => 96,
        Key::F6 => 97,
        Key::F7 => 98,
        Key::F8 => 100,
        Key::F9 => 101,
        Key::F10 => 109,
        Key::F11 => 103,
        Key::F12 => 111,
        Key::Raw(v) => v as u16,
        _ => return None,
    })
}

pub struct MacCursor {
    last_x: i32,
    last_y: i32,
    seq: u32,
    cached_bounds: (CGRect, Instant),
}

impl MacCursor {
    pub fn new() -> Self {
        Self {
            last_x: -1,
            last_y: -1,
            seq: 0,
            cached_bounds: (unsafe { CGDisplayBounds(CGMainDisplayID()) }, Instant::now()),
        }
    }
}

impl Default for MacCursor {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorCapturer for MacCursor {
    fn poll(&mut self, display: &DisplayInfo) -> Option<(CursorPos, Option<CursorBitmapData>)> {
        if self.cached_bounds.1.elapsed() >= Duration::from_millis(250) {
            self.cached_bounds = (unsafe { CGDisplayBounds(CGMainDisplayID()) }, Instant::now());
        }
        let bounds = self.cached_bounds.0;
        let pt = current_cursor_pt();
        let nx = ((pt.x - bounds.origin.x) / bounds.size.x.max(1.0)).clamp(0.0, 1.0);
        let ny = ((pt.y - bounds.origin.y) / bounds.size.y.max(1.0)).clamp(0.0, 1.0);
        let x = (nx * display.width as f64).round() as i32;
        let y = (ny * display.height as f64).round() as i32;
        if x == self.last_x && y == self.last_y {
            return None;
        }
        self.last_x = x;
        self.last_y = y;
        self.seq = self.seq.wrapping_add(1);
        Some((
            CursorPos {
                seq: self.seq,
                visible: true,
                t_host_ns: now_ns(),
                cursor_id: 0,
                x,
                y,
            },
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::compute_capture_and_stream_sizes;

    #[test]
    fn native_4k_display_streams_1_to_1_without_scaling() {
        let (cap, stream) = compute_capture_and_stream_sizes(
            3840,
            2160,
            3840,
            2160,
            3840,
            false,
            (0.0, 0.0, 1.0, 1.0),
            None,
        );
        assert_eq!(cap, (3840, 2160));
        assert_eq!(stream, (3840, 2160));
    }

    #[test]
    fn capped_4k_captures_native_and_defers_downscale_to_vt_scaler() {
        let (cap, stream) = compute_capture_and_stream_sizes(
            3840,
            2160,
            3840,
            2160,
            2560,
            false,
            (0.0, 0.0, 1.0, 1.0),
            None,
        );
        // SCStream captures native 3840x2160 (zero blurry SCStream downscale);
        // VtEncoder downscales cleanly via VTPixelTransferSession to 2560x1440.
        assert_eq!(cap, (3840, 2160));
        assert_eq!(stream, (2560, 1440));
    }

    #[test]
    fn retina_6k_uses_exact_2_to_1_unzoomed_and_caps_zoomed_area_and_phone_viewport() {
        let (cap_full, stream_full) = compute_capture_and_stream_sizes(
            6400,
            3600,
            3200,
            1800,
            3840,
            false,
            (0.0, 0.0, 1.0, 1.0),
            None,
        );
        assert_eq!(cap_full, (3200, 1800));
        assert_eq!(stream_full, (3200, 1800));

        // 2x zoom on 6K Retina captures true 3200x1800 physical Retina pixels (4x more detail than points!).
        let (cap_zoom, stream_zoom) = compute_capture_and_stream_sizes(
            6400,
            3600,
            3200,
            1800,
            3840,
            false,
            (0.25, 0.25, 0.5, 0.5),
            None,
        );
        assert_eq!(cap_zoom, (3200, 1808));
        assert_eq!(stream_zoom, (3200, 1808));

        // Slight portrait-ish zoom on 6K (0.60 x 0.99 = 3840x3564 phys = 13.7 MP) must NOT exceed 4K area!
        let (cap_mid, stream_mid) = compute_capture_and_stream_sizes(
            6400,
            3600,
            3200,
            1800,
            3840,
            false,
            (0.2, 0.0, 0.60, 0.99),
            None,
        );
        assert!((stream_mid.0 as u64) * (stream_mid.1 as u64) <= 3840 * 2160);
        assert_eq!(cap_mid, (1920, 1776));

        // Phone viewport (1179x2556) zoomed on 6K caps stream cleanly near native phone pixels.
        let (_cap_ph, stream_ph) = compute_capture_and_stream_sizes(
            6400,
            3600,
            3200,
            1800,
            3840,
            false,
            (0.25, 0.0, 0.26, 1.0),
            Some((1179, 2556)),
        );
        assert!(stream_ph.0 <= 1360 && stream_ph.1 <= 2944, "got {stream_ph:?}");

        // Unzoomed portrait phone (960x2142) on 4K caps stream to crisp 1600x900 (1.67x supersampled)
        // instead of wasting 4K encode/Wi-Fi bandwidth into a 960x540 box; 4K desktop keeps 3840x2160.
        let (_cap_p9, stream_p9) = compute_capture_and_stream_sizes(
            3840,
            2160,
            3840,
            2160,
            3840,
            false,
            (0.0, 0.0, 1.0, 1.0),
            Some((960, 2142)),
        );
        assert_eq!(stream_p9, (1600, 900));
        let (_cap_desk, stream_desk) = compute_capture_and_stream_sizes(
            3840,
            2160,
            3840,
            2160,
            3840,
            false,
            (0.0, 0.0, 1.0, 1.0),
            Some((3840, 2160)),
        );
        assert_eq!(stream_desk, (3840, 2160));

        // Explicit 6K full capture mode captures 6400x3600 and VT-scales to 3840x2160.
        let (cap_6k, stream_6k) = compute_capture_and_stream_sizes(
            6400,
            3600,
            3200,
            1800,
            3840,
            true,
            (0.0, 0.0, 1.0, 1.0),
            None,
        );
        assert_eq!(cap_6k, (6400, 3600));
        assert_eq!(stream_6k, (3840, 2160));
    }

    #[test]
    fn plan_macos_text_chunks_utf16_without_splitting_surrogates_and_maps_newlines() {
        use super::{PlannedMacText, plan_macos_text};
        // 19 ASCII chars + 1 emoji (2 UTF-16 units) must split before the emoji so surrogate pairs stay intact.
        let s = format!("{}🚀\r\nab\tc", "a".repeat(19));
        let planned = plan_macos_text(&s);
        assert_eq!(
            planned,
            vec![
                PlannedMacText::Unicode("a".repeat(19).encode_utf16().collect()),
                PlannedMacText::Unicode("🚀".encode_utf16().collect()),
                PlannedMacText::VirtualKey(36),
                PlannedMacText::Unicode("ab".encode_utf16().collect()),
                PlannedMacText::VirtualKey(48),
                PlannedMacText::Unicode("c".encode_utf16().collect()),
            ]
        );
    }
}
