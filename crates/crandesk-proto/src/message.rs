//! Control and media message types for CranDesk.

use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// Classification of a direct peer endpoint, used to prefer the lowest-latency physical link.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum PathKind {
    /// Direct Thunderbolt / USB4 bridge or point-to-point link.
    Thunderbolt = 0,
    /// Local Ethernet or LAN subnet.
    Lan = 1,
    /// Wi-Fi LAN interface (still direct, no relay).
    Wifi = 2,
    /// Tailscale WireGuard direct peer address (`100.64.0.0/10` or `fd7a:115c:a1e0::/48`).
    Tailscale = 3,
    /// Other direct or user-supplied address.
    Other = 4,
}

impl PathKind {
    /// Short badge label for the viewer HUD and peer list.
    pub fn label(self) -> &'static str {
        match self {
            PathKind::Thunderbolt => "TB",
            PathKind::Lan => "LAN",
            PathKind::Wifi => "Wi-Fi",
            PathKind::Tailscale => "TS",
            PathKind::Other => "IP",
        }
    }

    /// Classifies an IP address when no interface name metadata is available.
    pub fn classify_ip(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => {
                let o = v4.octets();
                if o[0] == 100 && (64..=127).contains(&o[1]) {
                    PathKind::Tailscale
                } else if o[0] == 169 && o[1] == 254 {
                    PathKind::Thunderbolt
                } else if o[0] == 10
                    || (o[0] == 172 && (16..=31).contains(&o[1]))
                    || (o[0] == 192 && o[1] == 168)
                {
                    PathKind::Lan
                } else {
                    PathKind::Other
                }
            }
            IpAddr::V6(v6) => {
                let segs = v6.segments();
                if segs[0] == 0xfd7a && segs[1] == 0x115c && segs[2] == 0xa1e0 {
                    PathKind::Tailscale
                } else if (segs[0] & 0xffc0) == 0xfe80 {
                    PathKind::Lan
                } else if (segs[0] & 0xfe00) == 0xfc00 {
                    PathKind::Lan
                } else {
                    PathKind::Other
                }
            }
        }
    }
}

/// One advertised IP+port candidate on a peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CandidateAddr {
    pub ip: IpAddr,
    pub port: u16,
    pub kind: PathKind,
}

/// Codec preference for the remote stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum CodecMode {
    /// Dirty-rect LZ4 tiles for crisp small edits; switches to hardware video on heavy motion.
    #[default]
    Auto = 0,
    /// Lossless dirty-rect BGRA/LZ4 tiles only (zero chroma blur, sub-ms small updates, works on CranOS).
    Tiles = 1,
    /// Low-latency hardware H.264 stream.
    H264 = 2,
    /// Low-latency hardware HEVC stream.
    Hevc = 3,
}

impl CodecMode {
    pub fn label(self) -> &'static str {
        match self {
            CodecMode::Auto => "Auto",
            CodecMode::Tiles => "Tiles",
            CodecMode::H264 => "H.264",
            CodecMode::Hevc => "HEVC",
        }
    }
}

/// Active transport format of a video/tile frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum TileEncoding {
    RawBgra = 0,
    Lz4Bgra = 1,
    RawRgba = 2,
    Lz4Rgba = 3,
}

impl TileEncoding {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::RawBgra),
            1 => Some(Self::Lz4Bgra),
            2 => Some(Self::RawRgba),
            3 => Some(Self::Lz4Rgba),
            _ => None,
        }
    }

    pub fn is_lz4(self) -> bool {
        matches!(self, Self::Lz4Bgra | Self::Lz4Rgba)
    }

    pub fn is_bgra(self) -> bool {
        matches!(self, Self::RawBgra | Self::Lz4Bgra)
    }
}

/// Active video codec tag on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum WireVideoCodec {
    H264 = 0,
    Hevc = 1,
}

impl WireVideoCodec {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::H264),
            1 => Some(Self::Hevc),
            _ => None,
        }
    }
}

/// Metadata for a single display exposed by a host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub index: u8,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub scale_milli: u32,
    pub primary: bool,
}

/// Normalized pointer button identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum MouseButton {
    Left = 0,
    Right = 1,
    Middle = 2,
    Back = 3,
    Forward = 4,
}

impl MouseButton {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            2 => Some(Self::Middle),
            3 => Some(Self::Back),
            4 => Some(Self::Forward),
            _ => None,
        }
    }
}

/// Platform-independent key identifiers (subset of USB HID usages for zero-mapping drift).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u16)]
pub enum Key {
    Char(u8),
    Enter = 0x100,
    Escape = 0x101,
    Backspace = 0x102,
    Tab = 0x103,
    Space = 0x104,
    Delete = 0x105,
    Home = 0x106,
    End = 0x107,
    PageUp = 0x108,
    PageDown = 0x109,
    Left = 0x10a,
    Right = 0x10b,
    Up = 0x10c,
    Down = 0x10d,
    ShiftLeft = 0x120,
    ShiftRight = 0x121,
    ControlLeft = 0x122,
    ControlRight = 0x123,
    AltLeft = 0x124,
    AltRight = 0x125,
    MetaLeft = 0x126,
    MetaRight = 0x127,
    CapsLock = 0x128,
    F1 = 0x130,
    F2 = 0x131,
    F3 = 0x132,
    F4 = 0x133,
    F5 = 0x134,
    F6 = 0x135,
    F7 = 0x136,
    F8 = 0x137,
    F9 = 0x138,
    F10 = 0x139,
    F11 = 0x13a,
    F12 = 0x13b,
    /// Raw platform keycode fallback when unmapped.
    Raw(u32),
}

/// Modifier bitmask sent with input events.
pub mod mods {
    pub const SHIFT: u8 = 1 << 0;
    pub const CTRL: u8 = 1 << 1;
    pub const ALT: u8 = 1 << 2;
    pub const META: u8 = 1 << 3;
}

/// Input action sent from viewer to host.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum InputAction {
    /// Absolute normalized pointer coordinates in `[0.0, 1.0]` over the active display.
    PointerMoveAbs { x: f32, y: f32 },
    /// Relative pointer motion in host pixels.
    PointerMoveRel { dx: i32, dy: i32 },
    /// Mouse button transition.
    PointerButton {
        button: MouseButton,
        pressed: bool,
        x: f32,
        y: f32,
    },
    /// Smooth scroll delta in pixels.
    Scroll { dx: f32, dy: f32 },
    /// Key press/release.
    Key {
        key: Key,
        pressed: bool,
        modifiers: u8,
    },
    /// Direct UTF-8 text input (used by mobile soft keyboards and IMEs).
    Text { text: String },
    /// Starts a fresh mouse drag at `(x, y)` with `clickState = 1` (never treated as a
    /// double-click by macOS window titlebars when initiated via tap + tap-hold + drag).
    PointerDragStart {
        button: MouseButton,
        x: f32,
        y: f32,
    },
}

/// Reliable control messages carried over the sealed TCP stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ControlMsg {
    ClientHello {
        client_name: String,
        caps: u32,
        candidates: Vec<CandidateAddr>,
        preferred_codec: CodecMode,
        max_fps: u32,
        bitrate_bps: u64,
        /// Nonce used to bind first-time pairing approval codes.
        client_nonce: [u8; 32],
    },
    HostWelcome {
        host_name: String,
        caps: u32,
        displays: Vec<DisplayInfo>,
        active_display: u8,
        candidates: Vec<CandidateAddr>,
        active_codec: CodecMode,
        requires_approval: bool,
        approval_commit: [u8; 32],
    },
    /// Host confirms pairing was approved (or client key was already trusted).
    SessionReady {
        approval_required: bool,
    },
    /// Host refused the connection.
    Rejected { reason: String },
    /// Client selects a different display on the host.
    SelectDisplay { index: u8 },
    /// Updated display list (hot-plug or resize).
    Displays(Vec<DisplayInfo>),
    /// Client updates codec, FPS, or bitrate preferences on the fly.
    Preferences {
        codec: CodecMode,
        max_fps: u32,
        bitrate_bps: u64,
    },
    /// Client requests a fresh full-frame tile refresh or video IDR.
    RequestKeyFrame,
    /// Host sends a cached cursor bitmap (referenced by `id` in `CursorPos`).
    CursorBitmap {
        id: u64,
        width: u16,
        height: u16,
        hotspot_x: i16,
        hotspot_y: i16,
        rgba: Vec<u8>,
    },
    /// Reliable copy of discrete input transitions (buttons/keys/text) so nothing gets stuck.
    ReliableInput {
        seq: u32,
        t_input_ns: u64,
        action: InputAction,
    },
    /// Clipboard synchronization.
    Clipboard { seq: u64, text: String },
    /// Clock sync / TCP keepalive ping.
    Ping { seq: u32, t0_ns: u64 },
    Pong {
        seq: u32,
        t0_ns: u64,
        t1_ns: u64,
        t2_ns: u64,
    },
    /// Host reports its preferred VPS rendezvous URL (empty when disabled).
    Bye,
    /// Client selects a normalized region-of-interest `[0.0, 1.0]` in display space.
    /// The host crops capture and encoding to this rectangle so only visible pixels traverse the wire.
    SetRegion { x: f32, y: f32, w: f32, h: f32 },
    /// Client asks the host to send its current OS clipboard (image PNG or text).
    RequestClipboard,
    /// PNG-encoded image clipboard synchronization.
    ClipboardImage { seq: u64, png: Vec<u8> },
    /// Multi-format clipboard bundle preserving rich text alongside plain text and PNG images.
    /// Entries are `(uti, bytes)` (e.g. `public.html`, `public.rtf`, `com.apple.flat-rtfd`,
    /// `public.utf8-plain-text`, `public.url`, `public.png`).
    ClipboardBundle {
        seq: u64,
        items: Vec<(String, Vec<u8>)>,
    },
    /// Client informs the host of its viewport pixel dimensions so zoomed crops stream at
    /// sharp native client resolution without wasting encoder/decoder budget on oversized crops.
    ViewportSize { width_px: u32, height_px: u32 },
}

/// Clamps a normalized region-of-interest rectangle `(x, y, w, h)` to valid bounds.
pub fn sanitize_region(x: f32, y: f32, w: f32, h: f32) -> (f32, f32, f32, f32) {
    let w = if w.is_finite() { w.clamp(0.08, 1.0) } else { 1.0 };
    let h = if h.is_finite() { h.clamp(0.08, 1.0) } else { 1.0 };
    let x = if x.is_finite() { x.clamp(0.0, 1.0 - w) } else { 0.0 };
    let y = if y.is_finite() { y.clamp(0.0, 1.0 - h) } else { 0.0 };
    (x, y, w, h)
}

/// Optional rendezvous server config (disabled by default: direct LAN/Tailscale only).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RendezvousConfig {
    pub enabled: bool,
    pub server: String,
    pub allow_relay: bool,
}
