//! CranDesk multiplatform Cranpose app (`desktop`, `android`, `ios`).

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod adb_usb;
#[cfg(target_os = "android")]
pub mod android_host_jni;
pub mod autostart;
pub mod client;
#[cfg(feature = "desktop")]
pub mod desktop_shell;
pub mod ios_broadcast;
pub mod ios_clip;
pub mod sys_info;
pub mod video_dec;

use crate::client::ViewerSession;
use cranpose::prelude::*;
use cranpose_ui::ImageBitmap;
use crandesk_core::{
    ApprovalDecision, KnownPeersStore, TrustStore, default_config_dir, load_or_create_identity,
    read_pending_approvals, write_approval_decision,
};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crandesk_host::server::{HostConfig, RunningHost, start_host};
use crandesk_proto::{
    DEFAULT_PORT, Identity,
    discovery::{Answer, discover_lan, local_candidates, probe_direct, query_peer_hints},
    fingerprint,
    identity::to_hex,
    message::{CodecMode, InputAction, PathKind},
};
use crandesk_ui::{
    CranDeskApp, DeskHostHandle, DeskUiHost, DeskUiState, PeerCard, PendingApprovalUi,
    TrustedPeerUi, UsbAndroidCard,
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
    #[cfg(target_os = "android")]
    android_a11y_enabled: bool,
    #[cfg(target_os = "android")]
    android_bt_hid_running: bool,
}

pub struct AppController {
    self_name: String,
    self_ip: Arc<Mutex<String>>,
    config_dir: std::path::PathBuf,
    identity: Identity,
    trust_store: Arc<Mutex<TrustStore>>,
    known_peers: Arc<Mutex<KnownPeersStore>>,
    peers: Arc<Mutex<Vec<PeerCard>>>,
    usb_android_devices: Arc<Mutex<Vec<UsbAndroidCard>>>,
    ios_hid_bridge: Arc<Mutex<Option<String>>>,
    shared: Arc<Mutex<client::ViewerShared>>,
    session: Arc<Mutex<Option<ViewerSession>>>,
    pending_viewport: Arc<Mutex<Option<(u32, u32)>>>,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    host: Arc<Mutex<Option<RunningHost>>>,
    last_bitmap: Arc<Mutex<(u64, Option<ImageBitmap>)>>,
    disk_cache: Arc<Mutex<DiskUiCache>>,
    lobby_epoch: Arc<AtomicU64>,
}

fn primary_local_ipv4() -> String {
    let mut cands = local_candidates(DEFAULT_PORT);
    // Prefer home/office Wi-Fi & Ethernet subnets (192.168.*, 172.16-31.*) ahead of carrier-NAT
    // 10.* cellular interfaces on Android phones, then fall back to Tailscale / other IPv4.
    cands.sort_by_key(|c| {
        let subnet_rank = match c.ip {
            std::net::IpAddr::V4(v4) => {
                let o = v4.octets();
                if o[0] == 192 && o[1] == 168 {
                    0u8
                } else if o[0] == 172 && (16..=31).contains(&o[1]) {
                    1u8
                } else if o[0] == 10 {
                    2u8
                } else {
                    3u8
                }
            }
            std::net::IpAddr::V6(_) => 9u8,
        };
        (c.kind, subnet_rank)
    });
    cands
        .into_iter()
        .find(|c| c.ip.is_ipv4() && !c.ip.is_loopback() && !c.ip.is_unspecified())
        .map(|c| c.ip.to_string())
        .unwrap_or_default()
}

impl AppController {
    pub fn new(initial_connect: Option<String>, start_sharing: bool) -> Self {
        Self::new_with_name(initial_connect, start_sharing, None)
    }

    pub fn new_with_name(
        initial_connect: Option<String>,
        start_sharing: bool,
        custom_name: Option<String>,
    ) -> Self {
        let dir = default_config_dir();
        let identity = load_or_create_identity(&dir)
            .unwrap_or_else(|_| Identity::generate().expect("generate identity"));
        let trust_store = Arc::new(Mutex::new(TrustStore::load(&dir)));
        let known_peers = Arc::new(Mutex::new(KnownPeersStore::load(&dir)));
        let self_name = custom_name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(sys_info::local_hostname);
        let initial_ip = primary_local_ipv4();

        let ctrl = Self {
            self_name,
            self_ip: Arc::new(Mutex::new(initial_ip)),
            config_dir: dir,
            identity,
            trust_store,
            known_peers,
            peers: Arc::new(Mutex::new(Vec::new())),
            usb_android_devices: Arc::new(Mutex::new(Vec::new())),
            ios_hid_bridge: Arc::new(Mutex::new(None)),
            shared: Arc::new(Mutex::new(client::ViewerShared::default())),
            session: Arc::new(Mutex::new(None)),
            pending_viewport: Arc::new(Mutex::new(None)),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            host: Arc::new(Mutex::new(None)),
            last_bitmap: Arc::new(Mutex::new((0, None))),
            disk_cache: Arc::new(Mutex::new(DiskUiCache {
                last_refresh: Instant::now() - Duration::from_secs(10),
                pending_approvals: Vec::new(),
                trusted_peers: Vec::new(),
                #[cfg(target_os = "android")]
                android_a11y_enabled: false,
                #[cfg(target_os = "android")]
                android_bt_hid_running: false,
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
        #[allow(unused_mut)]
        let mut changed = pending != cache.pending_approvals || trusted != cache.trusted_peers;
        #[cfg(target_os = "android")]
        {
            let a11y = crandesk_host::android::is_accessibility_enabled();
            let bt = crandesk_host::android::is_bt_hid_running();
            if a11y != cache.android_a11y_enabled || bt != cache.android_bt_hid_running {
                cache.android_a11y_enabled = a11y;
                cache.android_bt_hid_running = bt;
                changed = true;
            }
        }
        if changed {
            cache.pending_approvals = pending;
            cache.trusted_peers = trusted;
            self.lobby_epoch.fetch_add(1, Ordering::AcqRel);
        }
        changed
    }

    pub fn refresh_peers(&self) {
        let peers = self.peers.clone();
        let self_ip = self.self_ip.clone();
        let usb_android_devices = self.usb_android_devices.clone();
        let ios_hid_bridge = self.ios_hid_bridge.clone();
        let shared = self.shared.clone();
        let trust = self.trust_store.clone();
        let known = self.known_peers.clone();
        let lobby_epoch = self.lobby_epoch.clone();
        let self_fp = fingerprint(&self.identity.public_key());
        let self_pub_hex = to_hex(&self.identity.public_key());
        std::thread::Builder::new()
            .name("crandesk-scan".into())
            .spawn(move || {
                *self_ip.lock() = primary_local_ipv4();
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                {
                    let found_usb: Vec<UsbAndroidCard> = crate::adb_usb::discover_adb_devices()
                        .into_iter()
                        .map(|d| UsbAndroidCard {
                            serial: d.serial,
                            model: d.model,
                            transport: d.transport,
                        })
                        .collect();
                    *usb_android_devices.lock() = found_usb;
                }
                #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                let _ = &usb_android_devices;
                #[cfg(target_os = "ios")]
                {
                    let found_bt = crandesk_host::ios::active_hid_bridge()
                        .or_else(|| {
                            crandesk_bt_hid::discover_hid_bridge(Duration::from_millis(550))
                        })
                        .map(|a| a.to_string());
                    *ios_hid_bridge.lock() = found_bt;
                }
                #[cfg(not(target_os = "ios"))]
                let _ = &ios_hid_bridge;
                {
                    let mut sh = shared.lock();
                    sh.status_line = "Scanning LAN & Tailscale for CranDesk peers...".into();
                    sh.bump_ui();
                }
                lobby_epoch.fetch_add(1, Ordering::AcqRel);
                let mut by_fp: HashMap<[u8; 8], PeerCard> = HashMap::new();
                let mut verified_eps_by_fp: HashMap<[u8; 8], (String, Vec<SocketAddr>)> =
                    HashMap::new();
                let local_ips: Vec<std::net::IpAddr> = local_candidates(DEFAULT_PORT)
                    .into_iter()
                    .map(|c| c.ip)
                    .collect();

                let mut merge_discovered =
                    |src: SocketAddr, ans: Answer, measured_src_rtt: Option<f32>| {
                        if ans.fingerprint == self_fp || src.ip().is_loopback() {
                            return;
                        }
                        let src_addr = SocketAddr::new(src.ip(), ans.port);
                        let src_rtt = measured_src_rtt
                            .or_else(|| sys_info::probe_rtt_ms(src_addr, Duration::from_millis(650)));
                        let mut chosen = (PathKind::classify_ip(src.ip()), src_addr, src_rtt);
                        let mut verified_eps = vec![src_addr];
                        for c in &ans.candidates {
                            if !c.ip.is_ipv4() || c.ip.is_loopback() || c.ip.is_unspecified() {
                                continue;
                            }
                            let ca = SocketAddr::new(c.ip, c.port);
                            if !verified_eps.contains(&ca) {
                                verified_eps.push(ca);
                            }
                            if c.kind >= chosen.0 || ca == src_addr {
                                continue;
                            }
                            if let Some(rtt) = sys_info::probe_rtt_ms(ca, Duration::from_millis(200))
                                && chosen.2.is_none_or(|prev| rtt < prev + 0.5)
                            {
                                chosen = (c.kind, ca, Some(rtt));
                            }
                        }
                        verified_eps_by_fp
                            .entry(ans.fingerprint)
                            .and_modify(|(name, eps)| {
                                *name = ans.name.clone();
                                for ep in &verified_eps {
                                    if !eps.contains(ep) {
                                        eps.push(*ep);
                                    }
                                }
                            })
                            .or_insert_with(|| (ans.name.clone(), verified_eps));
                        let replace = by_fp.get(&ans.fingerprint).is_none_or(|prev| {
                            let prev_rtt = prev.rtt_ms.unwrap_or(f32::MAX);
                            let next_rtt = chosen.2.unwrap_or(f32::MAX);
                            next_rtt + 0.25 < prev_rtt
                                || (prev.path_kind.is_none_or(|pk| chosen.0 < pk)
                                    && next_rtt <= prev_rtt + 0.5)
                        });
                        if replace {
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
                    };

                // 1. LAN UDP broadcast discovery — skip self, keep reachable source addr, upgrade
                // only to faster verified candidates. Wait 1.1s so Wi-Fi power-save hosts wake.
                let mut lan_hosts: Vec<SocketAddr> = Vec::new();
                for (src, ans) in discover_lan(DEFAULT_PORT, Duration::from_millis(1100)) {
                    if ans.fingerprint == self_fp || src.ip().is_loopback() {
                        continue;
                    }
                    lan_hosts.push(SocketAddr::new(src.ip(), ans.port));
                    merge_discovered(src, ans, None);
                }

                // 2. Gather unicast probe targets (zero-hardcode):
                //    (a) Local Tailscale CLI peers (macOS/Linux)
                //    (b) LAN peer-hint gossip from LAN-discovered desktop hosts (enables iOS/Android
                //        to discover cross-subnet and Tailscale hosts without local Tailscale CLI)
                //    (c) Previously discovered/connected endpoints from persistent `known_peers.json`
                //        (keeps working away from home on 5G + Tailscale with zero LAN hosts!)
                //    (d) Previously trusted peer addresses.
                let mut unicast_targets: Vec<SocketAddr> = Vec::new();
                let mut push_target = |sa: SocketAddr| {
                    if sa.ip().is_loopback()
                        || sa.ip().is_unspecified()
                        || local_ips.contains(&sa.ip())
                        || unicast_targets.contains(&sa)
                    {
                        return;
                    }
                    unicast_targets.push(sa);
                };
                for ts in sys_info::tailscale_peers() {
                    push_target(SocketAddr::new(ts.ip, DEFAULT_PORT));
                }
                if !lan_hosts.is_empty() {
                    let hinted = Mutex::new(Vec::<SocketAddr>::new());
                    std::thread::scope(|s| {
                        for host_addr in &lan_hosts {
                            let host_addr = *host_addr;
                            let hinted = &hinted;
                            s.spawn(move || {
                                for h in query_peer_hints(host_addr, Duration::from_millis(250)) {
                                    hinted.lock().push(SocketAddr::new(h.ip, h.port));
                                }
                            });
                        }
                    });
                    for sa in hinted.into_inner() {
                        push_target(sa);
                    }
                }
                for ep in known.lock().candidate_endpoints() {
                    push_target(ep);
                }
                for saved in trust.lock().peers() {
                    if saved.pubkey_hex == self_pub_hex {
                        continue;
                    }
                    if let Some(addr) = &saved.last_addr
                        && let Ok(ip) = addr.parse::<std::net::IpAddr>()
                    {
                        push_target(SocketAddr::new(ip, DEFAULT_PORT));
                    }
                }

                // 3. Probe all unicast targets in parallel so cross-subnet LAN, Tailscale, and
                //    Wi-Fi power-save hosts (which can take 400–800 ms on first wake packet)
                //    resolve in a single parallel ~1.1 s window with built-in retry.
                if !unicast_targets.is_empty() {
                    let probed = Mutex::new(Vec::<(SocketAddr, Answer, f32)>::new());
                    std::thread::scope(|s| {
                        for target in unicast_targets {
                            let probed = &probed;
                            s.spawn(move || {
                                let t0 = Instant::now();
                                if let Some((src, ans)) =
                                    probe_direct(target, Duration::from_millis(1100))
                                {
                                    let rtt = t0.elapsed().as_secs_f32() * 1000.0;
                                    probed.lock().push((src, ans, rtt));
                                }
                            });
                        }
                    });
                    for (src, ans, rtt) in probed.into_inner() {
                        merge_discovered(src, ans, Some(rtt));
                    }
                }

                // Persist all verified online peer endpoints for fast future/away-from-home scans.
                if !verified_eps_by_fp.is_empty() {
                    let mut ks = known.lock();
                    for (fp_bytes, (name, eps)) in &verified_eps_by_fp {
                        let fp_hex = format_fp_hex(fp_bytes);
                        ks.record(&fp_hex, name, eps);
                    }
                }

                let mut cards: Vec<PeerCard> = by_fp.into_values().collect();
                let self_fp_hex = format_fp_hex(&self_fp);

                // 4. Previously discovered hosts (known_peers.json) not currently answering:
                //    keeps their freshest verified IP visible under Saved Peers even while asleep.
                for kp in known.lock().peers() {
                    if kp.fingerprint_hex == self_fp_hex {
                        continue;
                    }
                    let Some(ep) = kp.endpoints.iter().find_map(|s| {
                        let sa: SocketAddr = s.parse().ok()?;
                        (!sa.ip().is_loopback() && !local_ips.contains(&sa.ip())).then_some(sa)
                    }) else {
                        continue;
                    };
                    let ep_str = ep.to_string();
                    if !cards
                        .iter()
                        .any(|c| c.endpoint == ep_str || c.name.eq_ignore_ascii_case(&kp.name))
                    {
                        cards.push(PeerCard {
                            name: kp.name.clone(),
                            endpoint: ep_str,
                            path_kind: Some(PathKind::classify_ip(ep.ip())),
                            rtt_ms: None,
                            trusted: false,
                            online: false,
                        });
                    }
                }

                // 5. Previously trusted peers not already listed (excluding self)
                for saved in trust.lock().peers() {
                    if saved.pubkey_hex == self_pub_hex {
                        continue;
                    }
                    if let Some(addr) = &saved.last_addr
                        && !addr
                            .parse::<std::net::IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback() || local_ips.contains(&ip))
                        && !cards.iter().any(|c| {
                            c.endpoint.starts_with(addr.as_str())
                                || c.name.eq_ignore_ascii_case(&saved.name)
                        })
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
        let pending_vp = self.pending_viewport.clone();
        let known = self.known_peers.clone();
        let self_fp = fingerprint(&self.identity.public_key());
        {
            let mut sh = shared.lock();
            sh.status_line = format!("Connecting to {endpoint}...");
            sh.bump_ui();
        }
        std::thread::Builder::new()
            .name("crandesk-connect".into())
            .spawn(move || {
                let parsed_addr = client::parse_endpoint(&endpoint).ok();
                if let Some(addr) = parsed_addr {
                    let is_local = addr.ip().is_loopback()
                        || local_candidates(DEFAULT_PORT)
                            .iter()
                            .any(|c| c.ip == addr.ip());
                    if is_local && addr.port() == DEFAULT_PORT {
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
                        if let Some((vw, vh)) = pending_vp.lock().take() {
                            s.set_viewport_px(vw, vh);
                        }
                        *session.lock() = Some(s);
                        // Cache the peer's verified LAN + Tailscale endpoints for future automatic
                        // discovery (especially helpful after a first-time manual IP connect).
                        if let Some(addr) = parsed_addr
                            && let Some((src, ans)) =
                                probe_direct(addr, Duration::from_millis(250))
                            && ans.fingerprint != self_fp
                        {
                            let mut eps = vec![SocketAddr::new(src.ip(), ans.port)];
                            for c in &ans.candidates {
                                if c.ip.is_ipv4() && !c.ip.is_loopback() {
                                    let ca = SocketAddr::new(c.ip, c.port);
                                    if !eps.contains(&ca) {
                                        eps.push(ca);
                                    }
                                }
                            }
                            known
                                .lock()
                                .record(&format_fp_hex(&ans.fingerprint), &ans.name, &eps);
                        }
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

    pub fn host_running(&self) -> bool {
        #[cfg(target_os = "android")]
        {
            android_host_jni::is_running()
        }
        #[cfg(target_os = "ios")]
        {
            false
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            self.host.lock().is_some()
        }
    }

    pub fn stop_host(&self) {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            if let Some(h) = self.host.lock().take() {
                h.stop();
                let mut sh = self.shared.lock();
                sh.status_line = "Screen sharing stopped.".into();
                sh.bump_ui();
                self.lobby_epoch.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    pub fn has_pending_approvals(&self) -> bool {
        self.refresh_disk_cache_if_stale();
        !self.disk_cache.lock().pending_approvals.is_empty()
    }

    /// Reads the cached pending-approval flag with zero disk I/O (safe on the UI main thread).
    pub fn has_pending_approvals_cached(&self) -> bool {
        !self.disk_cache.lock().pending_approvals.is_empty()
    }

    /// Reads the UI epoch with zero disk I/O (safe on the UI main thread's `about_to_wait`).
    pub fn ui_epoch_fast(&self) -> u64 {
        let sh_epoch = self.shared.lock().ui_epoch;
        let l_epoch = self.lobby_epoch.load(Ordering::Acquire);
        #[cfg(target_os = "android")]
        let a_epoch = android_host_jni::state_epoch();
        #[cfg(not(target_os = "android"))]
        let a_epoch = 0u64;
        sh_epoch.wrapping_add(l_epoch).wrapping_add(a_epoch).max(1)
    }

    pub fn autostart_enabled(&self) -> bool {
        autostart::is_enabled()
    }

    pub fn set_autostart(&self, enable: bool) {
        match autostart::set_enabled(enable) {
            Ok(()) => {
                let mut sh = self.shared.lock();
                sh.status_line = if enable {
                    "Autostart enabled (CranDesk will start in the system tray at login).".into()
                } else {
                    "Autostart disabled.".into()
                };
                sh.bump_ui();
                self.lobby_epoch.fetch_add(1, Ordering::AcqRel);
            }
            Err(e) => {
                let mut sh = self.shared.lock();
                sh.status_line = format!("Autostart update failed: {e}");
                sh.bump_ui();
            }
        }
    }

    pub fn toggle_host(&self) {
        #[cfg(target_os = "android")]
        {
            match crandesk_host::android::toggle_in_app_share() {
                Ok(()) => {
                    let mut sh = self.shared.lock();
                    sh.status_line = if android_host_jni::is_running() {
                        "Stopping Android screen share...".into()
                    } else {
                        "Starting Android screen share (approve capture prompt if shown)...".into()
                    };
                    sh.bump_ui();
                    self.lobby_epoch.fetch_add(1, Ordering::AcqRel);
                }
                Err(e) => {
                    let mut sh = self.shared.lock();
                    sh.status_line = format!("Android share failed: {e}");
                    sh.bump_ui();
                }
            }
            return;
        }
        #[cfg(target_os = "ios")]
        {
            match ios_broadcast::trigger_broadcast_picker() {
                Ok(()) => {
                    let mut sh = self.shared.lock();
                    sh.status_line =
                        "Select CranDesk in the broadcast sheet to start iOS screen sharing."
                            .into();
                    sh.bump_ui();
                }
                Err(e) => {
                    let mut sh = self.shared.lock();
                    sh.status_line = format!("iOS share failed: {e}");
                    sh.bump_ui();
                }
            }
            return;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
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
}

impl DeskUiHost for AppController {
    fn ui_epoch(&self) -> u64 {
        self.refresh_disk_cache_if_stale();
        let sh_epoch = self.shared.lock().ui_epoch;
        let l_epoch = self.lobby_epoch.load(Ordering::Acquire);
        #[cfg(target_os = "android")]
        let a_epoch = android_host_jni::state_epoch();
        #[cfg(not(target_os = "android"))]
        let a_epoch = 0u64;
        sh_epoch.wrapping_add(l_epoch).wrapping_add(a_epoch).max(1)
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
        #[cfg(target_os = "android")]
        let (host_running, android_control_ready, android_bt_hid_running) = {
            let cache = self.disk_cache.lock();
            (
                android_host_jni::is_running(),
                Some(cache.android_a11y_enabled),
                Some(cache.android_bt_hid_running),
            )
        };
        #[cfg(target_os = "ios")]
        let (host_running, android_control_ready, android_bt_hid_running) = (false, None, None);
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let (host_running, android_control_ready, android_bt_hid_running) =
            (self.host.lock().is_some(), None, None);
        DeskUiState {
            self_name: self.self_name.clone(),
            self_ip: self.self_ip.lock().clone(),
            host_running,
            host_port: DEFAULT_PORT,
            peers: self.peers.lock().clone(),
            usb_android_devices: self.usb_android_devices.lock().clone(),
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
            autostart_supported: autostart::is_supported(),
            autostart_enabled: autostart::is_enabled(),
            android_control_ready,
            android_bt_hid_running,
            is_ios: cfg!(target_os = "ios"),
            ios_hid_bridge: self.ios_hid_bridge.lock().clone(),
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

    fn on_connect_usb_android(&self, serial: String) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let model = self
                .usb_android_devices
                .lock()
                .iter()
                .find(|d| d.serial == serial)
                .map(|d| d.model.clone())
                .unwrap_or_else(|| serial.clone());
            let shared = self.shared.clone();
            let session = self.session.clone();
            let known = self.known_peers.clone();
            let id = self.identity.clone();
            let self_name = self.self_name.clone();
            let self_pub_hex = to_hex(&self.identity.public_key());
            let self_fp = fingerprint(&self.identity.public_key());
            {
                let mut sh = shared.lock();
                sh.status_line = format!("Launching native ADB control host on {model}...");
                sh.bump_ui();
            }
            if let Some(prev) = session.lock().take() {
                prev.disconnect();
            }
            std::thread::Builder::new()
                .name("crandesk-adb-connect".into())
                .spawn(move || {
                    match crate::adb_usb::launch_shell_host(&serial, &model, &self_pub_hex) {
                        Ok(ep) => {
                            {
                                let mut sh = shared.lock();
                                sh.status_line = format!("Connecting to {model} ({ep})...");
                                sh.bump_ui();
                            }
                            match ViewerSession::connect(
                                &ep,
                                &self_name,
                                &id,
                                CodecMode::Auto,
                                120,
                                20_000_000,
                                shared.clone(),
                            ) {
                                Ok(s) => {
                                    *session.lock() = Some(s);
                                    if let Ok(addr) = client::parse_endpoint(&ep)
                                        && let Some((src, ans)) =
                                            probe_direct(addr, Duration::from_millis(250))
                                        && ans.fingerprint != self_fp
                                    {
                                        known.lock().record(
                                            &format_fp_hex(&ans.fingerprint),
                                            &ans.name,
                                            &[SocketAddr::new(src.ip(), ans.port)],
                                        );
                                    }
                                }
                                Err(e) => {
                                    let mut sh = shared.lock();
                                    sh.status_line = format!("Connect to {model} failed: {e}");
                                    sh.bump_ui();
                                }
                            }
                        }
                        Err(e) => {
                            let mut sh = shared.lock();
                            sh.status_line = e;
                            sh.bump_ui();
                        }
                    }
                })
                .ok();
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let _ = serial;
    }

    fn on_open_android_control_settings(&self) {
        #[cfg(target_os = "android")]
        {
            if let Err(e) = crandesk_host::android::open_accessibility_settings() {
                let mut sh = self.shared.lock();
                sh.status_line = format!("Could not open Accessibility Settings: {e}");
                sh.bump_ui();
            }
        }
    }

    fn on_toggle_android_bt_hid(&self) {
        #[cfg(target_os = "android")]
        {
            match crandesk_host::android::toggle_bt_hid() {
                Ok(()) => {
                    let mut sh = self.shared.lock();
                    sh.status_line = if crandesk_host::android::is_bt_hid_running() {
                        "Stopping iOS Bluetooth HID bridge...".into()
                    } else {
                        "Starting iOS Bluetooth HID bridge on UDP :9971...".into()
                    };
                    sh.bump_ui();
                    self.invalidate_disk_cache();
                }
                Err(e) => {
                    let mut sh = self.shared.lock();
                    sh.status_line = format!("Bluetooth HID bridge failed: {e}");
                    sh.bump_ui();
                }
            }
        }
    }

    fn on_disconnect(&self) {
        if let Some(s) = self.session.lock().take() {
            s.disconnect();
        }
    }

    fn on_toggle_host(&self) {
        self.toggle_host();
    }

    fn on_toggle_autostart(&self) {
        self.set_autostart(!self.autostart_enabled());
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
        } else {
            *self.pending_viewport.lock() = Some((width_px, height_px));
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

fn format_fp_hex(fp: &[u8; 8]) -> String {
    let mut s = String::with_capacity(16);
    for b in fp {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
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
