//! CranDesk streaming host server (discovery responder, encrypted TCP control, direct UDP probes,
//! low-latency input injection, decoupled cursor tracking, and adaptive tile/video streaming).

use crate::{open_native_backend_with_profile, video_enc};
use crandesk_core::{
    AbrDecision, AbrSample, AbrTier, AdaptiveController, ApprovalDecision, DEFAULT_TILE_SIZE,
    LinkAbrController, MIN_ABR_BITRATE_BPS, PendingApprovalRecord, StreamChoice, TileEncoder,
    TrustStore, choose_video_parity_count_with_streak, clear_pending_approval,
    encode_video_parity_shards, packetize_tiles, poll_approval_decision, scale_stream_size,
    write_pending_approval,
};
use crandesk_proto::{
    Identity, MAGIC, MAX_LAN_UDP_PAYLOAD, PROTOCOL_VERSION, caps,
    discovery::{Answer, PeerHint, PeersAnswer, PeersQuery, Query, local_candidates},
    fingerprint, format_code, max_udp_payload_for,
    message::{CodecMode, ControlMsg, WireVideoCodec},
    now_ns, secure,
    session::{host_handshake, tune_udp},
    wire::{
        CURSOR_POS_LEN, FEEDBACK_FORCE_IDR_SENTINEL, Feedback, KIND_FEEDBACK, KIND_INPUT,
        KIND_PROBE, PROBE_ACK_LEN, Probe, ProbeAck, VIDEO_HEADER_LEN, VideoHeader,
        decode_input_datagram, video_flags,
    },
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crandesk_proto::{
    DEFAULT_PORT,
    discovery::{MAX_PEER_HINTS, probe_direct},
    message::PathKind,
};
use cranvr_proto::{
    fec::{Fec, ParityController},
    message::LossReport,
    udp_pace::{UdpBurstPacer, send_with_backpressure, spin_pause},
    wire::PacketBuf,
};
#[cfg(not(target_os = "macos"))]
use parking_lot::Condvar;
use parking_lot::Mutex;
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Configuration for running a CranDesk host server.
#[derive(Clone)]
pub struct HostConfig {
    pub name: String,
    pub port: u16,
    pub identity: Identity,
    pub trust_store: Arc<Mutex<TrustStore>>,
    /// When true, accepts first-time LAN/Tailscale peers automatically and persists their key.
    /// (Disable for interactive 6-digit approval UX.)
    pub auto_trust: bool,
    pub synthetic: bool,
    pub synthetic_width: u32,
    pub synthetic_height: u32,
    pub max_fps: u32,
    pub preferred_codec: CodecMode,
    pub bitrate_bps: u64,
    pub allow_video: bool,
}

/// Handle to a running host server. Dropping it stops the discovery responder.
pub struct RunningHost {
    pub port: u16,
    pub fingerprint: [u8; 8],
    stop: Arc<AtomicBool>,
}

impl RunningHost {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Drop for RunningHost {
    fn drop(&mut self) {
        self.stop();
    }
}

struct HostSessionSlots {
    active_cancel: Mutex<Option<Arc<AtomicBool>>>,
    stream_gate: Mutex<()>,
    /// Exclusive reader gate synchronizing the idle `crandesk-discovery` `recv_from` loop with
    /// active session startup so `crandesk-discovery` can never steal early Probe/Input packets.
    udp_rx_gate: Mutex<()>,
}

struct ActiveFlagGuard(Arc<AtomicBool>);

impl Drop for ActiveFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Starts the CranDesk host listener, discovery responder, and per-session streaming workers.
pub fn start_host(cfg: HostConfig) -> Result<RunningHost, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let fp = fingerprint(&cfg.identity.public_key());
    let host_caps = caps::HOST
        | caps::TILES
        | caps::CURSOR
        | caps::INPUT
        | if cfg.allow_video {
            caps::H264 | caps::HEVC
        } else {
            0
        };

    let listener = TcpListener::bind(("0.0.0.0", cfg.port))
        .map_err(|e| format!("tcp bind failed on {}: {e}", cfg.port))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking: {e}"))?;

    let udp = UdpSocket::bind(("0.0.0.0", cfg.port))
        .map_err(|e| format!("udp bind failed on {}: {e}", cfg.port))?;
    let _ = udp.set_broadcast(true);
    tune_udp(&udp);
    udp.set_read_timeout(Some(Duration::from_millis(2)))
        .map_err(|e| format!("udp timeout: {e}"))?;
    let udp_shared = Arc::new(udp);

    // Periodically cache verified online CranDesk peers (Tailscale + their faster LAN candidates)
    // so mobile clients on the same LAN can discover cross-subnet and Tailscale hosts with zero
    // hardcoding via `PeersQuery`/`PeersAnswer` gossip.
    let peer_hints: Arc<Mutex<Vec<PeerHint>>> = Arc::new(Mutex::new(Vec::new()));
    if !cfg.synthetic {
        let hints_bg = peer_hints.clone();
        let stop_hints = stop.clone();
        let _ = thread::Builder::new()
            .name("crandesk-peer-hints".into())
            .spawn(move || {
                while !stop_hints.load(Ordering::Acquire) {
                    let fresh = collect_gossip_peer_hints(fp);
                    *hints_bg.lock() = fresh;
                    for _ in 0..120 {
                        if stop_hints.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            });
    }

    let slots = Arc::new(HostSessionSlots {
        active_cancel: Mutex::new(None),
        stream_gate: Mutex::new(()),
        udp_rx_gate: Mutex::new(()),
    });

    // Idle discovery responder sharing the single UDP socket whenever no session owns it.
    let session_active = Arc::new(AtomicBool::new(false));
    let disc_udp = udp_shared.clone();
    let disc_stop = stop.clone();
    let disc_active = session_active.clone();
    let disc_slots = slots.clone();
    let disc_name = cfg.name.clone();
    let disc_port = cfg.port;
    let disc_hints = peer_hints.clone();
    thread::Builder::new()
        .name("crandesk-discovery".into())
        .spawn(move || {
            let mut buf = [0u8; 512];
            while !disc_stop.load(Ordering::Acquire) {
                if disc_active.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
                let _rx_guard = disc_slots.udp_rx_gate.lock();
                if disc_active.load(Ordering::Acquire) || disc_stop.load(Ordering::Acquire) {
                    continue;
                }
                match disc_udp.recv_from(&mut buf) {
                    Ok((n, src)) => {
                        reply_if_discovery(
                            &disc_udp,
                            &buf[..n],
                            src,
                            disc_port,
                            &disc_name,
                            fp,
                            host_caps,
                            &disc_hints,
                        );
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => {
                        // Never permanently kill LAN discovery on transient Wi-Fi roam / SSID
                        // switch errors (`ENETDOWN`, `ENETRESET`, `ECONNRESET`).
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        })
        .map_err(|e| format!("spawn discovery: {e}"))?;

    let stop_accept = stop.clone();
    let cfg_clone = cfg.clone();
    let port = cfg.port;
    let hints_accept = peer_hints.clone();
    thread::Builder::new()
        .name("crandesk-host-accept".into())
        .spawn(move || {
            log::info!(
                "CranDesk host '{}' listening on 0.0.0.0:{port} (fp {:02x?})",
                cfg_clone.name,
                fp
            );
            while !stop_accept.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, addr)) => {
                        let _ = stream.set_nonblocking(false);
                        log::info!("incoming viewer from {addr}");
                        // Handle handshake, approval, and session handoff on a dedicated thread
                        // so waiting for first-time approval (or a stale mobile socket) NEVER
                        // blocks new connections or UDP discovery.
                        let cfg_conn = cfg_clone.clone();
                        let udp_conn = udp_shared.clone();
                        let stop_conn = stop_accept.clone();
                        let active_conn = session_active.clone();
                        let slots_conn = slots.clone();
                        let hints_conn = hints_accept.clone();
                        let _ = thread::Builder::new()
                            .name("crandesk-host-conn".into())
                            .spawn(move || {
                                if let Err(e) = serve_session(
                                    stream,
                                    addr,
                                    &cfg_conn,
                                    &udp_conn,
                                    host_caps,
                                    fp,
                                    &stop_conn,
                                    &active_conn,
                                    &slots_conn,
                                    &hints_conn,
                                ) {
                                    log::warn!("session from {addr} ended: {e}");
                                }
                            });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => {
                        log::error!("accept error: {e}");
                        break;
                    }
                }
            }
            if let Some(old) = slots.active_cancel.lock().take() {
                old.store(true, Ordering::Release);
            }
        })
        .map_err(|e| format!("spawn host accept: {e}"))?;

    Ok(RunningHost { port, fingerprint: fp, stop })
}

fn collect_gossip_peer_hints(self_fp: [u8; 8]) -> Vec<PeerHint> {
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = self_fp;
        Vec::new()
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let mut bins: Vec<std::path::PathBuf> = vec![std::path::PathBuf::from("tailscale")];
        #[cfg(target_os = "macos")]
        {
            bins.push("/Applications/Tailscale.app/Contents/MacOS/Tailscale".into());
            bins.push("/opt/homebrew/bin/tailscale".into());
            bins.push("/usr/local/bin/tailscale".into());
        }
        if let Ok(home) = std::env::var("HOME") {
            bins.push(std::path::Path::new(&home).join(".local/bin/tailscale"));
        }
        let stdout = bins.into_iter().find_map(|bin| {
            let out = std::process::Command::new(&bin)
                .args(["status", "--json"])
                .output()
                .ok()?;
            out.status.success().then_some(out.stdout)
        });
        let Some(stdout) = stdout else {
            return Vec::new();
        };
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(&stdout) else {
            return Vec::new();
        };
        let Some(peers) = val.get("Peer").and_then(|p| p.as_object()) else {
            return Vec::new();
        };
        let local_ips: Vec<std::net::IpAddr> = local_candidates(DEFAULT_PORT)
            .into_iter()
            .map(|c| c.ip)
            .collect();
        let mut ts_addrs: Vec<SocketAddr> = Vec::new();
        for (_id, p) in peers {
            if !p.get("Online").and_then(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            let Some(ips) = p.get("TailscaleIPs").and_then(|v| v.as_array()) else {
                continue;
            };
            if let Some(ip) = ips
                .iter()
                .filter_map(|v| v.as_str())
                .filter_map(|s| s.parse::<std::net::IpAddr>().ok())
                .find(|ip| ip.is_ipv4() && !local_ips.contains(ip))
            {
                ts_addrs.push(SocketAddr::new(ip, DEFAULT_PORT));
            }
        }
        if ts_addrs.is_empty() {
            return Vec::new();
        }
        let collected = Mutex::new(Vec::<PeerHint>::new());
        thread::scope(|s| {
            for addr in ts_addrs {
                let collected = &collected;
                s.spawn(move || {
                    if let Some((src, ans)) = probe_direct(addr, Duration::from_millis(280)) {
                        if ans.fingerprint == self_fp || src.ip().is_loopback() {
                            return;
                        }
                        let mut guard = collected.lock();
                        // Include the peer's faster advertised IPv4 LAN candidates AND its
                        // Tailscale address so mobile clients can prefer direct LAN when home
                        // and keep Tailscale cached for away-from-home.
                        for c in &ans.candidates {
                            if c.ip.is_ipv4() && !c.ip.is_loopback() && !c.ip.is_unspecified() {
                                guard.push(PeerHint {
                                    ip: c.ip,
                                    port: c.port,
                                });
                            }
                        }
                        if src.ip().is_ipv4() && !src.ip().is_loopback() {
                            guard.push(PeerHint {
                                ip: src.ip(),
                                port: ans.port,
                            });
                        }
                    }
                });
            }
        });
        let mut hints = collected.into_inner();
        hints.sort_by_key(|h| (PathKind::classify_ip(h.ip), h.ip.to_string(), h.port));
        hints.dedup();
        hints.truncate(MAX_PEER_HINTS);
        hints
    }
}

#[allow(clippy::too_many_arguments)]
fn reply_if_discovery(
    udp: &UdpSocket,
    packet: &[u8],
    src: SocketAddr,
    port: u16,
    name: &str,
    fp: [u8; 8],
    caps: u32,
    peer_hints: &Arc<Mutex<Vec<PeerHint>>>,
) -> bool {
    if packet.len() < 15 || packet[..4] != MAGIC {
        return false;
    }
    if let Some(q) = Query::decode(packet) {
        let answer = Answer {
            version: PROTOCOL_VERSION,
            nonce: q.nonce,
            port,
            fingerprint: fp,
            caps,
            name: name.to_owned(),
            candidates: local_candidates(port),
        };
        let _ = udp.send_to(&answer.encode(), src);
        return true;
    }
    if let Some(pq) = PeersQuery::decode(packet) {
        let peers = peer_hints.lock().clone();
        let answer = PeersAnswer {
            version: PROTOCOL_VERSION,
            nonce: pq.nonce,
            peers,
        };
        let _ = udp.send_to(&answer.encode(), src);
        return true;
    }
    false
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
#[derive(Default)]
struct InputQueue {
    discrete: std::collections::VecDeque<crandesk_proto::message::InputAction>,
    latest_move: Option<crandesk_proto::message::InputAction>,
    buttons_held: u8,
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
impl InputQueue {
    fn button_bit(button: crandesk_proto::message::MouseButton) -> u8 {
        match button {
            crandesk_proto::message::MouseButton::Left => 1,
            crandesk_proto::message::MouseButton::Right => 2,
            crandesk_proto::message::MouseButton::Middle => 4,
            crandesk_proto::message::MouseButton::Back => 8,
            crandesk_proto::message::MouseButton::Forward => 16,
        }
    }

    fn push(&mut self, action: crandesk_proto::message::InputAction) {
        match &action {
            crandesk_proto::message::InputAction::PointerMoveAbs { .. } => {
                if self.buttons_held == 0 {
                    // Coalesce unpressed hover moves to keep cursor latency minimal.
                    self.latest_move = Some(action);
                } else {
                    // While a mouse button is held (window drag / text selection), preserve
                    // intermediate drag samples in order so brief host CPU spikes cannot collapse
                    // an entire drag into a single instant jump right before MouseUp.
                    if self.discrete.len() < 48 {
                        self.discrete.push_back(action);
                    } else if matches!(
                        self.discrete.back(),
                        Some(crandesk_proto::message::InputAction::PointerMoveAbs { .. })
                    ) {
                        if let Some(last) = self.discrete.back_mut() {
                            *last = action;
                        }
                    } else if self.discrete.len() < 256 {
                        self.discrete.push_back(action);
                    }
                }
            }
            crandesk_proto::message::InputAction::PointerButton {
                button, pressed, ..
            } => {
                if let Some(mv) = self.latest_move.take() {
                    self.discrete.push_back(mv);
                }
                let bit = Self::button_bit(*button);
                if *pressed {
                    self.buttons_held |= bit;
                } else {
                    self.buttons_held &= !bit;
                }
                if self.discrete.len() < 256 {
                    self.discrete.push_back(action);
                }
            }
            crandesk_proto::message::InputAction::PointerDragStart { button, .. } => {
                if let Some(mv) = self.latest_move.take() {
                    self.discrete.push_back(mv);
                }
                self.buttons_held |= Self::button_bit(*button);
                if self.discrete.len() < 256 {
                    self.discrete.push_back(action);
                }
            }
            _ => {
                if let Some(mv) = self.latest_move.take() {
                    self.discrete.push_back(mv);
                }
                if self.discrete.len() < 256 {
                    self.discrete.push_back(action);
                }
            }
        }
    }

    fn pop(&mut self) -> Option<crandesk_proto::message::InputAction> {
        self.discrete.pop_front().or_else(|| self.latest_move.take())
    }

    fn is_empty(&self) -> bool {
        self.discrete.is_empty() && self.latest_move.is_none()
    }
}

/// Returns true iff `seq` is strictly newer than `last_seq` in 32-bit wrapping sequence space.
/// Used to drop out-of-order UDP `PointerMoveAbs` packets so stale moves never jerk the cursor
/// backwards mid-stroke over Wi-Fi while still allowing discrete TCP/UDP events via dedup.
fn is_newer_input_seq(last_seq: Option<u32>, seq: u32) -> bool {
    match last_seq {
        None => true,
        Some(prev) => {
            let diff = seq.wrapping_sub(prev);
            diff != 0 && diff < 0x8000_0000
        }
    }
}

struct CachedIdrState {
    payload: Option<(Vec<u8>, u16, u16, WireVideoCodec, bool, u8)>,
    /// True ONLY while `payload` is still the encoder's exact current reference frame (zero
    /// non-IDR P-frames have been emitted since `payload` was encoded). Retransmitting a cached
    /// IDR after subsequent P-frames would flush the viewer's HEVC/H.264 DPB out of sync with the
    /// encoder's DPB and cause all subsequent P-frames to fail decode (`-12909` / grey freeze).
    is_current_ref: bool,
}

impl CachedIdrState {
    fn new() -> Self {
        Self {
            payload: None,
            is_current_ref: false,
        }
    }

    fn note_encoded(
        &mut self,
        is_key: bool,
        payload: Option<(Vec<u8>, u16, u16, WireVideoCodec, bool, u8)>,
    ) {
        if is_key {
            self.payload = payload;
            self.is_current_ref = self.payload.is_some();
        } else {
            self.is_current_ref = false;
        }
    }

    fn invalidate(&mut self) {
        self.payload = None;
        self.is_current_ref = false;
    }

    fn retransmit_safe(&self) -> Option<(Vec<u8>, u16, u16, WireVideoCodec, bool, u8)> {
        if self.is_current_ref {
            self.payload.clone()
        } else {
            None
        }
    }
}

fn negotiate_video_profile(client_caps: u32) -> crate::VideoProfile {
    let allow_444 = std::env::var("CRANDESK_HEVC_444").ok().as_deref() != Some("0");
    let force_10bit = std::env::var("CRANDESK_HEVC_10BIT").ok().as_deref() == Some("1");
    let allow_10bit = std::env::var("CRANDESK_HEVC_10BIT").ok().as_deref() != Some("0");
    if force_10bit && (client_caps & caps::HEVC_10BIT) != 0 {
        return crate::VideoProfile::Yuv420_10;
    }
    if allow_444 && (client_caps & caps::HEVC_444) != 0 {
        return crate::VideoProfile::Yuv444_8;
    }
    if allow_10bit && (client_caps & caps::HEVC_10BIT) != 0 {
        return crate::VideoProfile::Yuv420_10;
    }
    crate::VideoProfile::Yuv420_8
}

#[allow(clippy::too_many_arguments)]
fn serve_session(
    stream: std::net::TcpStream,
    peer_tcp: SocketAddr,
    cfg: &HostConfig,
    udp: &Arc<UdpSocket>,
    host_caps: u32,
    fp: [u8; 8],
    stop: &Arc<AtomicBool>,
    session_active: &Arc<AtomicBool>,
    slots: &Arc<HostSessionSlots>,
    peer_hints: &Arc<Mutex<Vec<PeerHint>>>,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    crate::macos::elevate_realtime_qos();

    let mut sess = host_handshake(stream, &cfg.identity, Duration::from_secs(5))
        .map_err(|e| format!("handshake: {e}"))?;

    let (client_name, client_caps, mut pref_codec, mut max_fps, mut bitrate_bps, client_nonce) =
        match sess.ctrl_rx.recv().map_err(|e| format!("read hello: {e}"))? {
            ControlMsg::ClientHello {
                client_name,
                caps: client_caps,
                preferred_codec,
                max_fps,
                bitrate_bps,
                client_nonce,
                ..
            } => (
                client_name,
                client_caps,
                preferred_codec,
                max_fps,
                bitrate_bps,
                client_nonce,
            ),
            other => return Err(format!("expected ClientHello, got {other:?}")),
        };
    let video_profile = negotiate_video_profile(client_caps);
    log::info!(
        "client '{client_name}' ({peer_tcp}) caps=0x{client_caps:x} -> negotiated profile={video_profile:?}"
    );

    // Placeholder display metadata for HostWelcome so untrusted peers never start
    // GPU screen capture or block active sessions while awaiting user approval.
    // Real display dimensions are sent via `ControlMsg::Displays` once capture starts.
    let initial_display = crandesk_proto::message::DisplayInfo {
        index: 0,
        name: cfg.name.clone(),
        width: if cfg.synthetic { cfg.synthetic_width } else { 1920 },
        height: if cfg.synthetic { cfg.synthetic_height } else { 1080 },
        refresh_hz: max_fps.max(cfg.max_fps).clamp(1, 240),
        scale_milli: 1000,
        primary: true,
    };

    let peer_key = sess.info.peer_key;
    let already_trusted = {
        let mut ts = cfg.trust_store.lock();
        ts.reload_if_changed();
        ts.is_trusted(&peer_key)
    };
    let host_nonce = cranvr_proto::identity::random_bytes().map_err(|e| e.to_string())?;
    let commit = secure::approval_commit(&host_nonce, &sess.info.transcript, &peer_key);
    let requires_approval = !already_trusted && !cfg.auto_trust;

    sess.ctrl_tx
        .send(&ControlMsg::HostWelcome {
            host_name: cfg.name.clone(),
            caps: host_caps,
            displays: vec![initial_display],
            active_display: 0,
            candidates: local_candidates(cfg.port),
            active_codec: pref_codec,
            requires_approval,
            approval_commit: commit,
        })
        .map_err(|e| format!("send welcome: {e}"))?;

    let mut initial_control_allowed = true;
    if !already_trusted {
        let code = secure::approval_code(
            &sess.info.transcript,
            &peer_key,
            &host_nonce,
            &client_nonce,
        );
        log::info!(
            "new viewer '{client_name}' from {peer_tcp} pairing code: {}",
            format_code(code)
        );
        if cfg.auto_trust {
            cfg.trust_store.lock().trust_with_control(
                &peer_key,
                client_name.clone(),
                Some(peer_tcp.ip().to_string()),
                true,
            );
        } else {
            let store_dir = cfg.trust_store.lock().dir().to_path_buf();
            let req_id = format!("{:x}", now_ns());
            let created_unix_s = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let rec = PendingApprovalRecord {
                id: req_id.clone(),
                name: client_name.clone(),
                peer_addr: peer_tcp.ip().to_string(),
                pubkey_hex: crandesk_proto::identity::to_hex(&peer_key),
                code,
                created_unix_s,
            };
            let _ = write_pending_approval(&store_dir, &rec);
            let _ = sess.ctrl_rx.set_read_timeout(Some(Duration::from_millis(120)));
            let deadline = Instant::now() + Duration::from_secs(60);
            let decision = loop {
                if stop.load(Ordering::Acquire) {
                    break Some(ApprovalDecision::Deny);
                }
                if let Some(d) = poll_approval_decision(&store_dir, &req_id) {
                    break Some(d);
                }
                if Instant::now() >= deadline {
                    break None;
                }
                // Abort approval wait immediately if the client disconnects or cancels.
                match sess.ctrl_rx.recv() {
                    Ok(ControlMsg::Bye) => break None,
                    Ok(_) => {}
                    Err(crandesk_proto::session::SessionError::Proto(
                        cranvr_proto::Error::Timeout,
                    )) => {}
                    Err(crandesk_proto::session::SessionError::Io(e))
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break None,
                }
            };
            clear_pending_approval(&store_dir, &req_id);
            match decision {
                Some(ApprovalDecision::AllowControl) => {
                    initial_control_allowed = true;
                    cfg.trust_store.lock().trust_with_control(
                        &peer_key,
                        client_name.clone(),
                        Some(peer_tcp.ip().to_string()),
                        true,
                    );
                }
                Some(ApprovalDecision::ViewOnly) => {
                    initial_control_allowed = false;
                    cfg.trust_store.lock().trust_with_control(
                        &peer_key,
                        client_name.clone(),
                        Some(peer_tcp.ip().to_string()),
                        false,
                    );
                }
                Some(ApprovalDecision::Deny) | None => {
                    let _ = sess.ctrl_tx.send(&ControlMsg::Rejected {
                        reason: "connection declined by host".into(),
                    });
                    return Err("peer not approved".into());
                }
            }
        }
    } else if !cfg.auto_trust {
        initial_control_allowed = cfg.trust_store.lock().is_control_allowed(&peer_key);
    }

    // Peer is authenticated and approved: preempt any previous/stale streaming session
    // cleanly so switching between Mac and iPhone (or reconnecting after sleep) is instant.
    let session_done = Arc::new(AtomicBool::new(false));
    {
        let prev = slots.active_cancel.lock().replace(session_done.clone());
        if let Some(old) = prev {
            old.store(true, Ordering::Release);
        }
    }
    let _stream_guard = slots.stream_gate.lock();
    if session_done.load(Ordering::Acquire) || stop.load(Ordering::Acquire) {
        return Ok(());
    }
    session_active.store(true, Ordering::Release);
    let _active_guard = ActiveFlagGuard(session_active.clone());
    // Wait for any in-flight idle discovery `recv_from` (<= 2 ms) to exit before the session's
    // UDP thread takes over socket reads, eliminating startup Probe/Input packet theft.
    drop(slots.udp_rx_gate.lock());

    #[cfg(target_os = "ios")]
    crate::ios::note_viewer_ip(peer_tcp.ip());

    let prefer_yuv = cfg.allow_video && pref_codec != CodecMode::Tiles;
    let t_backend = Instant::now();
    let (mut capturer, mut injector, mut cursor) = open_native_backend_with_profile(
        cfg.synthetic,
        cfg.synthetic_width,
        cfg.synthetic_height,
        max_fps.max(cfg.max_fps).clamp(1, 240),
        prefer_yuv,
        video_profile,
    )?;
    log::info!(
        "session backend ready for '{client_name}' ({peer_tcp}) in {:.1} ms",
        t_backend.elapsed().as_secs_f32() * 1000.0
    );
    capturer.set_prefer_yuv(prefer_yuv);
    capturer.set_video_profile(video_profile);
    let displays = capturer.displays();
    let active_display = displays.first().cloned().ok_or("no displays available")?;

    sess.ctrl_tx
        .send(&ControlMsg::SessionReady {
            approval_required: requires_approval,
        })
        .map_err(|e| format!("send ready: {e}"))?;
    let _ = sess.ctrl_tx.send(&ControlMsg::Displays(displays));

    let control_allowed = Arc::new(AtomicBool::new(initial_control_allowed));
    let trust_for_input = cfg.trust_store.clone();
    let auto_trust_flag = cfg.auto_trust;

    const RECOVERY_NONE: u8 = 0;
    const RECOVERY_LTR: u8 = 1;
    const RECOVERY_IDR: u8 = 2;
    let recovery_req = Arc::new(AtomicU8::new(RECOVERY_IDR));
    let client_recovery_pending = Arc::new(AtomicBool::new(false));
    let session_epoch = Instant::now();
    let last_client_activity_ms = Arc::new(AtomicU64::new(0));
    let last_input_seq = Arc::new(AtomicU32::new(0));
    let peer_udp = Arc::new(Mutex::new(None::<SocketAddr>));
    let pref_state = Arc::new(Mutex::new((
        if pref_codec == CodecMode::Auto {
            cfg.preferred_codec
        } else {
            pref_codec
        },
        max_fps.clamp(1, 240),
        bitrate_bps.clamp(500_000, 160_000_000),
    )));
    let display_state = Arc::new(Mutex::new(active_display.clone()));
    let display_gen = Arc::new(AtomicU64::new(1));
    let region_state = Arc::new(Mutex::new(None::<((f32, f32, f32, f32), u8)>));
    let viewport_state = Arc::new(Mutex::new(None::<(u32, u32)>));
    let pending_paste = Arc::new(AtomicBool::new(false));
    let has_reliable_inputs = Arc::new(AtomicBool::new(false));
    let reliable_inputs = Arc::new(Mutex::new(
        std::collections::VecDeque::<(u32, crandesk_proto::message::InputAction)>::new(),
    ));
    #[cfg(target_os = "macos")]
    let ltr_tracker = Arc::new(Mutex::new(crate::LtrTracker::default()));
    let parity_ctrl = Arc::new(Mutex::new(ParityController::new(0.0, 0.30)));
    let packets_sent_window = Arc::new(AtomicU32::new(0));
    let video_bytes_sent_window = Arc::new(AtomicU64::new(0));
    let last_sent_rate_at = Arc::new(Mutex::new(Instant::now()));
    let idr_loss_streak = Arc::new(AtomicU8::new(0));
    let abr_ctrl = Arc::new(Mutex::new(LinkAbrController::new(
        bitrate_bps,
        Instant::now(),
    )));

    // On macOS, `CGEventPost(kCGHIDEventTap)` completes in ~3 microseconds (non-blocking), so
    // injecting directly inside the realtime `crandesk-host-udp` thread eliminates Condvar/thread
    // scheduler wakeup latency (1-20+ ms under high host CPU load). On Linux/Android/other hosts
    // where XTest / shell input can block, keep a dedicated input worker thread.
    #[cfg(not(target_os = "macos"))]
    let input_queue = Arc::new((Mutex::new(InputQueue::default()), Condvar::new()));
    #[cfg(not(target_os = "macos"))]
    let input_thread = {
        let in_q_worker = input_queue.clone();
        let in_disp_worker = display_state.clone();
        let in_disp_gen = display_gen.clone();
        let in_done_worker = session_done.clone();
        let in_stop_worker = stop.clone();
        let mut cached_disp = active_display.clone();
        let mut cached_gen = in_disp_gen.load(Ordering::Acquire);
        thread::Builder::new()
            .name("crandesk-host-input".into())
            .spawn(move || {
                let (lock, cv) = &*in_q_worker;
                while !in_done_worker.load(Ordering::Acquire)
                    && !in_stop_worker.load(Ordering::Acquire)
                {
                    let action = {
                        let mut q = lock.lock();
                        if q.is_empty() {
                            let _ = cv.wait_for(&mut q, Duration::from_millis(20));
                        }
                        q.pop()
                    };
                    if let Some(act) = action {
                        let disp_gen = in_disp_gen.load(Ordering::Acquire);
                        if disp_gen != cached_gen {
                            cached_disp = in_disp_worker.lock().clone();
                            cached_gen = disp_gen;
                        }
                        injector.inject(&act, &cached_disp);
                    }
                }
            })
            .map_err(|e| format!("spawn input: {e}"))?
    };

    let ctrl_tx = Arc::new(Mutex::new(sess.ctrl_tx));
    let udp_tx = Arc::new(sess.udp_tx);
    let mut udp_rx = sess.udp_rx;

    // Thread 1: UDP receive loop (ultra-low-latency probes, input dispatch, feedback/LTR ACKs).
    let udp_rx_sock = udp.clone();
    let udp_tx_ack = udp_tx.clone();
    let peer_udp_rx = peer_udp.clone();
    let done_udp = session_done.clone();
    let stop_udp = stop.clone();
    let recovery_udp = recovery_req.clone();
    let client_rec_udp = client_recovery_pending.clone();
    let last_seq_udp = last_input_seq.clone();
    let ctrl_allow_udp = control_allowed.clone();
    let paste_udp = pending_paste.clone();
    let has_reliable_udp = has_reliable_inputs.clone();
    let reliable_udp = reliable_inputs.clone();
    #[cfg(not(target_os = "macos"))]
    let in_q_udp = input_queue.clone();
    #[cfg(target_os = "macos")]
    let in_disp_udp = display_state.clone();
    #[cfg(target_os = "macos")]
    let in_disp_gen_udp = display_gen.clone();
    #[cfg(target_os = "macos")]
    let mut cached_disp_udp = active_display.clone();
    #[cfg(target_os = "macos")]
    let mut cached_disp_gen_udp = in_disp_gen_udp.load(Ordering::Acquire);
    #[cfg(target_os = "macos")]
    let ltr_udp = ltr_tracker.clone();
    let parity_udp = parity_ctrl.clone();
    let packets_sent_udp = packets_sent_window.clone();
    let video_bytes_udp = video_bytes_sent_window.clone();
    let last_sent_rate_udp = last_sent_rate_at.clone();
    let idr_streak_udp = idr_loss_streak.clone();
    let abr_udp = abr_ctrl.clone();
    let activity_udp = last_client_activity_ms.clone();
    let disc_name_s = cfg.name.clone();
    let disc_port_s = cfg.port;
    let disc_hints_s = peer_hints.clone();
    let udp_thread = thread::Builder::new()
        .name("crandesk-host-udp".into())
        .spawn(move || {
            #[cfg(target_os = "macos")]
            crate::macos::elevate_realtime_qos();
            let mut buf = [0u8; 2048];
            let mut pbuf = PacketBuf::new();
            let mut seen_order = std::collections::VecDeque::<u32>::with_capacity(256);
            let mut seen_set = std::collections::HashSet::<u32>::with_capacity(256);
            let mut last_move_seq: Option<u32> = None;
            let mut last_peer_src: Option<SocketAddr> = None;
            let mut mark_if_new = |seq: u32| -> bool {
                if !seen_set.insert(seq) {
                    return false;
                }
                seen_order.push_back(seq);
                if seen_order.len() > 256
                    && let Some(old) = seen_order.pop_front()
                {
                    seen_set.remove(&old);
                }
                true
            };
            #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
            let mut dispatch_input = |action: crandesk_proto::message::InputAction| {
                #[cfg(target_os = "macos")]
                {
                    let disp_gen = in_disp_gen_udp.load(Ordering::Acquire);
                    if disp_gen != cached_disp_gen_udp {
                        cached_disp_udp = in_disp_udp.lock().clone();
                        cached_disp_gen_udp = disp_gen;
                    }
                    injector.inject(&action, &cached_disp_udp);
                }
                #[cfg(not(target_os = "macos"))]
                {
                    in_q_udp.0.lock().push(action);
                    in_q_udp.1.notify_one();
                }
            };
            while !done_udp.load(Ordering::Acquire) && !stop_udp.load(Ordering::Acquire) {
                // Replay any discrete Key/Button event that dropped over UDP and arrived on TCP.
                if has_reliable_udp.swap(false, Ordering::AcqRel)
                    && ctrl_allow_udp.load(Ordering::Acquire)
                {
                    let drained: Vec<_> = {
                        let mut q = reliable_udp.lock();
                        if q.is_empty() {
                            Vec::new()
                        } else {
                            q.drain(..).collect()
                        }
                    };
                    for (seq, action) in drained {
                        if mark_if_new(seq) {
                            last_seq_udp.fetch_max(seq, Ordering::AcqRel);
                            dispatch_input(action);
                        }
                    }
                }
                if paste_udp.swap(false, Ordering::AcqRel)
                    && ctrl_allow_udp.load(Ordering::Acquire)
                {
                    let mod_flag = if cfg!(target_os = "macos") {
                        crandesk_proto::message::mods::META
                    } else {
                        crandesk_proto::message::mods::CTRL
                    };
                    dispatch_input(crandesk_proto::message::InputAction::Key {
                        key: crandesk_proto::message::Key::Char(b'v'),
                        pressed: true,
                        modifiers: mod_flag,
                    });
                    dispatch_input(crandesk_proto::message::InputAction::Key {
                        key: crandesk_proto::message::Key::Char(b'v'),
                        pressed: false,
                        modifiers: 0,
                    });
                }
                match udp_rx_sock.recv_from(&mut buf) {
                    Ok((n, src)) => {
                        if reply_if_discovery(
                            &udp_rx_sock,
                            &buf[..n],
                            src,
                            disc_port_s,
                            &disc_name_s,
                            fp,
                            host_caps,
                            &disc_hints_s,
                        ) {
                            continue;
                        }
                        let t1_ns = now_ns();
                        let Ok(plain) = udp_rx.open(&mut buf[..n]) else {
                            continue;
                        };
                        if plain.is_empty() {
                            continue;
                        }
                        activity_udp.store(
                            session_epoch.elapsed().as_millis() as u64,
                            Ordering::Relaxed,
                        );
                        match plain[0] {
                            KIND_PROBE => {
                                if let Some(p) = Probe::decode(plain) {
                                    if last_peer_src.is_none() {
                                        last_peer_src = Some(src);
                                        let mut cur = peer_udp_rx.lock();
                                        if cur.is_none() {
                                            *cur = Some(src);
                                            abr_udp.lock().set_path(src.ip(), Instant::now());
                                        }
                                    }
                                    let ack = ProbeAck {
                                        seq: p.seq,
                                        path_tag: p.path_tag,
                                        t0_ns: p.t0_ns,
                                        t1_ns,
                                        t2_ns: now_ns(),
                                    };
                                    let mut raw = [0u8; PROBE_ACK_LEN];
                                    ack.encode(&mut raw);
                                    if udp_tx_ack.seal(&raw, &mut pbuf).is_ok() {
                                        let _ = udp_rx_sock.send_to(pbuf.datagram(), src);
                                    }
                                }
                            }
                            KIND_INPUT => {
                                if last_peer_src != Some(src) {
                                    last_peer_src = Some(src);
                                    *peer_udp_rx.lock() = Some(src);
                                    abr_udp.lock().set_path(src.ip(), Instant::now());
                                }
                                if !ctrl_allow_udp.load(Ordering::Acquire) {
                                    continue;
                                }
                                if let Some((seq, _t_in, action)) = decode_input_datagram(plain) {
                                    if matches!(
                                        action,
                                        crandesk_proto::message::InputAction::PointerMoveAbs { .. }
                                    ) {
                                        if !is_newer_input_seq(last_move_seq, seq) {
                                            continue;
                                        }
                                        last_move_seq = Some(seq);
                                    }
                                    if mark_if_new(seq) {
                                        last_seq_udp.fetch_max(seq, Ordering::AcqRel);
                                        dispatch_input(action);
                                    }
                                }
                            }
                            KIND_FEEDBACK => {
                                if last_peer_src != Some(src) {
                                    last_peer_src = Some(src);
                                    *peer_udp_rx.lock() = Some(src);
                                    abr_udp.lock().set_path(src.ip(), Instant::now());
                                }
                                if let Some(fb) = Feedback::decode(plain) {
                                    #[cfg(target_os = "macos")]
                                    if fb.last_complete_frame > 0 {
                                        ltr_udp
                                            .lock()
                                            .on_frames_confirmed_through(fb.last_complete_frame);
                                    }
                                    let now = Instant::now();
                                    let sent = packets_sent_udp.swap(0, Ordering::AcqRel);
                                    let sent_bytes = video_bytes_udp.swap(0, Ordering::AcqRel);
                                    let sent_bps = {
                                        let mut prev = last_sent_rate_udp.lock();
                                        let secs = now.duration_since(*prev).as_secs_f64();
                                        *prev = now;
                                        if secs >= 0.02 {
                                            ((sent_bytes as f64 * 8.0) / secs) as u64
                                        } else {
                                            0
                                        }
                                    };
                                    let (expected_pkts, lost_pkts) =
                                        if sent > 0 || fb.request_keyframe {
                                            let expected = sent.max(1);
                                            let (lost, units_lost) = if fb.request_keyframe {
                                                let pkts = if fb.lost_packets
                                                    == FEEDBACK_FORCE_IDR_SENTINEL
                                                {
                                                    // Force-IDR / startup stall sentinel without a
                                                    // packet tally still indicates severe burst loss.
                                                    (expected / 5).max(1)
                                                } else {
                                                    u32::from(fb.lost_packets)
                                                        .max(1)
                                                        .min(expected)
                                                };
                                                (pkts, 1)
                                            } else {
                                                (u32::from(fb.lost_packets).min(expected), 0)
                                            };
                                            parity_udp.lock().on_report(&LossReport {
                                                packets_expected: expected,
                                                packets_received: expected.saturating_sub(lost),
                                                packets_recovered: if fb.request_keyframe {
                                                    0
                                                } else {
                                                    lost
                                                },
                                                units_complete: u32::from(!fb.request_keyframe),
                                                units_recovered: u32::from(
                                                    !fb.request_keyframe && lost > 0,
                                                ),
                                                units_lost,
                                            });
                                            (expected, lost)
                                        } else {
                                            (0, 0)
                                        };
                                    abr_udp.lock().on_sample(
                                        AbrSample {
                                            rtt_us: (fb.rtt_us > 0).then_some(fb.rtt_us),
                                            recv_kbps: (fb.recv_kbps > 0).then_some(fb.recv_kbps),
                                            sent_bps,
                                            packets_expected: expected_pkts,
                                            packets_lost: lost_pkts,
                                            frame_lost: fb.request_keyframe,
                                            tx_enobufs: false,
                                        },
                                        now,
                                    );
                                    if fb.request_keyframe {
                                        client_rec_udp.store(true, Ordering::Release);
                                        let next_streak = idr_streak_udp
                                            .load(Ordering::Acquire)
                                            .saturating_add(1)
                                            .min(4);
                                        idr_streak_udp.store(next_streak, Ordering::Release);
                                        let kind = if fb.lost_packets == FEEDBACK_FORCE_IDR_SENTINEL
                                            || fb.last_complete_frame == 0
                                        {
                                            RECOVERY_IDR
                                        } else {
                                            RECOVERY_LTR
                                        };
                                        recovery_udp.fetch_max(kind, Ordering::AcqRel);
                                    } else if fb.last_complete_frame > 0 {
                                        idr_streak_udp.store(0, Ordering::Release);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => {
                        // Survive transient OS socket errors during Wi-Fi band switches without
                        // dropping UDP discovery replies or input handling.
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        })
        .map_err(|e| format!("spawn udp rx: {e}"))?;

    // Thread 2: TCP control receive loop (preferences, pings, reliable discrete input, bye).
    let mut ctrl_rx = sess.ctrl_rx;
    let ctrl_tx_rx = ctrl_tx.clone();
    let done_ctrl = session_done.clone();
    let stop_ctrl = stop.clone();
    let pref_ctrl = pref_state.clone();
    let recovery_ctrl = recovery_req.clone();
    let last_seq_ctrl = last_input_seq.clone();
    let trust_ctrl = trust_for_input.clone();
    let ctrl_allow_ctrl = control_allowed.clone();
    let region_ctrl = region_state.clone();
    let viewport_ctrl = viewport_state.clone();
    let paste_ctrl = pending_paste.clone();
    let has_reliable_ctrl = has_reliable_inputs.clone();
    let reliable_ctrl = reliable_inputs.clone();
    let activity_ctrl = last_client_activity_ms.clone();
    let peer_udp_ctrl = peer_udp.clone();
    let ctrl_thread = thread::Builder::new()
        .name("crandesk-host-ctrl".into())
        .spawn(move || {
            let _ = ctrl_rx.set_read_timeout(Some(Duration::from_millis(50)));
            let mut last_poll = Instant::now();
            let mut host_region_tag: u8 = 1;
            while !done_ctrl.load(Ordering::Acquire) && !stop_ctrl.load(Ordering::Acquire) {
                // Reap half-open zombie sessions (e.g. after Wi-Fi SSID/IP change) if the client
                // sends neither UDP probes/feedback nor TCP control messages for > 12 seconds.
                if peer_udp_ctrl.lock().is_some() {
                    let now_ms = session_epoch.elapsed().as_millis() as u64;
                    let last_ms = activity_ctrl.load(Ordering::Relaxed);
                    if now_ms.saturating_sub(last_ms) >= 12_000 {
                        log::info!(
                            "ending stale session from {peer_tcp} (no client traffic for 12 s)"
                        );
                        break;
                    }
                }
                if !auto_trust_flag && last_poll.elapsed() >= Duration::from_millis(250) {
                    last_poll = Instant::now();
                    let mut ts = trust_ctrl.lock();
                    ts.reload_if_changed();
                    if !ts.is_trusted(&peer_key) {
                        break;
                    }
                    ctrl_allow_ctrl.store(ts.is_control_allowed(&peer_key), Ordering::Release);
                }
                match ctrl_rx.recv() {
                    Ok(msg) => {
                        activity_ctrl.store(
                            session_epoch.elapsed().as_millis() as u64,
                            Ordering::Relaxed,
                        );
                        match msg {
                            ControlMsg::Ping { seq, t0_ns } => {
                                let t1_ns = now_ns();
                                let _ = ctrl_tx_rx.lock().send(&ControlMsg::Pong {
                                    seq,
                                    t0_ns,
                                    t1_ns,
                                    t2_ns: now_ns(),
                                });
                            }
                            ControlMsg::Preferences {
                                codec,
                                max_fps: fps,
                                bitrate_bps: br,
                            } => {
                                *pref_ctrl.lock() =
                                    (codec, fps.clamp(1, 240), br.clamp(500_000, 160_000_000));
                                recovery_ctrl.fetch_max(RECOVERY_IDR, Ordering::AcqRel);
                            }
                            ControlMsg::RequestKeyFrame => {
                                recovery_ctrl.fetch_max(RECOVERY_IDR, Ordering::AcqRel);
                            }
                            ControlMsg::SetRegion { x, y, w, h } => {
                                host_region_tag = video_flags::next_region_tag(host_region_tag);
                                *region_ctrl.lock() = Some((
                                    crandesk_proto::message::sanitize_region(x, y, w, h),
                                    host_region_tag,
                                ));
                                recovery_ctrl.fetch_max(RECOVERY_IDR, Ordering::AcqRel);
                            }
                            ControlMsg::ViewportSize {
                                width_px,
                                height_px,
                            } => {
                                *viewport_ctrl.lock() = Some((width_px, height_px));
                            }
                            ControlMsg::RequestClipboard => {
                                let t0 = Instant::now();
                                match crate::clipboard::read_clipboard() {
                                    Some(crate::clipboard::ClipboardPayload::Bundle(items)) => {
                                        let total: usize = items.iter().map(|(_, b)| b.len()).sum();
                                        let fmts: Vec<&str> =
                                            items.iter().map(|(u, _)| u.as_str()).collect();
                                        log::info!(
                                            "clipboard read bundle {:?} ({total} bytes) in {:.2} ms",
                                            fmts,
                                            t0.elapsed().as_secs_f32() * 1000.0
                                        );
                                        let _ =
                                            ctrl_tx_rx.lock().send(&ControlMsg::ClipboardBundle {
                                                seq: now_ns(),
                                                items,
                                            });
                                    }
                                    Some(crate::clipboard::ClipboardPayload::ImagePng(png)) => {
                                        log::info!(
                                            "clipboard read PNG ({} bytes) in {:.2} ms",
                                            png.len(),
                                            t0.elapsed().as_secs_f32() * 1000.0
                                        );
                                        let _ =
                                            ctrl_tx_rx.lock().send(&ControlMsg::ClipboardImage {
                                                seq: now_ns(),
                                                png,
                                            });
                                    }
                                    Some(crate::clipboard::ClipboardPayload::Text(text)) => {
                                        log::info!(
                                            "clipboard read text ({} bytes) in {:.2} ms",
                                            text.len(),
                                            t0.elapsed().as_secs_f32() * 1000.0
                                        );
                                        let _ = ctrl_tx_rx.lock().send(&ControlMsg::Clipboard {
                                            seq: now_ns(),
                                            text,
                                        });
                                    }
                                    None => {
                                        log::info!(
                                            "clipboard read empty in {:.2} ms",
                                            t0.elapsed().as_secs_f32() * 1000.0
                                        );
                                    }
                                }
                            }
                            ControlMsg::Clipboard { text, .. } => {
                                if ctrl_allow_ctrl.load(Ordering::Acquire) {
                                    let t0 = Instant::now();
                                    let ok = crate::clipboard::write_clipboard_text(&text);
                                    log::info!(
                                        "clipboard write text ({} bytes, ok={ok}) in {:.2} ms",
                                        text.len(),
                                        t0.elapsed().as_secs_f32() * 1000.0
                                    );
                                    if ok {
                                        thread::sleep(Duration::from_millis(10));
                                        paste_ctrl.store(true, Ordering::Release);
                                    }
                                }
                            }
                            ControlMsg::ClipboardImage { png, .. } => {
                                if ctrl_allow_ctrl.load(Ordering::Acquire) {
                                    let t0 = Instant::now();
                                    let ok = crate::clipboard::write_clipboard_png(&png);
                                    log::info!(
                                        "clipboard write PNG ({} bytes, ok={ok}) in {:.2} ms",
                                        png.len(),
                                        t0.elapsed().as_secs_f32() * 1000.0
                                    );
                                    if ok {
                                        thread::sleep(Duration::from_millis(10));
                                        paste_ctrl.store(true, Ordering::Release);
                                    }
                                }
                            }
                            ControlMsg::ClipboardBundle { items, .. } => {
                                if ctrl_allow_ctrl.load(Ordering::Acquire) {
                                    let t0 = Instant::now();
                                    let total: usize = items.iter().map(|(_, b)| b.len()).sum();
                                    let fmts: Vec<&str> =
                                        items.iter().map(|(u, _)| u.as_str()).collect();
                                    let ok = crate::clipboard::write_clipboard_bundle(&items);
                                    log::info!(
                                        "clipboard write bundle {:?} ({total} bytes, ok={ok}) in {:.2} ms",
                                        fmts,
                                        t0.elapsed().as_secs_f32() * 1000.0
                                    );
                                    if ok {
                                        thread::sleep(Duration::from_millis(10));
                                        paste_ctrl.store(true, Ordering::Release);
                                    }
                                }
                            }
                            ControlMsg::ReliableInput { seq, action, .. } => {
                                if ctrl_allow_ctrl.load(Ordering::Acquire) {
                                    last_seq_ctrl.fetch_max(seq, Ordering::AcqRel);
                                    let mut q = reliable_ctrl.lock();
                                    if q.len() < 128 {
                                        q.push_back((seq, action));
                                        has_reliable_ctrl.store(true, Ordering::Release);
                                    }
                                }
                            }
                            ControlMsg::Bye => break,
                            _ => {}
                        }
                    }
                    Err(crandesk_proto::session::SessionError::Proto(
                        cranvr_proto::Error::Timeout,
                    )) => {}
                    Err(crandesk_proto::session::SessionError::Io(e))
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
            done_ctrl.store(true, Ordering::Release);
        })
        .map_err(|e| format!("spawn ctrl rx: {e}"))?;

    // Thread 3: Decoupled cursor polling loop (2 ms cadence, completely independent of
    // capture & hardware encode latency so cursor motion stays instant).
    let cursor_udp = udp.clone();
    let cursor_udp_tx = udp_tx.clone();
    let cursor_ctrl_tx = ctrl_tx.clone();
    let cursor_peer = peer_udp.clone();
    let cursor_disp = display_state.clone();
    let cursor_disp_gen = display_gen.clone();
    let mut cached_cursor_disp = active_display.clone();
    let mut cached_cursor_gen = cursor_disp_gen.load(Ordering::Acquire);
    let cursor_done = session_done.clone();
    let cursor_stop = stop.clone();
    let cursor_thread = thread::Builder::new()
        .name("crandesk-host-cursor".into())
        .spawn(move || {
            #[cfg(target_os = "macos")]
            crate::macos::elevate_realtime_qos();
            let mut c_pbuf = PacketBuf::new();
            while !cursor_done.load(Ordering::Acquire) && !cursor_stop.load(Ordering::Acquire) {
                let target = *cursor_peer.lock();
                if let Some(udp_dst) = target {
                    let disp_gen = cursor_disp_gen.load(Ordering::Acquire);
                    if disp_gen != cached_cursor_gen {
                        cached_cursor_disp = cursor_disp.lock().clone();
                        cached_cursor_gen = disp_gen;
                    }
                    if let Some((cpos, maybe_bmp)) = cursor.poll(&cached_cursor_disp) {
                        if let Some(bmp) = maybe_bmp {
                            let _ = cursor_ctrl_tx.lock().send(&ControlMsg::CursorBitmap {
                                id: bmp.id,
                                width: bmp.width,
                                height: bmp.height,
                                hotspot_x: bmp.hotspot_x,
                                hotspot_y: bmp.hotspot_y,
                                rgba: bmp.rgba,
                            });
                        }
                        let mut raw = [0u8; CURSOR_POS_LEN];
                        cpos.encode(&mut raw);
                        if cursor_udp_tx.seal(&raw, &mut c_pbuf).is_ok() {
                            let _ = cursor_udp.send_to(c_pbuf.datagram(), udp_dst);
                        }
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
        })
        .map_err(|e| format!("spawn cursor: {e}"))?;

    // Main session thread: capture + adaptive tile/video encode + RS-SIMD FEC + paced UDP send.
    struct VideoSenderState {
        pkt: Vec<u8>,
        pbuf: PacketBuf,
        fec: Fec,
        parity_pad: Vec<u8>,
        frame_seq: u32,
        cached_idr: CachedIdrState,
        last_idr_sent: Instant,
    }

    #[allow(clippy::too_many_arguments)]
    fn send_video_au(
        st: &mut VideoSenderState,
        udp: &UdpSocket,
        udp_tx: &crandesk_proto::session::DatagramTx,
        parity_ctrl: &Mutex<ParityController>,
        packets_sent_window: &AtomicU32,
        video_bytes_sent_window: &AtomicU64,
        abr_decision: AbrDecision,
        idr_loss_streak: u8,
        au: &[u8],
        is_key: bool,
        is_ltr_frame: bool,
        is_ltr_refresh: bool,
        cursor_baked: bool,
        region_tag: u8,
        wc: WireVideoCodec,
        width: u16,
        height: u16,
        ack_seq: u32,
        t_cap: u64,
        t_enc: u64,
        udp_dst: SocketAddr,
    ) -> (u32, bool) {
        st.frame_seq = st.frame_seq.wrapping_add(1);
        let fseq = st.frame_seq;
        let max_payload = max_udp_payload_for(udp_dst.ip());
        // Always even so Reed-Solomon SIMD GF(2^16) shards require zero extra padding on data packets.
        let max_chunk = (max_payload - VIDEO_HEADER_LEN) & !1;
        let frag_count = au.len().div_ceil(max_chunk).max(1);
        let parity_count = choose_video_parity_count_with_streak(
            udp_dst.ip(),
            frag_count,
            is_key,
            &parity_ctrl.lock(),
            idr_loss_streak,
        );
        let total_packets = frag_count + parity_count as usize;
        let path_kind = crandesk_proto::message::PathKind::classify_ip(udp_dst.ip());
        let mut pacer = match path_kind {
            crandesk_proto::message::PathKind::Thunderbolt => {
                UdpBurstPacer::for_lan_burst(udp_dst.ip(), total_packets)
            }
            _ => UdpBurstPacer::for_burst(udp_dst.ip(), total_packets),
        };
        // Smooth Wi-Fi/LAN bursts (>120 packets, e.g. 720p..1080p IDRs) to ~128 Mbps
        // (480 us / 8 pkts), and step down to ~75 Mbps (900 us / 8 pkts) for giant >300-packet
        // 4:4:4 keyframes or consecutive IDR loss streaks so frame 1 lands cleanly without
        // saturating Wi-Fi AP rings, while normal P-frames (<= 24 packets) stay at zero pacing.
        if !udp_dst.ip().is_loopback()
            && path_kind != crandesk_proto::message::PathKind::Thunderbolt
        {
            if total_packets > 120 {
                pacer.on_congestion();
            }
            if total_packets > 300 || (total_packets > 48 && idr_loss_streak >= 1) {
                pacer.on_congestion();
            }
        }
        // Under ABR congestion (<35 Mbps target), apply exact deadline-scheduled micro-pacing so
        // keyframes and large P-frames (e.g. progressive stillness refinement P-frames >= 24 pkts)
        // glide smoothly at the true target wire rate without overflowing crowded Wi-Fi AP rings.
        let large_pframe = !is_key && total_packets >= 24;
        let abr_pace_rate = if is_key {
            abr_decision.keyframe_pacing_bps
        } else if large_pframe {
            abr_decision
                .keyframe_pacing_bps
                .or(abr_decision.pframe_pacing_bps)
        } else {
            abr_decision.pframe_pacing_bps
        };
        let pace_group = abr_pace_rate.map_or(4usize, |bps| {
            if bps < 6_000_000 {
                1
            } else if bps < 14_000_000 {
                2
            } else {
                4
            }
        });
        let pace_t0 = Instant::now();
        let pace_budget = if is_key {
            Duration::from_millis(1200)
        } else if large_pframe {
            Duration::from_millis(320)
        } else {
            Duration::from_millis(20)
        };
        let pace_step = |idx: usize, pacer: &UdpBurstPacer| {
            if let Some(bps) = abr_pace_rate.filter(|_| total_packets > 4) {
                if idx % pace_group == pace_group - 1 && idx + 1 < total_packets {
                    let sent_bits = (idx as u64 + 1) * (max_payload as u64) * 8;
                    let expected_us =
                        sent_bits.saturating_mul(1_000_000) / bps.max(1_000_000);
                    let target = pace_t0 + Duration::from_micros(expected_us).min(pace_budget);
                    if let Some(wait) = target.checked_duration_since(Instant::now()) {
                        if wait <= Duration::from_micros(600) {
                            spin_pause(wait);
                        } else {
                            thread::sleep(wait);
                        }
                    }
                }
            } else {
                pacer.after_packet(idx, total_packets);
            }
        };

        let mut base_flags = video_flags::pack_region_tag(region_tag);
        if is_key {
            base_flags |= video_flags::KEYFRAME;
        }
        if cursor_baked {
            base_flags |= video_flags::CURSOR_BAKED;
        }
        if is_ltr_frame {
            base_flags |= video_flags::LTR_FRAME;
        }
        if is_ltr_refresh {
            base_flags |= video_flags::LTR_REFRESH;
        }

        let mut hit_enobufs = false;
        for idx in 0..frag_count {
            let off = idx * max_chunk;
            let end = (off + max_chunk).min(au.len());
            let hdr = VideoHeader {
                flags: base_flags,
                codec: wc,
                parity_count,
                frame_seq: fseq,
                width,
                height,
                total_len: au.len() as u32,
                frag_offset: off as u32,
                ack_input_seq: ack_seq,
                t_capture_ns: t_cap,
                t_encode_ns: t_enc,
                frag_index: idx as u16,
                frag_count: frag_count as u16,
            };
            st.pkt.clear();
            st.pkt.resize(VIDEO_HEADER_LEN, 0);
            let hslice: &mut [u8; VIDEO_HEADER_LEN] =
                (&mut st.pkt[..VIDEO_HEADER_LEN]).try_into().unwrap();
            hdr.encode(hslice);
            st.pkt.extend_from_slice(&au[off..end]);
            if udp_tx.seal(&st.pkt, &mut st.pbuf).is_ok() {
                let (res, congested) =
                    send_with_backpressure(|| udp.send_to(st.pbuf.datagram(), udp_dst));
                if let Err(e) = res {
                    log::warn!("video udp.send_to failed (len={}): {e}", st.pbuf.datagram().len());
                    hit_enobufs = true;
                } else if congested {
                    hit_enobufs = true;
                    pacer.on_congestion();
                }
            }
            pace_step(idx, &pacer);
        }

        if parity_count > 0 {
            let VideoSenderState {
                pkt,
                pbuf,
                fec,
                parity_pad,
                ..
            } = st;
            let _ = encode_video_parity_shards(
                fec,
                au,
                max_chunk,
                parity_count as usize,
                parity_pad,
                |p_idx, shard| {
                    let hdr = VideoHeader {
                        flags: base_flags | video_flags::FEC_PARITY,
                        codec: wc,
                        parity_count,
                        frame_seq: fseq,
                        width,
                        height,
                        total_len: au.len() as u32,
                        frag_offset: max_chunk as u32,
                        ack_input_seq: ack_seq,
                        t_capture_ns: t_cap,
                        t_encode_ns: t_enc,
                        frag_index: p_idx,
                        frag_count: frag_count as u16,
                    };
                    pkt.clear();
                    pkt.resize(VIDEO_HEADER_LEN, 0);
                    let hslice: &mut [u8; VIDEO_HEADER_LEN] =
                        (&mut pkt[..VIDEO_HEADER_LEN]).try_into().unwrap();
                    hdr.encode(hslice);
                    pkt.extend_from_slice(shard);
                    if udp_tx.seal(pkt, pbuf).is_ok() {
                        let (res, congested) =
                            send_with_backpressure(|| udp.send_to(pbuf.datagram(), udp_dst));
                        if let Err(e) = res {
                            log::warn!(
                                "video fec udp.send_to failed (len={}): {e}",
                                pbuf.datagram().len()
                            );
                            hit_enobufs = true;
                        } else if congested {
                            hit_enobufs = true;
                            pacer.on_congestion();
                        }
                    }
                    pace_step(frag_count + p_idx as usize, &pacer);
                },
            );
        }
        packets_sent_window.fetch_add(total_packets as u32, Ordering::Relaxed);
        video_bytes_sent_window.fetch_add(
            (au.len() + total_packets * VIDEO_HEADER_LEN + (parity_count as usize) * max_chunk)
                as u64,
            Ordering::Relaxed,
        );
        if is_key {
            st.last_idr_sent = Instant::now();
        }
        (fseq, hit_enobufs)
    }

    let sender_state = Arc::new(Mutex::new(VideoSenderState {
        pkt: Vec::with_capacity(MAX_LAN_UDP_PAYLOAD),
        pbuf: PacketBuf::new(),
        fec: Fec::new(),
        parity_pad: Vec::with_capacity(MAX_LAN_UDP_PAYLOAD),
        frame_seq: 0,
        cached_idr: CachedIdrState::new(),
        last_idr_sent: Instant::now() - Duration::from_secs(1),
    }));

    let encoder_gen = Arc::new(AtomicU64::new(1));
    // Tracks recent heavy motion P-frames: `(latest_heavy, prev_heavy, latest_was_giant)`.
    let heavy_motion_state: Arc<Mutex<(Option<Instant>, Option<Instant>, bool)>> =
        Arc::new(Mutex::new((None, None, false)));
    // Tracks the size of the latest encoded non-key P-frame (bytes) and monotonic count so
    // progressive stillness P-frame refinement stops immediately once converged (< 12 KB).
    let last_pframe_telemetry = Arc::new((AtomicUsize::new(0), AtomicU64::new(0)));

    let video_sink: crate::VideoOutputSink = {
        let st_arc = sender_state.clone();
        let udp_cb = udp.clone();
        let udp_tx_cb = udp_tx.clone();
        let peer_cb = peer_udp.clone();
        let done_cb = session_done.clone();
        let parity_cb = parity_ctrl.clone();
        let pkts_sent_cb = packets_sent_window.clone();
        let bytes_sent_cb = video_bytes_sent_window.clone();
        let abr_cb = abr_ctrl.clone();
        let idr_streak_cb = idr_loss_streak.clone();
        let enc_gen_cb = encoder_gen.clone();
        let heavy_motion_cb = heavy_motion_state.clone();
        let pframe_tel_cb = last_pframe_telemetry.clone();
        #[cfg(target_os = "macos")]
        let ltr_cb = ltr_tracker.clone();
        Arc::new(move |unit: crate::EncodedVideoUnit| {
            if done_cb.load(Ordering::Acquire) {
                return;
            }
            // Discard stale frames flushed asynchronously by an old VideoToolbox session or
            // submitted before a SetRegion reconfiguration so obsolete pre-zoom frames never
            // hit the wire.
            if unit.meta.encoder_gen != enc_gen_cb.load(Ordering::Acquire) {
                return;
            }
            let Some(udp_dst) = *peer_cb.lock() else {
                return;
            };
            if !unit.is_key {
                pframe_tel_cb.0.store(unit.au.len(), Ordering::Relaxed);
                pframe_tel_cb.1.fetch_add(1, Ordering::Release);
            }
            if !unit.is_key && unit.au.len() >= 25_000 {
                let mut hm = heavy_motion_cb.lock();
                hm.1 = hm.0;
                hm.0 = Some(Instant::now());
                hm.2 = unit.au.len() >= 60_000;
            }
            let abr_dec = abr_cb.lock().decision();
            let mut st = st_arc.lock();
            let (fseq, hit_enobufs) = send_video_au(
                &mut st,
                &udp_cb,
                &udp_tx_cb,
                &parity_cb,
                &pkts_sent_cb,
                &bytes_sent_cb,
                abr_dec,
                idr_streak_cb.load(Ordering::Acquire),
                &unit.au,
                unit.is_key,
                unit.ltr_token.is_some(),
                unit.is_ltr_refresh,
                unit.meta.cursor_baked,
                unit.meta.region_tag,
                unit.meta.codec,
                unit.meta.width,
                unit.meta.height,
                unit.meta.ack_input_seq,
                unit.meta.t_capture_ns,
                unit.t_encode_ns,
                udp_dst,
            );
            if hit_enobufs {
                abr_cb.lock().on_sample(
                    AbrSample {
                        tx_enobufs: true,
                        ..Default::default()
                    },
                    Instant::now(),
                );
            }
            #[cfg(target_os = "macos")]
            if let Some(tok) = unit.ltr_token {
                ltr_cb.lock().note_sent_ns(fseq, tok, now_ns());
            }
            let _ = fseq;
            let idr_payload = unit.is_key.then_some((
                unit.au,
                unit.meta.width,
                unit.meta.height,
                unit.meta.codec,
                unit.meta.cursor_baked,
                unit.meta.region_tag,
            ));
            st.cached_idr.note_encoded(unit.is_key, idr_payload);
        })
    };

    let mut tile_enc = TileEncoder::new(DEFAULT_TILE_SIZE);
    let mut adaptive = AdaptiveController::new();
    let mut video_encoder: Option<Box<dyn crate::VideoEncoder>> = None;
    let mut video_dims = (
        0u32,
        0u32,
        0u32,
        0u32,
        WireVideoCodec::H264,
        video_profile,
    );
    // Initialize ABR path from TCP peer IP right away so Wi-Fi/LAN peers open the initial
    // encoder with `max_qp` unlocked (`allow_max_qp_cap = false`, live in-place `set_bitrate`,
    // zero session teardown) while loopback/Thunderbolt immediately unlock full `max_qp=20`.
    abr_ctrl.lock().set_path(peer_tcp.ip(), Instant::now());
    let initial_abr = abr_ctrl.lock().decision();
    let mut active_profile = video_profile;
    let mut active_abr_scale = initial_abr.resolution_scale;
    let mut last_abr_tier = AbrTier::Ultra;
    let mut last_calm_sharpen = false;
    let mut hw_video_available = true;
    #[cfg(target_os = "macos")]
    if cfg.allow_video
        && pref_codec != CodecMode::Tiles
        && pref_codec != CodecMode::H264
        && (client_caps & caps::HEVC) != 0
        && let Some((sw, sh)) = capturer.current_stream_size()
    {
        let enc_fps = active_display.refresh_hz.min(max_fps).clamp(1, 240);
        // Start Wi-Fi/LAN sessions at a moderate 14 Mbps initial IDR ceiling so IDR #0 lands
        // cleanly without a 1.4 MB burst, then progressive P-frames refine to 40-45 dB.
        let init_bps = if initial_abr.bypass {
            bitrate_bps
        } else {
            bitrate_bps.min(14_000_000).max(MIN_ABR_BITRATE_BPS)
        };
        video_encoder = video_enc::open_video_encoder(
            WireVideoCodec::Hevc,
            sw,
            sh,
            sw,
            sh,
            enc_fps,
            init_bps,
            video_profile,
            initial_abr.allow_max_qp_cap,
            Some(video_sink.clone()),
            Some(ltr_tracker.clone()),
        );
        if video_encoder.is_some() {
            video_dims = (sw, sh, sw, sh, WireVideoCodec::Hevc, video_profile);
        }
    }
    let mut sent_initial_sync = false;
    let mut last_send = Instant::now() - Duration::from_secs(1);
    // macOS progressive stillness P-frame refinement state:
    // `(frame, last_activity_at, refine_passes_left, raw_stream_size, small_streak, last_seen_p_seq)`
    #[cfg(target_os = "macos")]
    let mut still_frame: Option<(crate::CapturedFrame, Instant, u8, (u32, u32), u8, u64)> = None;

    while !session_done.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
        let target = *peer_udp.lock();
        let Some(udp_dst) = target else {
            thread::sleep(Duration::from_millis(2));
            continue;
        };
        if !sent_initial_sync {
            sent_initial_sync = true;
            capturer.set_prefer_yuv(cfg.allow_video && pref_codec != CodecMode::Tiles);
            capturer.set_video_profile(video_profile);
            capturer.request_keyframe();
        }

        // Keep input/cursor display bounds and viewer display metadata synced across mobile
        // portrait/landscape rotations or late ReplayKit aspect-ratio discovery.
        let cur_displays = capturer.displays();
        if let Some(first) = cur_displays.first() {
            let changed = {
                let mut ds = display_state.lock();
                if ds.width != first.width || ds.height != first.height {
                    *ds = first.clone();
                    true
                } else {
                    false
                }
            };
            if changed {
                display_gen.fetch_add(1, Ordering::AcqRel);
                let _ = ctrl_tx.lock().send(&ControlMsg::Displays(cur_displays));
            }
        }

        // 1. Apply any codec / bitrate / ROI updates immediately.
        let (codec_mode, fps, br) = *pref_state.lock();
        if codec_mode != pref_codec {
            capturer.set_prefer_yuv(cfg.allow_video && codec_mode != CodecMode::Tiles);
        }
        if let Some(((rx, ry, rw, rh), rtag)) = region_state.lock().take() {
            capturer.set_region_tagged(rx, ry, rw, rh, rtag);
            // Invalidate any cached pre-zoom IDR, stillness frame, and in-flight encoder
            // submissions so stale pre-zoom frames can NEVER be retransmitted after SetRegion.
            encoder_gen.fetch_add(1, Ordering::AcqRel);
            sender_state.lock().cached_idr.invalidate();
            #[cfg(target_os = "macos")]
            {
                still_frame = None;
            }
        }
        if let Some((vw, vh)) = viewport_state.lock().take() {
            capturer.set_client_viewport(vw, vh);
            #[cfg(target_os = "macos")]
            if let Some((sw, sh)) = capturer.current_stream_size()
                && let Some((
                    ref mut cached,
                    ref mut at,
                    ref mut refine_left,
                    ref mut raw_sz,
                    ref mut small_streak,
                    _,
                )) = still_frame
                && *raw_sz != (sw, sh)
            {
                *raw_sz = (sw, sh);
                cached.target_width = sw;
                cached.target_height = sh;
                *at = Instant::now() - Duration::from_secs(1);
                *refine_left = 8;
                *small_streak = 0;
            }
        }
        pref_codec = codec_mode;
        max_fps = fps;
        if br != bitrate_bps {
            bitrate_bps = br;
            abr_ctrl.lock().set_max_bitrate(bitrate_bps);
        }

        // Evaluate current bidirectional ABR tier, bitrate, and FPS cap.
        // Native resolution (`1.00x`) and negotiated chroma (`Yuv444_8`) stay constant throughout
        // the session on Wi-Fi/LAN while live in-place `set_bitrate` adapts cleanly from
        // 1.2–60 Mbps, ensuring still parts of the screen NEVER blur when another region moves.
        let (abr_dec, abr_ewma_rtt_ms) = {
            let guard = abr_ctrl.lock();
            (guard.decision(), guard.ewma_rtt_ms())
        };
        let heavy_motion_active = {
            let (latest, prev, giant) = *heavy_motion_state.lock();
            latest.is_some_and(|t| {
                (giant && t.elapsed() < Duration::from_millis(600))
                    || (t.elapsed() < Duration::from_millis(1200)
                        && prev.is_some_and(|p| p.elapsed() < Duration::from_millis(1400)))
            })
        };
        let allow_quality_downgrade =
            heavy_motion_active || client_recovery_pending.load(Ordering::Acquire);
        let hold_crisp = video_encoder.is_some() && !allow_quality_downgrade;
        let effective_scale = if hold_crisp {
            abr_dec.resolution_scale.max(active_abr_scale)
        } else {
            abr_dec.resolution_scale
        };
        let effective_max_qp = abr_dec.allow_max_qp_cap;
        let effective_profile = if abr_dec.prefer_full_chroma
            || (hold_crisp && active_profile == crate::VideoProfile::Yuv444_8)
        {
            video_profile
        } else {
            crate::VideoProfile::Yuv420_8
        };
        // During active heavy motion, strictly obey `abr_dec.target_bps` in-place so moving areas
        // stay ultra-responsive with zero drops while still areas remain untouched (`SKIP`).
        // During calm / almost-still viewing, lift in-place `set_bitrate` to `encoder_bitrate_bps`
        // (22–30 Mbps) so incoming tiny updates and progressive still P-frames refine to 40-45 dB.
        let live_enc_bps = if heavy_motion_active {
            abr_dec.target_bps
        } else {
            abr_dec.encoder_bitrate_bps
        };
        let profile_changed = effective_profile != active_profile;
        if profile_changed {
            active_profile = effective_profile;
            capturer.set_video_profile(effective_profile);
        }
        if abr_dec.tier != last_abr_tier
            || abr_dec.calm_sharpen_active != last_calm_sharpen
            || profile_changed
        {
            let promoted = abr_dec.tier < last_abr_tier
                || (abr_dec.calm_sharpen_active && !last_calm_sharpen);
            log::info!(
                "ABR tier {} -> {} (calm_sharpen={}, target={:.1} Mbps, enc={:.1} Mbps, scale={:.2}x, profile={effective_profile:?}, max_qp={}, fps_cap={:?}, rtt={:.1} ms)",
                last_abr_tier.label(),
                abr_dec.tier.label(),
                abr_dec.calm_sharpen_active,
                abr_dec.target_bps as f64 / 1_000_000.0,
                live_enc_bps as f64 / 1_000_000.0,
                effective_scale,
                effective_max_qp,
                abr_dec.fps_cap,
                abr_ewma_rtt_ms
            );
            last_abr_tier = abr_dec.tier;
            last_calm_sharpen = abr_dec.calm_sharpen_active;
            // When calm-sharpen activates or bandwidth recovers, trigger smooth progressive
            // P-frame refinement (ZERO IDR! ZERO encoder reopen!) so any soft pixels sharpen
            // straight to 40-45 dB without ever sending a giant IDR or blurring still parts.
            if promoted {
                #[cfg(target_os = "macos")]
                if let Some((_, ref mut at, ref mut refine_left, _, ref mut small_streak, _)) =
                    still_frame
                {
                    *at = Instant::now() - Duration::from_millis(250);
                    *refine_left = (*refine_left).max(if abr_dec.bypass { 1 } else { 8 });
                    *small_streak = 0;
                }
                #[cfg(not(target_os = "macos"))]
                {
                    capturer.request_static_capture();
                }
            }
        }

        #[cfg(target_os = "linux")]
        if let Some(ref venc) = video_encoder {
            // Wait for the in-process hardware encoder worker to finish before capturing via
            // XShmGetImage so Linux frames are always fresh with zero mailbox queuing lag or
            // PCIe/GPU contention between Xorg and NVENC/VA-API.
            venc.wait_idle(Duration::from_millis(20));
        }

        let Some(mut frame) = capturer.capture(Duration::from_millis(4))? else {
            // Static desktop:
            // (a) Handle viewer keyframe/recovery requests safely without ever desynchronizing
            // the HEVC/H.264 DPB:
            //  - If ZERO P-frames were emitted since the last IDR (`retransmit_safe()`), re-send
            //    the cached IDR directly (e.g. initial IDR lost on startup/SetRegion).
            //  - If P-frames HAVE been emitted since the last IDR, NEVER retransmit that stale
            //    IDR (doing so flushes the viewer's DPB while the encoder stays on POC=N, causing
            //    every subsequent typing/keystroke P-frame to fail decode!). Instead, encode a
            //    genuine fresh IDR from the latest `still_frame` (macOS) or trigger an immediate
            //    static capture (Linux X11), keeping `recovery_req` armed until submitted.
            let pending_rec = recovery_req.load(Ordering::Acquire);
            if pending_rec != RECOVERY_NONE {
                let (cooldown_ok, safe_idr) = {
                    let st = sender_state.lock();
                    (
                        st.last_idr_sent.elapsed() >= Duration::from_millis(120),
                        st.cached_idr.retransmit_safe(),
                    )
                };
                if !cooldown_ok {
                    continue;
                }
                if let Some((au, w, h, wc, baked, rtag)) = safe_idr {
                    recovery_req.store(RECOVERY_NONE, Ordering::Release);
                    client_recovery_pending.store(false, Ordering::Release);
                    let mut st = sender_state.lock();
                    let now = now_ns();
                    let ack_seq = last_input_seq.load(Ordering::Acquire);
                    let _ = send_video_au(
                        &mut st,
                        &udp,
                        &udp_tx,
                        &parity_ctrl,
                        &packets_sent_window,
                        &video_bytes_sent_window,
                        abr_dec,
                        idr_loss_streak.load(Ordering::Acquire),
                        &au,
                        true,
                        false,
                        false,
                        baked,
                        rtag,
                        wc,
                        w,
                        h,
                        ack_seq,
                        now,
                        now,
                        udp_dst,
                    );
                    last_send = Instant::now();
                    continue;
                }
                #[cfg(target_os = "macos")]
                if let Some((
                    ref mut cached,
                    ref mut at,
                    ref mut refine_left,
                    raw_sz,
                    ref mut small_streak,
                    ref mut last_p_seq,
                )) = still_frame
                    && video_encoder.as_ref().is_some_and(|v| v.in_flight() == 0)
                {
                    cached.t_capture_ns = now_ns();
                    let (sw, sh) = scale_stream_size(raw_sz.0, raw_sz.1, effective_scale);
                    cached.target_width = sw;
                    cached.target_height = sh;
                    // Keep recovery IDRs compact (~4-14 Mbps on Wi-Fi) so they never drop in a
                    // giant burst; progressive P-frames immediately refine to 40-45 dB afterward.
                    let recovery_bps = if abr_dec.bypass {
                        bitrate_bps
                    } else {
                        abr_dec.target_bps.clamp(4_000_000, 14_000_000)
                    };
                    let actual_bps = recovery_bps
                        .min(video_enc::pixel_bitrate_ceiling(bitrate_bps, sw, sh))
                        .max(MIN_ABR_BITRATE_BPS);
                    if let Some(ref venc) = video_encoder
                        && video_dims != (sw, sh, sw, sh, venc.codec(), effective_profile)
                    {
                        let wc = venc.codec();
                        let enc_fps = active_display
                            .refresh_hz
                            .min(abr_dec.fps_cap.map_or(max_fps, |cap| max_fps.min(cap)))
                            .clamp(1, 240);
                        encoder_gen.fetch_add(1, Ordering::AcqRel);
                        drop(video_encoder.take());
                        sender_state.lock().cached_idr.invalidate();
                        video_encoder = video_enc::open_video_encoder(
                            wc,
                            cached.width,
                            cached.height,
                            sw,
                            sh,
                            enc_fps,
                            actual_bps,
                            effective_profile,
                            effective_max_qp,
                            Some(video_sink.clone()),
                            Some(ltr_tracker.clone()),
                        );
                        video_dims = (sw, sh, sw, sh, wc, effective_profile);
                        active_abr_scale = effective_scale;
                    }
                    if let Some(ref mut venc) = video_encoder {
                        venc.set_bitrate(actual_bps);
                        let qp_swapped = venc.set_max_qp_enabled(effective_max_qp);
                        let rec_code = recovery_req.swap(RECOVERY_NONE, Ordering::AcqRel);
                        client_recovery_pending.store(false, Ordering::Release);
                        let rec = if qp_swapped {
                            crate::RecoveryRequest::ForceIdr
                        } else {
                            match rec_code {
                                RECOVERY_LTR => crate::RecoveryRequest::LtrOrIdr,
                                _ => crate::RecoveryRequest::ForceIdr,
                            }
                        };
                        let meta = crate::EncodedVideoMeta {
                            width: sw as u16,
                            height: sh as u16,
                            codec: venc.codec(),
                            cursor_baked: cached.cursor_baked,
                            ack_input_seq: last_input_seq.load(Ordering::Acquire),
                            t_capture_ns: cached.t_capture_ns,
                            region_tag: cached.region_tag,
                            encoder_gen: encoder_gen.load(Ordering::Acquire),
                        };
                        match venc.submit_async(cached, rec, meta, &video_sink) {
                            Ok(true) => {
                                *at = Instant::now();
                                *refine_left = if abr_dec.bypass { 1 } else { 8 };
                                *small_streak = 0;
                                *last_p_seq = last_pframe_telemetry.1.load(Ordering::Acquire);
                                last_send = Instant::now();
                                continue;
                            }
                            Ok(false) => {
                                recovery_req.fetch_max(rec_code.max(RECOVERY_IDR), Ordering::AcqRel);
                            }
                            Err(e) => {
                                log::warn!("recovery video submit failed: {e}");
                                recovery_req.fetch_max(rec_code.max(RECOVERY_IDR), Ordering::AcqRel);
                            }
                        }
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {
                    capturer.request_keyframe();
                    capturer.request_static_capture();
                }
            }
            // (b) Progressive stillness P-frame refinement: feeds a small paced train of P-frames
            // (ZERO IDR! ZERO encoder reopen!) with `set_bitrate` lifted in-place to 22-30 Mbps
            // so both startup IDRs and recently-moved desktop regions converge cleanly to 40-45 dB
            // Retina 4:4:4, stopping automatically as soon as 2 consecutive P-frames drop < 12 KB.
            #[cfg(target_os = "macos")]
            if let Some((
                ref mut cached,
                ref mut at,
                ref mut refine_left,
                raw_sz,
                ref mut small_streak,
                ref mut last_p_seq,
            )) = still_frame
                && *refine_left > 0
                && video_encoder.as_ref().is_none_or(|v| v.in_flight() == 0)
            {
                let refine_interval = if abr_dec.bypass {
                    Duration::from_millis(110)
                } else if abr_dec.target_bps >= 25_000_000 {
                    Duration::from_millis(55)
                } else if abr_dec.target_bps >= 10_000_000 {
                    Duration::from_millis(130)
                } else {
                    Duration::from_millis(200)
                };
                if at.elapsed() >= refine_interval && last_send.elapsed() >= refine_interval {
                    let cur_p_seq = last_pframe_telemetry.1.load(Ordering::Acquire);
                    if cur_p_seq != *last_p_seq {
                        *last_p_seq = cur_p_seq;
                        let last_len = last_pframe_telemetry.0.load(Ordering::Relaxed);
                        if last_len < 12_000 {
                            *small_streak = small_streak.saturating_add(1);
                        } else {
                            *small_streak = 0;
                        }
                    }
                    if !abr_dec.bypass && *small_streak >= 2 {
                        *refine_left = 0;
                    } else {
                        *refine_left = refine_left.saturating_sub(1);
                        *at = Instant::now();
                        cached.t_capture_ns = now_ns();
                        let (sw, sh) = scale_stream_size(raw_sz.0, raw_sz.1, effective_scale);
                        cached.target_width = sw;
                        cached.target_height = sh;
                        let refine_bps = if abr_dec.bypass {
                            bitrate_bps
                        } else if abr_dec.target_bps >= 10_000_000 {
                            30_000_000u64.max(abr_dec.target_bps)
                        } else {
                            22_000_000u64.max(abr_dec.target_bps)
                        };
                        let actual_bps = refine_bps
                            .min(video_enc::pixel_bitrate_ceiling(bitrate_bps, sw, sh))
                            .max(MIN_ABR_BITRATE_BPS);
                        if let Some(ref venc) = video_encoder
                            && video_dims != (sw, sh, sw, sh, venc.codec(), effective_profile)
                        {
                            let wc = venc.codec();
                            let enc_fps = active_display
                                .refresh_hz
                                .min(abr_dec.fps_cap.map_or(max_fps, |cap| max_fps.min(cap)))
                                .clamp(1, 240);
                            encoder_gen.fetch_add(1, Ordering::AcqRel);
                            drop(video_encoder.take());
                            sender_state.lock().cached_idr.invalidate();
                            video_encoder = video_enc::open_video_encoder(
                                wc,
                                cached.width,
                                cached.height,
                                sw,
                                sh,
                                enc_fps,
                                actual_bps,
                                effective_profile,
                                effective_max_qp,
                                Some(video_sink.clone()),
                                Some(ltr_tracker.clone()),
                            );
                            video_dims = (sw, sh, sw, sh, wc, effective_profile);
                            active_abr_scale = effective_scale;
                            recovery_req.fetch_max(RECOVERY_IDR, Ordering::AcqRel);
                        }
                        if let Some(ref mut venc) = video_encoder {
                            venc.set_bitrate(actual_bps);
                            let qp_swapped = venc.set_max_qp_enabled(effective_max_qp);
                            let rec_code = recovery_req.swap(RECOVERY_NONE, Ordering::AcqRel);
                            client_recovery_pending.store(false, Ordering::Release);
                            let rec = if qp_swapped || rec_code != RECOVERY_NONE {
                                crate::RecoveryRequest::ForceIdr
                            } else {
                                crate::RecoveryRequest::None
                            };
                            let meta = crate::EncodedVideoMeta {
                                width: sw as u16,
                                height: sh as u16,
                                codec: venc.codec(),
                                cursor_baked: cached.cursor_baked,
                                ack_input_seq: last_input_seq.load(Ordering::Acquire),
                                t_capture_ns: cached.t_capture_ns,
                                region_tag: cached.region_tag,
                                encoder_gen: encoder_gen.load(Ordering::Acquire),
                            };
                            match venc.submit_async(cached, rec, meta, &video_sink) {
                                Ok(true) => {
                                    last_send = Instant::now();
                                }
                                Ok(false) => {
                                    *refine_left = refine_left.saturating_add(1);
                                    if rec_code != RECOVERY_NONE {
                                        recovery_req.fetch_max(rec_code, Ordering::AcqRel);
                                    }
                                }
                                Err(e) => {
                                    log::warn!("stillness video submit failed: {e}");
                                    if rec_code != RECOVERY_NONE {
                                        recovery_req.fetch_max(rec_code, Ordering::AcqRel);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            continue;
        };

        // Respect max_fps (and any active ABR congestion FPS cap) without dropping vsync-jittered
        // SCStream frames when unconstrained (80% guard prevents halving 60 fps -> 30 fps).
        let eff_max_fps = abr_dec.fps_cap.map_or(max_fps, |cap| max_fps.min(cap)).max(1);
        let min_interval = Duration::from_secs_f64(0.80 / eff_max_fps as f64);
        let rec_code = recovery_req.swap(RECOVERY_NONE, Ordering::AcqRel);
        let mut recovery = match rec_code {
            RECOVERY_IDR => crate::RecoveryRequest::ForceIdr,
            RECOVERY_LTR => crate::RecoveryRequest::LtrOrIdr,
            _ => crate::RecoveryRequest::None,
        };
        if frame.force_idr {
            recovery = crate::RecoveryRequest::ForceIdr;
        }
        let force = !matches!(recovery, crate::RecoveryRequest::None);
        let pace_fps = abr_dec.fps_cap.is_some()
            || (!frame.has_native_pb() && frame.pre_encoded.is_none());
        if !force && pace_fps && last_send.elapsed() < min_interval {
            continue;
        }
        let ack_seq = last_input_seq.load(Ordering::Acquire);

        let want_video = cfg.allow_video && pref_codec != CodecMode::Tiles;

        // Zero-copy pre-encoded hardware video fast path (Android MediaCodec / iOS ReplayKit):
        // emit the Annex-B access unit straight onto the encrypted UDP+FEC wire without re-encoding.
        if want_video && let Some(pre) = frame.pre_encoded.take() {
            if force && !pre.is_key {
                capturer.request_keyframe();
                recovery_req.fetch_max(RECOVERY_IDR, Ordering::AcqRel);
            }
            let (sw, sh) = frame.stream_size();
            video_sink(crate::EncodedVideoUnit {
                au: pre.annex_b,
                is_key: pre.is_key,
                is_ltr_refresh: false,
                ltr_token: None,
                t_encode_ns: now_ns(),
                meta: crate::EncodedVideoMeta {
                    width: sw as u16,
                    height: sh as u16,
                    codec: pre.codec,
                    cursor_baked: frame.cursor_baked,
                    ack_input_seq: ack_seq,
                    t_capture_ns: frame.t_capture_ns,
                    region_tag: frame.region_tag,
                    encoder_gen: encoder_gen.load(Ordering::Acquire),
                },
            });
            last_send = Instant::now();
            continue;
        }

        let (stream_w, stream_h) = frame.stream_size();
        let needs_hw_scale = stream_w != frame.width || stream_h != frame.height;
        // Bypass CPU tile encoding when hardware video is preferred:
        // - macOS zero-copy CVPixelBuffer (`frame.has_native_pb()`)
        // - Linux GPU-scaled sessions (`needs_hw_scale`, e.g. ultrawide 5760x2160 or phone viewports),
        //   preventing 200ms CPU tile encodes and 145 Mbps raw tile bursts over Wi-Fi.
        let direct_hevc = want_video
            && hw_video_available
            && (frame.has_native_pb() || needs_hw_scale || cfg!(target_os = "linux"))
            && matches!(pref_codec, CodecMode::Hevc | CodecMode::Auto);

        let (choice, mut tiles) = if direct_hevc {
            (StreamChoice::VideoHevc, Vec::new())
        } else if want_video && matches!(pref_codec, CodecMode::H264 | CodecMode::Hevc) {
            (
                if pref_codec == CodecMode::Hevc {
                    StreamChoice::VideoHevc
                } else {
                    StreamChoice::VideoH264
                },
                Vec::new(),
            )
        } else {
            let (tiles, dirty_frac) = {
                #[cfg(target_os = "macos")]
                let direct = if frame.pixels.is_empty()
                    && let Some(ref pb) = frame.native_pb
                    && pb.pixel_format() == 0x4247_5241
                {
                    pb.with_pixels(|data, stride| {
                        tile_enc.encode(
                            frame.width,
                            frame.height,
                            stride,
                            true,
                            data,
                            force,
                            frame.damage_rects.as_deref(),
                        )
                    })
                } else {
                    None
                };
                #[cfg(not(target_os = "macos"))]
                let direct: Option<(Vec<crandesk_core::DirtyTile>, f32)> = None;

                if let Some(res) = direct {
                    res
                } else {
                    frame.ensure_pixels();
                    tile_enc.encode(
                        frame.width,
                        frame.height,
                        frame.stride,
                        frame.is_bgra,
                        &frame.pixels,
                        force,
                        frame.damage_rects.as_deref(),
                    )
                }
            };
            let choice = if want_video {
                adaptive.choose(pref_codec, dirty_frac, true, true)
            } else {
                StreamChoice::Tiles
            };
            (choice, tiles)
        };

        let mut sent_video = false;
        if let StreamChoice::VideoH264 | StreamChoice::VideoHevc = choice {
            let wc = if choice == StreamChoice::VideoHevc {
                WireVideoCodec::Hevc
            } else {
                WireVideoCodec::H264
            };
            let (raw_sw, raw_sh) = frame.stream_size();
            let (sw, sh) = scale_stream_size(raw_sw, raw_sh, effective_scale);
            frame.target_width = sw;
            frame.target_height = sh;
            let req_bps = if !matches!(recovery, crate::RecoveryRequest::None) && !abr_dec.bypass {
                // Compact startup / recovery IDRs (~4-14 Mbps) land reliably on Wi-Fi without
                // burst loss; progressive P-frames immediately refine every pixel to 40-45 dB.
                abr_dec.target_bps.clamp(4_000_000, 14_000_000)
            } else {
                live_enc_bps
            };
            let actual_bps = req_bps
                .min(video_enc::pixel_bitrate_ceiling(bitrate_bps, sw, sh))
                .max(MIN_ABR_BITRATE_BPS);
            // On macOS, VtEncoder downscales arbitrary capture sizes dynamically via
            // VTPixelTransferSession; on Linux, FFmpeg rawvideo stdin requires exact input dims.
            #[cfg(target_os = "macos")]
            let desired_dims = (sw, sh, sw, sh, wc, effective_profile);
            #[cfg(not(target_os = "macos"))]
            let desired_dims = (frame.width, frame.height, sw, sh, wc, effective_profile);
            let enc_fps = active_display
                .refresh_hz
                .min(abr_dec.fps_cap.map_or(max_fps, |cap| max_fps.min(cap)))
                .clamp(1, 240);
            if video_encoder.is_none() || video_dims != desired_dims {
                // Bump generation and drop the previous encoder BEFORE opening the new one so
                // any frames flushed during old session teardown are discarded instead of racing
                // onto the wire with obsolete dimensions.
                encoder_gen.fetch_add(1, Ordering::AcqRel);
                drop(video_encoder.take());
                sender_state.lock().cached_idr.invalidate();
                #[cfg(target_os = "macos")]
                let ltr_arg = Some(ltr_tracker.clone());
                #[cfg(not(target_os = "macos"))]
                let ltr_arg: Option<()> = None;
                video_encoder = video_enc::open_video_encoder(
                    wc,
                    frame.width,
                    frame.height,
                    sw,
                    sh,
                    enc_fps,
                    actual_bps,
                    effective_profile,
                    effective_max_qp,
                    Some(video_sink.clone()),
                    ltr_arg,
                );
                if video_encoder.is_none() {
                    hw_video_available = false;
                }
                video_dims = desired_dims;
                active_abr_scale = effective_scale;
                recovery = crate::RecoveryRequest::ForceIdr;
            }
            if let Some(ref mut venc) = video_encoder {
                venc.set_bitrate(actual_bps);
                if venc.set_max_qp_enabled(effective_max_qp) {
                    recovery = crate::RecoveryRequest::ForceIdr;
                }
                if !matches!(recovery, crate::RecoveryRequest::None) {
                    client_recovery_pending.store(false, Ordering::Release);
                }
                let meta = crate::EncodedVideoMeta {
                    width: sw as u16,
                    height: sh as u16,
                    codec: wc,
                    cursor_baked: frame.cursor_baked,
                    ack_input_seq: ack_seq,
                    t_capture_ns: frame.t_capture_ns,
                    region_tag: frame.region_tag,
                    encoder_gen: encoder_gen.load(Ordering::Acquire),
                };
                match venc.submit_async(&mut frame, recovery, meta, &video_sink) {
                    Ok(submitted) => {
                        sent_video = true;
                        if submitted {
                            last_send = Instant::now();
                            #[cfg(target_os = "macos")]
                            if let Some(ref pb) = frame.native_pb {
                                let is_idr = !matches!(recovery, crate::RecoveryRequest::None);
                                let passes = if abr_dec.bypass {
                                    1u8
                                } else if is_idr || heavy_motion_active {
                                    8u8
                                } else {
                                    4u8
                                };
                                still_frame = Some((
                                    crate::CapturedFrame {
                                        width: frame.width,
                                        height: frame.height,
                                        target_width: raw_sw,
                                        target_height: raw_sh,
                                        stride: frame.stride,
                                        is_bgra: frame.is_bgra,
                                        pixels: Vec::new(),
                                        native_pb: Some(pb.clone()),
                                        pre_encoded: None,
                                        damage_rects: None,
                                        cursor_baked: frame.cursor_baked,
                                        t_capture_ns: frame.t_capture_ns,
                                        region_tag: frame.region_tag,
                                        force_idr: false,
                                    },
                                    Instant::now(),
                                    passes,
                                    (raw_sw, raw_sh),
                                    0,
                                    last_pframe_telemetry.1.load(Ordering::Acquire),
                                ));
                            }
                        } else if rec_code != RECOVERY_NONE || frame.force_idr {
                            // Never drop a requested recovery on backpressure.
                            let restore = if frame.force_idr {
                                RECOVERY_IDR
                            } else {
                                rec_code
                            };
                            recovery_req.fetch_max(restore, Ordering::AcqRel);
                        }
                    }
                    Err(e) => {
                        log::warn!("video encode failed: {e}");
                        video_encoder = None;
                        if rec_code != RECOVERY_NONE {
                            recovery_req.fetch_max(RECOVERY_IDR, Ordering::AcqRel);
                        }
                    }
                }
            }
        }

        if !sent_video && tiles.is_empty() && !hw_video_available {
            frame.ensure_pixels();
            let (fallback_tiles, _) = tile_enc.encode(
                frame.width,
                frame.height,
                frame.stride,
                frame.is_bgra,
                &frame.pixels,
                force,
                frame.damage_rects.as_deref(),
            );
            tiles = fallback_tiles;
        }

        if !sent_video
            && !tiles.is_empty()
            && (matches!(choice, StreamChoice::Tiles) || !hw_video_available)
        {
            let t_enc = now_ns();
            let mut st = sender_state.lock();
            st.frame_seq = st.frame_seq.wrapping_add(1);
            let fseq = st.frame_seq;
            let pkts = packetize_tiles(
                fseq,
                frame.width as u16,
                frame.height as u16,
                &tiles,
                force,
                frame.cursor_baked,
                ack_seq,
                frame.t_capture_ns,
                t_enc,
                max_udp_payload_for(udp_dst.ip()),
            );
            let pkt_count = pkts.len();
            let mut tile_pacer = UdpBurstPacer::for_burst(udp_dst.ip(), pkt_count);
            for (idx, pkt) in pkts.into_iter().enumerate() {
                if let Err(e) = udp_tx.seal(&pkt, &mut st.pbuf) {
                    log::warn!("udp_tx.seal failed: {e}");
                    continue;
                }
                let (res, congested) =
                    send_with_backpressure(|| udp.send_to(st.pbuf.datagram(), udp_dst));
                if let Err(e) = res {
                    log::warn!("udp.send_to failed (len={}): {e}", st.pbuf.datagram().len());
                } else if congested {
                    tile_pacer.on_congestion();
                }
                tile_pacer.after_packet(idx, pkt_count);
            }
            last_send = Instant::now();
        }
    }

    session_done.store(true, Ordering::Release);
    #[cfg(not(target_os = "macos"))]
    input_queue.1.notify_all();
    let _ = ctrl_tx.lock().send(&ControlMsg::Bye);
    let _ = udp_thread.join();
    #[cfg(not(target_os = "macos"))]
    let _ = input_thread.join();
    let _ = ctrl_thread.join();
    let _ = cursor_thread.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{CachedIdrState, InputQueue};
    use crandesk_proto::message::{InputAction, MouseButton, WireVideoCodec};

    #[test]
    fn input_queue_coalesces_hover_but_preserves_drag_trajectory() {
        let mut q = InputQueue::default();
        // Unpressed hover moves coalesce to the newest cursor position.
        q.push(InputAction::PointerMoveAbs { x: 0.1, y: 0.1 });
        q.push(InputAction::PointerMoveAbs { x: 0.2, y: 0.2 });
        q.push(InputAction::PointerMoveAbs { x: 0.3, y: 0.3 });

        // Pressing Left flushes the latest hover position, then preserves every drag sample
        // in FIFO order so macOS WindowServer receives smooth drag events before MouseUp.
        q.push(InputAction::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 0.3,
            y: 0.3,
        });
        q.push(InputAction::PointerMoveAbs { x: 0.4, y: 0.3 });
        q.push(InputAction::PointerMoveAbs { x: 0.5, y: 0.3 });
        q.push(InputAction::PointerMoveAbs { x: 0.6, y: 0.3 });
        q.push(InputAction::PointerButton {
            button: MouseButton::Left,
            pressed: false,
            x: 0.6,
            y: 0.3,
        });

        let mut drained = Vec::new();
        while let Some(act) = q.pop() {
            drained.push(act);
        }
        assert_eq!(drained.len(), 6);
        assert!(matches!(drained[0], InputAction::PointerMoveAbs { x, .. } if (x - 0.3).abs() < 1e-5));
        assert!(matches!(drained[1], InputAction::PointerButton { pressed: true, .. }));
        assert!(matches!(drained[2], InputAction::PointerMoveAbs { x, .. } if (x - 0.4).abs() < 1e-5));
        assert!(matches!(drained[3], InputAction::PointerMoveAbs { x, .. } if (x - 0.5).abs() < 1e-5));
        assert!(matches!(drained[4], InputAction::PointerMoveAbs { x, .. } if (x - 0.6).abs() < 1e-5));
        assert!(matches!(drained[5], InputAction::PointerButton { pressed: false, .. }));
    }

    #[test]
    fn negotiate_video_profile_selects_best_mutually_supported_format() {
        use crandesk_proto::caps;
        assert_eq!(
            super::negotiate_video_profile(caps::HEVC | caps::HEVC_10BIT | caps::HEVC_444),
            crate::VideoProfile::Yuv444_8
        );
        assert_eq!(
            super::negotiate_video_profile(caps::HEVC | caps::HEVC_10BIT),
            crate::VideoProfile::Yuv420_10
        );
        assert_eq!(
            super::negotiate_video_profile(caps::HEVC),
            crate::VideoProfile::Yuv420_8
        );
    }

    #[test]
    fn cached_idr_is_only_safe_to_retransmit_before_any_pframe_advances_dpb() {
        let mut cache = CachedIdrState::new();
        assert!(cache.retransmit_safe().is_none());

        let idr = (vec![0, 0, 0, 1, 0x28], 640u16, 928u16, WireVideoCodec::Hevc, false, 2u8);
        cache.note_encoded(true, Some(idr.clone()));
        // Immediately after IDR (zero P-frames emitted), retransmit is DPB-safe.
        assert_eq!(cache.retransmit_safe(), Some(idr.clone()));

        // The instant ANY non-IDR P-frame is emitted, the encoder's DPB moves past `idr`,
        // so retransmitting `idr` MUST be blocked to prevent wiping the viewer's DPB.
        cache.note_encoded(false, None);
        assert!(cache.retransmit_safe().is_none());

        // Encoding a genuine fresh IDR re-arms the cache cleanly.
        let idr2 = (vec![0, 0, 0, 1, 0x28, 9], 640u16, 928u16, WireVideoCodec::Hevc, false, 2u8);
        cache.note_encoded(true, Some(idr2.clone()));
        assert_eq!(cache.retransmit_safe(), Some(idr2));

        // Reconfig invalidation clears cache.
        cache.invalidate();
        assert!(cache.retransmit_safe().is_none());
    }

    #[test]
    fn is_newer_input_seq_rejects_out_of_order_and_handles_wraparound() {
        use super::is_newer_input_seq;
        assert!(is_newer_input_seq(None, 1));
        assert!(is_newer_input_seq(Some(10), 11));
        assert!(is_newer_input_seq(Some(10), 15));
        assert!(!is_newer_input_seq(Some(10), 10));
        assert!(!is_newer_input_seq(Some(10), 9));
        assert!(!is_newer_input_seq(Some(10), 1));
        // 32-bit wraparound
        assert!(is_newer_input_seq(Some(u32::MAX), 0));
        assert!(!is_newer_input_seq(Some(0), u32::MAX));
    }
}
