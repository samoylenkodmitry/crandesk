//! CranDesk multiplatform Cranpose app (`desktop`, `android`, `ios`).

pub mod client;
pub mod sys_info;
pub mod video_dec;

use crate::client::ViewerSession;
use cranpose::prelude::*;
use cranpose_ui::ImageBitmap;
use crandesk_core::{TrustStore, default_config_dir, load_or_create_identity};
use crandesk_host::server::{HostConfig, RunningHost, start_host};
use crandesk_proto::{
    DEFAULT_PORT, Identity,
    discovery::{discover_lan, probe_direct},
    message::{CodecMode, InputAction, PathKind},
};
use crandesk_ui::{CranDeskApp, DeskHostHandle, DeskUiHost, DeskUiState, PeerCard};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

pub struct AppController {
    self_name: String,
    identity: Identity,
    trust_store: Arc<Mutex<TrustStore>>,
    peers: Arc<Mutex<Vec<PeerCard>>>,
    shared: Arc<Mutex<client::ViewerShared>>,
    session: Arc<Mutex<Option<ViewerSession>>>,
    host: Arc<Mutex<Option<RunningHost>>>,
    last_bitmap: Arc<Mutex<(u64, Option<ImageBitmap>)>>,
}

impl AppController {
    pub fn new(initial_connect: Option<String>, start_sharing: bool) -> Self {
        let dir = default_config_dir();
        let identity = load_or_create_identity(&dir)
            .unwrap_or_else(|_| Identity::generate().expect("generate identity"));
        let trust_store = Arc::new(Mutex::new(TrustStore::load(&dir)));
        let self_name = sys_info::local_hostname();

        let ctrl = Self {
            self_name,
            identity,
            trust_store,
            peers: Arc::new(Mutex::new(Vec::new())),
            shared: Arc::new(Mutex::new(client::ViewerShared::default())),
            session: Arc::new(Mutex::new(None)),
            host: Arc::new(Mutex::new(None)),
            last_bitmap: Arc::new(Mutex::new((0, None))),
        };
        if start_sharing {
            ctrl.toggle_host();
        }
        ctrl.refresh_peers();
        if let Some(ep) = initial_connect {
            ctrl.connect(ep);
        }
        ctrl
    }

    pub fn refresh_peers(&self) {
        let peers = self.peers.clone();
        let shared = self.shared.clone();
        let trust = self.trust_store.clone();
        std::thread::Builder::new()
            .name("crandesk-scan".into())
            .spawn(move || {
                shared.lock().status_line = "Scanning LAN & Tailscale for CranDesk peers...".into();
                let mut by_fp: HashMap<[u8; 8], PeerCard> = HashMap::new();

                // 1. LAN UDP broadcast discovery — keep reachable source addr, upgrade only to faster verified candidates.
                for (src, ans) in discover_lan(DEFAULT_PORT, Duration::from_millis(450)) {
                    let src_addr = SocketAddr::new(src.ip(), ans.port);
                    let src_rtt = sys_info::probe_rtt_ms(src_addr, Duration::from_millis(180));
                    let mut chosen = (
                        PathKind::classify_ip(src.ip()),
                        src_addr,
                        src_rtt,
                    );
                    for c in &ans.candidates {
                        if !c.ip.is_ipv4() || c.kind >= chosen.0 {
                            continue;
                        }
                        let ca = SocketAddr::new(c.ip, c.port);
                        if ca == src_addr {
                            continue;
                        }
                        if let Some(rtt) = sys_info::probe_rtt_ms(ca, Duration::from_millis(100))
                            && chosen.2.is_none_or(|prev| rtt < prev + 0.5)
                        {
                            chosen = (c.kind, ca, Some(rtt));
                        }
                    }
                    by_fp.insert(
                        ans.fingerprint,
                        PeerCard {
                            name: ans.name,
                            endpoint: chosen.1.to_string(),
                            path_kind: Some(chosen.0),
                            rtt_ms: chosen.2,
                            trusted: false,
                            online: true,
                        },
                    );
                }

                // 2. Tailscale direct unicast discovery (automatically prefers LAN candidate if faster!)
                for ts in sys_info::tailscale_peers() {
                    let probe_addr = SocketAddr::new(ts.ip, DEFAULT_PORT);
                    let t0 = std::time::Instant::now();
                    if let Some((src, ans)) = probe_direct(probe_addr, Duration::from_millis(220)) {
                        let ts_rtt = t0.elapsed().as_secs_f32() * 1000.0;
                        // Pick best advertised local candidate and measure its RTT if reachable.
                        let mut chosen = (PathKind::classify_ip(src.ip()), SocketAddr::new(src.ip(), ans.port), ts_rtt);
                        for c in &ans.candidates {
                            if !c.ip.is_ipv4() || c.kind >= chosen.0 {
                                continue;
                            }
                            let ca = SocketAddr::new(c.ip, c.port);
                            if let Some(rtt) = sys_info::probe_rtt_ms(ca, Duration::from_millis(120))
                                && rtt < chosen.2 + 0.5
                            {
                                chosen = (c.kind, ca, rtt);
                            }
                        }
                        let replace = by_fp
                            .get(&ans.fingerprint)
                            .is_none_or(|prev| prev.rtt_ms.unwrap_or(f32::MAX) > chosen.2);
                        if replace {
                            by_fp.insert(
                                ans.fingerprint,
                                PeerCard {
                                    name: ans.name,
                                    endpoint: chosen.1.to_string(),
                                    path_kind: Some(chosen.0),
                                    rtt_ms: Some(chosen.2),
                                    trusted: false,
                                    online: true,
                                },
                            );
                        }
                    }
                }

                let mut cards: Vec<PeerCard> = by_fp.into_values().collect();

                // 3. Previously trusted peers not currently answering
                for saved in trust.lock().peers() {
                    if let Some(addr) = &saved.last_addr
                        && !cards.iter().any(|c| c.endpoint.starts_with(addr.as_str()))
                    {
                        cards.push(PeerCard {
                            name: saved.name.clone(),
                            endpoint: format!("{addr}:{DEFAULT_PORT}"),
                            path_kind: addr.parse().ok().map(PathKind::classify_ip),
                            rtt_ms: None,
                            trusted: true,
                            online: false,
                        });
                    }
                }

                cards.sort_by(|a, b| {
                    (!a.online)
                        .cmp(&(!b.online))
                        .then_with(|| {
                            a.rtt_ms
                                .unwrap_or(9999.0)
                                .partial_cmp(&b.rtt_ms.unwrap_or(9999.0))
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                });
                let online_count = cards.iter().filter(|c| c.online).count();
                *peers.lock() = cards;
                shared.lock().status_line = format!("Found {online_count} online peer(s).");
            })
            .ok();
    }

    pub fn connect(&self, endpoint: String) {
        let id = self.identity.clone();
        let name = self.self_name.clone();
        let shared = self.shared.clone();
        let session = self.session.clone();
        shared.lock().status_line = format!("Connecting to {endpoint}...");
        std::thread::Builder::new()
            .name("crandesk-connect".into())
            .spawn(move || match ViewerSession::connect(
                &endpoint,
                &name,
                &id,
                CodecMode::Auto,
                240,
                40_000_000,
                shared.clone(),
            ) {
                Ok(s) => {
                    *session.lock() = Some(s);
                }
                Err(e) => {
                    shared.lock().status_line = format!("Connect failed: {e}");
                }
            })
            .ok();
    }

    pub fn toggle_host(&self) {
        let mut slot = self.host.lock();
        if let Some(h) = slot.take() {
            h.stop();
            self.shared.lock().status_line = "Screen sharing stopped.".into();
            return;
        }
        let cfg = HostConfig {
            name: self.self_name.clone(),
            port: DEFAULT_PORT,
            identity: self.identity.clone(),
            trust_store: self.trust_store.clone(),
            auto_trust: true,
            synthetic: false,
            synthetic_width: 1920,
            synthetic_height: 1080,
            max_fps: 240,
            preferred_codec: CodecMode::Auto,
            bitrate_bps: 40_000_000,
            allow_video: true,
        };
        match start_host(cfg) {
            Ok(h) => {
                self.shared.lock().status_line = format!("Sharing on port {}", h.port);
                *slot = Some(h);
            }
            Err(e) => {
                self.shared.lock().status_line = format!("Host failed: {e}");
            }
        }
    }
}

impl DeskUiHost for AppController {
    fn state(&self) -> DeskUiState {
        let sh = self.shared.lock();
        let using_hw_video = sh.video_frames.is_some()
            && matches!(sh.active_codec, CodecMode::H264 | CodecMode::Hevc | CodecMode::Auto)
            && sh.last_video_nal.is_some();
        DeskUiState {
            self_name: self.self_name.clone(),
            host_running: self.host.lock().is_some(),
            host_port: DEFAULT_PORT,
            peers: self.peers.lock().clone(),
            connected_name: sh.connected_name.clone(),
            active_path: sh.active_path,
            active_addr: sh.active_addr.clone(),
            active_codec: sh.active_codec,
            frame_size: sh.frame_size,
            stats: sh.stats,
            status_line: sh.status_line.clone(),
            show_hud: true,
            safe_top_dp: if cfg!(target_os = "ios") { 44.0 } else { 0.0 },
            using_hw_video,
        }
    }

    fn current_frame(&self) -> Option<ImageBitmap> {
        let sh = self.shared.lock();
        if sh.frame_gen == 0 || sh.latest_frame.width <= 1 {
            return None;
        }
        let mut cache = self.last_bitmap.lock();
        if cache.0 != sh.frame_gen {
            let bmp = ImageBitmap::from_rgba8(
                sh.latest_frame.width,
                sh.latest_frame.height,
                sh.latest_frame.pixels.clone(),
            )
            .ok();
            *cache = (sh.frame_gen, bmp);
        }
        cache.1.clone()
    }

    fn cursor_overlay(&self) -> Option<(f32, f32, Option<ImageBitmap>)> {
        let sh = self.shared.lock();
        if !sh.cursor_visible {
            return None;
        }
        Some((sh.cursor_norm.0, sh.cursor_norm.1, None))
    }

    fn video_frames(&self) -> Option<cranpose::DecodedFrames> {
        let sh = self.shared.lock();
        if sh.last_video_nal.is_none()
            || !matches!(sh.active_codec, CodecMode::H264 | CodecMode::Hevc | CodecMode::Auto)
        {
            return None;
        }
        sh.video_frames.clone()
    }

    fn on_refresh_peers(&self) {
        self.refresh_peers();
    }

    fn on_connect(&self, endpoint: String) {
        self.connect(endpoint);
    }

    fn on_disconnect(&self) {
        if let Some(s) = self.session.lock().take() {
            s.disconnect();
        }
    }

    fn on_toggle_host(&self) {
        self.toggle_host();
    }

    fn on_set_codec(&self, codec: CodecMode) {
        if let Some(ref s) = *self.session.lock() {
            s.set_codec(codec);
        }
    }

    fn on_request_keyframe(&self) {
        if let Some(ref s) = *self.session.lock() {
            s.request_keyframe();
        }
    }

    fn on_input(&self, action: InputAction) {
        if let Some(ref s) = *self.session.lock() {
            s.send_input(action);
        }
    }
}

/// Entrypoint composable shared by desktop, iOS, and Android shells.
#[composable]
pub fn CranDeskRoot(host: DeskHostHandle) {
    CranDeskApp(host);
}

#[cfg(all(feature = "android", target_os = "android"))]
#[composable]
fn AndroidEntry() {
    let ctrl =
        cranpose_core::remember(|| DeskHostHandle(std::rc::Rc::new(AppController::new(None, false))))
            .with(Clone::clone);
    CranDeskRoot(ctrl);
}

#[cfg(all(feature = "android", target_os = "android"))]
cranpose::android_main! {
    launcher: cranpose::AppLauncher::new().with_title("CranDesk"),
    content: AndroidEntry,
}
