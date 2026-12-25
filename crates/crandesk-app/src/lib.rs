//! CranDesk multiplatform Cranpose app (`desktop`, `android`, `ios`).

pub mod client;
pub mod video_dec;

use crate::client::ViewerSession;
use cranpose::prelude::*;
use cranpose_ui::ImageBitmap;
use crandesk_core::{TrustStore, default_config_dir, load_or_create_identity};
use crandesk_host::server::{HostConfig, RunningHost, start_host};
use crandesk_proto::{
    DEFAULT_PORT, Identity,
    discovery::discover_lan,
    message::{CodecMode, InputAction, PathKind},
};
use crandesk_ui::{CranDeskApp, DeskHostHandle, DeskUiHost, DeskUiState, PeerCard};
use parking_lot::Mutex;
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
        let self_name = std::env::var("HOSTNAME")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "crandesk-node".into());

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
                shared.lock().status_line = "Scanning LAN for CranDesk peers...".into();
                let found = discover_lan(DEFAULT_PORT, Duration::from_millis(600));
                let mut cards: Vec<PeerCard> = found
                    .into_iter()
                    .map(|(src, ans)| {
                        let best_kind = ans
                            .candidates
                            .iter()
                            .map(|c| c.kind)
                            .min()
                            .unwrap_or_else(|| PathKind::classify_ip(src.ip()));
                        PeerCard {
                            name: ans.name,
                            endpoint: format!("{}:{}", src.ip(), ans.port),
                            path_kind: Some(best_kind),
                            rtt_ms: None,
                            trusted: false,
                            online: true,
                        }
                    })
                    .collect();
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
                let n = cards.len();
                *peers.lock() = cards;
                shared.lock().status_line = format!("Found {n} peer(s).");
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
        Some((
            sh.cursor_norm.0 * sh.frame_size.0 as f32,
            sh.cursor_norm.1 * sh.frame_size.1 as f32,
            None,
        ))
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
    let ctrl = cranpose_core::remember(|| DeskHostHandle(std::rc::Rc::new(AppController::new(None, false))))
        .with(Clone::clone);
    CranDeskRoot(ctrl);
}

#[cfg(all(feature = "android", target_os = "android"))]
cranpose::android_main! {
    launcher: cranpose::AppLauncher::new().with_title("CranDesk"),
    content: AndroidEntry,
}
