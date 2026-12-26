//! Android host backend supporting both:
//! - Variant 1: Standalone in-app host (`MediaProjection` + `AccessibilityService`)
//! - Variant 2: ADB/shell-privileged host (`app_process` + `DisplayManager`/`SurfaceControl` + `InputManager`)
//!
//! Both variants feed zero-copy `MediaCodec` Annex-B HEVC/H.264 frames (or RGBA frames when a
//! viewer selects `CodecMode::Tiles`, e.g. CranOS native) through this single shared bridge.

#![allow(unsafe_op_in_unsafe_fn)]

use crate::{
    CapturedFrame, CursorBitmapData, CursorCapturer, InputInjector, PreEncodedVideo,
    ScreenCapturer, map_key_to_android_keycode, map_mods_to_android_meta,
};
use crandesk_proto::message::{DisplayInfo, InputAction, MouseButton, WireVideoCodec};
use crandesk_proto::now_ns;
use crandesk_proto::wire::CursorPos;
use jni_sys::{
    JNI_EDETACHED, JNI_OK, JNI_VERSION_1_6, JNIEnv, JavaVM, jboolean, jclass, jint, jmethodID,
    jobject, jstring, jvalue,
};
use parking_lot::{Condvar, Mutex};
use std::collections::VecDeque;
use std::ffi::{CString, c_void};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const TOUCH_DOWN: i32 = 0;
const TOUCH_UP: i32 = 1;
const TOUCH_MOVE: i32 = 2;
const TOUCH_HOVER: i32 = 3;

const GLOBAL_BACK: i32 = 1;
const GLOBAL_HOME: i32 = 2;
const GLOBAL_RECENTS: i32 = 3;

enum AndroidFrame {
    Video {
        codec: WireVideoCodec,
        is_key: bool,
        width: u32,
        height: u32,
        annex_b: Vec<u8>,
        t_capture_ns: u64,
    },
    Rgba {
        width: u32,
        height: u32,
        stride: usize,
        pixels: Vec<u8>,
        t_capture_ns: u64,
    },
}

struct JniCallbacks {
    vm: *mut JavaVM,
    bridge_cls: jclass,
    m_request_kf: jmethodID,
    m_set_video_mode: jmethodID,
    m_touch: jmethodID,
    m_scroll: jmethodID,
    m_key: jmethodID,
    m_text: jmethodID,
    m_global: jmethodID,
    m_toggle_in_app: jmethodID,
    m_is_a11y_enabled: jmethodID,
    m_open_a11y_settings: jmethodID,
    m_is_bt_hid_running: jmethodID,
    m_toggle_bt_hid: jmethodID,
}

// SAFETY: JavaVM*, GlobalRef jclass, and static jmethodIDs are process-global and thread-safe.
unsafe impl Send for JniCallbacks {}
unsafe impl Sync for JniCallbacks {}

struct BridgeInner {
    display: DisplayInfo,
    /// Strict FIFO queue for pre-encoded video AUs so P-frames are NEVER dropped/overwritten
    /// out of order (which breaks HEVC/H.264 DPB references). RGBA frames replace the tail.
    frame_queue: VecDeque<AndroidFrame>,
    cursor_x: i32,
    cursor_y: i32,
    cursor_seq: u32,
    cursor_dirty: bool,
    left_down: bool,
    jni: Option<JniCallbacks>,
}

struct AndroidBridge {
    inner: Mutex<BridgeInner>,
    frame_cv: Condvar,
}

static BRIDGE: OnceLock<Arc<AndroidBridge>> = OnceLock::new();

fn bridge() -> &'static Arc<AndroidBridge> {
    BRIDGE.get_or_init(|| {
        Arc::new(AndroidBridge {
            inner: Mutex::new(BridgeInner {
                display: DisplayInfo {
                    index: 0,
                    name: "Android".into(),
                    width: 1080,
                    height: 1920,
                    refresh_hz: 60,
                    scale_milli: 1000,
                    primary: true,
                },
                frame_queue: VecDeque::with_capacity(8),
                cursor_x: 540,
                cursor_y: 960,
                cursor_seq: 0,
                cursor_dirty: false,
                left_down: false,
                jni: None,
            }),
            frame_cv: Condvar::new(),
        })
    })
}

/// Registers the Java `dev.crandesk.app.CranDeskHostBridge` class and resolves static callback IDs.
///
/// # Safety
/// Must be called from a valid JNI thread with `env` and `bridge_cls` pointing to
/// `dev.crandesk.app.CranDeskHostBridge`.
pub unsafe fn register_jni_bridge(env: *mut JNIEnv, bridge_cls: jclass) {
    if env.is_null() || bridge_cls.is_null() {
        return;
    }
    let mut vm: *mut JavaVM = std::ptr::null_mut();
    let get_vm = (**env).GetJavaVM.expect("GetJavaVM");
    if get_vm(env, &mut vm) != JNI_OK || vm.is_null() {
        log::error!("android host bridge: GetJavaVM failed");
        return;
    }
    let new_global = (**env).NewGlobalRef.expect("NewGlobalRef");
    let global_cls = new_global(env, bridge_cls) as jclass;
    if global_cls.is_null() {
        log::error!("android host bridge: NewGlobalRef failed");
        return;
    }
    let get_static = (**env).GetStaticMethodID.expect("GetStaticMethodID");
    let find_m = |name: &str, sig: &str| -> jmethodID {
        let cname = CString::new(name).unwrap();
        let csig = CString::new(sig).unwrap();
        let m = get_static(env, global_cls, cname.as_ptr(), csig.as_ptr());
        if (**env).ExceptionCheck.unwrap()(env) != 0 {
            (**env).ExceptionClear.unwrap()(env);
            return std::ptr::null_mut();
        }
        m
    };

    let cbs = JniCallbacks {
        vm,
        bridge_cls: global_cls,
        m_request_kf: find_m("onRequestKeyframe", "()V"),
        m_set_video_mode: find_m("onSetVideoMode", "(Z)V"),
        m_touch: find_m("onTouchEvent", "(IFF)V"),
        m_scroll: find_m("onScrollEvent", "(FFFF)V"),
        m_key: find_m("onKeyEvent", "(IZI)V"),
        m_text: find_m("onTextInput", "(Ljava/lang/String;)V"),
        m_global: find_m("onGlobalAction", "(I)V"),
        m_toggle_in_app: find_m("toggleInAppShare", "(Landroid/content/Context;)V"),
        m_is_a11y_enabled: find_m("isAccessibilityEnabled", "(Landroid/content/Context;)Z"),
        m_open_a11y_settings: find_m("openAccessibilitySettings", "(Landroid/content/Context;)V"),
        m_is_bt_hid_running: find_m("isBtHidRunning", "()Z"),
        m_toggle_bt_hid: find_m("toggleBtHid", "(Landroid/content/Context;)V"),
    };
    bridge().inner.lock().jni = Some(cbs);
    log::info!("android host JNI bridge registered");
}

fn with_jni<F>(f: F)
where
    F: FnOnce(*mut JNIEnv, &JniCallbacks),
{
    let guard = bridge().inner.lock();
    let Some(ref jni) = guard.jni else {
        return;
    };
    let vm = jni.vm;
    let cbs_copy = JniCallbacks {
        vm: jni.vm,
        bridge_cls: jni.bridge_cls,
        m_request_kf: jni.m_request_kf,
        m_set_video_mode: jni.m_set_video_mode,
        m_touch: jni.m_touch,
        m_scroll: jni.m_scroll,
        m_key: jni.m_key,
        m_text: jni.m_text,
        m_global: jni.m_global,
        m_toggle_in_app: jni.m_toggle_in_app,
        m_is_a11y_enabled: jni.m_is_a11y_enabled,
        m_open_a11y_settings: jni.m_open_a11y_settings,
        m_is_bt_hid_running: jni.m_is_bt_hid_running,
        m_toggle_bt_hid: jni.m_toggle_bt_hid,
    };
    drop(guard);

    unsafe {
        let mut env_ptr: *mut c_void = std::ptr::null_mut();
        let get_env = (**vm).GetEnv.expect("GetEnv");
        let rc = get_env(vm, &mut env_ptr, JNI_VERSION_1_6);
        let attached = if rc == JNI_EDETACHED {
            let attach = (**vm).AttachCurrentThread.expect("AttachCurrentThread");
            if attach(vm, &mut env_ptr, std::ptr::null_mut()) != JNI_OK {
                return;
            }
            true
        } else if rc == JNI_OK {
            false
        } else {
            return;
        };
        let env = env_ptr as *mut JNIEnv;
        if !env.is_null() {
            f(env, &cbs_copy);
            if (**env).ExceptionCheck.unwrap()(env) != 0 {
                (**env).ExceptionClear.unwrap()(env);
            }
        }
        if attached {
            let detach = (**vm).DetachCurrentThread.expect("DetachCurrentThread");
            let _ = detach(vm);
        }
    }
}

/// Ensures `CranDeskHostBridge` is loaded and registered via the Android Activity's ClassLoader.
fn ensure_bridge_registered_from_activity() -> Result<jobject, String> {
    let ctx = ndk_context::android_context();
    let vm = ctx.vm() as *mut JavaVM;
    let activity = ctx.context() as jobject;
    if vm.is_null() || activity.is_null() {
        return Err("Android Activity context unavailable".into());
    }
    if bridge().inner.lock().jni.is_some() {
        return Ok(activity);
    }
    unsafe {
        let mut env_ptr: *mut c_void = std::ptr::null_mut();
        let get_env = (**vm).GetEnv.expect("GetEnv");
        let rc = get_env(vm, &mut env_ptr, JNI_VERSION_1_6);
        let attached = if rc == JNI_EDETACHED {
            let attach = (**vm).AttachCurrentThread.expect("AttachCurrentThread");
            if attach(vm, &mut env_ptr, std::ptr::null_mut()) != JNI_OK {
                return Err("AttachCurrentThread failed".into());
            }
            true
        } else if rc == JNI_OK {
            false
        } else {
            return Err("GetEnv failed".into());
        };
        let env = env_ptr as *mut JNIEnv;
        let res = (|| -> Result<(), String> {
            let act_cls = (**env).GetObjectClass.unwrap()(env, activity);
            let get_cl = (**env).GetMethodID.unwrap()(
                env,
                act_cls,
                c"getClassLoader".as_ptr(),
                c"()Ljava/lang/ClassLoader;".as_ptr(),
            );
            let cl = (**env).CallObjectMethod.unwrap()(env, activity, get_cl);
            let cl_cls = (**env).GetObjectClass.unwrap()(env, cl);
            let load_cls = (**env).GetMethodID.unwrap()(
                env,
                cl_cls,
                c"loadClass".as_ptr(),
                c"(Ljava/lang/String;)Ljava/lang/Class;".as_ptr(),
            );
            let name_j = (**env).NewStringUTF.unwrap()(
                env,
                c"dev.crandesk.app.CranDeskHostBridge".as_ptr(),
            );
            let load_args = [jvalue { l: name_j }];
            let bridge_cls =
                (**env).CallObjectMethodA.unwrap()(env, cl, load_cls, load_args.as_ptr()) as jclass;
            if (**env).ExceptionCheck.unwrap()(env) != 0 || bridge_cls.is_null() {
                (**env).ExceptionClear.unwrap()(env);
                return Err("CranDeskHostBridge class not found".into());
            }
            register_jni_bridge(env, bridge_cls);
            Ok(())
        })();
        if attached {
            let _ = (**vm).DetachCurrentThread.unwrap()(vm);
        }
        res.map(|()| activity)
    }
}

/// Triggers Variant 1 (in-app `MediaProjection` screen share) from the Android CranDesk UI.
pub fn toggle_in_app_share() -> Result<(), String> {
    let activity = ensure_bridge_registered_from_activity()?;
    let mut called = false;
    with_jni(|env, cbs| {
        if !cbs.m_toggle_in_app.is_null() {
            unsafe {
                let args = [jvalue { l: activity }];
                (**env).CallStaticVoidMethodA.unwrap()(
                    env,
                    cbs.bridge_cls,
                    cbs.m_toggle_in_app,
                    args.as_ptr(),
                );
            }
            called = true;
        }
    });
    if called {
        Ok(())
    } else {
        Err("toggleInAppShare method unavailable".into())
    }
}

/// Returns whether Android's `CranDeskAccessibilityService` is currently enabled for remote input.
pub fn is_accessibility_enabled() -> bool {
    let Ok(activity) = ensure_bridge_registered_from_activity() else {
        return false;
    };
    let mut enabled = false;
    with_jni(|env, cbs| {
        if !cbs.m_is_a11y_enabled.is_null() {
            unsafe {
                let args = [jvalue { l: activity }];
                let v = (**env).CallStaticBooleanMethodA.unwrap()(
                    env,
                    cbs.bridge_cls,
                    cbs.m_is_a11y_enabled,
                    args.as_ptr(),
                );
                enabled = v != 0;
            }
        }
    });
    enabled
}

/// Opens Android's Accessibility Settings screen so the user can enable CranDesk Remote Control.
pub fn open_accessibility_settings() -> Result<(), String> {
    let activity = ensure_bridge_registered_from_activity()?;
    let mut called = false;
    with_jni(|env, cbs| {
        if !cbs.m_open_a11y_settings.is_null() {
            unsafe {
                let args = [jvalue { l: activity }];
                (**env).CallStaticVoidMethodA.unwrap()(
                    env,
                    cbs.bridge_cls,
                    cbs.m_open_a11y_settings,
                    args.as_ptr(),
                );
            }
            called = true;
        }
    });
    if called {
        Ok(())
    } else {
        Err("openAccessibilitySettings unavailable".into())
    }
}

/// Returns whether the built-in Android Bluetooth HID bridge (for iOS remote control) is active.
pub fn is_bt_hid_running() -> bool {
    if ensure_bridge_registered_from_activity().is_err() {
        return false;
    }
    let mut running = false;
    with_jni(|env, cbs| {
        if !cbs.m_is_bt_hid_running.is_null() {
            unsafe {
                let v = (**env).CallStaticBooleanMethodA.unwrap()(
                    env,
                    cbs.bridge_cls,
                    cbs.m_is_bt_hid_running,
                    std::ptr::null(),
                );
                running = v != 0;
            }
        }
    });
    running
}

/// Toggles the built-in Android Bluetooth HID bridge (UDP :9971 -> Bluetooth HID Mouse+Keyboard).
pub fn toggle_bt_hid() -> Result<(), String> {
    let activity = ensure_bridge_registered_from_activity()?;
    let mut called = false;
    with_jni(|env, cbs| {
        if !cbs.m_toggle_bt_hid.is_null() {
            unsafe {
                let args = [jvalue { l: activity }];
                (**env).CallStaticVoidMethodA.unwrap()(
                    env,
                    cbs.bridge_cls,
                    cbs.m_toggle_bt_hid,
                    args.as_ptr(),
                );
            }
            called = true;
        }
    });
    if called {
        Ok(())
    } else {
        Err("toggleBtHid unavailable".into())
    }
}

/// Updates active display geometry from Android (called on start and orientation changes).
pub fn update_display_info(width: u32, height: u32, refresh_hz: u32) {
    let mut inner = bridge().inner.lock();
    inner.display.width = width.max(16);
    inner.display.height = height.max(16);
    inner.display.refresh_hz = refresh_hz.clamp(30, 240);
}

/// Pushes a zero-copy `MediaCodec` Annex-B HEVC/H.264 access unit into the active CranDesk host.
pub fn push_video_frame(
    codec: WireVideoCodec,
    is_key: bool,
    width: u32,
    height: u32,
    annex_b: Vec<u8>,
    t_capture_ns: u64,
) {
    let b = bridge();
    let mut inner = b.inner.lock();
    // If a fresh IDR arrives, discard obsolete older frames so latency stays minimal without
    // ever breaking inter-frame P-frame continuity.
    if is_key {
        inner.frame_queue.clear();
    } else if inner.frame_queue.len() >= 16 {
        // Bound memory when no viewer is attached; request a clean IDR when the queue overflows.
        inner.frame_queue.clear();
        drop(inner);
        with_jni(|env, cbs| {
            if !cbs.m_request_kf.is_null() {
                unsafe {
                    (**env).CallStaticVoidMethodA.unwrap()(
                        env,
                        cbs.bridge_cls,
                        cbs.m_request_kf,
                        std::ptr::null(),
                    );
                }
            }
        });
        return;
    }
    inner.frame_queue.push_back(AndroidFrame::Video {
        codec,
        is_key,
        width,
        height,
        annex_b,
        t_capture_ns: if t_capture_ns == 0 { now_ns() } else { t_capture_ns },
    });
    b.frame_cv.notify_one();
}

/// Pushes an RGBA frame into the active CranDesk host (used for `CodecMode::Tiles` / CranOS).
pub fn push_rgba_frame(
    width: u32,
    height: u32,
    stride: usize,
    pixels: Vec<u8>,
    t_capture_ns: u64,
) {
    let b = bridge();
    let mut inner = b.inner.lock();
    // RGBA tile frames are self-contained, so keep only the freshest frame.
    inner.frame_queue.clear();
    inner.frame_queue.push_back(AndroidFrame::Rgba {
        width,
        height,
        stride,
        pixels,
        t_capture_ns: if t_capture_ns == 0 { now_ns() } else { t_capture_ns },
    });
    b.frame_cv.notify_one();
}

pub fn open_backend() -> Result<
    (
        Box<dyn ScreenCapturer>,
        Box<dyn InputInjector>,
        Box<dyn CursorCapturer>,
    ),
    String,
> {
    Ok((
        Box::new(AndroidCapturer),
        Box::new(AndroidInput),
        Box::new(AndroidCursor),
    ))
}

struct AndroidCapturer;

impl ScreenCapturer for AndroidCapturer {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![bridge().inner.lock().display.clone()]
    }

    fn select_display(&mut self, _index: u8) -> Result<(), String> {
        Ok(())
    }

    fn set_prefer_yuv(&mut self, yuv: bool) {
        with_jni(|env, cbs| {
            if !cbs.m_set_video_mode.is_null() {
                unsafe {
                    let args = [jvalue {
                        z: if yuv { 1 as jboolean } else { 0 as jboolean },
                    }];
                    (**env).CallStaticVoidMethodA.unwrap()(
                        env,
                        cbs.bridge_cls,
                        cbs.m_set_video_mode,
                        args.as_ptr(),
                    );
                }
            }
        });
    }

    fn request_keyframe(&mut self) {
        with_jni(|env, cbs| {
            if !cbs.m_request_kf.is_null() {
                unsafe {
                    (**env).CallStaticVoidMethodA.unwrap()(
                        env,
                        cbs.bridge_cls,
                        cbs.m_request_kf,
                        std::ptr::null(),
                    );
                }
            }
        });
    }

    fn request_static_capture(&mut self) {
        self.request_keyframe();
    }

    fn capture(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, String> {
        let b = bridge();
        let mut inner = b.inner.lock();
        if inner.frame_queue.is_empty() {
            let _ = b.frame_cv.wait_for(&mut inner, timeout);
        }
        let Some(frame) = inner.frame_queue.pop_front() else {
            return Ok(None);
        };
        drop(inner);
        match frame {
            AndroidFrame::Video {
                codec,
                is_key,
                width,
                height,
                annex_b,
                t_capture_ns,
            } => Ok(Some(CapturedFrame {
                width,
                height,
                target_width: width,
                target_height: height,
                stride: width as usize * 4,
                is_bgra: false,
                pixels: Vec::new(),
                pre_encoded: Some(PreEncodedVideo {
                    codec,
                    is_key,
                    annex_b,
                }),
                damage_rects: None,
                cursor_baked: false,
                t_capture_ns,
                region_tag: 1,
                force_idr: false,
            })),
            AndroidFrame::Rgba {
                width,
                height,
                stride,
                pixels,
                t_capture_ns,
            } => Ok(Some(CapturedFrame {
                width,
                height,
                target_width: width,
                target_height: height,
                stride,
                is_bgra: false,
                pixels,
                pre_encoded: None,
                damage_rects: None,
                cursor_baked: false,
                t_capture_ns,
                region_tag: 1,
                force_idr: false,
            })),
        }
    }
}

struct AndroidInput;

impl AndroidInput {
    fn send_touch(action: i32, px: f32, py: f32) {
        with_jni(|env, cbs| {
            if !cbs.m_touch.is_null() {
                unsafe {
                    let args = [
                        jvalue { i: action as jint },
                        jvalue { f: px },
                        jvalue { f: py },
                    ];
                    (**env).CallStaticVoidMethodA.unwrap()(
                        env,
                        cbs.bridge_cls,
                        cbs.m_touch,
                        args.as_ptr(),
                    );
                }
            }
        });
    }

    fn send_global(action: i32) {
        with_jni(|env, cbs| {
            if !cbs.m_global.is_null() {
                unsafe {
                    let args = [jvalue { i: action as jint }];
                    (**env).CallStaticVoidMethodA.unwrap()(
                        env,
                        cbs.bridge_cls,
                        cbs.m_global,
                        args.as_ptr(),
                    );
                }
            }
        });
    }
}

impl InputInjector for AndroidInput {
    fn inject(&mut self, action: &InputAction, display: &DisplayInfo) {
        let dw = display.width.max(1) as f32;
        let dh = display.height.max(1) as f32;
        match action {
            InputAction::PointerMoveAbs { x, y } => {
                let px = (x.clamp(0.0, 1.0) * dw).clamp(0.0, dw - 1.0);
                let py = (y.clamp(0.0, 1.0) * dh).clamp(0.0, dh - 1.0);
                let down = {
                    let mut inner = bridge().inner.lock();
                    inner.cursor_x = px.round() as i32;
                    inner.cursor_y = py.round() as i32;
                    inner.cursor_dirty = true;
                    inner.left_down
                };
                Self::send_touch(if down { TOUCH_MOVE } else { TOUCH_HOVER }, px, py);
            }
            InputAction::PointerMoveRel { dx, dy } => {
                let (px, py, down) = {
                    let mut inner = bridge().inner.lock();
                    let nx = (inner.cursor_x + *dx).clamp(0, display.width as i32 - 1);
                    let ny = (inner.cursor_y + *dy).clamp(0, display.height as i32 - 1);
                    inner.cursor_x = nx;
                    inner.cursor_y = ny;
                    inner.cursor_dirty = true;
                    (nx as f32, ny as f32, inner.left_down)
                };
                Self::send_touch(if down { TOUCH_MOVE } else { TOUCH_HOVER }, px, py);
            }
            InputAction::PointerButton {
                button,
                pressed,
                x,
                y,
            } => {
                let px = (x.clamp(0.0, 1.0) * dw).clamp(0.0, dw - 1.0);
                let py = (y.clamp(0.0, 1.0) * dh).clamp(0.0, dh - 1.0);
                {
                    let mut inner = bridge().inner.lock();
                    inner.cursor_x = px.round() as i32;
                    inner.cursor_y = py.round() as i32;
                    inner.cursor_dirty = true;
                    if *button == MouseButton::Left {
                        inner.left_down = *pressed;
                    }
                }
                match button {
                    MouseButton::Left => {
                        Self::send_touch(if *pressed { TOUCH_DOWN } else { TOUCH_UP }, px, py);
                    }
                    MouseButton::Right | MouseButton::Back => {
                        if *pressed {
                            Self::send_global(GLOBAL_BACK);
                        }
                    }
                    MouseButton::Middle => {
                        if *pressed {
                            Self::send_global(GLOBAL_HOME);
                        }
                    }
                    MouseButton::Forward => {
                        if *pressed {
                            Self::send_global(GLOBAL_RECENTS);
                        }
                    }
                }
            }
            InputAction::PointerDragStart { button, x, y } => {
                if *button == MouseButton::Left {
                    let px = (x.clamp(0.0, 1.0) * dw).clamp(0.0, dw - 1.0);
                    let py = (y.clamp(0.0, 1.0) * dh).clamp(0.0, dh - 1.0);
                    {
                        let mut inner = bridge().inner.lock();
                        inner.cursor_x = px.round() as i32;
                        inner.cursor_y = py.round() as i32;
                        inner.cursor_dirty = true;
                        inner.left_down = true;
                    }
                    Self::send_touch(TOUCH_DOWN, px, py);
                }
            }
            InputAction::Scroll { dx, dy } => {
                let (cx, cy) = {
                    let inner = bridge().inner.lock();
                    (inner.cursor_x as f32, inner.cursor_y as f32)
                };
                with_jni(|env, cbs| {
                    if !cbs.m_scroll.is_null() {
                        unsafe {
                            let args = [
                                jvalue { f: cx },
                                jvalue { f: cy },
                                jvalue { f: *dx },
                                jvalue { f: *dy },
                            ];
                            (**env).CallStaticVoidMethodA.unwrap()(
                                env,
                                cbs.bridge_cls,
                                cbs.m_scroll,
                                args.as_ptr(),
                            );
                        }
                    }
                });
            }
            InputAction::Key {
                key,
                pressed,
                modifiers,
            } => {
                if let Some(kc) = map_key_to_android_keycode(*key) {
                    let meta = map_mods_to_android_meta(*modifiers);
                    with_jni(|env, cbs| {
                        if !cbs.m_key.is_null() {
                            unsafe {
                                let args = [
                                    jvalue { i: kc as jint },
                                    jvalue {
                                        z: if *pressed { 1 as jboolean } else { 0 as jboolean },
                                    },
                                    jvalue { i: meta as jint },
                                ];
                                (**env).CallStaticVoidMethodA.unwrap()(
                                    env,
                                    cbs.bridge_cls,
                                    cbs.m_key,
                                    args.as_ptr(),
                                );
                            }
                        }
                    });
                }
            }
            InputAction::Text { text } => {
                if let Ok(ctext) = CString::new(text.as_str()) {
                    with_jni(|env, cbs| {
                        if !cbs.m_text.is_null() {
                            unsafe {
                                let jstr: jstring =
                                    (**env).NewStringUTF.unwrap()(env, ctext.as_ptr());
                                if !jstr.is_null() {
                                    let args = [jvalue { l: jstr }];
                                    (**env).CallStaticVoidMethodA.unwrap()(
                                        env,
                                        cbs.bridge_cls,
                                        cbs.m_text,
                                        args.as_ptr(),
                                    );
                                    (**env).DeleteLocalRef.unwrap()(env, jstr);
                                }
                            }
                        }
                    });
                }
            }
        }
    }
}

struct AndroidCursor;

impl CursorCapturer for AndroidCursor {
    fn poll(&mut self, _display: &DisplayInfo) -> Option<(CursorPos, Option<CursorBitmapData>)> {
        let mut inner = bridge().inner.lock();
        if !inner.cursor_dirty {
            return None;
        }
        inner.cursor_dirty = false;
        inner.cursor_seq = inner.cursor_seq.wrapping_add(1);
        Some((
            CursorPos {
                seq: inner.cursor_seq,
                x: inner.cursor_x,
                y: inner.cursor_y,
                cursor_id: 0,
                visible: true,
                t_host_ns: now_ns(),
            },
            None,
        ))
    }
}
