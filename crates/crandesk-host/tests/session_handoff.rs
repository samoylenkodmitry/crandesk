use crandesk_core::{TrustStore, read_pending_approvals};
use crandesk_host::server::{HostConfig, start_host};
use crandesk_proto::{
    Identity, caps,
    discovery::probe_direct,
    message::{CodecMode, ControlMsg},
    now_ns,
    session::client_handshake,
};
use parking_lot::Mutex;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn connect_hello(port: u16, id: &Identity, name: &str) -> (crandesk_proto::session::EstablishedSession, bool) {
    let stream = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(2),
    )
    .expect("tcp connect");
    let mut sess = client_handshake(stream, id, Duration::from_secs(2)).expect("handshake");
    sess.ctrl_tx
        .send(&ControlMsg::ClientHello {
            client_name: name.to_owned(),
            caps: caps::VIEWER | caps::TILES,
            candidates: Vec::new(),
            preferred_codec: CodecMode::Tiles,
            max_fps: 30,
            bitrate_bps: 4_000_000,
            client_nonce: [7u8; 32],
        })
        .expect("send hello");
    let welcome = sess.ctrl_rx.recv().expect("read welcome");
    match welcome {
        ControlMsg::HostWelcome { requires_approval, .. } => (sess, requires_approval),
        other => panic!("unexpected welcome: {other:?}"),
    }
}

#[test]
fn pending_approval_never_blocks_trusted_peer_or_discovery_and_handoff_preempts() {
    let tmp = std::env::temp_dir().join(format!("crandesk-handoff-{}", now_ns()));
    std::fs::create_dir_all(&tmp).unwrap();

    let host_id = Identity::generate().unwrap();
    let untrusted_id = Identity::generate().unwrap();
    let trusted_a = Identity::generate().unwrap();
    let trusted_b = Identity::generate().unwrap();

    let mut ts = TrustStore::load(&tmp);
    ts.trust(&trusted_a.public_key(), "trusted-a".into(), None);
    ts.trust(&trusted_b.public_key(), "trusted-b".into(), None);

    let port = free_port();
    let host = start_host(HostConfig {
        name: "test-host".into(),
        port,
        identity: host_id,
        trust_store: Arc::new(Mutex::new(ts)),
        auto_trust: false,
        synthetic: true,
        synthetic_width: 320,
        synthetic_height: 180,
        max_fps: 30,
        preferred_codec: CodecMode::Tiles,
        bitrate_bps: 4_000_000,
        allow_video: false,
    })
    .expect("start host");

    // 1. Untrusted client connects and sits in approval wait.
    let (untrusted_sess, req_approval) = connect_hello(port, &untrusted_id, "iPhone");
    assert!(req_approval, "untrusted peer must require approval");
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(read_pending_approvals(&tmp).len(), 1);

    // 2. While untrusted client is awaiting approval, UDP discovery must still reply immediately.
    let disc = probe_direct(
        SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(400),
    );
    assert!(disc.is_some(), "UDP discovery blocked while approval pending");

    // 3. While untrusted client is awaiting approval, a trusted peer must connect immediately.
    let t0 = Instant::now();
    let (mut sess_a, req_a) = connect_hello(port, &trusted_a, "mac-a");
    assert!(!req_a);
    match sess_a.ctrl_rx.recv().expect("ready a") {
        ControlMsg::SessionReady { .. } => {}
        other => panic!("expected SessionReady for A, got {other:?}"),
    }
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "trusted peer blocked by pending approval: {:?}",
        t0.elapsed()
    );

    // 4. A second trusted peer preempts the active session cleanly (old peer receives Bye).
    let t1 = Instant::now();
    let (mut sess_b, req_b) = connect_hello(port, &trusted_b, "mac-b");
    assert!(!req_b);
    match sess_b.ctrl_rx.recv().expect("ready b") {
        ControlMsg::SessionReady { .. } => {}
        other => panic!("expected SessionReady for B, got {other:?}"),
    }
    assert!(
        t1.elapsed() < Duration::from_secs(2),
        "handoff preemption stalled: {:?}",
        t1.elapsed()
    );
    // Drain Displays / Bye on A to verify A was cleanly notified.
    let _ = sess_a.ctrl_rx.set_read_timeout(Some(Duration::from_secs(1)));
    let mut got_bye = false;
    for _ in 0..8 {
        match sess_a.ctrl_rx.recv() {
            Ok(ControlMsg::Bye) | Err(_) => {
                got_bye = true;
                break;
            }
            Ok(_) => {}
        }
    }
    assert!(got_bye, "preempted session did not close cleanly");

    // 5. Dropping the untrusted peer cancels its approval wait & deletes the pending file quickly.
    drop(untrusted_sess);
    let cancel_deadline = Instant::now() + Duration::from_secs(2);
    while !read_pending_approvals(&tmp).is_empty() && Instant::now() < cancel_deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        read_pending_approvals(&tmp).is_empty(),
        "stale pending approval file remained after untrusted client disconnected"
    );

    host.stop();
    let _ = std::fs::remove_dir_all(&tmp);
}
