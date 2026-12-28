//! Real-time CranDesk viewer session: multi-path UDP probe racing, encrypted handshake,
//! dirty-tile reassembly & decode, hardware H.264/HEVC video decode, input forwarding,
//! independent cursor overlay, and truthful stage-by-stage latency telemetry.

use crandesk_core::{
    FecVideoReassembler, FrameBuffer, LatencyHistogram, LatencySnapshot, PathSample, PathSelector,
    TileDecoder, TilePacketAssembler,
};
use crandesk_proto::{
    ClockSync, DEFAULT_PORT, Identity, caps,
    discovery::local_candidates,
    message::{CandidateAddr, CodecMode, ControlMsg, InputAction, PathKind},
    now_ns,
    session::{DatagramTx, client_handshake, tune_udp_interactive},
    wire::{
        CursorPos, FEEDBACK_EXT_LEN, FEEDBACK_FORCE_IDR_SENTINEL, Feedback, KIND_CURSOR,
        KIND_PROBE_ACK, KIND_TILE, KIND_VIDEO, PROBE_LEN, Probe, ProbeAck, VIDEO_HEADER_LEN,
        VideoHeader, encode_input_datagram, tile_flags, video_flags,
    },
};
use cranvr_proto::{sequence_gate::VideoSequenceGate, wire::PacketBuf};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// One dirty tile rectangle ready for partial GPU texture upload (`queue.write_texture`).
pub struct DirtyPatch {
    pub frame_w: u32,
    pub frame_h: u32,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

/// Shared state read by the Cranpose UI thread without blocking network loops.
pub struct ViewerShared {
    pub connected_name: Option<String>,
    pub active_path: Option<PathKind>,
    pub active_addr: String,
    pub active_codec: CodecMode,
    pub frame_size: (u32, u32),
    pub display_size: (u32, u32),
    /// Desired / requested normalized region of interest (used for HUD and cursor mapping).
    pub region: (f32, f32, f32, f32),
    /// Region of interest of the video frame CURRENTLY presented on the GPU (updated only when
    /// the host's matching region-tagged frame actually arrives/presents — never overwritten
    /// prematurely by `set_region`, preventing zoom snap-back).
    pub stream_region: (f32, f32, f32, f32),
    /// Rolling `1..=7` map from wire `region_tag` -> requested normalized region.
    pub region_tags: [(f32, f32, f32, f32); 8],
    pub last_sent_region_tag: u8,
    pub presented_region_tag: u8,
    pub stats: LatencySnapshot,
    pub status_line: String,
    pub latest_frame: FrameBuffer,
    pub dirty_patches: Vec<DirtyPatch>,
    pub frame_gen: u64,
    pub cursor_norm: (f32, f32),
    pub cursor_disp: (f32, f32),
    pub cursor_visible: bool,
    pub has_video_frame: bool,
    pub incoming_clipboard: Option<String>,
    pub video_frames: Option<cranpose_services::DecodedFrames>,
    /// Monotonic epoch bumped ONLY when UI-visible state changes (cursor, tiles, stats, status,
    /// region, codec, connection) — NOT on every hardware video frame, since `PlayerSurfaceIntake`
    /// wakes independently on decoded GPU frames.
    pub ui_epoch: u64,
}

impl ViewerShared {
    pub fn bump_ui(&mut self) {
        self.ui_epoch = self.ui_epoch.wrapping_add(1).max(1);
    }

    /// Records that a video frame stamped with `region_tag` (`1..=7`, `0` = legacy host) just
    /// presented on screen, promoting `stream_region` to the matching requested crop.
    pub fn note_presented_region_tag(&mut self, tag: u8) -> Option<(f32, f32, f32, f32)> {
        let t = tag & 0x07;
        if t == 0 {
            return None;
        }
        let reg = self.region_tags[t as usize];
        self.stream_region = reg;
        self.presented_region_tag = t;
        Some(reg)
    }

    /// Resets region-tag tracking for a fresh session at full-screen `(0, 0, 1, 1)`.
    pub fn reset_region_tracking(&mut self) {
        let full = (0.0, 0.0, 1.0, 1.0);
        self.region = full;
        self.stream_region = full;
        self.region_tags = [full; 8];
        self.last_sent_region_tag = 1;
        self.presented_region_tag = 1;
    }
}

impl Default for ViewerShared {
    fn default() -> Self {
        let full = (0.0, 0.0, 1.0, 1.0);
        Self {
            connected_name: None,
            active_path: None,
            active_addr: String::new(),
            active_codec: CodecMode::Auto,
            frame_size: (1920, 1080),
            display_size: (1920, 1080),
            region: full,
            stream_region: full,
            region_tags: [full; 8],
            last_sent_region_tag: 1,
            presented_region_tag: 1,
            stats: LatencySnapshot::default(),
            status_line: String::new(),
            latest_frame: FrameBuffer::new(1, 1, false),
            dirty_patches: Vec::new(),
            frame_gen: 0,
            cursor_norm: (0.5, 0.5),
            cursor_disp: (0.5, 0.5),
            cursor_visible: false,
            has_video_frame: false,
            incoming_clipboard: None,
            video_frames: None,
            ui_epoch: 1,
        }
    }
}

/// Distinguishes genuine hardware decode failures (where `submitted` advances without `decoded`
/// advancing and `dropped` increases) from harmless `FrameQueue`/`latest_frame` UI skips (where
/// `decoded` DOES advance). Prevents false-positive IDR storms while recovering on the very first
/// failed keystroke on a static desktop.
#[derive(Default)]
struct DecodeDropTracker {
    last_decoded: u64,
    last_dropped: u64,
    stalled_submits: u64,
    last_submit_at: Option<Instant>,
}

impl DecodeDropTracker {
    fn reset(&mut self) {
        self.last_decoded = 0;
        self.last_dropped = 0;
        self.stalled_submits = 0;
        self.last_submit_at = None;
    }

    fn note_recovery_requested(&mut self) {
        self.stalled_submits = 0;
        self.last_submit_at = None;
    }

    /// Called right after `vdec.submit()` succeeds. Returns `(new_real_failures, should_request_idr)`.
    fn on_submit(&mut self, submitted: u64, decoded: u64, dropped: u64, now: Instant) -> (u64, bool) {
        if decoded < self.last_decoded || dropped < self.last_dropped {
            self.reset();
        }
        self.last_submit_at = Some(now);
        if decoded > self.last_decoded || decoded >= submitted {
            self.last_decoded = decoded;
            self.last_dropped = dropped;
            self.stalled_submits = 0;
            return (0, false);
        }
        // Only count as a stall when `submitted > decoded` (previous frames haven't produced
        // output yet) and `dropped` rose with ZERO decoded progress.
        if dropped > self.last_dropped && submitted > decoded {
            let delta = (dropped - self.last_dropped).min(submitted - decoded);
            self.last_dropped = dropped;
            self.stalled_submits = self.stalled_submits.saturating_add(delta);
            return (delta, self.stalled_submits >= 3);
        }
        if submitted.saturating_sub(decoded) >= 4 {
            self.stalled_submits = self.stalled_submits.saturating_add(1);
            return (0, self.stalled_submits >= 3);
        }
        (0, false)
    }

    /// Called on the 50 ms idle tick when no new frames arrived (e.g. static typing desktop).
    /// Hardware decode completes in 1-5 ms, so if `submitted > decoded` AND a drop was observed
    /// (either asynchronously since `on_submit` or synchronously inside `vdec.submit()`) after
    /// >= 45 ms of silence, even a SINGLE failed keystroke frame is caught immediately!
    fn on_idle_check(
        &mut self,
        submitted: u64,
        decoded: u64,
        dropped: u64,
        now: Instant,
    ) -> (u64, bool) {
        if decoded < self.last_decoded || dropped < self.last_dropped {
            self.reset();
        }
        if decoded > self.last_decoded || decoded >= submitted {
            self.last_decoded = decoded;
            self.last_dropped = dropped;
            self.stalled_submits = 0;
            return (0, false);
        }
        let Some(at) = self.last_submit_at else {
            return (0, false);
        };
        if now.saturating_duration_since(at) >= Duration::from_millis(45) && submitted > decoded {
            if dropped > self.last_dropped {
                let delta = (dropped - self.last_dropped).min(submitted - decoded);
                self.last_dropped = dropped;
                self.stalled_submits = 0;
                self.last_submit_at = None;
                return (delta, true);
            }
            if self.stalled_submits > 0 {
                self.stalled_submits = 0;
                self.last_submit_at = None;
                return (0, true);
            }
        }
        (0, false)
    }
}

/// Elevates the current thread to Apple `QOS_CLASS_USER_INTERACTIVE` so UDP receive and
/// hardware video decode threads run on performance cores ahead of background tasks.
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn elevate_realtime_qos() {
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    unsafe {
        let _ = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

/// Suppress host `KIND_CURSOR` echo packets for 200 ms after local pointer movement so delayed
/// round-trip echoes never pull the cursor backwards mid-stroke.
const LOCAL_CURSOR_ECHO_SUPPRESS_NS: u64 = 200_000_000;

/// Returns true iff `seq` is strictly newer than `last_seq` in 32-bit wrapping sequence space.
fn is_newer_cursor_seq(last_seq: Option<u32>, seq: u32) -> bool {
    match last_seq {
        None => true,
        Some(prev) => {
            let diff = seq.wrapping_sub(prev);
            diff != 0 && diff < 0x8000_0000
        }
    }
}

/// Returns true when incoming remote cursor telemetry should be accepted rather than suppressed
/// as a stale echo of recent local pointer motion.
fn should_accept_remote_cursor(now_ns: u64, last_local_move_ns: u64) -> bool {
    last_local_move_ns == 0
        || now_ns.saturating_sub(last_local_move_ns) >= LOCAL_CURSOR_ECHO_SUPPRESS_NS
}

/// Packs an IPv4 `SocketAddr` into a single non-zero `u64` (top bit set) for lock-free reads on
/// the high-frequency `send_input` hot path; returns `0` for IPv6 (falling back to the Mutex).
fn pack_ipv4_addr(addr: SocketAddr) -> u64 {
    match addr {
        SocketAddr::V4(v4) => {
            (1u64 << 63) | ((u32::from(*v4.ip()) as u64) << 16) | (v4.port() as u64)
        }
        SocketAddr::V6(_) => 0,
    }
}

fn unpack_ipv4_addr(packed: u64) -> Option<SocketAddr> {
    if packed & (1u64 << 63) == 0 {
        return None;
    }
    let ip = std::net::Ipv4Addr::from(((packed >> 16) & 0xFFFF_FFFF) as u32);
    let port = (packed & 0xFFFF) as u16;
    Some(SocketAddr::from((ip, port)))
}

/// Live connection handle owned by the app or benchmark harness.
pub struct ViewerSession {
    pub shared: Arc<Mutex<ViewerShared>>,
    stop: Arc<AtomicBool>,
    udp: Arc<UdpSocket>,
    udp_tx: Arc<DatagramTx>,
    ctrl_out: mpsc::Sender<ControlMsg>,
    active_target: Arc<Mutex<SocketAddr>>,
    active_target_v4: Arc<AtomicU64>,
    last_viewport_px: Mutex<(u32, u32)>,
    input_seq: AtomicU32,
    input_times: Arc<Mutex<HashMap<u32, u64>>>,
    last_move_sample_ns: AtomicU64,
    last_local_move_ns: Arc<AtomicU64>,
    cursor_visible_hint: AtomicBool,
    send_scratch: Mutex<(Vec<u8>, PacketBuf)>,
}

impl ViewerSession {
    /// Connects to `endpoint` (`ip`, `host`, or `ip:port`), races all direct candidate routes,
    /// and spawns receive/probe threads.
    pub fn connect(
        endpoint: &str,
        client_name: &str,
        identity: &Identity,
        preferred_codec: CodecMode,
        max_fps: u32,
        bitrate_bps: u64,
        shared: Arc<Mutex<ViewerShared>>,
    ) -> Result<Self, String> {
        let addr = parse_endpoint(endpoint)?;
        // Connect TCP directly to the user's chosen/discovered endpoint first (zero pre-probe
        // delay and never stalls behind unreachable 169.254 link-local interfaces).
        // Extra candidates from HostWelcome are raced asynchronously over UDP afterwards.
        let mut candidates = vec![CandidateAddr {
            ip: addr.ip(),
            port: addr.port(),
            kind: PathKind::classify_ip(addr.ip()),
        }];

        let tcp_kind = PathKind::classify_ip(addr.ip());
        let tcp_addr = addr;
        let stream = TcpStream::connect_timeout(&tcp_addr, Duration::from_secs(3))
            .map_err(|e| format!("{tcp_addr}: {e}"))?;

        let mut sess = client_handshake(stream, identity, Duration::from_secs(5))
            .map_err(|e| format!("handshake: {e}"))?;
        if !addr.ip().is_loopback() && sess.info.peer_key == identity.public_key() {
            return Err("Cannot connect to this device itself.".into());
        }

        let client_nonce = cranvr_proto::identity::random_bytes().map_err(|e| e.to_string())?;
        let client_video_caps = crate::video_dec::detect_client_video_caps();
        sess.ctrl_tx
            .send(&ControlMsg::ClientHello {
                client_name: client_name.to_owned(),
                caps: caps::VIEWER
                    | caps::TILES
                    | caps::H264
                    | caps::HEVC
                    | caps::CURSOR
                    | caps::INPUT
                    | client_video_caps,
                candidates: local_candidates(DEFAULT_PORT),
                preferred_codec,
                max_fps,
                bitrate_bps,
                client_nonce,
            })
            .map_err(|e| format!("send hello: {e}"))?;

        let welcome = sess.ctrl_rx.recv().map_err(|e| format!("read welcome: {e}"))?;
        let (host_name, _active_display, displays, host_cands, requires_approval) = match welcome {
            ControlMsg::HostWelcome {
                host_name,
                active_display,
                displays,
                candidates,
                requires_approval,
                ..
            } => (host_name, active_display, displays, candidates, requires_approval),
            ControlMsg::Rejected { reason } => return Err(format!("rejected: {reason}")),
            other => return Err(format!("unexpected welcome: {other:?}")),
        };
        if requires_approval {
            let mut sh = shared.lock();
            sh.status_line = format!(
                "Waiting for approval on {host_name} — open CranDesk on {host_name} and tap Allow"
            );
            sh.bump_ui();
            let _ = sess.ctrl_rx.set_read_timeout(Some(Duration::from_secs(65)));
        }
        match sess.ctrl_rx.recv().map_err(|e| format!("read ready: {e}"))? {
            ControlMsg::SessionReady { .. } => {}
            ControlMsg::Rejected { reason } => return Err(format!("rejected: {reason}")),
            other => return Err(format!("expected SessionReady, got {other:?}")),
        }
        let _ = sess.ctrl_rx.set_read_timeout(None);
        let active_display = _active_display;

        if !addr.ip().is_loopback() {
            for c in host_cands {
                if !candidates.iter().any(|e| e.ip == c.ip && e.port == c.port) {
                    candidates.push(c);
                }
            }
        }

        let disp_size = displays
            .iter()
            .find(|d| d.index == active_display)
            .or_else(|| displays.first())
            .map(|d| (d.width, d.height))
            .unwrap_or((1920, 1080));

        let udp = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("udp bind: {e}"))?;
        tune_udp_interactive(&udp);
        udp.set_read_timeout(Some(Duration::from_millis(4)))
            .map_err(|e| format!("udp timeout: {e}"))?;
        let udp = Arc::new(udp);
        let udp_tx = Arc::new(sess.udp_tx);
        let mut udp_rx = sess.udp_rx;
        let stop = Arc::new(AtomicBool::new(false));
        let active_target = Arc::new(Mutex::new(tcp_addr));
        let active_target_v4 = Arc::new(AtomicU64::new(pack_ipv4_addr(tcp_addr)));
        let input_times = Arc::new(Mutex::new(HashMap::<u32, u64>::new()));

        // Dedicated non-blocking TCP writer thread so UI-thread `send_input` / `set_region`
        // NEVER stalls waiting on Wi-Fi TCP send buffers or socket locks.
        let (ctrl_out, ctrl_out_rx) = mpsc::channel::<ControlMsg>();
        let mut ctrl_tx_bg = sess.ctrl_tx;
        thread::Builder::new()
            .name("crandesk-client-ctrl-tx".into())
            .spawn(move || {
                while let Ok(msg) = ctrl_out_rx.recv() {
                    let is_bye = matches!(msg, ControlMsg::Bye);
                    if ctrl_tx_bg.send(&msg).is_err() || is_bye {
                        break;
                    }
                }
            })
            .map_err(|e| format!("spawn ctrl tx: {e}"))?;

        {
            let mut sh = shared.lock();
            sh.connected_name = Some(host_name);
            sh.active_path = Some(tcp_kind);
            sh.active_addr = tcp_addr.to_string();
            sh.active_codec = preferred_codec;
            sh.frame_size = disp_size;
            sh.display_size = disp_size;
            sh.reset_region_tracking();
            sh.status_line.clear();
            sh.bump_ui();
        }

        // Send initial probes across ALL candidate endpoints (after UDP RX thread is live so
        // ProbeAck never sits in the kernel buffer waiting for thread spawn).
        let mut selector = PathSelector::new();
        selector.add_candidates(&candidates);
        let selector = Arc::new(Mutex::new(selector));
        let clock = Arc::new(Mutex::new(ClockSync::new()));
        let hist = Arc::new(Mutex::new(LatencyHistogram::new()));
        let rx_bytes = Arc::new(AtomicU64::new(0));
        let stats_win = Arc::new(Mutex::new((Instant::now(), 0u32)));
        let live_rtt_us = Arc::new(AtomicU32::new(0));
        let live_recv_kbps = Arc::new(AtomicU32::new(0));
        let udp_ready = Arc::new(AtomicBool::new(false));

        // Dedicated hardware video decode thread so UDP receive & RTT probes never stall.
        struct VideoJob {
            codec: crandesk_proto::message::WireVideoCodec,
            width: u32,
            height: u32,
            is_key: bool,
            is_ltr_refresh: bool,
            region_tag: u8,
            au: Vec<u8>,
            frame_seq: u32,
            ack_input_seq: u32,
            t_capture_ns: u64,
            t_encode_ns: u64,
            latest_rtt_ns: u64,
        }
        let (vdec_tx, vdec_rx) = std::sync::mpsc::channel::<VideoJob>();
        let vdec_shared = shared.clone();
        let vdec_hist = hist.clone();
        let vdec_in_times = input_times.clone();
        let vdec_rx_bytes = rx_bytes.clone();
        let vdec_stats_win = stats_win.clone();
        let vdec_stop = stop.clone();
        let vdec_udp = udp.clone();
        let vdec_udp_tx = udp_tx.clone();
        let vdec_target = active_target.clone();
        let vdec_live_rtt = live_rtt_us.clone();
        let vdec_live_kbps = live_recv_kbps.clone();
        thread::Builder::new()
            .name("crandesk-client-vdec".into())
            .spawn(move || {
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                elevate_realtime_qos();
                let mut vdec = crate::video_dec::LowLatencyDecoder::new();
                let mut pbuf = PacketBuf::new();
                let mut last_fb = Instant::now();
                let mut need_idr = false;
                let mut need_full_idr = false;
                let mut last_seen_seq = 0u32;
                let mut drop_tracker = DecodeDropTracker::default();
                let mut queued = std::collections::VecDeque::<VideoJob>::new();
                while !vdec_stop.load(Ordering::Acquire) {
                    if queued.is_empty() {
                        match vdec_rx.recv_timeout(Duration::from_millis(50)) {
                            Ok(j) => queued.push_back(j),
                            Err(_) => {
                                // On a static/typing desktop, detect even a single async hardware
                                // decode error (-12909) within ~50 ms without waiting for 3 frames.
                                if !need_idr
                                    && !need_full_idr
                                    && let Some(ds) = vdec.stats()
                                {
                                    let (real_drops, req_idr) = drop_tracker.on_idle_check(
                                        ds.submitted,
                                        ds.decoded,
                                        ds.dropped,
                                        Instant::now(),
                                    );
                                    if real_drops > 0 {
                                        vdec_hist.lock().record_dropped(real_drops);
                                    }
                                    if req_idr {
                                        need_idr = true;
                                        need_full_idr = true;
                                        drop_tracker.note_recovery_requested();
                                    }
                                }
                                // Keep retrying hard IDR recovery while decoder is stalled waiting
                                // for a keyframe (prevents permanent freeze if one Feedback/IDR is
                                // lost over Wi-Fi on a static desktop).
                                if (need_idr || need_full_idr)
                                    && last_fb.elapsed() > Duration::from_millis(220)
                                {
                                    let fb = Feedback {
                                        last_complete_frame: last_seen_seq,
                                        request_keyframe: true,
                                        lost_packets: FEEDBACK_FORCE_IDR_SENTINEL,
                                        rtt_us: vdec_live_rtt.load(Ordering::Relaxed),
                                        recv_kbps: vdec_live_kbps.load(Ordering::Relaxed),
                                    };
                                    let mut raw = [0u8; FEEDBACK_EXT_LEN];
                                    fb.encode_ext(&mut raw);
                                    if vdec_udp_tx.seal(&raw, &mut pbuf).is_ok() {
                                        let _ =
                                            vdec_udp.send_to(pbuf.datagram(), *vdec_target.lock());
                                    }
                                    last_fb = Instant::now();
                                }
                                continue;
                            }
                        }
                    }
                    // Drain any extra queued frames in strict FIFO order; if a newer IDR is already
                    // waiting, skip older frames before it so the decoder never wastes time on stale
                    // frames while ALWAYS preserving P-frame decode order.
                    while let Ok(more) = vdec_rx.try_recv() {
                        queued.push_back(more);
                    }
                    if let Some(last_idr_pos) = queued.iter().rposition(|j| j.is_key)
                        && last_idr_pos > 0
                    {
                        queued.drain(..last_idr_pos);
                        vdec_hist.lock().record_dropped(last_idr_pos as u64);
                    }
                    let Some(job) = queued.pop_front() else {
                        continue;
                    };
                    last_seen_seq = job.frame_seq;
                    if need_full_idr && !job.is_key {
                        continue;
                    }
                    if need_idr && !job.is_key && !job.is_ltr_refresh {
                        continue;
                    }
                    if job.is_key {
                        need_idr = false;
                        need_full_idr = false;
                        drop_tracker.note_recovery_requested();
                    } else if job.is_ltr_refresh && !need_full_idr {
                        need_idr = false;
                        drop_tracker.note_recovery_requested();
                    }
                    let au_len = job.au.len();
                    let t_dec0 = now_ns();
                    let frame_meta = ((job.region_tag as u64) << 32) | (job.frame_seq as u64);
                    let maybe_new_queue = match vdec.submit(
                        job.codec,
                        job.width,
                        job.height,
                        job.is_key,
                        &job.au,
                        frame_meta,
                    ) {
                        Ok(q) => q,
                        Err(e) => {
                            log::warn!("hardware video decode error: {e}");
                            need_idr = true;
                            need_full_idr = true;
                            if last_fb.elapsed() > Duration::from_millis(100) {
                                let fb = Feedback {
                                    last_complete_frame: job.frame_seq,
                                    request_keyframe: true,
                                    lost_packets: FEEDBACK_FORCE_IDR_SENTINEL,
                                    rtt_us: vdec_live_rtt.load(Ordering::Relaxed),
                                    recv_kbps: vdec_live_kbps.load(Ordering::Relaxed),
                                };
                                let mut raw = [0u8; FEEDBACK_EXT_LEN];
                                fb.encode_ext(&mut raw);
                                if vdec_udp_tx.seal(&raw, &mut pbuf).is_ok() {
                                    let _ = vdec_udp.send_to(pbuf.datagram(), *vdec_target.lock());
                                }
                                last_fb = Instant::now();
                            }
                            continue;
                        }
                    };
                    let t_dec1 = now_ns();
                    if maybe_new_queue.is_some() {
                        drop_tracker.reset();
                    }
                    // Read true hardware decode time from Cranpose's DecoderStats when decoded
                    // frames are completing (falls back to submit time before first completion).
                    let dec_stats = vdec.stats();
                    if let Some(ds) = dec_stats {
                        let (real_drops, req_idr) = drop_tracker.on_submit(
                            ds.submitted,
                            ds.decoded,
                            ds.dropped,
                            Instant::now(),
                        );
                        if real_drops > 0 {
                            vdec_hist.lock().record_dropped(real_drops);
                        }
                        if req_idr && last_fb.elapsed() > Duration::from_millis(150) {
                            need_idr = true;
                            need_full_idr = true;
                            drop_tracker.note_recovery_requested();
                            let fb = Feedback {
                                last_complete_frame: job.frame_seq,
                                request_keyframe: true,
                                lost_packets: FEEDBACK_FORCE_IDR_SENTINEL,
                                rtt_us: vdec_live_rtt.load(Ordering::Relaxed),
                                recv_kbps: vdec_live_kbps.load(Ordering::Relaxed),
                            };
                            let mut raw = [0u8; FEEDBACK_EXT_LEN];
                            fb.encode_ext(&mut raw);
                            if vdec_udp_tx.seal(&raw, &mut pbuf).is_ok() {
                                let _ = vdec_udp.send_to(pbuf.datagram(), *vdec_target.lock());
                            }
                            last_fb = Instant::now();
                        }
                    }
                    let hw_dec_ns = dec_stats
                        .filter(|s| s.decoded > 0 && !s.last_decode.is_zero())
                        .map(|s| s.last_decode.as_nanos() as u64)
                        .unwrap_or_else(|| t_dec1.saturating_sub(t_dec0));

                    let mut sh = vdec_shared.lock();
                    let size_changed = sh.frame_size != (job.width, job.height);
                    sh.frame_size = (job.width, job.height);
                    let mut ui_dirty = size_changed || !sh.has_video_frame;
                    if let Some(q) = maybe_new_queue {
                        sh.video_frames = Some(q);
                        ui_dirty = true;
                    }
                    sh.has_video_frame = true;
                    sh.frame_gen += 1;
                    let enc_ns = job.t_encode_ns.saturating_sub(job.t_capture_ns);
                    let one_way = job.latest_rtt_ns / 2;
                    let e2e_ns = vdec_in_times
                        .lock()
                        .remove(&job.ack_input_seq)
                        .map(|t_in| t_dec1.saturating_sub(t_in).saturating_add(hw_dec_ns))
                        .filter(|&d| d < 500_000_000)
                        .unwrap_or(one_way + enc_ns + hw_dec_ns);
                    let mut h = vdec_hist.lock();
                    h.push_frame(
                        job.latest_rtt_ns,
                        enc_ns,
                        one_way,
                        hw_dec_ns,
                        e2e_ns,
                        au_len,
                        job.is_key,
                    );
                    let mut win = vdec_stats_win.lock();
                    win.1 += 1;
                    let secs = win.0.elapsed().as_secs_f32();
                    if secs >= 0.25 || sh.stats.samples == 0 {
                        let bytes = if secs >= 0.25 {
                            vdec_rx_bytes.swap(0, Ordering::Relaxed)
                        } else {
                            vdec_rx_bytes.load(Ordering::Relaxed)
                        };
                        let fps = if secs > 0.001 { win.1 as f32 / secs } else { 0.0 };
                        let mbps = if secs > 0.001 {
                            (bytes as f32 * 8.0) / (secs * 1_000_000.0)
                        } else {
                            0.0
                        };
                        sh.stats = h.snapshot(fps, mbps);
                        ui_dirty = true;
                        if secs >= 0.25 {
                            *win = (Instant::now(), 0);
                        }
                    }
                    if ui_dirty {
                        sh.bump_ui();
                    }
                }
            })
            .map_err(|e| format!("spawn vdec: {e}"))?;

        // Thread 2: UDP media/probe/cursor receive loop (spawned BEFORE probes so ProbeAck
        // experiences zero thread-startup delay on loopback/LAN!).
        let udp_r = udp.clone();
        let udp_tx_fb = udp_tx.clone();
        let stop_rx = stop.clone();
        let shared_rx = shared.clone();
        let target_rx = active_target.clone();
        let target_v4_rx = active_target_v4.clone();
        let sel_rx = selector.clone();
        let clk_rx = clock.clone();
        let hist_rx = hist.clone();
        let in_times_rx = input_times.clone();
        let rx_bytes_udp = rx_bytes.clone();
        let stats_win_udp = stats_win.clone();
        let live_rtt_udp = live_rtt_us.clone();
        let live_kbps_udp = live_recv_kbps.clone();
        let ready_udp = udp_ready.clone();
        let last_local_move_ns = Arc::new(AtomicU64::new(0));
        let last_local_move_rx = last_local_move_ns.clone();
        thread::Builder::new()
            .name("crandesk-client-udp".into())
            .spawn(move || {
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                elevate_realtime_qos();
                let mut buf = [0u8; 2048];
                let mut pbuf = PacketBuf::new();
                let mut asm = TilePacketAssembler::new();
                let mut dec = TileDecoder::new();
                let mut video_asm = FecVideoReassembler::new();
                let mut video_gate = VideoSequenceGate::<VideoJob>::new();
                let mut ready_jobs: Vec<VideoJob> = Vec::with_capacity(4);
                let mut latest_rtt_ns = 0u64;
                let connected_at = Instant::now();
                let mut last_fb = Instant::now() - Duration::from_secs(1);
                let mut last_health_fb = Instant::now();
                let mut last_maint = Instant::now();
                let mut recv_win_start = Instant::now();
                let mut recv_win_bytes = 0u64;
                let mut fec_recovered_since_fb = 0u16;
                let mut max_video_seq = 0u32;
                let mut last_complete_seq = 0u32;
                let mut any_keyframe_synced = false;
                let mut awaiting_recovery = false;
                let mut last_cursor_seq: Option<u32> = None;
                ready_udp.store(true, Ordering::Release);

                while !stop_rx.load(Ordering::Acquire) {
                    match udp_r.recv_from(&mut buf) {
                        Ok((n, src)) => {
                            let t_rx = now_ns();
                            rx_bytes_udp.fetch_add(n as u64, Ordering::Relaxed);
                            recv_win_bytes = recv_win_bytes.saturating_add(n as u64);
                            let recv_el = recv_win_start.elapsed();
                            if recv_el >= Duration::from_millis(250) {
                                let kbps = ((recv_win_bytes as f64 * 8.0)
                                    / (recv_el.as_secs_f64() * 1000.0))
                                    .min(u32::MAX as f64) as u32;
                                live_kbps_udp.store(kbps, Ordering::Relaxed);
                                recv_win_bytes = 0;
                                recv_win_start = Instant::now();
                            }
                            let Ok(plain) = udp_rx.open(&mut buf[..n]) else {
                                log::warn!("udp_rx.open failed (len={n})");
                                continue;
                            };
                            if plain.is_empty() {
                                continue;
                            }
                            match plain[0] {
                                KIND_PROBE_ACK => {
                                    if let Some(ack) = ProbeAck::decode(plain) {
                                        let rtt_ns =
                                            t_rx.saturating_sub(ack.t0_ns)
                                                .saturating_sub(ack.t2_ns.saturating_sub(ack.t1_ns));
                                        let kind = PathKind::classify_ip(src.ip());
                                        // Record instantaneous active-path RTT so host ABR sees
                                        // both queuing spikes and rapid link upgrades immediately.
                                        if *target_rx.lock() == src {
                                            let rtt_us = (rtt_ns / 1_000)
                                                .clamp(1, u32::MAX as u64) as u32;
                                            live_rtt_udp.store(rtt_us, Ordering::Relaxed);
                                        }
                                        if let Some(est) =
                                            clk_rx.lock().add(ack.t0_ns, ack.t1_ns, ack.t2_ns, t_rx)
                                        {
                                            latest_rtt_ns = est.rtt_ns;
                                            let mut sh = shared_rx.lock();
                                            if sh.stats.samples == 0 {
                                                sh.stats.rtt_ms = latest_rtt_ns as f32 / 1_000_000.0;
                                            }
                                        }
                                        if let Some(best) = sel_rx.lock().record(PathSample {
                                            addr: src,
                                            kind,
                                            rtt_ns,
                                            observed_ns: t_rx,
                                        }) {
                                            *target_rx.lock() = best.addr;
                                            target_v4_rx
                                                .store(pack_ipv4_addr(best.addr), Ordering::Release);
                                            let mut sh = shared_rx.lock();
                                            sh.active_path = Some(best.kind);
                                            sh.active_addr = best.addr.to_string();
                                            sh.bump_ui();
                                        }
                                    }
                                }
                                KIND_CURSOR => {
                                    if let Some(c) = CursorPos::decode(plain) {
                                        if !is_newer_cursor_seq(last_cursor_seq, c.seq) {
                                            continue;
                                        }
                                        last_cursor_seq = Some(c.seq);
                                        if !should_accept_remote_cursor(
                                            t_rx,
                                            last_local_move_rx.load(Ordering::Acquire),
                                        ) {
                                            continue;
                                        }
                                        let mut sh = shared_rx.lock();
                                        let (dw, dh) = sh.display_size;
                                        let (rx, ry, rw, rh) = sh.region;
                                        let fx = (c.x as f32 / dw.max(1) as f32).clamp(0.0, 1.0);
                                        let fy = (c.y as f32 / dh.max(1) as f32).clamp(0.0, 1.0);
                                        let new_norm = (
                                            (fx - rx) / rw.max(0.001),
                                            (fy - ry) / rh.max(0.001),
                                        );
                                        let new_vis = c.visible
                                            && fx >= rx
                                            && fx <= rx + rw
                                            && fy >= ry
                                            && fy <= ry + rh;
                                        let changed = (sh.cursor_norm.0 - new_norm.0).abs() > 0.0002
                                            || (sh.cursor_norm.1 - new_norm.1).abs() > 0.0002
                                            || sh.cursor_visible != new_vis;
                                        sh.cursor_disp = (fx, fy);
                                        sh.cursor_norm = new_norm;
                                        sh.cursor_visible = new_vis;
                                        if changed
                                            && cfg!(any(target_os = "ios", target_os = "android"))
                                        {
                                            sh.bump_ui();
                                        }
                                    }
                                }
                                KIND_TILE => {
                                    let t_dec0 = now_ns();
                                    match asm.push(plain) {
                                        Ok(Some((hdr, payload))) => {
                                            let payload_len = payload.len();
                                            let mut sh = shared_rx.lock();
                                            let mut fb = std::mem::replace(
                                                &mut sh.latest_frame,
                                                FrameBuffer::new(1, 1, false),
                                            );
                                            let decoded = dec.decode_into_rgba(&hdr, &payload, &mut fb);
                                            sh.latest_frame = fb;
                                            if let Err(ref e) = decoded {
                                                log::warn!("tile decode err: {e:?}");
                                            }
                                            if decoded.is_ok() {
                                                any_keyframe_synced = true;
                                                let t_dec1 = now_ns();
                                                sh.frame_size = (hdr.frame_w as u32, hdr.frame_h as u32);
                                                if hdr.flags & tile_flags::KEYFRAME != 0 {
                                                    sh.stream_region = sh.region;
                                                }
                                                if hdr.flags & tile_flags::FRAME_END != 0 {
                                                    sh.frame_gen += 1;
                                                    sh.bump_ui();
                                                    let enc_ns = hdr.t_encode_ns.saturating_sub(hdr.t_capture_ns);
                                                    let dec_ns = t_dec1.saturating_sub(t_dec0);
                                                    let one_way = latest_rtt_ns / 2;
                                                    let e2e_ns = in_times_rx
                                                        .lock()
                                                        .remove(&hdr.ack_input_seq)
                                                        .map(|t_in| t_dec1.saturating_sub(t_in))
                                                        .filter(|&d| d < 500_000_000)
                                                        .unwrap_or_else(|| one_way + enc_ns + dec_ns);
                                                    let mut h = hist_rx.lock();
                                                    let is_key = hdr.flags & tile_flags::KEYFRAME != 0;
                                                    h.push_frame(
                                                        latest_rtt_ns,
                                                        enc_ns,
                                                        one_way,
                                                        dec_ns,
                                                        e2e_ns,
                                                        payload_len,
                                                        is_key,
                                                    );
                                                    let mut win = stats_win_udp.lock();
                                                    win.1 += 1;
                                                    let secs = win.0.elapsed().as_secs_f32();
                                                    if secs >= 0.25 || sh.stats.samples == 0 {
                                                        let bytes = if secs >= 0.25 {
                                                            rx_bytes_udp.swap(0, Ordering::Relaxed)
                                                        } else {
                                                            rx_bytes_udp.load(Ordering::Relaxed)
                                                        };
                                                        let fps = if secs > 0.001 { win.1 as f32 / secs } else { 0.0 };
                                                        let mbps = if secs > 0.001 {
                                                            (bytes as f32 * 8.0) / (secs * 1_000_000.0)
                                                        } else {
                                                            0.0
                                                        };
                                                        sh.stats = h.snapshot(fps, mbps);
                                                        if secs >= 0.25 {
                                                            *win = (Instant::now(), 0);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(e) => {
                                            log::warn!("tile asm err: {e:?}");
                                            if last_fb.elapsed() > Duration::from_millis(200) {
                                                let fb = Feedback {
                                                    last_complete_frame: 0,
                                                    request_keyframe: true,
                                                    lost_packets: FEEDBACK_FORCE_IDR_SENTINEL,
                                                    rtt_us: live_rtt_udp.load(Ordering::Relaxed),
                                                    recv_kbps: live_kbps_udp.load(Ordering::Relaxed),
                                                };
                                                let mut raw = [0u8; FEEDBACK_EXT_LEN];
                                                fb.encode_ext(&mut raw);
                                                if udp_tx_fb.seal(&raw, &mut pbuf).is_ok() {
                                                    let _ = udp_r.send_to(pbuf.datagram(), *target_rx.lock());
                                                }
                                                last_fb = Instant::now();
                                            }
                                        }
                                    }
                                }
                                KIND_VIDEO => {
                                    if let Some(hdr) = VideoHeader::decode(plain)
                                        && hdr.frag_count > 0
                                    {
                                        let frag = &plain[VIDEO_HEADER_LEN..];
                                        let is_key = hdr.flags & video_flags::KEYFRAME != 0;
                                        let is_ltr = hdr.flags & video_flags::LTR_FRAME != 0;
                                        let is_ltr_refresh =
                                            hdr.flags & video_flags::LTR_REFRESH != 0;
                                        let region_tag = video_flags::unpack_region_tag(hdr.flags);
                                        if hdr.frame_seq.wrapping_sub(max_video_seq) < 10_000 {
                                            max_video_seq = hdr.frame_seq;
                                        }
                                        let completed = video_asm.push(&hdr, frag);
                                        let mut trigger_recovery = false;
                                        if let Some(done) = completed {
                                            fec_recovered_since_fb = fec_recovered_since_fb
                                                .saturating_add(done.recovered_shards);
                                            ready_jobs.clear();
                                            let job = VideoJob {
                                                codec: hdr.codec,
                                                width: hdr.width as u32,
                                                height: hdr.height as u32,
                                                is_key,
                                                is_ltr_refresh,
                                                region_tag,
                                                au: done.au,
                                                frame_seq: hdr.frame_seq,
                                                ack_input_seq: hdr.ack_input_seq,
                                                t_capture_ns: hdr.t_capture_ns,
                                                t_encode_ns: hdr.t_encode_ns,
                                                latest_rtt_ns,
                                            };
                                            if video_gate.on_complete(
                                                hdr.frame_seq,
                                                is_key || is_ltr_refresh,
                                                job,
                                                &mut ready_jobs,
                                            ) {
                                                trigger_recovery = true;
                                                awaiting_recovery = true;
                                            }
                                            if ready_jobs.is_empty() {
                                                // Orphaned P-frame completed before our first IDR
                                                // ever arrived (e.g. initial IDR dropped over Wi-Fi):
                                                // NEVER mark startup synced or ACK it as healthy!
                                                // If an IDR is actively streaming in `video_asm`,
                                                // let it finish instead of triggering a colliding IDR.
                                                if !any_keyframe_synced
                                                    && !video_asm.has_active_keyframe(
                                                        Duration::from_millis(80),
                                                    )
                                                {
                                                    awaiting_recovery = true;
                                                    trigger_recovery = true;
                                                }
                                            } else {
                                                any_keyframe_synced = true;
                                                let mut got_recovery = false;
                                                for ready in ready_jobs.drain(..) {
                                                    if ready
                                                        .frame_seq
                                                        .wrapping_sub(last_complete_seq)
                                                        < 10_000
                                                    {
                                                        last_complete_seq = ready.frame_seq;
                                                    }
                                                    if ready.is_key || ready.is_ltr_refresh {
                                                        awaiting_recovery = false;
                                                        got_recovery = true;
                                                    }
                                                    let _ = vdec_tx.send(ready);
                                                }
                                                // Confirm recovery/LTR frames immediately and
                                                // periodically report FEC-recovered shard counts
                                                // so the host's ParityController & streak adapt.
                                                let report_health = got_recovery
                                                    || is_ltr
                                                    || (fec_recovered_since_fb > 0
                                                        && last_health_fb.elapsed()
                                                            >= Duration::from_millis(120))
                                                    || last_health_fb.elapsed()
                                                        >= Duration::from_millis(180);
                                                if report_health {
                                                    let fb = Feedback {
                                                        last_complete_frame: last_complete_seq,
                                                        request_keyframe: false,
                                                        lost_packets: fec_recovered_since_fb
                                                            .min(FEEDBACK_FORCE_IDR_SENTINEL - 1),
                                                        rtt_us: live_rtt_udp
                                                            .load(Ordering::Relaxed),
                                                        recv_kbps: live_kbps_udp
                                                            .load(Ordering::Relaxed),
                                                    };
                                                    let mut raw = [0u8; FEEDBACK_EXT_LEN];
                                                    fb.encode_ext(&mut raw);
                                                    if udp_tx_fb.seal(&raw, &mut pbuf).is_ok() {
                                                        let _ = udp_r.send_to(
                                                            pbuf.datagram(),
                                                            *target_rx.lock(),
                                                        );
                                                    }
                                                    fec_recovered_since_fb = 0;
                                                    last_health_fb = Instant::now();
                                                }
                                            }
                                        }
                                        // Fast packet-loss detection: prune any incomplete frame > 2
                                        // behind the newest arrived frame and immediately gate
                                        // orphaned P-frames until a clean recovery IDR/LTR arrives.
                                        let lost_stats = video_asm
                                            .prune_older_than_seq_detailed(max_video_seq, 2);
                                        if lost_stats.frames > 0 {
                                            hist_rx.lock().record_dropped(lost_stats.frames as u64);
                                            video_gate.on_lost_incomplete();
                                            awaiting_recovery = true;
                                            trigger_recovery = true;
                                        }
                                        if trigger_recovery
                                            && last_fb.elapsed() > Duration::from_millis(200)
                                        {
                                            let lost_packets = if lost_stats.missing_packets > 0 {
                                                (lost_stats.missing_packets as u16)
                                                    .clamp(1, FEEDBACK_FORCE_IDR_SENTINEL - 1)
                                            } else if !any_keyframe_synced {
                                                FEEDBACK_FORCE_IDR_SENTINEL
                                            } else {
                                                1
                                            };
                                            let fb = Feedback {
                                                last_complete_frame: last_complete_seq,
                                                request_keyframe: true,
                                                lost_packets,
                                                rtt_us: live_rtt_udp.load(Ordering::Relaxed),
                                                recv_kbps: live_kbps_udp.load(Ordering::Relaxed),
                                            };
                                            let mut raw = [0u8; FEEDBACK_EXT_LEN];
                                            fb.encode_ext(&mut raw);
                                            if udp_tx_fb.seal(&raw, &mut pbuf).is_ok() {
                                                let _ = udp_r
                                                    .send_to(pbuf.datagram(), *target_rx.lock());
                                            }
                                            last_fb = Instant::now();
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
                        Err(_) => break,
                    }

                    // Periodic self-healing maintenance runs regardless of incoming UDP cursor or
                    // P-frame traffic so continuous traffic can NEVER starve stalled-IDR recovery:
                    // (a) Prune any incomplete partial frame stalled >150 ms with actual missing
                    //     packet count so the host's ParityController raises FEC immediately.
                    // (b) If no first keyframe synced within 250 ms of connecting, request an IDR.
                    // (c) While `awaiting_recovery` is active, retry every 220 ms until synced.
                    if last_maint.elapsed() >= Duration::from_millis(40) {
                        last_maint = Instant::now();
                        let expired = video_asm.prune_expired_detailed(Duration::from_millis(150));
                        let active_idr = video_asm.has_active_keyframe(Duration::from_millis(80));
                        let stalled_startup = !any_keyframe_synced
                            && !active_idr
                            && connected_at.elapsed() > Duration::from_millis(250);
                        if expired.frames > 0 {
                            hist_rx.lock().record_dropped(expired.frames as u64);
                            video_gate.on_lost_incomplete();
                            awaiting_recovery = true;
                        }
                        let recv_el = recv_win_start.elapsed();
                        if recv_el >= Duration::from_millis(250) {
                            let kbps = ((recv_win_bytes as f64 * 8.0)
                                / (recv_el.as_secs_f64() * 1000.0))
                                .min(u32::MAX as f64) as u32;
                            live_kbps_udp.store(kbps, Ordering::Relaxed);
                            recv_win_bytes = 0;
                            recv_win_start = Instant::now();
                        }
                        if (expired.frames > 0
                            || stalled_startup
                            || (awaiting_recovery && !active_idr))
                            && last_fb.elapsed() > Duration::from_millis(220)
                        {
                            let lost_packets = if expired.missing_packets > 0 {
                                (expired.missing_packets as u16)
                                    .clamp(1, FEEDBACK_FORCE_IDR_SENTINEL - 1)
                            } else {
                                FEEDBACK_FORCE_IDR_SENTINEL
                            };
                            let fb = Feedback {
                                last_complete_frame: last_complete_seq,
                                request_keyframe: true,
                                lost_packets,
                                rtt_us: live_rtt_udp.load(Ordering::Relaxed),
                                recv_kbps: live_kbps_udp.load(Ordering::Relaxed),
                            };
                            let mut raw = [0u8; FEEDBACK_EXT_LEN];
                            fb.encode_ext(&mut raw);
                            if udp_tx_fb.seal(&raw, &mut pbuf).is_ok() {
                                let _ = udp_r.send_to(pbuf.datagram(), *target_rx.lock());
                            }
                            last_fb = Instant::now();
                        } else if any_keyframe_synced
                            && !awaiting_recovery
                            && last_health_fb.elapsed() >= Duration::from_millis(350)
                        {
                            // Periodic idle link-health heartbeat so host ABR sees Wi-Fi
                            // recovery (e.g. 2.4 GHz -> 5 GHz switch) even on a static desktop.
                            let fb = Feedback {
                                last_complete_frame: last_complete_seq,
                                request_keyframe: false,
                                lost_packets: fec_recovered_since_fb
                                    .min(FEEDBACK_FORCE_IDR_SENTINEL - 1),
                                rtt_us: live_rtt_udp.load(Ordering::Relaxed),
                                recv_kbps: live_kbps_udp.load(Ordering::Relaxed),
                            };
                            let mut raw = [0u8; FEEDBACK_EXT_LEN];
                            fb.encode_ext(&mut raw);
                            if udp_tx_fb.seal(&raw, &mut pbuf).is_ok() {
                                let _ = udp_r.send_to(pbuf.datagram(), *target_rx.lock());
                            }
                            fec_recovered_since_fb = 0;
                            last_health_fb = Instant::now();
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn udp rx: {e}"))?;

        // Wait up to 10 ms for UDP RX thread to enter its loop before sending Probe 0 so
        // loopback/LAN initial RTT never includes thread-spawn scheduling latency.
        let wait_deadline = Instant::now() + Duration::from_millis(10);
        while !udp_ready.load(Ordering::Acquire) && Instant::now() < wait_deadline {
            std::thread::yield_now();
        }
        {
            let mut pbuf = PacketBuf::new();
            let probe = Probe {
                seq: 0,
                path_tag: 0,
                t0_ns: now_ns(),
            };
            let mut raw = [0u8; PROBE_LEN];
            probe.encode(&mut raw);
            if udp_tx.seal(&raw, &mut pbuf).is_ok() {
                let _ = udp.send_to(pbuf.datagram(), tcp_addr);
            }
        }

        // Thread 1: UDP probe loop (fast 25 ms startup burst locks onto true min RTT in <120 ms,
        // then probes the active path every 200 ms for responsive ABR RTT tracking and races all
        // candidates every 800 ms for instant LAN/Thunderbolt failover).
        let probe_udp = udp.clone();
        let probe_udp_tx = udp_tx.clone();
        let probe_selector = selector.clone();
        let probe_active_target = active_target.clone();
        let stop_probe = stop.clone();
        thread::Builder::new()
            .name("crandesk-client-probe".into())
            .spawn(move || {
                let mut seq = 0u32;
                let mut count = 0u32;
                let mut pbuf = PacketBuf::new();
                while !stop_probe.load(Ordering::Acquire) {
                    let probe_all = count < 12 || count % 4 == 0;
                    if probe_all {
                        let cands = probe_selector.lock().candidates();
                        for (i, (addr, _kind)) in cands.into_iter().enumerate() {
                            if !addr.is_ipv4() {
                                continue;
                            }
                            seq = seq.wrapping_add(1);
                            let probe = Probe {
                                seq,
                                path_tag: i as u16,
                                t0_ns: now_ns(),
                            };
                            let mut raw = [0u8; PROBE_LEN];
                            probe.encode(&mut raw);
                            if probe_udp_tx.seal(&raw, &mut pbuf).is_ok() {
                                let _ = probe_udp.send_to(pbuf.datagram(), addr);
                            }
                        }
                    } else {
                        let active = *probe_active_target.lock();
                        if active.is_ipv4() {
                            seq = seq.wrapping_add(1);
                            let probe = Probe {
                                seq,
                                path_tag: 0,
                                t0_ns: now_ns(),
                            };
                            let mut raw = [0u8; PROBE_LEN];
                            probe.encode(&mut raw);
                            if probe_udp_tx.seal(&raw, &mut pbuf).is_ok() {
                                let _ = probe_udp.send_to(pbuf.datagram(), active);
                            }
                        }
                    }
                    count += 1;
                    let wait = if count < 6 {
                        Duration::from_millis(25)
                    } else if count < 12 {
                        Duration::from_millis(120)
                    } else {
                        Duration::from_millis(200)
                    };
                    thread::sleep(wait);
                }
            })
            .map_err(|e| format!("spawn probe: {e}"))?;

        // Thread 3: TCP control rx (cursor bitmaps, pongs, display updates).
        let mut ctrl_rx = sess.ctrl_rx;
        let stop_ctrl = stop.clone();
        let shared_ctrl = shared.clone();
        thread::Builder::new()
            .name("crandesk-client-ctrl".into())
            .spawn(move || {
                let _ = ctrl_rx.set_read_timeout(Some(Duration::from_millis(250)));
                while !stop_ctrl.load(Ordering::Acquire) {
                    match ctrl_rx.recv() {
                        Ok(ControlMsg::Displays(d)) => {
                            if let Some(first) = d.first() {
                                let mut sh = shared_ctrl.lock();
                                sh.frame_size = (first.width, first.height);
                                sh.display_size = (first.width, first.height);
                                sh.bump_ui();
                            }
                        }
                        Ok(ControlMsg::Clipboard { text, .. }) => {
                            let len = text.chars().count();
                            let mut sh = shared_ctrl.lock();
                            sh.incoming_clipboard = Some(text);
                            sh.status_line = format!("Copied {len} chars from host clipboard.");
                            sh.bump_ui();
                        }
                        Ok(ControlMsg::ClipboardImage { png, .. }) => {
                            let kb = png.len().div_ceil(1024);
                            let sh_w = shared_ctrl.clone();
                            std::thread::Builder::new()
                                .name("crandesk-clip-write".into())
                                .spawn(move || {
                                    if cfg!(target_os = "ios") {
                                        crate::ios_clip::write_png(&png);
                                    } else {
                                        crandesk_host::clipboard::write_clipboard_png(&png);
                                    }
                                    let mut sh = sh_w.lock();
                                    sh.status_line =
                                        format!("Copied {kb} KB image from host clipboard.");
                                    sh.bump_ui();
                                })
                                .ok();
                        }
                        Ok(ControlMsg::ClipboardBundle { items, .. }) => {
                            let total: usize = items.iter().map(|(_, b)| b.len()).sum();
                            let n_fmts = items.len();
                            let sh_w = shared_ctrl.clone();
                            std::thread::Builder::new()
                                .name("crandesk-clip-write".into())
                                .spawn(move || {
                                    if cfg!(target_os = "ios") {
                                        crate::ios_clip::write_bundle(&items);
                                    } else if cfg!(any(target_os = "macos", target_os = "linux")) {
                                        crandesk_host::clipboard::write_clipboard_bundle(&items);
                                    } else if let Some((_, b)) = items
                                        .iter()
                                        .find(|(u, _)| u == "public.utf8-plain-text")
                                        && let Ok(txt) = std::str::from_utf8(b)
                                    {
                                        sh_w.lock().incoming_clipboard = Some(txt.to_owned());
                                    }
                                    let mut sh = sh_w.lock();
                                    sh.status_line = format!(
                                        "Copied {n_fmts} formats ({} KB) from host clipboard.",
                                        total.div_ceil(1024)
                                    );
                                    sh.bump_ui();
                                })
                                .ok();
                        }
                        Ok(ControlMsg::Bye) => break,
                        Ok(_) => {}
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
                if !stop_ctrl.swap(true, Ordering::AcqRel) {
                    let mut sh = shared_ctrl.lock();
                    sh.connected_name = None;
                    sh.active_path = None;
                    sh.active_addr.clear();
                    sh.has_video_frame = false;
                    sh.status_line = "Disconnected from host.".into();
                    sh.bump_ui();
                }
            })
            .map_err(|e| format!("spawn ctrl rx: {e}"))?;

        Ok(Self {
            shared,
            stop,
            udp,
            udp_tx,
            ctrl_out,
            active_target,
            active_target_v4,
            last_viewport_px: Mutex::new((0, 0)),
            input_seq: AtomicU32::new(1),
            input_times,
            last_move_sample_ns: AtomicU64::new(0),
            last_local_move_ns,
            cursor_visible_hint: AtomicBool::new(false),
            send_scratch: Mutex::new((Vec::with_capacity(128), PacketBuf::new())),
        })
    }

    /// Sends an input event over the sealed WMM `AC_VO` fast-path UDP socket with zero per-move
    /// heap allocations and zero desktop UI-state lock contention.
    pub fn send_input(&self, action: InputAction) {
        let seq = self.input_seq.fetch_add(1, Ordering::AcqRel);
        let t_in = now_ns();
        let move_pos = match action {
            InputAction::PointerMoveAbs { x, y } => Some((x, y)),
            _ => None,
        };
        let is_move = move_pos.is_some();
        let is_discrete = matches!(
            action,
            InputAction::PointerButton { .. }
                | InputAction::PointerDragStart { .. }
                | InputAction::Key { .. }
                | InputAction::Text { .. }
        );
        // Send the sealed UDP datagram FIRST before any telemetry/UI bookkeeping so wire-launch
        // latency stays <20 microseconds even during 1000 Hz mouse sweeps.
        let dst = unpack_ipv4_addr(self.active_target_v4.load(Ordering::Acquire))
            .unwrap_or_else(|| *self.active_target.lock());
        {
            let mut scratch = self.send_scratch.lock();
            let (raw, pbuf) = &mut *scratch;
            raw.clear();
            encode_input_datagram(seq, t_in, &action, raw);
            if self.udp_tx.seal(raw, pbuf).is_ok() {
                let _ = self.udp.send_to(pbuf.datagram(), dst);
                // Redundant UDP copy for discrete clicks/keys (host dedups by `seq`) so a single
                // lost Wi-Fi UDP packet never lets subsequent moves outrun a MouseDown before TCP arrives.
                if is_discrete && self.udp_tx.seal(raw, pbuf).is_ok() {
                    let _ = self.udp.send_to(pbuf.datagram(), dst);
                }
            }
        }
        // Mirror discrete state changes over TCP asynchronously so keys/buttons never stick on
        // UDP loss AND UI input dispatch never stalls on Wi-Fi TCP backpressure.
        if is_discrete {
            let _ = self.ctrl_out.send(ControlMsg::ReliableInput {
                seq,
                t_input_ns: t_in,
                action,
            });
        }
        if let Some((x, y)) = move_pos {
            self.last_local_move_ns.store(t_in, Ordering::Release);
            // Desktop uses the native OS pointer directly; avoid locking `self.shared` on every
            // mouse move (eliminating contention with video decode/UDP RX) while keeping mobile's
            // virtual trackpad cursor ring live.
            if cfg!(any(target_os = "ios", target_os = "android"))
                || !self.cursor_visible_hint.swap(true, Ordering::AcqRel)
            {
                let mut sh = self.shared.lock();
                let (rx, ry, rw, rh) = sh.region;
                let fx = x.clamp(0.0, 1.0);
                let fy = y.clamp(0.0, 1.0);
                let was_vis = sh.cursor_visible;
                sh.cursor_disp = (fx, fy);
                sh.cursor_norm = ((fx - rx) / rw.max(0.001), (fy - ry) / rh.max(0.001));
                sh.cursor_visible = true;
                if cfg!(any(target_os = "ios", target_os = "android")) || !was_vis {
                    sh.bump_ui();
                }
            }
        }
        // Sample E2E input timestamps on every discrete input and at most once per 8 ms for
        // continuous mouse moves instead of locking/pruning a 256-entry HashMap at 1000 Hz.
        let sample_ts = if !is_move {
            true
        } else {
            let prev = self.last_move_sample_ns.load(Ordering::Relaxed);
            if t_in.saturating_sub(prev) >= 8_000_000 {
                self.last_move_sample_ns.store(t_in, Ordering::Relaxed);
                true
            } else {
                false
            }
        };
        if sample_ts {
            let mut times = self.input_times.lock();
            if times.len() > 256 {
                let cutoff = t_in.saturating_sub(500_000_000);
                times.retain(|_, &mut ts| ts >= cutoff);
            }
            times.insert(seq, t_in);
        }
    }

    pub fn set_codec(&self, codec: CodecMode) {
        {
            let mut sh = self.shared.lock();
            sh.active_codec = codec;
            sh.bump_ui();
        }
        let _ = self.ctrl_out.send(ControlMsg::Preferences {
            codec,
            max_fps: 240,
            bitrate_bps: 60_000_000,
        });
    }

    pub fn request_keyframe(&self) {
        let _ = self.ctrl_out.send(ControlMsg::RequestKeyFrame);
    }

    pub fn request_clipboard(&self) {
        let _ = self.ctrl_out.send(ControlMsg::RequestClipboard);
    }

    pub fn send_clipboard_paste(&self, text: String) {
        let seq = now_ns();
        let _ = self.ctrl_out.send(ControlMsg::Clipboard { seq, text });
    }

    pub fn send_clipboard_image(&self, png: Vec<u8>) {
        let seq = now_ns();
        let _ = self.ctrl_out.send(ControlMsg::ClipboardImage { seq, png });
    }

    pub fn send_clipboard_bundle(&self, items: Vec<(String, Vec<u8>)>) {
        let seq = now_ns();
        let _ = self
            .ctrl_out
            .send(ControlMsg::ClipboardBundle { seq, items });
    }

    pub fn set_viewport_px(&self, width_px: u32, height_px: u32) {
        if width_px < 180 || height_px < 180 {
            return;
        }
        let mut last = self.last_viewport_px.lock();
        if last.0.abs_diff(width_px) < 16 && last.1.abs_diff(height_px) < 16 {
            return;
        }
        *last = (width_px, height_px);
        drop(last);
        let _ = self.ctrl_out.send(ControlMsg::ViewportSize {
            width_px,
            height_px,
        });
    }

    pub fn set_region(&self, x: f32, y: f32, w: f32, h: f32) {
        let (x, y, w, h) = crandesk_proto::message::sanitize_region(x, y, w, h);
        {
            let mut sh = self.shared.lock();
            let prev = sh.region;
            if (prev.0 - x).abs() < 0.001
                && (prev.1 - y).abs() < 0.001
                && (prev.2 - w).abs() < 0.001
                && (prev.3 - h).abs() < 0.001
            {
                return;
            }
            let next_tag = video_flags::next_region_tag(sh.last_sent_region_tag);
            sh.last_sent_region_tag = next_tag;
            sh.region_tags[next_tag as usize] = (x, y, w, h);
            // Update requested `region` only — keep `stream_region` on the actually presented
            // GPU frame's crop until the host's matching `next_tag` frame presents on screen!
            sh.region = (x, y, w, h);
            sh.bump_ui();
        }
        let _ = self.ctrl_out.send(ControlMsg::SetRegion { x, y, w, h });
    }

    pub fn disconnect(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.ctrl_out.send(ControlMsg::Bye);
        let mut sh = self.shared.lock();
        sh.connected_name = None;
        sh.active_path = None;
        sh.active_addr.clear();
        sh.bump_ui();
    }
}

impl Drop for ViewerSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

pub(crate) fn parse_endpoint(raw: &str) -> Result<SocketAddr, String> {
    let trimmed = raw.trim();
    if let Ok(sa) = trimmed.parse::<SocketAddr>() {
        return Ok(sa);
    }
    let with_port = if trimmed.contains(':') && !trimmed.starts_with('[') {
        trimmed.to_owned()
    } else {
        format!("{trimmed}:{DEFAULT_PORT}")
    };
    with_port
        .to_socket_addrs()
        .map_err(|e| format!("resolve {with_port}: {e}"))?
        .find(|a| a.is_ipv4())
        .or_else(|| with_port.to_socket_addrs().ok().and_then(|mut it| it.next()))
        .ok_or_else(|| format!("no address for {with_port}"))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    /// Mirrors the FIFO + IDR skip logic in `crandesk-client-vdec` to verify P-frames are never
    /// reordered when multiple frames accumulate while the decoder is busy.
    fn pop_next_decode_order(queued: &mut VecDeque<(u32, bool)>, incoming: &[(u32, bool)]) -> Option<(u32, bool)> {
        queued.extend(incoming.iter().copied());
        if let Some(last_idr_pos) = queued.iter().rposition(|&(_, is_key)| is_key)
            && last_idr_pos > 0
        {
            queued.drain(..last_idr_pos);
        }
        queued.pop_front()
    }

    #[test]
    fn vdec_queue_preserves_strict_fifo_order_and_fast_forwards_idrs() {
        let mut q = VecDeque::new();
        assert_eq!(pop_next_decode_order(&mut q, &[(1, true), (2, false), (3, false), (4, false)]), Some((1, true)));
        assert_eq!(pop_next_decode_order(&mut q, &[(5, false)]), Some((2, false)));
        assert_eq!(pop_next_decode_order(&mut q, &[]), Some((3, false)));
        assert_eq!(pop_next_decode_order(&mut q, &[(6, false)]), Some((4, false)));
        // When a newer IDR arrives while older P-frames are still buffered, skip straight to IDR.
        assert_eq!(pop_next_decode_order(&mut q, &[(7, true), (8, false)]), Some((7, true)));
        assert_eq!(pop_next_decode_order(&mut q, &[]), Some((8, false)));
        assert_eq!(pop_next_decode_order(&mut q, &[]), None);
    }

    #[test]
    fn video_sequence_gate_reorders_minor_jitter_and_blocks_orphaned_pframes() {
        use cranvr_proto::sequence_gate::VideoSequenceGate;
        let mut gate = VideoSequenceGate::<u32>::new();
        let mut out = Vec::new();
        // Before first IDR, P-frames are ignored.
        assert!(!gate.on_complete(1, false, 1, &mut out));
        assert!(out.is_empty());
        // IDR establishes continuity.
        assert!(!gate.on_complete(2, true, 2, &mut out));
        assert_eq!(out, vec![2]);
        out.clear();
        // Frame 4 arrives slightly before frame 3: buffered cleanly, then emitted in order (3, 4).
        assert!(!gate.on_complete(4, false, 4, &mut out));
        assert!(out.is_empty());
        assert!(!gate.on_complete(3, false, 3, &mut out));
        assert_eq!(out, vec![3, 4]);
        out.clear();
        // Frame 5 lost in reassembler: orphaned P-frames 6 & 7 must NOT reach decoder!
        gate.on_lost_incomplete();
        assert!(!gate.on_complete(6, false, 6, &mut out));
        assert!(!gate.on_complete(7, false, 7, &mut out));
        assert!(out.is_empty());
        // Recovery IDR or LTR-refresh resumes cleanly.
        assert!(!gate.on_complete(8, true, 8, &mut out));
        assert!(!gate.on_complete(9, false, 9, &mut out));
        assert_eq!(out, vec![8, 9]);
    }

    #[test]
    fn region_tag_handoff_holds_stream_region_until_matching_frame_presents() {
        use super::ViewerShared;
        use crandesk_proto::wire::video_flags;

        let mut sh = ViewerShared::default();
        assert_eq!(sh.region, (0.0, 0.0, 1.0, 1.0));
        assert_eq!(sh.stream_region, (0.0, 0.0, 1.0, 1.0));

        // Simulate SetRegion(target) from UI: requested region updates immediately, while
        // `stream_region` MUST remain at full-screen (preventing snap-back to 1.0x).
        let target = (0.25, 0.25, 0.5, 0.5);
        let tag2 = video_flags::next_region_tag(sh.last_sent_region_tag);
        sh.last_sent_region_tag = tag2;
        sh.region_tags[tag2 as usize] = target;
        sh.region = target;
        assert_eq!(sh.stream_region, (0.0, 0.0, 1.0, 1.0));

        // While stale pre-zoom tag 1 frames present, `stream_region` stays at full-screen.
        assert_eq!(sh.note_presented_region_tag(1), Some((0.0, 0.0, 1.0, 1.0)));
        assert_eq!(sh.stream_region, (0.0, 0.0, 1.0, 1.0));

        // Legacy host (tag 0) returns None without clobbering `stream_region`.
        assert_eq!(sh.note_presented_region_tag(0), None);
        assert_eq!(sh.stream_region, (0.0, 0.0, 1.0, 1.0));

        // On the exact VSync tag 2 presents, `stream_region` promotes atomically to `target`.
        assert_eq!(sh.note_presented_region_tag(tag2), Some(target));
        assert_eq!(sh.stream_region, target);
    }

    #[test]
    fn decode_drop_tracker_ignores_ui_queue_skips_and_catches_real_static_decode_failure() {
        use super::DecodeDropTracker;
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut tr = DecodeDropTracker::default();

        // Healthy decoding where `latest_frame()` / ring buffer evicts 10 unread frames while
        // `decoded` keeps advancing: MUST NEVER trigger a spurious IDR request!
        assert_eq!(tr.on_submit(1, 1, 0, t0), (0, false));
        assert_eq!(tr.on_submit(20, 20, 10, t0 + Duration::from_millis(100)), (0, false));
        assert_eq!(tr.on_idle_check(20, 20, 15, t0 + Duration::from_millis(200)), (0, false));

        // Static desktop typing (async failure): 1 single keystroke P-frame fails decode
        // (`submitted` goes 20->21, `decoded` stays 20, `dropped` rises 15->16 asynchronously).
        // Within 50ms idle check, MUST trigger IDR!
        assert_eq!(tr.on_submit(21, 20, 15, t0 + Duration::from_millis(250)), (0, false));
        assert_eq!(tr.on_idle_check(21, 20, 16, t0 + Duration::from_millis(300)), (1, true));
        tr.note_recovery_requested();

        // Static desktop typing (synchronous failure inside submit): `dropped` rises 16->17 during
        // `on_submit` itself; 50ms idle check MUST still trigger IDR!
        assert_eq!(tr.on_submit(22, 20, 17, t0 + Duration::from_millis(310)), (1, false));
        assert_eq!(tr.on_idle_check(22, 20, 17, t0 + Duration::from_millis(360)), (0, true));
        tr.note_recovery_requested();

        // Rapid continuous decode errors (3 consecutive failed submits): triggers immediate IDR.
        assert_eq!(tr.on_submit(23, 20, 18, t0 + Duration::from_millis(370)), (1, false));
        assert_eq!(tr.on_submit(24, 20, 19, t0 + Duration::from_millis(380)), (1, false));
        assert_eq!(tr.on_submit(25, 20, 20, t0 + Duration::from_millis(390)), (1, true));

        // Decoder recreation resets counters cleanly without false positives.
        tr.reset();
        assert_eq!(tr.on_submit(1, 1, 0, t0 + Duration::from_millis(450)), (0, false));
    }

    #[test]
    fn cursor_seq_monotonicity_and_local_echo_suppression_prevent_jitter() {
        use super::{
            LOCAL_CURSOR_ECHO_SUPPRESS_NS, is_newer_cursor_seq, should_accept_remote_cursor,
        };

        assert!(is_newer_cursor_seq(None, 1));
        assert!(is_newer_cursor_seq(Some(50), 51));
        assert!(!is_newer_cursor_seq(Some(50), 50));
        assert!(!is_newer_cursor_seq(Some(50), 49));
        assert!(is_newer_cursor_seq(Some(u32::MAX), 0));
        assert!(!is_newer_cursor_seq(Some(0), u32::MAX));

        // Before any local pointer motion, remote host cursor updates are accepted.
        assert!(should_accept_remote_cursor(1_000_000, 0));
        // During and right after active local motion (<200 ms), stale host echoes are suppressed.
        let t_move = 10_000_000_000u64;
        assert!(!should_accept_remote_cursor(t_move + 15_000_000, t_move));
        assert!(!should_accept_remote_cursor(
            t_move + LOCAL_CURSOR_ECHO_SUPPRESS_NS - 1,
            t_move
        ));
        // Once local motion settles for >=200 ms, remote updates resume cleanly.
        assert!(should_accept_remote_cursor(
            t_move + LOCAL_CURSOR_ECHO_SUPPRESS_NS,
            t_move
        ));
    }

    #[test]
    fn ipv4_socket_addr_packing_roundtrips_and_falls_back_on_ipv6() {
        use super::{pack_ipv4_addr, unpack_ipv4_addr};
        use std::net::SocketAddr;

        let v4: SocketAddr = "198.51.100.42:9970".parse().unwrap();
        let packed = pack_ipv4_addr(v4);
        assert_ne!(packed, 0);
        assert_eq!(unpack_ipv4_addr(packed), Some(v4));

        let v6: SocketAddr = "[::1]:9970".parse().unwrap();
        assert_eq!(pack_ipv4_addr(v6), 0);
        assert_eq!(unpack_ipv4_addr(0), None);
    }
}
