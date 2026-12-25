use crandesk_core::{
    AdaptiveController, DEFAULT_TILE_SIZE, FrameBuffer, LatencyHistogram, PathSample, PathSelector,
    StreamChoice, TileDecoder, TileEncoder, TilePacketAssembler, packetize_tiles,
};
use crandesk_proto::{
    MAX_UDP_PAYLOAD, caps,
    discovery::{Answer, Query},
    message::{CandidateAddr, CodecMode, PathKind},
    wire::{CursorPos, Probe, ProbeAck, PROBE_ACK_LEN, PROBE_LEN, CURSOR_POS_LEN},
};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

#[test]
fn discovery_roundtrip_and_amplification_bound() {
    let q = Query::new(0x1234_5678_9abc_def0);
    let qbytes = q.encode();
    let q2 = Query::decode(&qbytes).expect("decode query");
    assert_eq!(q, q2);

    let ans = Answer {
        version: 1,
        nonce: q.nonce,
        port: 9970,
        fingerprint: [1, 2, 3, 4, 5, 6, 7, 8],
        caps: caps::HOST | caps::TILES | caps::H264,
        name: "desk-node".into(),
        candidates: vec![
            CandidateAddr {
                ip: IpAddr::V4(Ipv4Addr::new(192, 168, 50, 20)),
                port: 9970,
                kind: PathKind::Lan,
            },
            CandidateAddr {
                ip: IpAddr::V4(Ipv4Addr::new(100, 98, 23, 1)),
                port: 9970,
                kind: PathKind::Tailscale,
            },
        ],
    };
    let abytes = ans.encode();
    assert!(abytes.len() <= qbytes.len());
    let ans2 = Answer::decode(&abytes).expect("decode answer");
    assert_eq!(ans, ans2);
}

#[test]
fn wire_probes_and_cursor_roundtrip() {
    let p = Probe {
        seq: 42,
        path_tag: 3,
        t0_ns: 999_111_222,
    };
    let mut pb = [0u8; PROBE_LEN];
    p.encode(&mut pb);
    assert_eq!(Probe::decode(&pb), Some(p));

    let ack = ProbeAck {
        seq: 42,
        path_tag: 3,
        t0_ns: 999_111_222,
        t1_ns: 999_222_333,
        t2_ns: 999_222_999,
    };
    let mut ab = [0u8; PROBE_ACK_LEN];
    ack.encode(&mut ab);
    assert_eq!(ProbeAck::decode(&ab), Some(ack));

    let c = CursorPos {
        seq: 7,
        visible: true,
        t_host_ns: 123_456,
        cursor_id: 99,
        x: 640,
        y: 360,
    };
    let mut cb = [0u8; CURSOR_POS_LEN];
    c.encode(&mut cb);
    assert_eq!(CursorPos::decode(&cb), Some(c));
}

#[test]
fn dirty_tile_encode_fragment_reassemble_decode_exact_pixels() {
    let w = 200u32;
    let h = 140u32;
    let mut src = FrameBuffer::new(w, h, true);
    for y in 0..h {
        for x in 0..w {
            let off = (y * w + x) as usize * 4;
            src.pixels[off] = (x % 256) as u8;
            src.pixels[off + 1] = (y % 256) as u8;
            src.pixels[off + 2] = ((x ^ y) % 256) as u8;
            src.pixels[off + 3] = 255;
        }
    }

    let mut enc = TileEncoder::new(DEFAULT_TILE_SIZE);
    let mut asm = TilePacketAssembler::new();
    let mut dec = TileDecoder::new();
    let mut dst = FrameBuffer::new(w, h, false);

    // Keyframe sends every tile and reproduces exact RGBA pixels.
    let (tiles, frac) = enc.encode(w, h, src.stride(), true, &src.pixels, true, None);
    assert!((frac - 1.0).abs() < f32::EPSILON);
    let pkts = packetize_tiles(1, w as u16, h as u16, &tiles, true, false, 1, 100, 200, MAX_UDP_PAYLOAD);
    for pkt in pkts {
        if let Some((hdr, payload)) = asm.push(&pkt).unwrap() {
            let _ = dec.decode_into_rgba(&hdr, &payload, &mut dst).unwrap();
        }
    }
    let mut expected = Vec::new();
    src.copy_to_rgba(&mut expected);
    assert_eq!(dst.pixels, expected);

    // Unchanged frame produces zero dirty tiles.
    let (tiles_empty, frac_empty) = enc.encode(w, h, src.stride(), true, &src.pixels, false, None);
    assert!(tiles_empty.is_empty());
    assert_eq!(frac_empty, 0.0);

    // Mutate one small patch and verify only 1 tile is emitted and decoded.
    let off = (20 * w + 20) as usize * 4;
    src.pixels[off] = 10;
    src.pixels[off + 1] = 200;
    src.pixels[off + 2] = 250;
    let (tiles_one, _) = enc.encode(w, h, src.stride(), true, &src.pixels, false, None);
    assert_eq!(tiles_one.len(), 1);
    let pkts_one = packetize_tiles(2, w as u16, h as u16, &tiles_one, false, false, 2, 300, 400, MAX_UDP_PAYLOAD);
    for pkt in pkts_one {
        if let Some((hdr, payload)) = asm.push(&pkt).unwrap() {
            let _ = dec.decode_into_rgba(&hdr, &payload, &mut dst).unwrap();
        }
    }
    src.copy_to_rgba(&mut expected);
    assert_eq!(dst.pixels, expected);
}

#[test]
fn path_selector_prefers_lowest_rtt_with_hysteresis() {
    let mut sel = PathSelector::new();
    let ts: SocketAddr = "100.98.0.1:9970".parse().unwrap();
    let lan: SocketAddr = "192.168.50.10:9970".parse().unwrap();
    let tb: SocketAddr = "169.254.1.2:9970".parse().unwrap();

    assert_eq!(
        sel.record(PathSample {
            addr: ts,
            kind: PathKind::Tailscale,
            rtt_ns: 4_000_000,
            observed_ns: 1_000,
        })
        .unwrap()
        .addr,
        ts
    );

    // LAN significantly beats Tailscale -> switches immediately.
    assert_eq!(
        sel.record(PathSample {
            addr: lan,
            kind: PathKind::Lan,
            rtt_ns: 1_500_000,
            observed_ns: 2_000,
        })
        .unwrap()
        .addr,
        lan
    );

    // Thunderbolt clearly faster -> switches.
    assert_eq!(
        sel.record(PathSample {
            addr: tb,
            kind: PathKind::Thunderbolt,
            rtt_ns: 250_000,
            observed_ns: 3_000,
        })
        .unwrap()
        .addr,
        tb
    );

    // Tiny noise within hysteresis margin does not flap.
    assert!(
        sel.record(PathSample {
            addr: lan,
            kind: PathKind::Lan,
            rtt_ns: 300_000,
            observed_ns: 4_000,
        })
        .is_none()
    );
    assert_eq!(sel.active().unwrap().addr, tb);
}

#[test]
fn path_selector_keeps_lan_over_tailscale_under_wifi_jitter_and_fails_over_when_stale() {
    let mut sel = PathSelector::new();
    let lan: SocketAddr = "192.168.1.10:9970".parse().unwrap();
    let ts: SocketAddr = "100.64.0.1:9970".parse().unwrap();

    // Even if Tailscale answers first at 5 ms, a direct LAN reply at 7 ms wins.
    assert_eq!(
        sel.record(PathSample {
            addr: ts,
            kind: PathKind::Tailscale,
            rtt_ns: 5_000_000,
            observed_ns: 1_000_000,
        })
        .unwrap()
        .addr,
        ts
    );
    assert_eq!(
        sel.record(PathSample {
            addr: lan,
            kind: PathKind::Lan,
            rtt_ns: 7_000_000,
            observed_ns: 2_000_000,
        })
        .unwrap()
        .addr,
        lan
    );

    // Wi-Fi jitter pushes LAN probe up to 10 ms while TS gets a lucky 5 ms probe: stay on LAN.
    assert!(
        sel.record(PathSample {
            addr: lan,
            kind: PathKind::Lan,
            rtt_ns: 10_000_000,
            observed_ns: 3_000_000,
        })
        .is_none()
    );
    assert!(
        sel.record(PathSample {
            addr: ts,
            kind: PathKind::Tailscale,
            rtt_ns: 5_000_000,
            observed_ns: 4_000_000,
        })
        .is_none()
    );
    assert_eq!(sel.active().unwrap().addr, lan);

    // If LAN goes silent past the 5 s staleness window, immediately fail over to Tailscale.
    assert_eq!(
        sel.record(PathSample {
            addr: ts,
            kind: PathKind::Tailscale,
            rtt_ns: 5_000_000,
            observed_ns: 6_000_000_000,
        })
        .unwrap()
        .addr,
        ts
    );
}

#[test]
fn adaptive_controller_and_histogram_work() {
    let mut ac = AdaptiveController::new();
    assert_eq!(ac.choose(CodecMode::Auto, 0.05, true, true), StreamChoice::Tiles);
    assert_eq!(ac.choose(CodecMode::Auto, 0.80, true, true), StreamChoice::Tiles);
    assert_eq!(ac.choose(CodecMode::Auto, 0.80, true, true), StreamChoice::Tiles);
    assert_eq!(ac.choose(CodecMode::Auto, 0.80, true, true), StreamChoice::VideoHevc);
    assert_eq!(ac.choose(CodecMode::Tiles, 0.99, true, true), StreamChoice::Tiles);

    let mut h = LatencyHistogram::new();
    for i in 1..=100u64 {
        h.push(i * 10_000, 200_000, 150_000, 100_000, i * 100_000);
    }
    let s = h.snapshot(200.0, 42.5);
    assert!(s.total_e2e_ms >= 4.9 && s.total_e2e_ms <= 5.1);
    assert!(s.p95_e2e_ms >= 9.4 && s.p95_e2e_ms <= 9.6);
    assert_eq!(s.samples, 100);
}
