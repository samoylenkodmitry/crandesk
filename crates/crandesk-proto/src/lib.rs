//! Wire protocol, multi-path endpoint discovery, and encrypted transport for CranDesk.
//!
//! Reuses `cranvr-proto`'s authenticated X25519 + Ed25519 + AES-256-GCM session crypto,
//! replay window, approval codes, and NTP-style clock sync so there is a single audited
//! security layer across CranVR and CranDesk.

pub mod discovery;
pub mod message;
#[cfg(feature = "std")]
pub mod session;
pub mod wire;

pub use cranvr_proto::{
    clock::{ClockSync, Estimate},
    identity::{self, FINGERPRINT_LEN, Identity, KEY_LEN, SIGNATURE_LEN, fingerprint, format_code},
    secure,
};
#[cfg(feature = "std")]
pub use cranvr_proto::clock::now_ns;

/// Default TCP control & UDP media/discovery port (separate from CranVR's 9950 and RustDesk).
pub const DEFAULT_PORT: u16 = 9970;

/// Wire protocol version. Both ends speak this exact version.
pub const PROTOCOL_VERSION: u16 = 1;

/// Magic header for CranDesk framing and LAN discovery.
pub const MAGIC: [u8; 4] = *b"CRDK";

/// Maximum plaintext payload per UDP datagram over Tailscale/WireGuard (1280 MTU).
pub const MAX_UDP_PAYLOAD: usize = 1200;

/// Maximum plaintext payload per UDP datagram over direct LAN/Wi-Fi/Thunderbolt (1500 Ethernet MTU).
/// 1420 + 25 (AES-256-GCM header+tag) + 8 (UDP) + 20 (IPv4) = 1473 <= 1500 (zero fragmentation).
pub const MAX_LAN_UDP_PAYLOAD: usize = 1420;

/// Returns the largest fragmentation-free UDP plaintext payload size for `ip`.
pub fn max_udp_payload_for(ip: std::net::IpAddr) -> usize {
    match message::PathKind::classify_ip(ip) {
        message::PathKind::Tailscale => MAX_UDP_PAYLOAD,
        _ => MAX_LAN_UDP_PAYLOAD,
    }
}

/// Capability flags advertised during discovery and handshake.
pub mod caps {
    pub const HOST: u32 = 1 << 0;
    pub const VIEWER: u32 = 1 << 1;
    pub const TILES: u32 = 1 << 2;
    pub const H264: u32 = 1 << 3;
    pub const HEVC: u32 = 1 << 4;
    pub const CURSOR: u32 = 1 << 5;
    pub const INPUT: u32 = 1 << 6;
    pub const CLIPBOARD: u32 = 1 << 7;
    /// Peer hardware decodes and GPU-renders 10-bit HEVC Main10 (`P010` / `xf20`).
    pub const HEVC_10BIT: u32 = 1 << 8;
    /// Peer hardware decodes and GPU-renders 8-bit 4:4:4 HEVC Main444 (`444f` / `rext`).
    pub const HEVC_444: u32 = 1 << 9;
    /// Peer hardware decodes and GPU-renders 10-bit 4:4:4 HEVC Main44410 (`xf44`).
    pub const HEVC_444_10BIT: u32 = 1 << 10;
}
