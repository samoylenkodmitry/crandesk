//! Featherweight C-ABI host library linked into `CranDeskBroadcast.appex` (`RPBroadcastSampleHandler`).
//!
//! Deliberately excludes `cranpose`, `wgpu`, and UI fonts so the ReplayKit extension runs in
//! ~10-15 MB RSS (well under iOS's hard 50 MB Broadcast Upload Extension memory ceiling).

#[cfg(target_os = "ios")]
mod ios_ffi {
    use crandesk_core::{TrustStore, default_config_dir, load_or_create_identity};
    use crandesk_host::ios::{self, RequestKeyframeCb, SetVideoModeCb};
    use crandesk_host::server::{HostConfig, RunningHost, start_host};
    use crandesk_proto::message::{CodecMode, WireVideoCodec};
    use parking_lot::Mutex;
    use std::ffi::{CStr, c_char};
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::sync::{Arc, OnceLock};

    static RUNNING: OnceLock<Mutex<Option<RunningHost>>> = OnceLock::new();

    fn slot() -> &'static Mutex<Option<RunningHost>> {
        RUNNING.get_or_init(|| Mutex::new(None))
    }

    unsafe fn cstr_opt(ptr: *const c_char) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn crandesk_ios_broadcast_start(
        name: *const c_char,
        port: u16,
        config_dir: *const c_char,
        width: u32,
        height: u32,
        fps: u32,
        hid_bridge_addr: *const c_char,
        on_request_kf: Option<RequestKeyframeCb>,
        on_set_video_mode: Option<SetVideoModeCb>,
    ) -> bool {
        let host_name = unsafe { cstr_opt(name) }.unwrap_or_else(|| "iPhone".into());
        let dir = unsafe { cstr_opt(config_dir) }
            .map(PathBuf::from)
            .unwrap_or_else(default_config_dir);
        let _ = std::fs::create_dir_all(&dir);
        let hid_addr: Option<SocketAddr> =
            unsafe { cstr_opt(hid_bridge_addr) }.and_then(|s| s.parse().ok());

        ios::register_callbacks(on_request_kf, on_set_video_mode, hid_addr);
        ios::update_display_info(width, height, fps);

        let Ok(identity) = load_or_create_identity(&dir) else {
            return false;
        };
        let trust_store = Arc::new(Mutex::new(TrustStore::load(&dir)));
        let mut guard = slot().lock();
        if let Some(prev) = guard.take() {
            prev.stop();
        }
        let cfg = HostConfig {
            name: host_name,
            port: port.max(1024),
            identity,
            trust_store,
            // Broadcast extension has no interactive UI; the user explicitly started sharing from
            // Control Center / Screen Broadcast picker.
            auto_trust: true,
            synthetic: false,
            synthetic_width: width.max(16),
            synthetic_height: height.max(16),
            max_fps: fps.clamp(30, 120),
            preferred_codec: CodecMode::Auto,
            bitrate_bps: 14_000_000,
            allow_video: true,
        };
        match start_host(cfg) {
            Ok(h) => {
                *guard = Some(h);
                true
            }
            Err(_) => false,
        }
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn crandesk_ios_broadcast_stop() {
        if let Some(h) = slot().lock().take() {
            h.stop();
        }
        ios::register_callbacks(None, None, None);
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn crandesk_ios_broadcast_update_display(width: u32, height: u32, fps: u32) {
        ios::update_display_info(width, height, fps);
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn crandesk_ios_broadcast_push_video(
        codec_id: u32,
        is_key: bool,
        width: u32,
        height: u32,
        data: *const u8,
        len: usize,
        t_capture_ns: u64,
    ) {
        if data.is_null() || len == 0 {
            return;
        }
        let bytes = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
        let codec = if codec_id == 1 {
            WireVideoCodec::H264
        } else {
            WireVideoCodec::Hevc
        };
        ios::push_video_frame(codec, is_key, width, height, bytes, t_capture_ns);
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn crandesk_ios_broadcast_push_rgba(
        width: u32,
        height: u32,
        stride: usize,
        data: *const u8,
        len: usize,
        t_capture_ns: u64,
    ) {
        if data.is_null() || len == 0 {
            return;
        }
        let bytes = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
        ios::push_rgba_frame(width, height, stride, bytes, t_capture_ns);
    }
}
