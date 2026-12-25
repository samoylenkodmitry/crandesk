//! Real-time CranDesk viewer session: multi-path UDP probe racing, encrypted handshake,
//! dirty-tile reassembly & decode, hardware H.264/HEVC video decode, input forwarding,
//! independent cursor overlay, and truthful stage-by-stage latency telemetry.

use crandesk_core::{
    FrameBuffer, LatencyHistogram, LatencySnapshot, PathSample, PathSelector, TileDecoder,
    TilePacketAssembler,
};
use crandesk_proto::{
    ClockSync, DEFAULT_PORT, Identity, caps,
    discovery::local_candidates,
    message::{CandidateAddr, CodecMode, ControlMsg, InputAction, PathKind},
    now_ns,
    session::{ControlTx, DatagramTx, client_handshake, tune_udp},
    wire::{
        CursorPos, Feedback, FEEDBACK_LEN, KIND_CURSOR, KIND_PROBE_ACK, KIND_TILE, KIND_VIDEO,
        PROBE_LEN, Probe, ProbeAck, VIDEO_HEADER_LEN, VideoHeader, encode_input_datagram,
        tile_flags,
    },
};
use cranvr_proto::wire::PacketBuf;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
    pub region: (f32, f32, f32, f32),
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
}

impl Default for ViewerShared {
    fn default() -> Self {
        Self {
            connected_name: None,
            active_path: None,
            active_addr: String::new(),
            active_codec: CodecMode::Auto,
            frame_size: (1920, 1080),
            display_size: (1920, 1080),
            region: (0.0, 0.0, 1.0, 1.0),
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
        }
    }
}

/// Live connection handle owned by the app or benchmark harness.
pub struct ViewerSession {
    pub shared: Arc<Mutex<ViewerShared>>,
    stop: Arc<AtomicBool>,
    udp: Arc<UdpSocket>,
    udp_tx: Arc<DatagramTx>,
    ctrl_tx: Arc<Mutex<ControlTx>>,
    active_target: Arc<Mutex<SocketAddr>>,
    input_seq: AtomicU32,
    input_times: Arc<Mutex<HashMap<u32, u64>>>,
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
        sess.ctrl_tx
            .send(&ControlMsg::ClientHello {
                client_name: client_name.to_owned(),
                caps: caps::VIEWER | caps::TILES | caps::H264 | caps::HEVC | caps::CURSOR | caps::INPUT,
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
            shared.lock().status_line = format!(
                "Waiting for approval on {host_name} — open CranDesk on {host_name} and tap Allow"
            );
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
        tune_udp(&udp);
        udp.set_read_timeout(Some(Duration::from_millis(4)))
            .map_err(|e| format!("udp timeout: {e}"))?;
        let udp = Arc::new(udp);
        let udp_tx = Arc::new(sess.udp_tx);
        let mut udp_rx = sess.udp_rx;
        let ctrl_tx = Arc::new(Mutex::new(sess.ctrl_tx));
        let stop = Arc::new(AtomicBool::new(false));
        let active_target = Arc::new(Mutex::new(tcp_addr));
        let input_times = Arc::new(Mutex::new(HashMap::<u32, u64>::new()));

        {
            let mut sh = shared.lock();
            sh.connected_name = Some(host_name);
            sh.active_path = Some(tcp_kind);
            sh.active_addr = tcp_addr.to_string();
            sh.active_codec = preferred_codec;
            sh.frame_size = disp_size;
            sh.display_size = disp_size;
            sh.region = (0.0, 0.0, 1.0, 1.0);
            sh.status_line.clear();
        }

        // Send initial probes immediately across ALL candidate endpoints.
        let mut selector = PathSelector::new();
        selector.add_candidates(&candidates);
        let selector = Arc::new(Mutex::new(selector));
        let clock = Arc::new(Mutex::new(ClockSync::new()));
        let hist = Arc::new(Mutex::new(LatencyHistogram::new()));
        let bytes_counter = Arc::new(Mutex::new((Instant::now(), 0u64, 0u32)));

        let send_probes = {
            let udp = udp.clone();
            let udp_tx = udp_tx.clone();
            let selector = selector.clone();
            let mut seq = 0u32;
            move || {
                let cands = selector.lock().candidates();
                let mut pbuf = PacketBuf::new();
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
                    if udp_tx.seal(&raw, &mut pbuf).is_ok() {
                        let _ = udp.send_to(pbuf.datagram(), addr);
                    }
                }
            }
        };

        // Fire the first UDP probe synchronously to `tcp_addr` right away so the host locks
        // `peer_udp` and sends the initial IDR frame in <2 ms without waiting for thread startup.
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

        // Thread 1: UDP probe loop (races LAN/TB/Tailscale paths and keeps NAT/firewall open).
        let stop_probe = stop.clone();
        thread::Builder::new()
            .name("crandesk-client-probe".into())
            .spawn(move || {
                let mut sender = send_probes;
                let mut count = 0u32;
                while !stop_probe.load(Ordering::Acquire) {
                    sender();
                    count += 1;
                    let wait = if count < 8 {
                        Duration::from_millis(100)
                    } else {
                        Duration::from_millis(750)
                    };
                    thread::sleep(wait);
                }
            })
            .map_err(|e| format!("spawn probe: {e}"))?;

        // Dedicated hardware video decode thread so UDP receive & RTT probes never stall.
        struct VideoJob {
            codec: crandesk_proto::message::WireVideoCodec,
            width: u32,
            height: u32,
            is_key: bool,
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
        let vdec_bc = bytes_counter.clone();
        let vdec_stop = stop.clone();
        let vdec_udp = udp.clone();
        let vdec_udp_tx = udp_tx.clone();
        let vdec_target = active_target.clone();
        thread::Builder::new()
            .name("crandesk-client-vdec".into())
            .spawn(move || {
                let mut vdec = crate::video_dec::LowLatencyDecoder::new();
                let mut pbuf = PacketBuf::new();
                let mut last_fb = Instant::now();
                let mut need_idr = false;
                while !vdec_stop.load(Ordering::Acquire) {
                    let Ok(job) = vdec_rx.recv_timeout(Duration::from_millis(50)) else {
                        continue;
                    };
                    if need_idr && !job.is_key {
                        continue;
                    }
                    if job.is_key {
                        need_idr = false;
                    }
                    let t_dec0 = now_ns();
                    let maybe_new_queue = match vdec.submit(
                        job.codec,
                        job.width,
                        job.height,
                        job.is_key,
                        &job.au,
                        job.frame_seq as u64,
                    ) {
                        Ok(q) => q,
                        Err(e) => {
                            log::warn!("hardware video decode error: {e}");
                            need_idr = true;
                            if last_fb.elapsed() > Duration::from_millis(120) {
                                let fb = Feedback {
                                    last_complete_frame: job.frame_seq,
                                    request_keyframe: true,
                                    lost_packets: 1,
                                };
                                let mut raw = [0u8; FEEDBACK_LEN];
                                fb.encode(&mut raw);
                                if vdec_udp_tx.seal(&raw, &mut pbuf).is_ok() {
                                    let _ = vdec_udp.send_to(pbuf.datagram(), *vdec_target.lock());
                                }
                                last_fb = Instant::now();
                            }
                            None
                        }
                    };
                    let t_dec1 = now_ns();
                    let mut sh = vdec_shared.lock();
                    sh.frame_size = (job.width, job.height);
                    if let Some(q) = maybe_new_queue {
                        sh.video_frames = Some(q);
                    }
                    sh.has_video_frame = true;
                    sh.frame_gen += 1;
                    let enc_ns = job.t_encode_ns.saturating_sub(job.t_capture_ns);
                    let dec_ns = t_dec1.saturating_sub(t_dec0);
                    let one_way = job.latest_rtt_ns / 2;
                    let e2e_ns = vdec_in_times
                        .lock()
                        .remove(&job.ack_input_seq)
                        .map(|t_in| t_dec1.saturating_sub(t_in))
                        .unwrap_or(one_way + enc_ns + dec_ns);
                    let mut h = vdec_hist.lock();
                    h.push(job.latest_rtt_ns, enc_ns, one_way, dec_ns, e2e_ns);
                    let mut bc = vdec_bc.lock();
                    bc.2 += 1;
                    let secs = bc.0.elapsed().as_secs_f32();
                    if secs >= 0.25 || sh.stats.samples == 1 {
                        let fps = if secs > 0.001 { bc.2 as f32 / secs } else { 0.0 };
                        let mbps = if secs > 0.001 {
                            (bc.1 as f32 * 8.0) / (secs * 1_000_000.0)
                        } else {
                            0.0
                        };
                        sh.stats = h.snapshot(fps, mbps);
                        if secs >= 0.25 {
                            *bc = (Instant::now(), 0, 0);
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn vdec: {e}"))?;

        // Thread 2: UDP media/probe/cursor receive loop.
        let udp_r = udp.clone();
        let udp_tx_fb = udp_tx.clone();
        let stop_rx = stop.clone();
        let shared_rx = shared.clone();
        let target_rx = active_target.clone();
        let sel_rx = selector.clone();
        let clk_rx = clock.clone();
        let hist_rx = hist.clone();
        let in_times_rx = input_times.clone();
        let bc_rx = bytes_counter.clone();
        thread::Builder::new()
            .name("crandesk-client-udp".into())
            .spawn(move || {
                let mut buf = [0u8; 2048];
                let mut pbuf = PacketBuf::new();
                let mut asm = TilePacketAssembler::new();
                let mut dec = TileDecoder::new();
                let mut video_asm: HashMap<u32, (VideoHeader, Vec<Option<Vec<u8>>>, usize)> =
                    HashMap::new();
                let mut latest_rtt_ns = 0u64;
                let mut last_fb = Instant::now();

                while !stop_rx.load(Ordering::Acquire) {
                    match udp_r.recv_from(&mut buf) {
                        Ok((n, src)) => {
                            let t_rx = now_ns();
                            {
                                let mut bc = bc_rx.lock();
                                bc.1 += n as u64;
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
                                        if let Some(est) =
                                            clk_rx.lock().add(ack.t0_ns, ack.t1_ns, ack.t2_ns, t_rx)
                                        {
                                            latest_rtt_ns = est.rtt_ns;
                                        }
                                        if let Some(best) = sel_rx.lock().record(PathSample {
                                            addr: src,
                                            kind,
                                            rtt_ns,
                                            observed_ns: t_rx,
                                        }) {
                                            *target_rx.lock() = best.addr;
                                            let mut sh = shared_rx.lock();
                                            sh.active_path = Some(best.kind);
                                            sh.active_addr = best.addr.to_string();
                                        }
                                    }
                                }
                                KIND_CURSOR => {
                                    if let Some(c) = CursorPos::decode(plain) {
                                        let mut sh = shared_rx.lock();
                                        let (dw, dh) = sh.display_size;
                                        let (rx, ry, rw, rh) = sh.region;
                                        let fx = (c.x as f32 / dw.max(1) as f32).clamp(0.0, 1.0);
                                        let fy = (c.y as f32 / dh.max(1) as f32).clamp(0.0, 1.0);
                                        sh.cursor_disp = (fx, fy);
                                        sh.cursor_norm = (
                                            (fx - rx) / rw.max(0.001),
                                            (fy - ry) / rh.max(0.001),
                                        );
                                        sh.cursor_visible = c.visible
                                            && fx >= rx
                                            && fx <= rx + rw
                                            && fy >= ry
                                            && fy <= ry + rh;
                                    }
                                }
                                KIND_TILE => {
                                    let t_dec0 = now_ns();
                                    match asm.push(plain) {
                                        Ok(Some((hdr, payload))) => {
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
                                            if let Ok(_rgba) = decoded {
                                                let t_dec1 = now_ns();
                                                sh.frame_size = (hdr.frame_w as u32, hdr.frame_h as u32);
                                                if hdr.flags & tile_flags::FRAME_END != 0 {
                                                    sh.frame_gen += 1;
                                                    let enc_ns = hdr.t_encode_ns.saturating_sub(hdr.t_capture_ns);
                                                    let dec_ns = t_dec1.saturating_sub(t_dec0);
                                                    let one_way = latest_rtt_ns / 2;
                                                    let e2e_ns = in_times_rx
                                                        .lock()
                                                        .remove(&hdr.ack_input_seq)
                                                        .map(|t_in| t_dec1.saturating_sub(t_in))
                                                        .unwrap_or_else(|| one_way + enc_ns + dec_ns);
                                                    let mut h = hist_rx.lock();
                                                    h.push(latest_rtt_ns, enc_ns, one_way, dec_ns, e2e_ns);
                                                    let mut bc = bc_rx.lock();
                                                    bc.2 += 1;
                                                    let secs = bc.0.elapsed().as_secs_f32();
                                                    if secs >= 0.25 || sh.stats.samples == 0 {
                                                        let fps = if secs > 0.001 { bc.2 as f32 / secs } else { 0.0 };
                                                        let mbps = if secs > 0.001 {
                                                            (bc.1 as f32 * 8.0) / (secs * 1_000_000.0)
                                                        } else {
                                                            0.0
                                                        };
                                                        sh.stats = h.snapshot(fps, mbps);
                                                        if secs >= 0.25 {
                                                            *bc = (Instant::now(), 0, 0);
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
                                                    lost_packets: 1,
                                                };
                                                let mut raw = [0u8; FEEDBACK_LEN];
                                                fb.encode(&mut raw);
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
                                        && (hdr.frag_index as usize) < hdr.frag_count as usize
                                    {
                                        let payload = plain[VIDEO_HEADER_LEN..].to_vec();
                                        let entry = video_asm.entry(hdr.frame_seq).or_insert_with(|| {
                                            (hdr, vec![None; hdr.frag_count as usize], 0)
                                        });
                                        if entry.1[hdr.frag_index as usize].is_none() {
                                            entry.1[hdr.frag_index as usize] = Some(payload);
                                            entry.2 += 1;
                                        }
                                        if entry.2 == hdr.frag_count as usize {
                                            let (_, parts, _) =
                                                video_asm.remove(&hdr.frame_seq).unwrap();
                                            let mut au = Vec::with_capacity(hdr.total_len as usize);
                                            for p in parts.into_iter().flatten() {
                                                au.extend_from_slice(&p);
                                            }
                                            let is_key = hdr.flags & crandesk_proto::wire::video_flags::KEYFRAME != 0;
                                            let _ = vdec_tx.send(VideoJob {
                                                codec: hdr.codec,
                                                width: hdr.width as u32,
                                                height: hdr.height as u32,
                                                is_key,
                                                au,
                                                frame_seq: hdr.frame_seq,
                                                ack_input_seq: hdr.ack_input_seq,
                                                t_capture_ns: hdr.t_capture_ns,
                                                t_encode_ns: hdr.t_encode_ns,
                                                latest_rtt_ns,
                                            });
                                            let min_keep = hdr.frame_seq.saturating_sub(6);
                                            let before = video_asm.len();
                                            video_asm.retain(|&s, _| s >= min_keep);
                                            if video_asm.len() < before
                                                && last_fb.elapsed() > Duration::from_millis(120)
                                            {
                                                let fb = Feedback {
                                                    last_complete_frame: hdr.frame_seq,
                                                    request_keyframe: true,
                                                    lost_packets: (before - video_asm.len()) as u16,
                                                };
                                                let mut raw = [0u8; FEEDBACK_LEN];
                                                fb.encode(&mut raw);
                                                if udp_tx_fb.seal(&raw, &mut pbuf).is_ok() {
                                                    let _ = udp_r.send_to(pbuf.datagram(), *target_rx.lock());
                                                }
                                                last_fb = Instant::now();
                                            }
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
                }
            })
            .map_err(|e| format!("spawn udp rx: {e}"))?;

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
                            }
                        }
                        Ok(ControlMsg::Clipboard { text, .. }) => {
                            let len = text.chars().count();
                            let mut sh = shared_ctrl.lock();
                            sh.incoming_clipboard = Some(text);
                            sh.status_line = format!("Copied {len} chars from host clipboard.");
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
                                    sh_w.lock().status_line =
                                        format!("Copied {kb} KB image from host clipboard.");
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
                                    sh_w.lock().status_line = format!(
                                        "Copied {n_fmts} formats ({} KB) from host clipboard.",
                                        total.div_ceil(1024)
                                    );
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
                }
            })
            .map_err(|e| format!("spawn ctrl rx: {e}"))?;

        Ok(Self {
            shared,
            stop,
            udp,
            udp_tx,
            ctrl_tx,
            active_target,
            input_seq: AtomicU32::new(1),
            input_times,
        })
    }

    /// Sends an input event over the sealed fast-path UDP socket (and updates local cursor immediately).
    pub fn send_input(&self, action: InputAction) {
        let seq = self.input_seq.fetch_add(1, Ordering::AcqRel);
        let t_in = now_ns();
        {
            let mut times = self.input_times.lock();
            if times.len() > 256 {
                times.clear();
            }
            times.insert(seq, t_in);
        }
        if let InputAction::PointerMoveAbs { x, y } = action {
            let mut sh = self.shared.lock();
            let (rx, ry, rw, rh) = sh.region;
            let fx = x.clamp(0.0, 1.0);
            let fy = y.clamp(0.0, 1.0);
            sh.cursor_disp = (fx, fy);
            sh.cursor_norm = ((fx - rx) / rw.max(0.001), (fy - ry) / rh.max(0.001));
            sh.cursor_visible = true;
        }
        let mut raw = Vec::with_capacity(64);
        encode_input_datagram(seq, t_in, &action, &mut raw);
        let mut pbuf = PacketBuf::new();
        if self.udp_tx.seal(&raw, &mut pbuf).is_ok() {
            let dst = *self.active_target.lock();
            let _ = self.udp.send_to(pbuf.datagram(), dst);
        }
        // Mirror discrete state changes over TCP so keys/buttons never stick on loss.
        if matches!(
            action,
            InputAction::PointerButton { .. }
                | InputAction::PointerDragStart { .. }
                | InputAction::Key { .. }
                | InputAction::Text { .. }
        ) {
            let _ = self.ctrl_tx.lock().send(&ControlMsg::ReliableInput {
                seq,
                t_input_ns: t_in,
                action,
            });
        }
    }

    pub fn set_codec(&self, codec: CodecMode) {
        self.shared.lock().active_codec = codec;
        let _ = self.ctrl_tx.lock().send(&ControlMsg::Preferences {
            codec,
            max_fps: 240,
            bitrate_bps: 40_000_000,
        });
    }

    pub fn request_keyframe(&self) {
        let _ = self.ctrl_tx.lock().send(&ControlMsg::RequestKeyFrame);
    }

    pub fn request_clipboard(&self) {
        let _ = self.ctrl_tx.lock().send(&ControlMsg::RequestClipboard);
    }

    pub fn send_clipboard_paste(&self, text: String) {
        let seq = now_ns();
        let _ = self
            .ctrl_tx
            .lock()
            .send(&ControlMsg::Clipboard { seq, text });
    }

    pub fn send_clipboard_image(&self, png: Vec<u8>) {
        let seq = now_ns();
        let _ = self
            .ctrl_tx
            .lock()
            .send(&ControlMsg::ClipboardImage { seq, png });
    }

    pub fn send_clipboard_bundle(&self, items: Vec<(String, Vec<u8>)>) {
        let seq = now_ns();
        let _ = self
            .ctrl_tx
            .lock()
            .send(&ControlMsg::ClipboardBundle { seq, items });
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
            sh.region = (x, y, w, h);
        }
        let _ = self
            .ctrl_tx
            .lock()
            .send(&ControlMsg::SetRegion { x, y, w, h });
    }

    pub fn disconnect(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.ctrl_tx.lock().send(&ControlMsg::Bye);
        let mut sh = self.shared.lock();
        sh.connected_name = None;
        sh.active_path = None;
        sh.active_addr.clear();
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
