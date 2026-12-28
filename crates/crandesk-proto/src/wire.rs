//! Fixed-offset binary framing for hot-path UDP datagrams (zero serde on tile/video/probe packets).

use crate::message::{InputAction, TileEncoding, WireVideoCodec};

/// Datagram kind byte (first byte of decrypted UDP payload).
pub const KIND_PROBE: u8 = 0x10;
pub const KIND_PROBE_ACK: u8 = 0x11;
pub const KIND_INPUT: u8 = 0x12;
pub const KIND_CURSOR: u8 = 0x13;
pub const KIND_TILE: u8 = 0x14;
pub const KIND_VIDEO: u8 = 0x15;
pub const KIND_FEEDBACK: u8 = 0x16;

/// Size of a `Probe` plaintext payload.
pub const PROBE_LEN: usize = 1 + 1 + 2 + 4 + 8 + 8; // 24 bytes
/// Size of a `ProbeAck` plaintext payload.
pub const PROBE_ACK_LEN: usize = 1 + 1 + 2 + 4 + 8 + 8 + 8; // 32 bytes
/// Size of a `CursorPos` plaintext payload.
pub const CURSOR_POS_LEN: usize = 1 + 1 + 2 + 4 + 8 + 8 + 4 + 4; // 32 bytes
/// Header size of a `TileChunk` plaintext payload.
pub const TILE_HEADER_LEN: usize = 48;
/// Header size of a `VideoChunk` plaintext payload.
pub const VIDEO_HEADER_LEN: usize = 44;

/// Flag bits on `TileChunk`.
pub mod tile_flags {
    pub const FRAME_END: u8 = 1 << 0;
    pub const KEYFRAME: u8 = 1 << 1;
    pub const CURSOR_BAKED: u8 = 1 << 2;
}

/// Flag bits on `VideoChunk`.
pub mod video_flags {
    pub const KEYFRAME: u8 = 1 << 0;
    pub const CURSOR_BAKED: u8 = 1 << 1;
    /// Frame carries a Long-Term Reference (LTR) candidate; client should ACK its `frame_seq`.
    pub const LTR_FRAME: u8 = 1 << 2;
    /// Frame is an LTR recovery P-frame referencing a previously acknowledged LTR frame.
    pub const LTR_REFRESH: u8 = 1 << 3;
    /// Datagram carries a Reed-Solomon SIMD FEC parity shard (`frag_index` in `0..parity_count`,
    /// `frag_offset` holds the uniform even `shard_len`).
    pub const FEC_PARITY: u8 = 1 << 4;
    /// Top 3 bits (`5..=7`) carry a rolling `1..=7` region generation tag (`0` = legacy/unset)
    /// so viewers synchronize GPU zoom-preview handoff on the exact VSync frame presenting the
    /// host's newly cropped stream (backward compatible with older peers that ignore high bits).
    pub const REGION_TAG_SHIFT: u8 = 5;
    pub const REGION_TAG_MASK: u8 = 0b111 << REGION_TAG_SHIFT;

    /// Advances a rolling `1..=7` region tag (never returning `0`, which marks legacy hosts).
    pub const fn next_region_tag(tag: u8) -> u8 {
        match tag & 0x07 {
            1..=6 => (tag & 0x07) + 1,
            _ => 1,
        }
    }

    /// Encodes a `0..=7` region tag into the high 3 bits of `VideoHeader::flags`.
    pub const fn pack_region_tag(tag: u8) -> u8 {
        (tag & 0x07) << REGION_TAG_SHIFT
    }

    /// Extracts the `0..=7` region tag from `VideoHeader::flags` (`0` = legacy/unset).
    pub const fn unpack_region_tag(flags: u8) -> u8 {
        (flags & REGION_TAG_MASK) >> REGION_TAG_SHIFT
    }
}

/// Sentinel value for `Feedback::lost_packets` requesting a hard IDR (VPS/SPS/PPS reset)
/// rather than a lightweight LTR P-frame recovery.
pub const FEEDBACK_FORCE_IDR_SENTINEL: u16 = u16::MAX;

/// Direct path RTT probe packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Probe {
    pub seq: u32,
    pub path_tag: u16,
    pub t0_ns: u64,
}

impl Probe {
    pub fn encode(&self, out: &mut [u8; PROBE_LEN]) {
        out[0] = KIND_PROBE;
        out[1] = 0;
        out[2..4].copy_from_slice(&self.path_tag.to_le_bytes());
        out[4..8].copy_from_slice(&self.seq.to_le_bytes());
        out[8..16].copy_from_slice(&self.t0_ns.to_le_bytes());
        out[16..24].copy_from_slice(&0u64.to_le_bytes());
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < PROBE_LEN || buf[0] != KIND_PROBE {
            return None;
        }
        Some(Self {
            path_tag: u16::from_le_bytes([buf[2], buf[3]]),
            seq: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            t0_ns: u64::from_le_bytes(buf[8..16].try_into().ok()?),
        })
    }
}

/// Direct path RTT probe reply (carries peer rx/tx timestamps for `ClockSync`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeAck {
    pub seq: u32,
    pub path_tag: u16,
    pub t0_ns: u64,
    pub t1_ns: u64,
    pub t2_ns: u64,
}

impl ProbeAck {
    pub fn encode(&self, out: &mut [u8; PROBE_ACK_LEN]) {
        out[0] = KIND_PROBE_ACK;
        out[1] = 0;
        out[2..4].copy_from_slice(&self.path_tag.to_le_bytes());
        out[4..8].copy_from_slice(&self.seq.to_le_bytes());
        out[8..16].copy_from_slice(&self.t0_ns.to_le_bytes());
        out[16..24].copy_from_slice(&self.t1_ns.to_le_bytes());
        out[24..32].copy_from_slice(&self.t2_ns.to_le_bytes());
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < PROBE_ACK_LEN || buf[0] != KIND_PROBE_ACK {
            return None;
        }
        Some(Self {
            path_tag: u16::from_le_bytes([buf[2], buf[3]]),
            seq: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            t0_ns: u64::from_le_bytes(buf[8..16].try_into().ok()?),
            t1_ns: u64::from_le_bytes(buf[16..24].try_into().ok()?),
            t2_ns: u64::from_le_bytes(buf[24..32].try_into().ok()?),
        })
    }
}

/// Separate cursor position update (decoupled from video/tile encoding for instant tracking).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorPos {
    pub seq: u32,
    pub visible: bool,
    pub t_host_ns: u64,
    pub cursor_id: u64,
    pub x: i32,
    pub y: i32,
}

impl CursorPos {
    pub fn encode(&self, out: &mut [u8; CURSOR_POS_LEN]) {
        out[0] = KIND_CURSOR;
        out[1] = u8::from(self.visible);
        out[2..4].copy_from_slice(&0u16.to_le_bytes());
        out[4..8].copy_from_slice(&self.seq.to_le_bytes());
        out[8..16].copy_from_slice(&self.t_host_ns.to_le_bytes());
        out[16..24].copy_from_slice(&self.cursor_id.to_le_bytes());
        out[24..28].copy_from_slice(&self.x.to_le_bytes());
        out[28..32].copy_from_slice(&self.y.to_le_bytes());
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < CURSOR_POS_LEN || buf[0] != KIND_CURSOR {
            return None;
        }
        Some(Self {
            visible: buf[1] != 0,
            seq: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            t_host_ns: u64::from_le_bytes(buf[8..16].try_into().ok()?),
            cursor_id: u64::from_le_bytes(buf[16..24].try_into().ok()?),
            x: i32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]),
            y: i32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]),
        })
    }
}

/// Header for one dirty tile fragment carried inside a sealed UDP datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileHeader {
    pub flags: u8,
    pub encoding: TileEncoding,
    pub frame_seq: u32,
    pub frame_w: u16,
    pub frame_h: u16,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub total_len: u32,
    pub frag_offset: u32,
    /// Latest client input sequence observed by the host before capturing this frame.
    pub ack_input_seq: u32,
    /// Monotonic capture timestamp on host clock (`ns`).
    pub t_capture_ns: u64,
    /// Monotonic host encode-completion timestamp (`ns`).
    pub t_encode_ns: u64,
}

impl TileHeader {
    pub fn encode(&self, out: &mut [u8; TILE_HEADER_LEN]) {
        out[0] = KIND_TILE;
        out[1] = self.flags;
        out[2] = self.encoding as u8;
        out[3] = 0;
        out[4..8].copy_from_slice(&self.frame_seq.to_le_bytes());
        out[8..10].copy_from_slice(&self.frame_w.to_le_bytes());
        out[10..12].copy_from_slice(&self.frame_h.to_le_bytes());
        out[12..14].copy_from_slice(&self.x.to_le_bytes());
        out[14..16].copy_from_slice(&self.y.to_le_bytes());
        out[16..18].copy_from_slice(&self.w.to_le_bytes());
        out[18..20].copy_from_slice(&self.h.to_le_bytes());
        out[20..24].copy_from_slice(&self.total_len.to_le_bytes());
        out[24..28].copy_from_slice(&self.frag_offset.to_le_bytes());
        out[28..32].copy_from_slice(&self.ack_input_seq.to_le_bytes());
        out[32..40].copy_from_slice(&self.t_capture_ns.to_le_bytes());
        out[40..48].copy_from_slice(&self.t_encode_ns.to_le_bytes());
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < TILE_HEADER_LEN || buf[0] != KIND_TILE {
            return None;
        }
        let encoding = TileEncoding::from_u8(buf[2])?;
        Some(Self {
            flags: buf[1],
            encoding,
            frame_seq: u32::from_le_bytes(buf[4..8].try_into().ok()?),
            frame_w: u16::from_le_bytes([buf[8], buf[9]]),
            frame_h: u16::from_le_bytes([buf[10], buf[11]]),
            x: u16::from_le_bytes([buf[12], buf[13]]),
            y: u16::from_le_bytes([buf[14], buf[15]]),
            w: u16::from_le_bytes([buf[16], buf[17]]),
            h: u16::from_le_bytes([buf[18], buf[19]]),
            total_len: u32::from_le_bytes(buf[20..24].try_into().ok()?),
            frag_offset: u32::from_le_bytes(buf[24..28].try_into().ok()?),
            ack_input_seq: u32::from_le_bytes(buf[28..32].try_into().ok()?),
            t_capture_ns: u64::from_le_bytes(buf[32..40].try_into().ok()?),
            t_encode_ns: u64::from_le_bytes(buf[40..48].try_into().ok()?),
        })
    }
}

/// Header for one Annex-B H.264/HEVC access unit fragment (or RS-SIMD parity shard) carried
/// inside a sealed UDP datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoHeader {
    pub flags: u8,
    pub codec: WireVideoCodec,
    /// Number of RS-SIMD parity shards accompanying this frame (`0` when FEC is disabled).
    pub parity_count: u8,
    pub frame_seq: u32,
    pub width: u16,
    pub height: u16,
    pub total_len: u32,
    /// Data packet: byte offset of this fragment inside the access unit.
    /// Parity packet (`FEC_PARITY` set): uniform even `shard_len` in bytes.
    pub frag_offset: u32,
    pub ack_input_seq: u32,
    pub t_capture_ns: u64,
    pub t_encode_ns: u64,
    /// Data packet: `0..frag_count`. Parity packet: `0..parity_count`.
    pub frag_index: u16,
    /// Total data shards for this frame (`1..=u16::MAX`).
    pub frag_count: u16,
}

impl VideoHeader {
    pub fn encode(&self, out: &mut [u8; VIDEO_HEADER_LEN]) {
        out[0] = KIND_VIDEO;
        out[1] = self.flags;
        out[2] = self.codec as u8;
        out[3] = self.parity_count;
        out[4..8].copy_from_slice(&self.frame_seq.to_le_bytes());
        out[8..10].copy_from_slice(&self.width.to_le_bytes());
        out[10..12].copy_from_slice(&self.height.to_le_bytes());
        out[12..16].copy_from_slice(&self.total_len.to_le_bytes());
        out[16..20].copy_from_slice(&self.frag_offset.to_le_bytes());
        out[20..24].copy_from_slice(&self.ack_input_seq.to_le_bytes());
        out[24..32].copy_from_slice(&self.t_capture_ns.to_le_bytes());
        out[32..40].copy_from_slice(&self.t_encode_ns.to_le_bytes());
        out[40..42].copy_from_slice(&self.frag_index.to_le_bytes());
        out[42..44].copy_from_slice(&self.frag_count.to_le_bytes());
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < VIDEO_HEADER_LEN || buf[0] != KIND_VIDEO {
            return None;
        }
        let codec = WireVideoCodec::from_u8(buf[2])?;
        Some(Self {
            flags: buf[1],
            codec,
            parity_count: buf[3],
            frame_seq: u32::from_le_bytes(buf[4..8].try_into().ok()?),
            width: u16::from_le_bytes([buf[8], buf[9]]),
            height: u16::from_le_bytes([buf[10], buf[11]]),
            total_len: u32::from_le_bytes(buf[12..16].try_into().ok()?),
            frag_offset: u32::from_le_bytes(buf[16..20].try_into().ok()?),
            ack_input_seq: u32::from_le_bytes(buf[20..24].try_into().ok()?),
            t_capture_ns: u64::from_le_bytes(buf[24..32].try_into().ok()?),
            t_encode_ns: u64::from_le_bytes(buf[32..40].try_into().ok()?),
            frag_index: u16::from_le_bytes([buf[40], buf[41]]),
            frag_count: u16::from_le_bytes([buf[42], buf[43]]),
        })
    }
}

/// Serializes an unreliable fast-path input datagram into `out`.
pub fn encode_input_datagram(seq: u32, t_input_ns: u64, action: &InputAction, out: &mut Vec<u8>) {
    out.clear();
    out.push(KIND_INPUT);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&t_input_ns.to_le_bytes());
    let _ = postcard::to_io(action, &mut *out);
}

/// Parses a fast-path input datagram.
pub fn decode_input_datagram(buf: &[u8]) -> Option<(u32, u64, InputAction)> {
    if buf.len() < 13 || buf[0] != KIND_INPUT {
        return None;
    }
    let seq = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
    let t_input_ns = u64::from_le_bytes(buf[5..13].try_into().ok()?);
    let action = postcard::from_bytes(&buf[13..]).ok()?;
    Some((seq, t_input_ns, action))
}

/// Lightweight receiver-to-host feedback datagram (missing tile/video frame requests + real-time
/// link RTT and received throughput telemetry for bidirectional adaptive bitrate control).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Feedback {
    pub last_complete_frame: u32,
    pub request_keyframe: bool,
    pub lost_packets: u16,
    /// Latest measured active-path RTT in microseconds (`0` = legacy peer / unknown).
    pub rtt_us: u32,
    /// Client's measured received media throughput in kbps over recent window (`0` = idle/unknown).
    pub recv_kbps: u32,
}

/// Legacy 8-byte wire length (accepted by all CranDesk versions).
pub const FEEDBACK_LEN: usize = 8;
/// Extended 16-byte wire length carrying `rtt_us` and `recv_kbps` (backward compatible: legacy
/// hosts read bytes `0..8`; newer hosts default `rtt_us = 0, recv_kbps = 0` for 8-byte packets).
pub const FEEDBACK_EXT_LEN: usize = 16;

impl Feedback {
    pub fn encode(&self, out: &mut [u8; FEEDBACK_LEN]) {
        out[0] = KIND_FEEDBACK;
        out[1] = u8::from(self.request_keyframe);
        out[2..4].copy_from_slice(&self.lost_packets.to_le_bytes());
        out[4..8].copy_from_slice(&self.last_complete_frame.to_le_bytes());
    }

    pub fn encode_ext(&self, out: &mut [u8; FEEDBACK_EXT_LEN]) {
        out[0] = KIND_FEEDBACK;
        out[1] = u8::from(self.request_keyframe);
        out[2..4].copy_from_slice(&self.lost_packets.to_le_bytes());
        out[4..8].copy_from_slice(&self.last_complete_frame.to_le_bytes());
        out[8..12].copy_from_slice(&self.rtt_us.to_le_bytes());
        out[12..16].copy_from_slice(&self.recv_kbps.to_le_bytes());
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < FEEDBACK_LEN || buf[0] != KIND_FEEDBACK {
            return None;
        }
        let (rtt_us, recv_kbps) = if buf.len() >= FEEDBACK_EXT_LEN {
            (
                u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
                u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
            )
        } else {
            (0, 0)
        };
        Some(Self {
            request_keyframe: buf[1] != 0,
            lost_packets: u16::from_le_bytes([buf[2], buf[3]]),
            last_complete_frame: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            rtt_us,
            recv_kbps,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_ext_roundtrips_and_decodes_legacy_8_byte_packets() {
        let fb = Feedback {
            last_complete_frame: 4242,
            request_keyframe: true,
            lost_packets: 7,
            rtt_us: 18_450,
            recv_kbps: 12_340,
        };
        let mut ext = [0u8; FEEDBACK_EXT_LEN];
        fb.encode_ext(&mut ext);
        assert_eq!(Feedback::decode(&ext), Some(fb));

        let mut legacy = [0u8; FEEDBACK_LEN];
        fb.encode(&mut legacy);
        assert_eq!(
            Feedback::decode(&legacy),
            Some(Feedback {
                last_complete_frame: 4242,
                request_keyframe: true,
                lost_packets: 7,
                rtt_us: 0,
                recv_kbps: 0,
            })
        );
    }

    #[test]
    fn region_tag_cycles_1_through_7_and_preserves_video_flags() {
        let mut tag = 1u8;
        let mut seen = Vec::new();
        for _ in 0..14 {
            seen.push(tag);
            tag = video_flags::next_region_tag(tag);
        }
        assert_eq!(seen, vec![1, 2, 3, 4, 5, 6, 7, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(video_flags::next_region_tag(0), 1);

        let lower = video_flags::KEYFRAME
            | video_flags::CURSOR_BAKED
            | video_flags::LTR_FRAME
            | video_flags::LTR_REFRESH
            | video_flags::FEC_PARITY;
        for t in 0u8..=7 {
            let flags = lower | video_flags::pack_region_tag(t);
            assert_eq!(video_flags::unpack_region_tag(flags), t);
            assert_eq!(flags & !video_flags::REGION_TAG_MASK, lower);
        }
    }
}
