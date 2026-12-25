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
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamOutput, SCStreamOutputType,
};
use parking_lot::{Condvar, Mutex};
use std::ffi::c_void;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
const K_CG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;

const K_CV_PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241;
const K_CV_PIXEL_FORMAT_420_FULL: u32 = 0x3432_3066;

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
    buf: Option<(u64, PixelBuffer)>,
}

struct OutputState {
    slot: Arc<(Mutex<FrameSlot>, Condvar)>,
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
            let image = unsafe {
                CMSampleBufferGetImageBuffer(sample as *const CMSampleBuffer as *const c_void)
            };
            if image.is_null() {
                return;
            }
            unsafe {
                CFRetain(image);
            }
            let pb = unsafe { PixelBuffer::adopt_raw(image as _) };
            let (lock, cv) = &*self.ivars().slot;
            let mut guard = lock.lock();
            guard.seq += 1;
            let seq = guard.seq;
            guard.buf = Some((seq, pb));
            cv.notify_one();
        }
    }
);

impl Output {
    fn new(slot: Arc<(Mutex<FrameSlot>, Condvar)>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputState { slot });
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
    cap_w: u32,
    cap_h: u32,
    fps: u32,
    prefer_yuv: bool,
    region: (f32, f32, f32, f32),
    pending_region: Option<(f32, f32, f32, f32)>,
    last_reconfig: Instant,
    stream: Retained<SCStream>,
    _output: Retained<Output>,
    slot: Arc<(Mutex<FrameSlot>, Condvar)>,
    last_seq: u64,
}

unsafe impl Send for MacCapturer {}

impl MacCapturer {
    fn region_output_size(
        phys_w: u32,
        phys_h: u32,
        max_w: u32,
        region: (f32, f32, f32, f32),
    ) -> (u32, u32) {
        let rw = (region.2 as f64 * phys_w as f64).max(320.0);
        let rh = (region.3 as f64 * phys_h as f64).max(180.0);
        // Cap both width and height to `max_w` so tall portrait crops on Retina/6K displays
        // keep exact aspect ratio and fast hardware VideoToolbox encode.
        let scale = (max_w as f64 / rw).min(max_w as f64 / rh).min(1.0);
        // Quantize to multiples of 16 so panning keeps encoder dimensions constant (no IDR stall).
        let w = (((rw * scale).round() as u32).max(320) + 8) & !15;
        let h = (((rh * scale).round() as u32).max(180) + 8) & !15;
        (w.max(320), h.max(180))
    }

    fn make_config(
        disp_pts_w: f64,
        disp_pts_h: f64,
        region: (f32, f32, f32, f32),
        cap_w: u32,
        cap_h: u32,
        fps: u32,
        prefer_yuv: bool,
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
                K_CV_PIXEL_FORMAT_420_FULL
            } else {
                K_CV_PIXEL_FORMAT_32BGRA
            });
            cfg.setQueueDepth(2);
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
        let (nw, nh) = Self::region_output_size(self.phys_w, self.phys_h, self.max_w, self.region);
        self.cap_w = nw;
        self.cap_h = nh;
        let cfg = Self::make_config(
            self.disp_pts_w,
            self.disp_pts_h,
            self.region,
            self.cap_w,
            self.cap_h,
            self.fps,
            self.prefer_yuv,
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
        let width = unsafe { sc_disp.width() } as u32;
        let height = unsafe { sc_disp.height() } as u32;
        let bounds = unsafe { CGDisplayBounds(disp_id) };
        let disp_pts_w = bounds.size.x.max(width as f64);
        let disp_pts_h = bounds.size.y.max(height as f64);
        let scale_milli = if bounds.size.x > 0.0 {
            ((width as f64 / bounds.size.x) * 1000.0).round() as u32
        } else {
            1000
        };
        let phys_w = width.max(1);
        let phys_h = height.max(1);

        let max_w = std::env::var("CRANDESK_MAX_WIDTH")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&v| v >= 640)
            .unwrap_or(2560);
        let region = (0.0f32, 0.0f32, 1.0f32, 1.0f32);
        let (cap_w, cap_h) = Self::region_output_size(phys_w, phys_h, max_w, region);
        let prefer_yuv = true;

        let empty: Retained<NSArray<objc2_screen_capture_kit::SCWindow>> = NSArray::new();
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &sc_disp,
                &empty,
            )
        };
        let cfg = Self::make_config(disp_pts_w, disp_pts_h, region, cap_w, cap_h, fps, prefer_yuv);

        let slot = Arc::new((Mutex::new(FrameSlot::default()), Condvar::new()));
        let output = Output::new(slot.clone());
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
                name: format!("Mac Display {cap_w}x{cap_h}"),
                width: cap_w,
                height: cap_h,
                refresh_hz: fps.clamp(1, 240),
                scale_milli,
                primary: true,
            },
            disp_pts_w,
            disp_pts_h,
            phys_w,
            phys_h,
            max_w,
            cap_w,
            cap_h,
            fps,
            prefer_yuv,
            region,
            pending_region: None,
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
        if self.last_reconfig.elapsed() >= Duration::from_millis(35) {
            self.region = clamped;
            self.pending_region = None;
            self.apply_config();
        } else {
            self.pending_region = Some(clamped);
        }
    }

    fn capture(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, String> {
        if let Some(pending) = self.pending_region
            && self.last_reconfig.elapsed() >= Duration::from_millis(35)
        {
            self.region = pending;
            self.pending_region = None;
            self.apply_config();
        }
        let (lock, cv) = &*self.slot;
        let mut guard = lock.lock();
        if guard.seq == self.last_seq {
            let _ = cv.wait_for(&mut guard, timeout);
        }
        if guard.seq == self.last_seq {
            return Ok(None);
        }
        let Some((seq, pb)) = guard.buf.take() else {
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
        // Zero-copy IOSurface handoff: VideoToolbox encodes directly from `native_pb`.
        // CPU `pixels` are only materialized lazily when lossless Tile mode is selected.
        Ok(Some(CapturedFrame {
            width: w,
            height: h,
            stride,
            is_bgra: true,
            pixels: Vec::new(),
            native_pb: Some(pb),
            damage_rects: None,
            cursor_baked: false,
            t_capture_ns,
        }))
    }
}

const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
const K_CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;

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
}

// SAFETY: `source` is an opaque CoreFoundation `CGEventSourceRef` created once and owned
// exclusively by this `MacInput` instance (moved onto the single host UDP/input thread).
unsafe impl Send for MacInput {}

impl MacInput {
    pub fn new() -> Self {
        let source = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE) };
        let mut inp = Self {
            source,
            pressed_mask: 0,
            held_mods: 0,
            click_state: 1,
            last_pt: None,
            last_click: None,
        };
        inp.reset_all_modifiers();
        inp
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
        let bounds = unsafe { CGDisplayBounds(CGMainDisplayID()) };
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
                    let utf16: Vec<u16> = text.encode_utf16().collect();
                    if !utf16.is_empty() {
                        let down = CGEventCreateKeyboardEvent(self.source, 0, true);
                        if !down.is_null() {
                            CGEventSetFlags(down, 0);
                            CGEventKeyboardSetUnicodeString(down, utf16.len(), utf16.as_ptr());
                            CGEventPost(0, down);
                            CFRelease(down);
                        }
                        let up = CGEventCreateKeyboardEvent(self.source, 0, false);
                        if !up.is_null() {
                            CGEventSetFlags(up, 0);
                            CGEventKeyboardSetUnicodeString(up, utf16.len(), utf16.as_ptr());
                            CGEventPost(0, up);
                            CFRelease(up);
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
}

impl MacCursor {
    pub fn new() -> Self {
        Self {
            last_x: -1,
            last_y: -1,
            seq: 0,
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
        let bounds = unsafe { CGDisplayBounds(CGMainDisplayID()) };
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
