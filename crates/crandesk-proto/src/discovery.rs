//! Zero-config LAN discovery (`CRDK` magic over UDP broadcast + IPv6 link-local `ff02::1`)
//! plus local interface enumeration for direct multi-path racing across Thunderbolt, LAN, Wi-Fi,
//! and Tailscale.
//!
//! Queries are strictly larger than answers to prevent reflection/amplification.

use crate::identity::FINGERPRINT_LEN;
use crate::message::{CandidateAddr, PathKind};
use crate::{MAGIC, PROTOCOL_VERSION};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

const KIND_QUERY: u8 = 1;
const KIND_ANSWER: u8 = 2;
const KIND_PEERS_QUERY: u8 = 3;
const KIND_PEERS_ANSWER: u8 = 4;
/// Fixed query length (>= max possible answer length).
pub const QUERY_LEN: usize = 224;
pub const MAX_NAME: usize = 40;
pub const MAX_CANDIDATES: usize = 8;
/// Maximum endpoint hints carried inside a single [`PeersAnswer`] (`<= QUERY_LEN`).
pub const MAX_PEER_HINTS: usize = 24;

/// One reachable CranDesk host endpoint gossiped over LAN discovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PeerHint {
    pub ip: IpAddr,
    pub port: u16,
}

/// Discovery request asking a LAN host for reachable peer endpoints it knows about
/// (e.g. online Tailscale or cross-subnet peers that mobile clients cannot query directly).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeersQuery {
    pub version: u16,
    pub nonce: u64,
}

impl PeersQuery {
    pub fn new(nonce: u64) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            nonce,
        }
    }

    pub fn encode(&self) -> [u8; QUERY_LEN] {
        let mut buf = [0u8; QUERY_LEN];
        buf[0..4].copy_from_slice(&MAGIC);
        buf[4] = KIND_PEERS_QUERY;
        buf[5..7].copy_from_slice(&self.version.to_le_bytes());
        buf[7..15].copy_from_slice(&self.nonce.to_le_bytes());
        buf
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 15 || bytes[0..4] != MAGIC || bytes[4] != KIND_PEERS_QUERY {
            return None;
        }
        Some(Self {
            version: u16::from_le_bytes([bytes[5], bytes[6]]),
            nonce: u64::from_le_bytes(bytes[7..15].try_into().ok()?),
        })
    }
}

/// Discovery response carrying known online CranDesk host endpoints (strictly `<= QUERY_LEN`
/// to guarantee zero reflection/amplification).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeersAnswer {
    pub version: u16,
    pub nonce: u64,
    pub peers: Vec<PeerHint>,
}

impl PeersAnswer {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(192);
        out.extend_from_slice(&MAGIC);
        out.push(KIND_PEERS_ANSWER);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&self.nonce.to_le_bytes());
        let count_pos = out.len();
        out.push(0);
        let mut written = 0u8;
        for p in self.peers.iter().take(MAX_PEER_HINTS) {
            let entry_len = match p.ip {
                IpAddr::V4(_) => 1 + 2 + 4,
                IpAddr::V6(_) => 1 + 2 + 16,
            };
            if out.len() + entry_len > QUERY_LEN {
                break;
            }
            match p.ip {
                IpAddr::V4(v4) => {
                    out.push(4);
                    out.extend_from_slice(&p.port.to_le_bytes());
                    out.extend_from_slice(&v4.octets());
                }
                IpAddr::V6(v6) => {
                    out.push(6);
                    out.extend_from_slice(&p.port.to_le_bytes());
                    out.extend_from_slice(&v6.octets());
                }
            }
            written += 1;
        }
        out[count_pos] = written;
        debug_assert!(
            out.len() <= QUERY_LEN,
            "peers answer must not exceed query size"
        );
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 16 || bytes[0..4] != MAGIC || bytes[4] != KIND_PEERS_ANSWER {
            return None;
        }
        let version = u16::from_le_bytes([bytes[5], bytes[6]]);
        let nonce = u64::from_le_bytes(bytes[7..15].try_into().ok()?);
        let count = (bytes[15] as usize).min(MAX_PEER_HINTS);
        let mut at = 16;
        let mut peers = Vec::with_capacity(count);
        for _ in 0..count {
            if at + 3 > bytes.len() {
                break;
            }
            let fam = bytes[at];
            let port = u16::from_le_bytes([bytes[at + 1], bytes[at + 2]]);
            at += 3;
            let ip = match fam {
                4 => {
                    if at + 4 > bytes.len() {
                        break;
                    }
                    let oct: [u8; 4] = bytes[at..at + 4].try_into().ok()?;
                    at += 4;
                    IpAddr::V4(Ipv4Addr::from(oct))
                }
                6 => {
                    if at + 16 > bytes.len() {
                        break;
                    }
                    let oct: [u8; 16] = bytes[at..at + 16].try_into().ok()?;
                    at += 16;
                    IpAddr::V6(Ipv6Addr::from(oct))
                }
                _ => break,
            };
            peers.push(PeerHint { ip, port });
        }
        Some(Self {
            version,
            nonce,
            peers,
        })
    }
}

/// Sanitizes a peer display name to fit discovery packets.
pub fn clean_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > MAX_NAME {
            break;
        }
        out.push(c);
    }
    out.trim().to_owned()
}

/// Discovery request broadcast by viewers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Query {
    pub version: u16,
    pub nonce: u64,
}

impl Query {
    pub fn new(nonce: u64) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            nonce,
        }
    }

    pub fn encode(&self) -> [u8; QUERY_LEN] {
        let mut buf = [0u8; QUERY_LEN];
        buf[0..4].copy_from_slice(&MAGIC);
        buf[4] = KIND_QUERY;
        buf[5..7].copy_from_slice(&self.version.to_le_bytes());
        buf[7..15].copy_from_slice(&self.nonce.to_le_bytes());
        buf
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 15 || bytes[0..4] != MAGIC || bytes[4] != KIND_QUERY {
            return None;
        }
        Some(Self {
            version: u16::from_le_bytes([bytes[5], bytes[6]]),
            nonce: u64::from_le_bytes(bytes[7..15].try_into().ok()?),
        })
    }
}

/// Discovery response advertising a host and all its direct candidate addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub version: u16,
    pub nonce: u64,
    pub port: u16,
    pub fingerprint: [u8; FINGERPRINT_LEN],
    pub caps: u32,
    pub name: String,
    pub candidates: Vec<CandidateAddr>,
}

impl Answer {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(192);
        out.extend_from_slice(&MAGIC);
        out.push(KIND_ANSWER);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&self.nonce.to_le_bytes());
        out.extend_from_slice(&self.port.to_le_bytes());
        out.extend_from_slice(&self.fingerprint);
        out.extend_from_slice(&self.caps.to_le_bytes());

        let name = clean_name(&self.name);
        let name_bytes = name.as_bytes();
        out.push(name_bytes.len() as u8);
        out.extend_from_slice(name_bytes);

        let count = self.candidates.len().min(MAX_CANDIDATES);
        out.push(count as u8);
        for c in &self.candidates[..count] {
            out.push(c.kind as u8);
            out.extend_from_slice(&c.port.to_le_bytes());
            match c.ip {
                IpAddr::V4(v4) => {
                    out.push(4);
                    out.extend_from_slice(&v4.octets());
                }
                IpAddr::V6(v6) => {
                    out.push(6);
                    out.extend_from_slice(&v6.octets());
                }
            }
        }
        debug_assert!(out.len() <= QUERY_LEN, "answer must not exceed query size");
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 31 || bytes[0..4] != MAGIC || bytes[4] != KIND_ANSWER {
            return None;
        }
        let version = u16::from_le_bytes([bytes[5], bytes[6]]);
        let nonce = u64::from_le_bytes(bytes[7..15].try_into().ok()?);
        let port = u16::from_le_bytes([bytes[15], bytes[16]]);
        let fingerprint: [u8; FINGERPRINT_LEN] = bytes[17..25].try_into().ok()?;
        let caps = u32::from_le_bytes(bytes[25..29].try_into().ok()?);
        let name_len = bytes[29] as usize;
        let mut at = 30;
        if name_len > MAX_NAME || at + name_len + 1 > bytes.len() {
            return None;
        }
        let name = std::str::from_utf8(&bytes[at..at + name_len])
            .ok()?
            .to_owned();
        at += name_len;
        let cand_count = (bytes[at] as usize).min(MAX_CANDIDATES);
        at += 1;
        let mut candidates = Vec::with_capacity(cand_count);
        for _ in 0..cand_count {
            if at + 4 > bytes.len() {
                break;
            }
            let kind = match bytes[at] {
                0 => PathKind::Thunderbolt,
                1 => PathKind::Lan,
                2 => PathKind::Wifi,
                3 => PathKind::Tailscale,
                _ => PathKind::Other,
            };
            let cport = u16::from_le_bytes([bytes[at + 1], bytes[at + 2]]);
            let fam = bytes[at + 3];
            at += 4;
            let ip = match fam {
                4 => {
                    if at + 4 > bytes.len() {
                        break;
                    }
                    let oct: [u8; 4] = bytes[at..at + 4].try_into().ok()?;
                    at += 4;
                    IpAddr::V4(Ipv4Addr::from(oct))
                }
                6 => {
                    if at + 16 > bytes.len() {
                        break;
                    }
                    let oct: [u8; 16] = bytes[at..at + 16].try_into().ok()?;
                    at += 16;
                    IpAddr::V6(Ipv6Addr::from(oct))
                }
                _ => break,
            };
            candidates.push(CandidateAddr {
                ip,
                port: cport,
                kind,
            });
        }
        Some(Self {
            version,
            nonce,
            port,
            fingerprint,
            caps,
            name,
            candidates,
        })
    }
}

/// Enumerates local non-loopback candidate addresses classified by interface type.
/// Prefers Thunderbolt bridges, Ethernet LAN, Wi-Fi, then Tailscale direct peers.
pub fn local_candidates(port: u16) -> Vec<CandidateAddr> {
    let mut out = enumerate_os_candidates(port);
    out.sort_by_key(|c| (c.kind, !c.ip.is_ipv4()));
    out.dedup_by(|a, b| a.ip == b.ip && a.port == b.port);
    out.truncate(MAX_CANDIDATES);
    out
}

#[cfg(all(feature = "std", unix))]
fn enumerate_os_candidates(port: u16) -> Vec<CandidateAddr> {
    use std::ffi::CStr;
    let mut out = Vec::new();
    let mut ifa: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: POSIX getifaddrs populates `ifa` and we free it before returning.
    if unsafe { libc::getifaddrs(&mut ifa) } != 0 {
        return out;
    }
    let mut cur = ifa;
    while !cur.is_null() {
        let entry = unsafe { &*cur };
        cur = entry.ifa_next;
        if entry.ifa_addr.is_null() || entry.ifa_name.is_null() {
            continue;
        }
        let flags = entry.ifa_flags as i32;
        if (flags & libc::IFF_UP) == 0 || (flags & libc::IFF_LOOPBACK) != 0 {
            continue;
        }
        let name = unsafe { CStr::from_ptr(entry.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let family = unsafe { (*entry.ifa_addr).sa_family } as i32;
        let ip = if family == libc::AF_INET {
            let sin = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
            let v4 = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            if v4.is_unspecified() || v4.is_loopback() {
                continue;
            }
            IpAddr::V4(v4)
        } else if family == libc::AF_INET6 {
            let sin6 = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in6) };
            let v6 = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            if v6.is_unspecified() || v6.is_loopback() {
                continue;
            }
            // Skip link-local IPv6 in advertised lists (no scope ID across peers).
            if (v6.segments()[0] & 0xffc0) == 0xfe80 {
                continue;
            }
            IpAddr::V6(v6)
        } else {
            continue;
        };
        let kind = classify_iface(&name, ip);
        // Skip noisy Docker/Anbox/Waydroid virtual bridges.
        if name.starts_with("docker")
            || name.starts_with("anbox")
            || name.starts_with("waydroid")
            || name.starts_with("br-")
        {
            continue;
        }
        // Skip unassigned APIPA 169.254.x.x addresses on non-bridge interfaces.
        if let IpAddr::V4(v4) = ip
            && v4.octets()[0] == 169
            && v4.octets()[1] == 254
            && !name.starts_with("bridge")
            && !name.starts_with("thunderbolt")
        {
            continue;
        }
        out.push(CandidateAddr { ip, port, kind });
    }
    unsafe { libc::freeifaddrs(ifa) };
    out
}

#[cfg(not(all(feature = "std", unix)))]
fn enumerate_os_candidates(_port: u16) -> Vec<CandidateAddr> {
    Vec::new()
}

fn classify_iface(name: &str, ip: IpAddr) -> PathKind {
    let by_ip = PathKind::classify_ip(ip);
    if by_ip == PathKind::Tailscale {
        return PathKind::Tailscale;
    }
    if name.starts_with("bridge") || name.starts_with("thunderbolt") {
        return PathKind::Thunderbolt;
    }
    if name.starts_with("wl") || name.starts_with("awdl") {
        return PathKind::Wifi;
    }
    if name.starts_with("eth") || name.starts_with("enp") || name.starts_with("eno") {
        return PathKind::Lan;
    }
    by_ip
}

/// Returns unicast `/24` LAN probe targets (`1..=254`, excluding self) for up to 2 local RFC1918
/// LAN/Wi-Fi interfaces so discovery still finds peers instantly when Wi-Fi routers drop or
/// throttle L2 UDP broadcasts (common on 5 GHz bands) or a peer roams to a new DHCP IP.
#[cfg(feature = "std")]
fn lan_unicast_sweep_targets(local: &[CandidateAddr], port: u16) -> Vec<std::net::SocketAddr> {
    use std::net::{SocketAddr, SocketAddrV4};

    let mut prefixes: Vec<([u8; 3], u8)> = Vec::new();
    for c in local {
        if let IpAddr::V4(v4) = c.ip
            && matches!(c.kind, PathKind::Lan | PathKind::Wifi)
            && v4.is_private()
        {
            let o = v4.octets();
            let prefix = [o[0], o[1], o[2]];
            if !prefixes.iter().any(|(p, _)| *p == prefix) {
                prefixes.push((prefix, o[3]));
                if prefixes.len() >= 2 {
                    break;
                }
            }
        }
    }
    let mut out = Vec::with_capacity(prefixes.len() * 253);
    for (p, own) in prefixes {
        for last in 1u8..=254 {
            if last == own {
                continue;
            }
            out.push(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::new(p[0], p[1], p[2], last),
                port,
            )));
        }
    }
    out
}

/// Broadcasts a discovery query on UDP IPv4 broadcast + subnet broadcasts AND runs a lightweight
/// paced unicast `/24` sweep (~3.8 KB total) so discovery works reliably even when Wi-Fi routers
/// filter L2 broadcasts or a peer roams across bands to a new DHCP address.
#[cfg(feature = "std")]
pub fn discover_lan(port: u16, timeout: std::time::Duration) -> Vec<(std::net::SocketAddr, Answer)> {
    use socket2::{Domain, Protocol, Socket, Type};
    use std::collections::HashMap;
    use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
    use std::time::{Duration, Instant};

    let nonce = crate::now_ns();
    let query = Query::new(nonce).encode();
    let sock = match Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_nonblocking(true);
    let _ = sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into());
    let udp: UdpSocket = sock.into();

    let local = local_candidates(port);
    let mut bcast_targets = vec![SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, port))];
    for c in &local {
        if let IpAddr::V4(v4) = c.ip {
            let o = v4.octets();
            if c.kind == PathKind::Lan || c.kind == PathKind::Wifi {
                bcast_targets.push(SocketAddr::V4(SocketAddrV4::new(
                    Ipv4Addr::new(o[0], o[1], o[2], 255),
                    port,
                )));
            }
        }
    }
    let sweep_targets = lan_unicast_sweep_targets(&local, port);
    for t in &bcast_targets {
        let _ = udp.send_to(&query, t);
    }

    let mut found: HashMap<[u8; FINGERPRINT_LEN], (SocketAddr, Answer)> = HashMap::new();
    let started = Instant::now();
    let deadline = started + timeout;
    let mut last_bcast = Instant::now();
    let mut sweep_idx = 0usize;
    let mut sweep_pass = 0u8;
    let mut last_sweep_batch = Instant::now() - Duration::from_millis(10);
    let mut buf = [0u8; 512];
    while Instant::now() < deadline {
        if last_bcast.elapsed() >= Duration::from_millis(220) {
            for t in &bcast_targets {
                let _ = udp.send_to(&query, t);
            }
            last_bcast = Instant::now();
        }
        // Paced unicast `/24` sweep: 32 x 15-byte probes every 4 ms (~32 ms per pass),
        // with one retry pass at 400 ms to wake sleeping Wi-Fi peers.
        if !sweep_targets.is_empty() && last_sweep_batch.elapsed() >= Duration::from_millis(4) {
            if sweep_idx < sweep_targets.len() {
                let end = (sweep_idx + 32).min(sweep_targets.len());
                for t in &sweep_targets[sweep_idx..end] {
                    let _ = udp.send_to(&query, t);
                }
                sweep_idx = end;
                last_sweep_batch = Instant::now();
            } else if sweep_pass == 0 && started.elapsed() >= Duration::from_millis(400) {
                sweep_pass = 1;
                sweep_idx = 0;
            }
        }
        match udp.recv_from(&mut buf) {
            Ok((n, src)) => {
                if let Some(mut ans) = Answer::decode(&buf[..n])
                    && ans.nonce == nonce
                {
                    if !ans.candidates.iter().any(|c| c.ip == src.ip() && c.port == ans.port) {
                        ans.candidates.insert(
                            0,
                            CandidateAddr {
                                ip: src.ip(),
                                port: ans.port,
                                kind: PathKind::classify_ip(src.ip()),
                            },
                        );
                    }
                    found.entry(ans.fingerprint).or_insert((src, ans));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(4));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(4));
            }
        }
    }
    found.into_values().collect()
}

/// Sends a direct unicast discovery query to `addr` (e.g. Tailscale IP, Wi-Fi power-save host,
/// or cross-subnet IP), retrying once halfway through `timeout` so a single dropped Wi-Fi
/// beacon/power-save packet never hides an online host.
#[cfg(feature = "std")]
pub fn probe_direct(
    addr: std::net::SocketAddr,
    timeout: std::time::Duration,
) -> Option<(std::net::SocketAddr, Answer)> {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
    use std::time::{Duration, Instant};

    let nonce = crate::now_ns();
    let query = Query::new(nonce).encode();
    let bind_addr: SocketAddr = if addr.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let udp = UdpSocket::bind(bind_addr).ok()?;
    let half = (timeout / 2).max(Duration::from_millis(60));
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 512];

    for attempt in 0..2 {
        let _ = udp.send_to(&query, addr);
        let slice_end = if attempt == 0 {
            (Instant::now() + half).min(deadline)
        } else {
            deadline
        };
        while let Some(rem) = slice_end.checked_duration_since(Instant::now()) {
            if rem.is_zero() {
                break;
            }
            let _ = udp.set_read_timeout(Some(rem));
            match udp.recv_from(&mut buf) {
                Ok((n, src)) => {
                    if let Some(mut ans) = Answer::decode(&buf[..n])
                        && ans.nonce == nonce
                    {
                        if !ans.candidates.iter().any(|c| c.ip == src.ip() && c.port == ans.port) {
                            ans.candidates.insert(
                                0,
                                CandidateAddr {
                                    ip: src.ip(),
                                    port: ans.port,
                                    kind: PathKind::classify_ip(src.ip()),
                                },
                            );
                        }
                        return Some((src, ans));
                    }
                }
                Err(_) => break,
            }
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    None
}

/// Queries a LAN-discovered host for reachable peer hints (e.g. online Tailscale and cross-subnet
/// CranDesk hosts that mobile devices cannot discover via local broadcast or CLI).
#[cfg(feature = "std")]
pub fn query_peer_hints(
    addr: std::net::SocketAddr,
    timeout: std::time::Duration,
) -> Vec<PeerHint> {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
    let nonce = crate::now_ns();
    let query = PeersQuery::new(nonce).encode();
    let bind_addr: SocketAddr = if addr.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let Ok(udp) = UdpSocket::bind(bind_addr) else {
        return Vec::new();
    };
    if udp.set_read_timeout(Some(timeout)).is_err() || udp.send_to(&query, addr).is_err() {
        return Vec::new();
    }
    let mut buf = [0u8; 512];
    let Ok((n, _src)) = udp.recv_from(&mut buf) else {
        return Vec::new();
    };
    let Some(ans) = PeersAnswer::decode(&buf[..n]) else {
        return Vec::new();
    };
    if ans.nonce != nonce {
        return Vec::new();
    }
    ans.peers
}

/// Runs a UDP discovery responder on `port` (`SO_REUSEPORT` where supported).
#[cfg(feature = "std")]
pub fn spawn_responder(
    port: u16,
    host_name: String,
    fingerprint: [u8; FINGERPRINT_LEN],
    caps: u32,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    use socket2::{Domain, Protocol, Socket, Type};
    use std::net::{SocketAddrV4, UdpSocket};
    use std::sync::atomic::Ordering;

    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    #[cfg(unix)]
    sock.set_reuse_port(true)?;
    sock.set_broadcast(true)?;
    sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())?;
    let udp: UdpSocket = sock.into();
    udp.set_read_timeout(Some(std::time::Duration::from_millis(200)))?;

    std::thread::Builder::new()
        .name("crandesk-discovery".into())
        .spawn(move || {
            let mut buf = [0u8; 512];
            while !stop.load(Ordering::Relaxed) {
                match udp.recv_from(&mut buf) {
                    Ok((n, src)) => {
                        if let Some(q) = Query::decode(&buf[..n]) {
                            let answer = Answer {
                                version: PROTOCOL_VERSION,
                                nonce: q.nonce,
                                port,
                                fingerprint,
                                caps,
                                name: host_name.clone(),
                                candidates: local_candidates(port),
                            };
                            let bytes = answer.encode();
                            let _ = udp.send_to(&bytes, src);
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peers_query_and_answer_roundtrip_and_never_amplify() {
        let q = PeersQuery::new(0x1122_3344_5566_7788);
        let qbytes = q.encode();
        assert_eq!(qbytes.len(), QUERY_LEN);
        assert_eq!(PeersQuery::decode(&qbytes), Some(q));
        assert!(Query::decode(&qbytes).is_none());

        let mut hints = Vec::new();
        for i in 1..=30u8 {
            hints.push(PeerHint {
                ip: IpAddr::V4(Ipv4Addr::new(100, 64, 0, i)),
                port: 9970,
            });
        }
        let ans = PeersAnswer {
            version: PROTOCOL_VERSION,
            nonce: q.nonce,
            peers: hints,
        };
        let encoded = ans.encode();
        assert!(
            encoded.len() <= QUERY_LEN,
            "answer len {} exceeded QUERY_LEN {}",
            encoded.len(),
            QUERY_LEN
        );
        let decoded = PeersAnswer::decode(&encoded).expect("decode peers answer");
        assert_eq!(decoded.nonce, q.nonce);
        assert_eq!(decoded.peers.len(), MAX_PEER_HINTS);
        assert_eq!(
            decoded.peers[0],
            PeerHint {
                ip: IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
                port: 9970
            }
        );

        // Mixed IPv6 hints must also respect the QUERY_LEN ceiling without overflow.
        let v6_ans = PeersAnswer {
            version: PROTOCOL_VERSION,
            nonce: 42,
            peers: (0..20u16)
                .map(|i| PeerHint {
                    ip: IpAddr::V6(Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, i + 1)),
                    port: 9970,
                })
                .collect(),
        };
        let v6_encoded = v6_ans.encode();
        assert!(v6_encoded.len() <= QUERY_LEN);
        let v6_decoded = PeersAnswer::decode(&v6_encoded).expect("decode v6 peers answer");
        assert!(!v6_decoded.peers.is_empty());
        assert!(v6_decoded.peers.len() < 20);
    }

    #[test]
    fn probe_direct_retries_after_dropped_first_packet() {
        use std::net::UdpSocket;
        use std::thread;
        use std::time::Duration;

        let responder = UdpSocket::bind("127.0.0.1:0").expect("bind responder");
        let addr = responder.local_addr().expect("local addr");
        responder
            .set_read_timeout(Some(Duration::from_millis(800)))
            .expect("set timeout");
        let handle = thread::spawn(move || {
            let mut buf = [0u8; 512];
            // Drop first probe packet (simulates sleeping Wi-Fi peer dropping wake beacon).
            let (n1, _src1) = responder.recv_from(&mut buf).expect("recv first probe");
            let q1 = Query::decode(&buf[..n1]).expect("decode first query");
            // Answer the second retry packet.
            let (n2, src2) = responder.recv_from(&mut buf).expect("recv retry probe");
            let q2 = Query::decode(&buf[..n2]).expect("decode retry query");
            assert_eq!(q1.nonce, q2.nonce);
            let ans = Answer {
                version: PROTOCOL_VERSION,
                nonce: q2.nonce,
                port: addr.port(),
                fingerprint: [7u8; FINGERPRINT_LEN],
                caps: crate::caps::HOST,
                name: "sleepy-peer".into(),
                candidates: Vec::new(),
            };
            responder.send_to(&ans.encode(), src2).expect("send answer");
        });

        let found = probe_direct(addr, Duration::from_millis(500));
        handle.join().expect("join responder");
        let (_src, ans) = found.expect("probe_direct must succeed on retry");
        assert_eq!(ans.name, "sleepy-peer");
        assert_eq!(ans.fingerprint, [7u8; FINGERPRINT_LEN]);
    }

    #[test]
    fn lan_unicast_sweep_targets_only_private_lan_prefixes_and_excludes_self() {
        let local = vec![
            CandidateAddr {
                ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
                port: 9970,
                kind: PathKind::Lan,
            },
            CandidateAddr {
                ip: IpAddr::V4(Ipv4Addr::new(100, 64, 1, 20)),
                port: 9970,
                kind: PathKind::Tailscale,
            },
            CandidateAddr {
                ip: IpAddr::V4(Ipv4Addr::new(169, 254, 12, 34)),
                port: 9970,
                kind: PathKind::Thunderbolt,
            },
            CandidateAddr {
                ip: IpAddr::V4(Ipv4Addr::new(198, 51, 100, 8)),
                port: 9970,
                kind: PathKind::Lan,
            },
        ];
        let targets = lan_unicast_sweep_targets(&local, 9970);
        assert_eq!(targets.len(), 253);
        assert!(targets.contains(&std::net::SocketAddr::from(([192, 168, 1, 25], 9970))));
        assert!(!targets.contains(&std::net::SocketAddr::from(([192, 168, 1, 10], 9970))));
        assert!(!targets.iter().any(|t| matches!(t.ip(), IpAddr::V4(v) if v.octets()[0] == 100)));
        assert!(!targets.iter().any(|t| matches!(t.ip(), IpAddr::V4(v) if v.octets()[0] == 169)));
        assert!(!targets.iter().any(|t| matches!(t.ip(), IpAddr::V4(v) if v.octets()[0] == 198)));
    }
}
