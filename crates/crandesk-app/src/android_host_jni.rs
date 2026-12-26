//! JNI host entrypoints exported from `libcrandesk_app.so` for both:
//! - Variant 1: In-app `MediaProjection` + `AccessibilityService` host (`CranDeskCaptureService`)
//! - Variant 2: ADB/shell-privileged `app_process` host (`CranDeskShellMain`)

#![allow(unsafe_op_in_unsafe_fn)]
#![cfg(target_os = "android")]

use crandesk_core::{TrustStore, default_config_dir, load_or_create_identity};
use crandesk_host::android as host_android;
use crandesk_host::server::{HostConfig, RunningHost, start_host};
use crandesk_proto::identity::from_hex;
use crandesk_proto::message::{CodecMode, WireVideoCodec};
use jni_sys::{JNIEnv, jboolean, jbyteArray, jclass, jint, jlong, jstring};
use parking_lot::Mutex;
use std::ffi::CStr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

static RUNNING_HOST: OnceLock<Mutex<Option<RunningHost>>> = OnceLock::new();
static HOST_STATE_EPOCH: AtomicU64 = AtomicU64::new(1);

fn running_host() -> &'static Mutex<Option<RunningHost>> {
    RUNNING_HOST.get_or_init(|| Mutex::new(None))
}

pub fn is_running() -> bool {
    running_host().lock().is_some()
}

pub fn state_epoch() -> u64 {
    HOST_STATE_EPOCH.load(Ordering::Acquire)
}

unsafe fn jstring_to_rust(env: *mut JNIEnv, s: jstring) -> Option<String> {
    if env.is_null() || s.is_null() {
        return None;
    }
    let get = (**env).GetStringUTFChars?;
    let rel = (**env).ReleaseStringUTFChars?;
    let ptr = get(env, s, std::ptr::null_mut());
    if ptr.is_null() {
        return None;
    }
    let out = CStr::from_ptr(ptr).to_string_lossy().into_owned();
    rel(env, s, ptr);
    Some(out)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_crandesk_app_CranDeskHostBridge_nativeRegisterBridge(
    env: *mut JNIEnv,
    cls: jclass,
) {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .try_init();
    host_android::register_jni_bridge(env, cls);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_crandesk_app_CranDeskHostBridge_nativeStartHost(
    env: *mut JNIEnv,
    cls: jclass,
    name: jstring,
    port: jint,
    config_dir: jstring,
    width: jint,
    height: jint,
    refresh_hz: jint,
    auto_trust: jboolean,
    trust_pubkey_hex: jstring,
) -> jboolean {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .try_init();
    host_android::register_jni_bridge(env, cls);
    host_android::update_display_info(
        width.max(16) as u32,
        height.max(16) as u32,
        refresh_hz.clamp(30, 240) as u32,
    );

    let host_name = jstring_to_rust(env, name)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(crate::sys_info::local_hostname);
    let dir = jstring_to_rust(env, config_dir)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_config_dir);
    let _ = std::fs::create_dir_all(&dir);

    let identity = match load_or_create_identity(&dir) {
        Ok(id) => id,
        Err(e) => {
            log::error!("android host identity failed: {e}");
            return 0;
        }
    };
    let mut ts = TrustStore::load(&dir);
    if let Some(hex) = jstring_to_rust(env, trust_pubkey_hex) {
        for raw_key in hex.split(',') {
            let trimmed = raw_key.trim();
            if trimmed.len() == 64
                && let Some(key) = from_hex(trimmed)
            {
                ts.trust_with_control(&key, "adb-controller".into(), None, true);
            }
        }
    }
    let trust_store = Arc::new(Mutex::new(ts));

    let mut slot = running_host().lock();
    if let Some(prev) = slot.take() {
        prev.stop();
    }

    let cfg = HostConfig {
        name: host_name,
        port: (port as u16).max(1024),
        identity,
        trust_store,
        auto_trust: auto_trust != 0,
        synthetic: false,
        synthetic_width: width.max(16) as u32,
        synthetic_height: height.max(16) as u32,
        max_fps: refresh_hz.clamp(30, 120) as u32,
        preferred_codec: CodecMode::Auto,
        bitrate_bps: 20_000_000,
        allow_video: true,
    };

    match start_host(cfg) {
        Ok(h) => {
            log::info!("Android CranDesk host started on port {}", h.port);
            *slot = Some(h);
            HOST_STATE_EPOCH.fetch_add(1, Ordering::AcqRel);
            1
        }
        Err(e) => {
            log::error!("Android CranDesk start_host failed: {e}");
            0
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_crandesk_app_CranDeskHostBridge_nativeStopHost(
    _env: *mut JNIEnv,
    _cls: jclass,
) {
    if let Some(h) = running_host().lock().take() {
        h.stop();
        HOST_STATE_EPOCH.fetch_add(1, Ordering::AcqRel);
        log::info!("Android CranDesk host stopped");
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_crandesk_app_CranDeskHostBridge_nativeIsHostRunning(
    _env: *mut JNIEnv,
    _cls: jclass,
) -> jboolean {
    if is_running() { 1 } else { 0 }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_crandesk_app_CranDeskHostBridge_nativeOnDisplayInfo(
    _env: *mut JNIEnv,
    _cls: jclass,
    width: jint,
    height: jint,
    refresh_hz: jint,
) {
    host_android::update_display_info(
        width.max(16) as u32,
        height.max(16) as u32,
        refresh_hz.clamp(30, 240) as u32,
    );
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_crandesk_app_CranDeskHostBridge_nativeOnVideoFrame(
    env: *mut JNIEnv,
    _cls: jclass,
    codec_id: jint,
    is_key: jboolean,
    width: jint,
    height: jint,
    data: jbyteArray,
    t_capture_ns: jlong,
) {
    if env.is_null() || data.is_null() {
        return;
    }
    let Some(get_len) = (**env).GetArrayLength else {
        return;
    };
    let Some(get_region) = (**env).GetByteArrayRegion else {
        return;
    };
    let len = get_len(env, data);
    if len <= 0 {
        return;
    }
    let mut buf = vec![0u8; len as usize];
    get_region(env, data, 0, len, buf.as_mut_ptr() as *mut i8);
    let codec = if codec_id == 1 {
        WireVideoCodec::H264
    } else {
        WireVideoCodec::Hevc
    };
    host_android::push_video_frame(
        codec,
        is_key != 0,
        width.max(16) as u32,
        height.max(16) as u32,
        buf,
        t_capture_ns.max(0) as u64,
    );
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_crandesk_app_CranDeskHostBridge_nativeOnRgbaFrame(
    env: *mut JNIEnv,
    _cls: jclass,
    width: jint,
    height: jint,
    stride: jint,
    data: jbyteArray,
    t_capture_ns: jlong,
) {
    if env.is_null() || data.is_null() {
        return;
    }
    let Some(get_len) = (**env).GetArrayLength else {
        return;
    };
    let Some(get_region) = (**env).GetByteArrayRegion else {
        return;
    };
    let len = get_len(env, data);
    if len <= 0 {
        return;
    }
    let mut buf = vec![0u8; len as usize];
    get_region(env, data, 0, len, buf.as_mut_ptr() as *mut i8);
    host_android::push_rgba_frame(
        width.max(16) as u32,
        height.max(16) as u32,
        stride.max(width * 4) as usize,
        buf,
        t_capture_ns.max(0) as u64,
    );
}
