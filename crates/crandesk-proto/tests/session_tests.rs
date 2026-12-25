use crandesk_proto::{
    Identity,
    message::ControlMsg,
    session::{client_handshake, host_handshake},
    wire::{Probe, PROBE_LEN},
};
use cranvr_proto::wire::PacketBuf;
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

#[test]
fn mutual_handshake_seals_tcp_and_udp() {
    let host_id = Identity::generate().unwrap();
    let client_id = Identity::generate().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let hid = host_id.clone();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut sess = host_handshake(stream, &hid, Duration::from_secs(3)).unwrap();
        let msg = sess.ctrl_rx.recv().unwrap();
        assert!(matches!(msg, ControlMsg::RequestKeyFrame));
        sess.ctrl_tx
            .send(&ControlMsg::SessionReady {
                approval_required: false,
            })
            .unwrap();
        sess
    });

    let stream = TcpStream::connect(addr).unwrap();
    let mut client = client_handshake(stream, &client_id, Duration::from_secs(3)).unwrap();
    assert_eq!(client.info.peer_key, host_id.public_key());

    client.ctrl_tx.send(&ControlMsg::RequestKeyFrame).unwrap();
    let reply = client.ctrl_rx.recv().unwrap();
    assert_eq!(
        reply,
        ControlMsg::SessionReady {
            approval_required: false
        }
    );

    let mut host = server.join().unwrap();
    assert_eq!(host.info.peer_key, client_id.public_key());

    // Seal a UDP probe from client and open on host.
    let probe = Probe {
        seq: 99,
        path_tag: 1,
        t0_ns: 42_000,
    };
    let mut raw = [0u8; PROBE_LEN];
    probe.encode(&mut raw);
    let mut pbuf = PacketBuf::new();
    client.udp_tx.seal(&raw, &mut pbuf).unwrap();
    let mut wire = pbuf.datagram().to_vec();
    let opened = host.udp_rx.open(&mut wire).unwrap();
    assert_eq!(Probe::decode(opened), Some(probe));

    // Replay must be rejected.
    assert!(host.udp_rx.open(&mut wire).is_err());
}
