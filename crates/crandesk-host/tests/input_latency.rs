use crandesk_core::TrustStore;
use crandesk_host::server::{HostConfig, start_host};
use crandesk_proto::{
    Identity, caps,
    message::{CodecMode, ControlMsg, InputAction},
    now_ns,
    session::{client_handshake, tune_udp_interactive},
    wire::{
        CursorPos, KIND_CURSOR, KIND_PROBE_ACK, PROBE_LEN, Probe, ProbeAck, encode_input_datagram,
    },
};
use cranvr_proto::wire::PacketBuf;
use parking_lot::Mutex;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

#[test]
fn loopback_udp_probe_and_input_hot_path_delivers_fast_and_losslessly() {
    let tmp = std::env::temp_dir().join(format!("crandesk-input-lat-{}", now_ns()));
    std::fs::create_dir_all(&tmp).unwrap();

    let host_id = Identity::generate().unwrap();
    let client_id = Identity::generate().unwrap();
    let ts = TrustStore::load(&tmp);

    let port = free_port();
    let host = start_host(HostConfig {
        name: "input-lat-host".into(),
        port,
        identity: host_id,
        trust_store: Arc::new(Mutex::new(ts)),
        auto_trust: true,
        synthetic: true,
        synthetic_width: 320,
        synthetic_height: 180,
        max_fps: 30,
        preferred_codec: CodecMode::Tiles,
        bitrate_bps: 4_000_000,
        allow_video: false,
    })
    .expect("start host");

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("tcp connect");
    let mut sess = client_handshake(stream, &client_id, Duration::from_secs(2)).expect("handshake");
    sess.ctrl_tx
        .send(&ControlMsg::ClientHello {
            client_name: "lat-client".into(),
            caps: caps::VIEWER | caps::TILES | caps::CURSOR | caps::INPUT,
            candidates: Vec::new(),
            preferred_codec: CodecMode::Tiles,
            max_fps: 30,
            bitrate_bps: 4_000_000,
            client_nonce: [3u8; 32],
        })
        .expect("send hello");
    match sess.ctrl_rx.recv().expect("welcome") {
        ControlMsg::HostWelcome { .. } => {}
        other => panic!("unexpected welcome: {other:?}"),
    }
    match sess.ctrl_rx.recv().expect("ready") {
        ControlMsg::SessionReady { .. } => {}
        other => panic!("unexpected ready: {other:?}"),
    }

    let udp = UdpSocket::bind("127.0.0.1:0").expect("bind client udp");
    tune_udp_interactive(&udp);
    udp.set_read_timeout(Some(Duration::from_millis(200)))
        .expect("set_read_timeout");

    let mut pbuf = PacketBuf::new();
    let mut rx_buf = [0u8; 2048];
    let mut raw_input = Vec::with_capacity(128);

    // 1. Measure 40 sealed UDP Probe -> ProbeAck roundtrips on the host UDP input thread.
    let mut probe_us = Vec::with_capacity(40);
    for seq in 1u32..=40 {
        let mut raw = [0u8; PROBE_LEN];
        Probe {
            seq,
            path_tag: 0,
            t0_ns: now_ns(),
        }
        .encode(&mut raw);
        let t0 = Instant::now();
        sess.udp_tx.seal(&raw, &mut pbuf).expect("seal probe");
        udp.send_to(pbuf.datagram(), addr).expect("send probe");

        let deadline = Instant::now() + Duration::from_secs(1);
        let mut got = false;
        while Instant::now() < deadline {
            if let Ok((n, _)) = udp.recv_from(&mut rx_buf)
                && let Ok(plain) = sess.udp_rx.open(&mut rx_buf[..n])
                && plain.first() == Some(&KIND_PROBE_ACK)
                && let Some(ack) = ProbeAck::decode(plain)
                && ack.seq == seq
            {
                probe_us.push(t0.elapsed().as_micros() as u64);
                got = true;
                break;
            }
        }
        assert!(got, "probe {seq} timed out");
    }
    probe_us.sort_unstable();
    let p50_us = probe_us[probe_us.len() / 2];
    let p95_us = probe_us[(probe_us.len() * 95) / 100];
    let max_us = *probe_us.last().unwrap();
    eprintln!(
        "loopback UDP probe RTT (n=40): min={} us p50={} us p95={} us max={} us",
        probe_us[0], p50_us, p95_us, max_us
    );
    assert!(
        p50_us < 20_000,
        "unexpectedly slow loopback UDP probe p50: {p50_us} us"
    );

    // 2. Send 20 sequential PointerMoveAbs datagrams and verify each lands at the exact pixel.
    let mut input_seq = 1u32;
    let mut cursor_us = Vec::with_capacity(20);
    for i in 0..20u32 {
        let nx = 0.1 + 0.04 * i as f32;
        let ny = 0.25 + 0.02 * i as f32;
        let expect_x = (nx * 320.0).round() as i32;
        let expect_y = (ny * 180.0).round() as i32;

        raw_input.clear();
        encode_input_datagram(
            input_seq,
            now_ns(),
            &InputAction::PointerMoveAbs { x: nx, y: ny },
            &mut raw_input,
        );
        input_seq += 1;
        let t0 = Instant::now();
        sess.udp_tx.seal(&raw_input, &mut pbuf).expect("seal input");
        udp.send_to(pbuf.datagram(), addr).expect("send input");

        let deadline = Instant::now() + Duration::from_secs(1);
        let mut landed = false;
        while Instant::now() < deadline {
            if let Ok((n, _)) = udp.recv_from(&mut rx_buf)
                && let Ok(plain) = sess.udp_rx.open(&mut rx_buf[..n])
                && plain.first() == Some(&KIND_CURSOR)
                && let Some(cpos) = CursorPos::decode(plain)
                && cpos.x == expect_x
                && cpos.y == expect_y
            {
                cursor_us.push(t0.elapsed().as_micros() as u64);
                landed = true;
                break;
            }
        }
        assert!(
            landed,
            "step {i} did not reach ({expect_x}, {expect_y}) within 1s"
        );
    }
    cursor_us.sort_unstable();
    eprintln!(
        "loopback INPUT->CURSOR RTT (includes 2ms cursor poll, n=20): min={} us p50={} us max={} us",
        cursor_us[0],
        cursor_us[cursor_us.len() / 2],
        cursor_us.last().unwrap()
    );

    // 3. Fire a 200-packet 1000Hz-style mouse sweep burst and verify the final coordinate lands cleanly.
    let final_nx = 0.875f32;
    let final_ny = 0.75f32;
    let final_x = (final_nx * 320.0).round() as i32;
    let final_y = (final_ny * 180.0).round() as i32;
    let burst_t0 = Instant::now();
    for step in 0..200u32 {
        let (nx, ny) = if step == 199 {
            (final_nx, final_ny)
        } else {
            (0.05 + (step as f32 / 200.0) * 0.8, 0.5)
        };
        raw_input.clear();
        encode_input_datagram(
            input_seq,
            now_ns(),
            &InputAction::PointerMoveAbs { x: nx, y: ny },
            &mut raw_input,
        );
        input_seq += 1;
        sess.udp_tx.seal(&raw_input, &mut pbuf).expect("seal burst");
        udp.send_to(pbuf.datagram(), addr).expect("send burst");
    }
    let burst_send_us = burst_t0.elapsed().as_micros();
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut final_landed = false;
    while Instant::now() < deadline {
        if let Ok((n, _)) = udp.recv_from(&mut rx_buf)
            && let Ok(plain) = sess.udp_rx.open(&mut rx_buf[..n])
            && plain.first() == Some(&KIND_CURSOR)
            && let Some(cpos) = CursorPos::decode(plain)
            && cpos.x == final_x
            && cpos.y == final_y
        {
            final_landed = true;
            break;
        }
    }
    eprintln!(
        "200-move burst send time: {} us ({:.1} us/move), burst-to-final-cursor: {} us",
        burst_send_us,
        burst_send_us as f64 / 200.0,
        burst_t0.elapsed().as_micros()
    );
    assert!(
        final_landed,
        "200-move burst final position ({final_x}, {final_y}) did not land"
    );

    let _ = sess.ctrl_tx.send(&ControlMsg::Bye);
    host.stop();
    let _ = std::fs::remove_dir_all(&tmp);
}
