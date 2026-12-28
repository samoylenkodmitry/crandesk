//! Encrypted TCP control + UDP low-latency datagram transport built directly on `cranvr-proto`'s
//! X25519 + Ed25519 + HKDF-SHA256 + AES-256-GCM handshake.

use crate::message::ControlMsg;
use crate::{KEY_LEN, MAGIC, PROTOCOL_VERSION};
use cranvr_proto::secure::{
    self, Ephemeral, HostHello, Role, TcpRx, TcpTx, UdpRx, UdpTx,
};
use cranvr_proto::wire::{
    Error as ProtoError, KIND_CONTROL, KIND_DATAGRAM, KIND_HANDSHAKE, PacketBuf,
    read_tcp_packet_limited,
};
use cranvr_proto::identity::Identity;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::time::Duration;

const PREAMBLE_LEN: usize = 6; // MAGIC (4) + version u16 LE
const MAX_HANDSHAKE_LEN: usize = 4096;
const MAX_CONTROL_LEN: usize = 16 << 20;
const SOCKET_BUFFER: usize = 4 << 20;

/// Errors returned by the CranDesk session layer.
#[derive(Debug)]
pub enum SessionError {
    Io(io::Error),
    Proto(ProtoError),
    VersionMismatch { ours: u16, theirs: u16 },
    BadMagic,
    AuthFailed(&'static str),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::Io(e) => write!(f, "io: {e}"),
            SessionError::Proto(e) => write!(f, "proto: {e}"),
            SessionError::VersionMismatch { ours, theirs } => {
                write!(f, "protocol version mismatch: ours={ours}, theirs={theirs}")
            }
            SessionError::BadMagic => write!(f, "not a CranDesk peer"),
            SessionError::AuthFailed(why) => write!(f, "auth failed: {why}"),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<io::Error> for SessionError {
    fn from(e: io::Error) -> Self {
        SessionError::Io(e)
    }
}

impl From<ProtoError> for SessionError {
    fn from(e: ProtoError) -> Self {
        SessionError::Proto(e)
    }
}

/// Authenticated peer info established by the handshake.
#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub peer_key: [u8; KEY_LEN],
    pub transcript: [u8; 32],
    pub peer_addr: SocketAddr,
}

/// Sealed TCP control channel (sender half).
pub struct ControlTx {
    stream: TcpStream,
    cipher: TcpTx,
    buf: PacketBuf,
}

impl ControlTx {
    pub fn send(&mut self, msg: &ControlMsg) -> Result<(), SessionError> {
        let body = self.buf.begin(KIND_CONTROL);
        let serialized = postcard::to_stdvec(msg).map_err(|e| SessionError::Proto(e.into()))?;
        body.extend_from_slice(&serialized);
        let framed = self.cipher.seal(&mut self.buf)?;
        self.stream.write_all(framed)?;
        Ok(())
    }

    pub fn try_clone_stream(&self) -> io::Result<TcpStream> {
        self.stream.try_clone()
    }
}

/// Sealed TCP control channel (receiver half).
pub struct ControlRx {
    stream: TcpStream,
    cipher: TcpRx,
    buf: Vec<u8>,
}

impl ControlRx {
    pub fn recv(&mut self) -> Result<ControlMsg, SessionError> {
        read_tcp_packet_limited(&mut self.stream, &mut self.buf, MAX_CONTROL_LEN)?;
        let content = self.cipher.open(&mut self.buf)?;
        if content.is_empty() || content[0] != KIND_CONTROL {
            return Err(SessionError::Proto(ProtoError::Unexpected("expected control packet")));
        }
        let msg: ControlMsg =
            postcard::from_bytes(&content[1..]).map_err(|e| SessionError::Proto(e.into()))?;
        Ok(msg)
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }
}

/// Sealed UDP datagram channel (sender half, thread-safe via `UdpTx` atomic counter).
pub struct DatagramTx {
    cipher: UdpTx,
}

impl DatagramTx {
    pub fn seal(&self, payload: &[u8], buf: &mut PacketBuf) -> Result<(), SessionError> {
        let out = buf.begin(KIND_DATAGRAM);
        out.extend_from_slice(payload);
        self.cipher.seal(buf)?;
        Ok(())
    }
}

/// Sealed UDP datagram channel (receiver half with replay window).
pub struct DatagramRx {
    cipher: UdpRx,
}

impl DatagramRx {
    pub fn open<'a>(&mut self, datagram: &'a mut [u8]) -> Result<&'a [u8], SessionError> {
        let content = self.cipher.open(datagram)?;
        if content.is_empty() || content[0] != KIND_DATAGRAM {
            return Err(SessionError::Proto(ProtoError::Unexpected("expected datagram")));
        }
        Ok(&content[1..])
    }
}

/// Complete established session split into independent TCP control and UDP media/input halves.
pub struct EstablishedSession {
    pub info: SessionInfo,
    pub ctrl_tx: ControlTx,
    pub ctrl_rx: ControlRx,
    pub udp_tx: DatagramTx,
    pub udp_rx: DatagramRx,
}

fn make_preamble() -> [u8; PREAMBLE_LEN] {
    let mut p = [0u8; PREAMBLE_LEN];
    p[0..4].copy_from_slice(&MAGIC);
    p[4..6].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    p
}

fn parse_preamble(bytes: &[u8; PREAMBLE_LEN]) -> Result<(), SessionError> {
    if bytes[0..4] != MAGIC {
        return Err(SessionError::BadMagic);
    }
    let ver = u16::from_le_bytes([bytes[4], bytes[5]]);
    if ver != PROTOCOL_VERSION {
        return Err(SessionError::VersionMismatch {
            ours: PROTOCOL_VERSION,
            theirs: ver,
        });
    }
    Ok(())
}

fn write_plain_packet(stream: &mut TcpStream, kind: u8, body: &[u8]) -> io::Result<()> {
    let len = (1 + body.len()) as u32;
    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(&[kind])?;
    stream.write_all(body)?;
    Ok(())
}

/// Configures low-latency socket options (TCP_NODELAY + DSCP EF).
pub fn tune_tcp(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let tos: libc::c_int = 0x10; // IPTOS_LOWDELAY
        unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_TOS,
                &tos as *const _ as *const libc::c_void,
                std::mem::size_of_val(&tos) as libc::socklen_t,
            );
        }
    }
}

/// Tunes a UDP socket for low-latency bursts without dropping keyframes or stalling in Wi-Fi power-save.
pub fn tune_udp(sock: &UdpSocket) {
    tune_udp_with_qos(sock, 0x80, 5);
}

/// Tunes a client UDP socket carrying tiny interactive input/probe/feedback packets for highest
/// 802.11e WMM Voice (`AC_VO`, DSCP EF) hardware priority so mouse moves, clicks, and keystrokes
/// jump strictly ahead of both bulk (`AC_BE`) traffic and 4K video (`AC_VI`) bursts.
pub fn tune_udp_interactive(sock: &UdpSocket) {
    tune_udp_with_qos(sock, 0xB8, 6);
}

fn tune_udp_with_qos(sock: &UdpSocket, ip_tos: i32, apple_service_type: i32) {
    let sock_ref = socket2::SockRef::from(sock);
    let _ = sock_ref.set_send_buffer_size(SOCKET_BUFFER);
    let _ = sock_ref.set_recv_buffer_size(SOCKET_BUFFER);
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let fd = sock.as_raw_fd();
        let tos: libc::c_int = ip_tos;
        unsafe {
            libc::setsockopt(
                fd,
                libc::IPPROTO_IP,
                libc::IP_TOS,
                &tos as *const _ as *const libc::c_void,
                std::mem::size_of_val(&tos) as libc::socklen_t,
            );
        }
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
            let svc: libc::c_int = apple_service_type;
            unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    SO_NET_SERVICE_TYPE,
                    &svc as *const _ as *const libc::c_void,
                    std::mem::size_of_val(&svc) as libc::socklen_t,
                );
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        let _ = apple_service_type;
    }
    #[cfg(not(unix))]
    let _ = (ip_tos, apple_service_type);
}

/// Runs the client side of the X25519 + Ed25519 mutual handshake over `stream`.
pub fn client_handshake(
    mut stream: TcpStream,
    identity: &Identity,
    timeout: Duration,
) -> Result<EstablishedSession, SessionError> {
    let peer_addr = stream.peer_addr()?;
    tune_tcp(&stream);
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let my_preamble = make_preamble();
    stream.write_all(&my_preamble)?;
    let mut peer_preamble = [0u8; PREAMBLE_LEN];
    stream.read_exact(&mut peer_preamble)?;
    parse_preamble(&peer_preamble)?;

    // Flight 1: ClientHello (fresh X25519 pubkey)
    let eph = Ephemeral::new()?;
    write_plain_packet(&mut stream, KIND_HANDSHAKE, &eph.public())?;

    // Flight 2: HostHello (fresh X25519 + Ed25519 pubkey + signature)
    let mut buf = Vec::new();
    read_tcp_packet_limited(&mut stream, &mut buf, MAX_HANDSHAKE_LEN)?;
    if buf.is_empty() || buf[0] != KIND_HANDSHAKE {
        return Err(SessionError::AuthFailed("missing host hello"));
    }
    let host_hello = HostHello::parse(&buf[1..])?;
    let transcript = secure::transcript_hash(
        &my_preamble,
        &peer_preamble,
        &eph.public(),
        &host_hello.ephemeral,
        &host_hello.key,
    );
    if !secure::verify_host(&host_hello.key, &transcript, &host_hello.signature) {
        return Err(SessionError::AuthFailed("invalid host signature"));
    }
    let shared = eph.agree(&host_hello.ephemeral)?;
    let mut channels = secure::derive(Role::Client, &shared, &transcript);

    // Flight 3: Sealed ClientAuth (Ed25519 pubkey + signature)
    let mut pbuf = PacketBuf::new();
    let auth_sig = secure::sign_as_client(identity, &transcript);
    let body = pbuf.begin(KIND_HANDSHAKE);
    body.extend_from_slice(&identity.public_key());
    body.extend_from_slice(&auth_sig);
    let framed = channels.tcp_tx.seal(&mut pbuf)?;
    stream.write_all(framed)?;

    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    let rx_stream = stream.try_clone()?;

    Ok(EstablishedSession {
        info: SessionInfo {
            peer_key: host_hello.key,
            transcript,
            peer_addr,
        },
        ctrl_tx: ControlTx {
            stream,
            cipher: channels.tcp_tx,
            buf: pbuf,
        },
        ctrl_rx: ControlRx {
            stream: rx_stream,
            cipher: channels.tcp_rx,
            buf: Vec::new(),
        },
        udp_tx: DatagramTx {
            cipher: channels.udp_tx,
        },
        udp_rx: DatagramRx {
            cipher: channels.udp_rx,
        },
    })
}

/// Runs the host side of the X25519 + Ed25519 mutual handshake over `stream`.
pub fn host_handshake(
    mut stream: TcpStream,
    identity: &Identity,
    timeout: Duration,
) -> Result<EstablishedSession, SessionError> {
    let peer_addr = stream.peer_addr()?;
    tune_tcp(&stream);
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let my_preamble = make_preamble();
    let mut peer_preamble = [0u8; PREAMBLE_LEN];
    stream.read_exact(&mut peer_preamble)?;
    stream.write_all(&my_preamble)?;
    parse_preamble(&peer_preamble)?;

    // Flight 1: ClientHello
    let mut buf = Vec::new();
    read_tcp_packet_limited(&mut stream, &mut buf, MAX_HANDSHAKE_LEN)?;
    if buf.len() != 1 + KEY_LEN || buf[0] != KIND_HANDSHAKE {
        return Err(SessionError::AuthFailed("bad client hello"));
    }
    let client_eph: [u8; KEY_LEN] = buf[1..].try_into().expect("checked length");

    // Flight 2: HostHello
    let eph = Ephemeral::new()?;
    let host_key = identity.public_key();
    let transcript = secure::transcript_hash(
        &peer_preamble,
        &my_preamble,
        &client_eph,
        &eph.public(),
        &host_key,
    );
    let hello = HostHello {
        ephemeral: eph.public(),
        key: host_key,
        signature: secure::sign_as_host(identity, &transcript),
    };
    write_plain_packet(&mut stream, KIND_HANDSHAKE, &hello.to_bytes())?;

    let shared = eph.agree(&client_eph)?;
    let mut channels = secure::derive(Role::Host, &shared, &transcript);

    // Flight 3: Sealed ClientAuth
    read_tcp_packet_limited(&mut stream, &mut buf, MAX_HANDSHAKE_LEN)?;
    let content = channels.tcp_rx.open(&mut buf)?;
    if content.is_empty() || content[0] != KIND_HANDSHAKE {
        return Err(SessionError::AuthFailed("missing client auth"));
    }
    let client_auth = secure::ClientAuth::parse(&content[1..])?;
    if !secure::verify_client(&client_auth.key, &transcript, &client_auth.signature) {
        return Err(SessionError::AuthFailed("invalid client signature"));
    }

    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    let rx_stream = stream.try_clone()?;

    Ok(EstablishedSession {
        info: SessionInfo {
            peer_key: client_auth.key,
            transcript,
            peer_addr,
        },
        ctrl_tx: ControlTx {
            stream,
            cipher: channels.tcp_tx,
            buf: PacketBuf::new(),
        },
        ctrl_rx: ControlRx {
            stream: rx_stream,
            cipher: channels.tcp_rx,
            buf: Vec::new(),
        },
        udp_tx: DatagramTx {
            cipher: channels.udp_tx,
        },
        udp_rx: DatagramRx {
            cipher: channels.udp_rx,
        },
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::{tune_udp, tune_udp_interactive};
    use std::net::UdpSocket;
    use std::os::unix::io::AsRawFd;

    fn getsockopt_i32(sock: &UdpSocket, level: libc::c_int, optname: libc::c_int) -> Option<i32> {
        let mut val: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                sock.as_raw_fd(),
                level,
                optname,
                &mut val as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        (rc == 0).then_some(val)
    }

    #[test]
    fn tune_udp_interactive_sets_dscp_ef_and_apple_voice_service_type() {
        let sock_video = UdpSocket::bind("127.0.0.1:0").unwrap();
        tune_udp(&sock_video);
        let sock_vo = UdpSocket::bind("127.0.0.1:0").unwrap();
        tune_udp_interactive(&sock_vo);

        assert_eq!(
            getsockopt_i32(&sock_video, libc::IPPROTO_IP, libc::IP_TOS),
            Some(0x80)
        );
        assert_eq!(
            getsockopt_i32(&sock_vo, libc::IPPROTO_IP, libc::IP_TOS),
            Some(0xB8)
        );

        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
            assert_eq!(
                getsockopt_i32(&sock_video, libc::SOL_SOCKET, SO_NET_SERVICE_TYPE),
                Some(5)
            );
            assert_eq!(
                getsockopt_i32(&sock_vo, libc::SOL_SOCKET, SO_NET_SERVICE_TYPE),
                Some(6)
            );
        }
    }
}
