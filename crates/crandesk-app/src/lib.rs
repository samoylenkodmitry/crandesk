//! CranDesk multiplatform Cranpose app (`desktop`, `android`, `ios`).

pub mod client;
pub mod ios_clip;
pub mod sys_info;
pub mod video_dec;

use crate::client::ViewerSession;
use cranpose::prelude::*;
use cranpose_ui::ImageBitmap;
use crandesk_core::{
    ApprovalDecision, TrustStore, default_config_dir, load_or_create_identity,
    read_pending_approvals, write_approval_decision,
};
use crandesk_host::server::{HostConfig, RunningHost, start_host};
use crandesk_proto::{
    DEFAULT_PORT, Identity,
    discovery::{discover_lan, local_candidates, probe_direct},
    fingerprint,
    identity::to_hex,
    message::{CodecMode, InputAction, PathKind},
};
use crandesk_ui::{
    CranDeskApp, DeskHostHandle, DeskUiHost, DeskUiState, PeerCard, PendingApprovalUi,
    TrustedPeerUi,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

struct DiskUiCache {
    last_refresh: Instant,
    pending_approvals: Vec<PendingApprovalUi>,
    trusted_peers: Vec<TrustedPeerUi>,
}

pub struct AppController {
    self_name: String,
    config_dir: std::path::PathBuf,
    identity: Identity,
    trust_store: Arc<Mutex<TrustStore>>,
    peers: Arc<Mutex<Vec<PeerCard>>>,
    shared: Arc<Mutex<client::ViewerShared>>,
    session: Arc<Mutex<Option<ViewerSession>>>,
    host: Arc<Mutex<Option<RunningHost>>>,
    last_bitmap: Arc<Mutex<(u64, Option<ImageBitmap>)>>,
    disk_cache: Arc<Mutex<DiskUiCache>>,
    lobby_epoch: Arc<AtomicU64>,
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
            config_dir: dir,
            identity,
            trust_store,
            peers: Arc::new(Mutex::new(Vec::new())),
            shared: Arc::new(Mutex::new(client::ViewerShared::default())),
            session: Arc::new(Mutex::new(None)),
            host: Arc::new(Mutex::new(None)),
            last_bitmap: Arc::new(Mutex::new((0, None))),
            disk_cache: Arc::new(Mutex::new(DiskUiCache {
                last_refresh: Instant::now() - Duration::from_secs(10),
                pending_approvals: Vec::new(),
                trusted_peers: Vec::new(),
            })),
            lobby_epoch: Arc::new(AtomicU64::new(1)),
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

    fn invalidate_disk_cache(&self) {
        self.disk_cache.lock().last_refresh = Instant::now() - Duration::from_secs(10);
        self.lobby_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn refresh_disk_cache_if_stale(&self) -> bool {
        let mut cache = self.disk_cache.lock();
        if cache.last_refresh.elapsed() < Duration::from_millis(500) {
            return false;
        }
        cache.last_refresh = Instant::now();
        let pending: Vec<PendingApprovalUi> = read_pending_approvals(&self.config_dir)
            .into_iter()
            .map(|p| PendingApprovalUi {
                id: p.id,
                name: p.name,
                peer_addr: p.peer_addr,
                code_display: crandesk_proto::format_code(p.code),
            })
            .collect();
        let trusted: Vec<TrustedPeerUi> = {
            let mut ts = self.trust_store.lock();
            ts.reload_if_changed();
            ts.peers()
                .map(|p| TrustedPeerUi {
                    name: p.name.clone(),
                    pubkey_hex: p.pubkey_hex.clone(),
                    last_addr: p.last_addr.clone().unwrap_or_default(),
                    allow_control: p.allow_control,
                })
                .collect()
        };
        let changed = pending != cache.pending_approvals || trusted != cache.trusted_peers;
        if changed {
            cache.pending_approvals = pending;
            cache.trusted_peers = trusted;
            self.lobby_epoch.fetch_add(1, Ordering::AcqRel);
        }
        changed
    }

    pub fn refresh_peers(&self) {
        let peers = self.peers.clone();
        let shared = self.shared.clone();
        let trust = self.trust_store.clone();
        let lobby_epoch = self.lobby_epoch.clone();
        let self_fp = fingerprint(&self.identity.public_key());
        let self_pub_hex = to_hex(&self.identity.public_key());
        std::thread::Builder::new()
            .name("crandesk-scan".into())
            .spawn(move || {
                {
                    let mut sh = shared.lock();
                    sh.status_line = "Scanning LAN & Tailscale for CranDesk peers...".into();
                    sh.bump_ui();
                }
                lobby_epoch.fetch_add(1, Ordering::AcqRel);
                let mut by_fp: HashMap<[u8; 8], PeerCard> = HashMap::new();
                let local_ips: Vec<std::net::IpAddr> = local_candidates(DEFAULT_PORT)
                    .into_iter()
                    .map(|c| c.ip)
                    .collect();

                // 1. LAN UDP broadcast discovery — skip self, keep reachable source addr, upgrade only to faster verified candidates.
                for (src, ans) in discover_lan(DEFAULT_PORT, Duration::from_millis(900)) {
                    if ans.fingerprint == self_fp || src.ip().is_loopback() {
                        continue;
                    }
                    let src_addr = SocketAddr::new(src.ip(), ans.port);
                    let src_rtt = sys_info::probe_rtt_ms(src_addr, Duration::from_millis(350));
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
                        if let Some(rtt) = sys_info::probe_rtt_ms(ca, Duration::from_millis(200))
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
                    if local_ips.contains(&ts.ip) {
                        continue;
                    }
                    let probe_addr = SocketAddr::new(ts.ip, DEFAULT_PORT);
                    let t0 = std::time::Instant::now();
                    if let Some((src, ans)) = probe_direct(probe_addr, Duration::from_millis(350)) {
                        if ans.fingerprint == self_fp || src.ip().is_loopback() {
                            continue;
                        }
                        let ts_rtt = t0.elapsed().as_secs_f32() * 1000.0;
                        // Pick best advertised local candidate and measure its RTT if reachable.
                        let mut chosen = (PathKind::classify_ip(src.ip()), SocketAddr::new(src.ip(), ans.port), ts_rtt);
                        for c in &ans.candidates {
                            if !c.ip.is_ipv4() || c.kind >= chosen.0 {
                                continue;
                            }
                            let ca = SocketAddr::new(c.ip, c.port);
                            if let Some(rtt) = sys_info::probe_rtt_ms(ca, Duration::from_millis(200))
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

                // 3. Previously trusted peers not currently answering (excluding self)
                for saved in trust.lock().peers() {
                    if saved.pubkey_hex == self_pub_hex {
                        continue;
                    }
                    if let Some(addr) = &saved.last_addr
                        && !addr.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback() || local_ips.contains(&ip))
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
                {
                    let mut sh = shared.lock();
                    sh.status_line = format!("Found {online_count} online peer(s).");
                    sh.bump_ui();
                }
                lobby_epoch.fetch_add(1, Ordering::AcqRel);
            })
            .ok();
    }

    pub fn connect(&self, endpoint: String) {
        if let Some(prev) = self.session.lock().take() {
            prev.disconnect();
        }
        let id = self.identity.clone();
        let name = self.self_name.clone();
        let shared = self.shared.clone();
        let session = self.session.clone();
        {
            let mut sh = shared.lock();
            sh.status_line = format!("Connecting to {endpoint}...");
            sh.bump_ui();
        }
        std::thread::Builder::new()
            .name("crandesk-connect".into())
            .spawn(move || {
                if let Ok(addr) = client::parse_endpoint(&endpoint) {
                    let is_local = addr.ip().is_loopback()
                        || local_candidates(DEFAULT_PORT)
                            .iter()
                            .any(|c| c.ip == addr.ip());
                    if is_local {
                        let mut sh = shared.lock();
                        sh.status_line = "Cannot connect to this device itself.".into();
                        sh.bump_ui();
                        return;
                    }
                }
                match ViewerSession::connect(
                    &endpoint,
                    &name,
                    &id,
                    CodecMode::Auto,
                    240,
                    60_000_000,
                    shared.clone(),
                ) {
                    Ok(s) => {
                        *session.lock() = Some(s);
                    }
                    Err(e) => {
                        let mut sh = shared.lock();
                        sh.status_line = format!("Connect failed: {e}");
                        sh.bump_ui();
                    }
                }
            })
            .ok();
    }

    pub fn toggle_host(&self) {
        let mut slot = self.host.lock();
        if let Some(h) = slot.take() {
            h.stop();
            let mut sh = self.shared.lock();
            sh.status_line = "Screen sharing stopped.".into();
            sh.bump_ui();
            self.lobby_epoch.fetch_add(1, Ordering::AcqRel);
            return;
        }
        let cfg = HostConfig {
            name: self.self_name.clone(),
            port: DEFAULT_PORT,
            identity: self.identity.clone(),
            trust_store: self.trust_store.clone(),
            auto_trust: false,
            synthetic: false,
            synthetic_width: 1920,
            synthetic_height: 1080,
            max_fps: 240,
            preferred_codec: CodecMode::Auto,
            bitrate_bps: 60_000_000,
            allow_video: true,
        };
        match start_host(cfg) {
            Ok(h) => {
                let mut sh = self.shared.lock();
                sh.status_line = format!("Sharing on port {}", h.port);
                sh.bump_ui();
                *slot = Some(h);
                self.lobby_epoch.fetch_add(1, Ordering::AcqRel);
            }
            Err(e) => {
                let mut sh = self.shared.lock();
                sh.status_line = format!("Host failed: {e}");
                sh.bump_ui();
            }
        }
    }
}

impl DeskUiHost for AppController {
    fn ui_epoch(&self) -> u64 {
        self.refresh_disk_cache_if_stale();
        let sh_epoch = self.shared.lock().ui_epoch;
        let l_epoch = self.lobby_epoch.load(Ordering::Acquire);
        sh_epoch.wrapping_add(l_epoch).max(1)
    }

    fn state(&self) -> DeskUiState {
        self.refresh_disk_cache_if_stale();
        let sh = self.shared.lock();
        let using_hw_video = sh.video_frames.is_some()
            && matches!(sh.active_codec, CodecMode::H264 | CodecMode::Hevc | CodecMode::Auto)
            && sh.has_video_frame;
        let (pending_approvals, trusted_peers) = {
            let cache = self.disk_cache.lock();
            (cache.pending_approvals.clone(), cache.trusted_peers.clone())
        };
        DeskUiState {
            self_name: self.self_name.clone(),
            host_running: self.host.lock().is_some(),
            host_port: DEFAULT_PORT,
            peers: self.peers.lock().clone(),
            pending_approvals,
            trusted_peers,
            connected_name: sh.connected_name.clone(),
            active_path: sh.active_path,
            active_addr: sh.active_addr.clone(),
            active_codec: sh.active_codec,
            frame_size: sh.frame_size,
            display_size: sh.display_size,
            cursor_disp: sh.cursor_disp,
            region: sh.region,
            stream_region: sh.stream_region,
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
        if !sh.has_video_frame
            || !matches!(sh.active_codec, CodecMode::H264 | CodecMode::Hevc | CodecMode::Auto)
        {
            return None;
        }
        sh.video_frames.clone()
    }

    fn on_video_frame_presented(
        &self,
        metadata: u64,
        _width: u32,
        _height: u32,
    ) -> Option<(f32, f32, f32, f32)> {
        let tag = ((metadata >> 32) & 0xFF) as u8;
        self.shared.lock().note_presented_region_tag(tag)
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

    fn on_set_region(&self, x: f32, y: f32, w: f32, h: f32) {
        if let Some(ref s) = *self.session.lock() {
            s.set_region(x, y, w, h);
        }
    }

    fn on_viewport_size(&self, width_px: u32, height_px: u32) {
        if let Some(ref s) = *self.session.lock() {
            s.set_viewport_px(width_px, height_px);
        }
    }

    fn on_take_clipboard(&self) {
        if let Some(ref s) = *self.session.lock() {
            s.request_clipboard();
        }
    }

    fn on_paste_clipboard(&self, text: String) {
        let session = self.session.clone();
        let shared = self.shared.clone();
        {
            let mut sh = shared.lock();
            sh.status_line = "Sending clipboard...".into();
            sh.bump_ui();
        }
        std::thread::Builder::new()
            .name("crandesk-paste".into())
            .spawn(move || {
                // Read clipboard completely off the UI thread so large rich-text/images never freeze the app.
                let t0 = std::time::Instant::now();
                let ios_items = crate::ios_clip::read_bundle();
                let payload = if !ios_items.is_empty() {
                    crandesk_host::clipboard::pack_bundle(ios_items)
                } else {
                    crandesk_host::clipboard::read_clipboard().or_else(|| {
                        (!text.is_empty())
                            .then_some(crandesk_host::clipboard::ClipboardPayload::Text(text))
                    })
                };
                let read_ms = t0.elapsed().as_secs_f32() * 1000.0;
                let Some(payload) = payload else {
                    let mut sh = shared.lock();
                    sh.status_line = "Clipboard is empty.".into();
                    sh.bump_ui();
                    return;
                };
                if let Some(ref s) = *session.lock() {
                    match payload {
                        crandesk_host::clipboard::ClipboardPayload::Bundle(items) => {
                            let total: usize = items.iter().map(|(_, b)| b.len()).sum();
                            let n_fmts = items.len();
                            let fmts: Vec<&str> = items.iter().map(|(u, _)| u.as_str()).collect();
                            let fmt_log = format!("{fmts:?}");
                            s.send_clipboard_bundle(items);
                            log::info!(
                                "paste sent bundle {fmt_log} ({total} bytes, read {read_ms:.2} ms, total {:.2} ms)",
                                t0.elapsed().as_secs_f32() * 1000.0
                            );
                            let mut sh = shared.lock();
                            sh.status_line = format!(
                                "Pasted {n_fmts} formats ({} KB) to host.",
                                total.div_ceil(1024)
                            );
                            sh.bump_ui();
                        }
                        crandesk_host::clipboard::ClipboardPayload::ImagePng(png) => {
                            if png.len() > crandesk_host::clipboard::MAX_CLIPBOARD_BYTES {
                                let mut sh = shared.lock();
                                sh.status_line = format!(
                                    "Clipboard image too large ({:.1} MB > 14 MB limit).",
                                    png.len() as f32 / (1024.0 * 1024.0)
                                );
                                sh.bump_ui();
                                return;
                            }
                            let kb = png.len().div_ceil(1024);
                            let len = png.len();
                            s.send_clipboard_image(png);
                            log::info!(
                                "paste sent PNG ({len} bytes, read {read_ms:.2} ms, total {:.2} ms)",
                                t0.elapsed().as_secs_f32() * 1000.0
                            );
                            let mut sh = shared.lock();
                            sh.status_line = format!("Pasted {kb} KB image to host.");
                            sh.bump_ui();
                        }
                        crandesk_host::clipboard::ClipboardPayload::Text(t) => {
                            let chars = t.chars().count();
                            let bytes = t.len();
                            s.send_clipboard_paste(t);
                            log::info!(
                                "paste sent text ({bytes} bytes, read {read_ms:.2} ms, total {:.2} ms)",
                                t0.elapsed().as_secs_f32() * 1000.0
                            );
                            let mut sh = shared.lock();
                            sh.status_line = format!("Pasted {chars} chars to host.");
                            sh.bump_ui();
                        }
                    }
                }
            })
            .ok();
    }

    fn take_received_clipboard(&self) -> Option<String> {
        self.shared.lock().incoming_clipboard.take()
    }

    fn on_input(&self, action: InputAction) {
        if let Some(ref s) = *self.session.lock() {
            s.send_input(action);
        }
    }

    fn on_approve_peer(&self, id: String, allow_control: bool) {
        let decision = if allow_control {
            ApprovalDecision::AllowControl
        } else {
            ApprovalDecision::ViewOnly
        };
        let _ = write_approval_decision(&self.config_dir, &id, decision);
        self.invalidate_disk_cache();
    }

    fn on_deny_peer(&self, id: String) {
        let _ = write_approval_decision(&self.config_dir, &id, ApprovalDecision::Deny);
        self.invalidate_disk_cache();
    }

    fn on_set_peer_control(&self, pubkey_hex: String, allow_control: bool) {
        let _ = self.trust_store.lock().set_allow_control(&pubkey_hex, allow_control);
        self.invalidate_disk_cache();
    }

    fn on_revoke_peer(&self, pubkey_hex: String) {
        let _ = self.trust_store.lock().revoke(&pubkey_hex);
        self.invalidate_disk_cache();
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
