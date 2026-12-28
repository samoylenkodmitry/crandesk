//! Reed-Solomon SIMD forward error correction (via `cranvr_proto::fec`) for CranDesk's UDP
//! video stream: zero-RTT recovery of multi-packet Wi-Fi IDR and P-frame losses without waiting
//! for an IDR round-trip.

use crandesk_proto::wire::{VideoHeader, video_flags};
use cranvr_proto::fec::{Fec, ParityController, parity_for};
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

const MAX_VIDEO_AU_LEN: usize = 16 * 1024 * 1024;
/// Baseline proactive parity share on multi-packet non-loopback IDRs (~12%, max 96 shards).
/// Protects large 4K / 4:4:4 Wi-Fi keyframes from burst packet drops in 0 RTT.
const IDR_BASE_PARITY_SHARE: f32 = 0.12;
const IDR_BASE_PARITY_CAP: usize = 96;
/// Light proactive parity for large non-IDR Wi-Fi P-frames (>= 32 packets / ~44 KB, e.g. window
/// drags or progressive stillness refinement P-frames) so bursty Wi-Fi drops recover in 0 RTT.
const LARGE_PFRAME_MIN_SHARDS: usize = 32;
const LARGE_PFRAME_PARITY_SHARE: f32 = 0.10;
const LARGE_PFRAME_PARITY_CAP: usize = 40;

/// Summary of incomplete frames retired during reassembler pruning.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneStats {
    /// Number of incomplete frames discarded.
    pub frames: usize,
    /// Total missing data packets across all discarded frames (for honest host FEC feedback).
    pub missing_packets: usize,
}

/// Selects how many RS-SIMD parity shards to attach to a video frame of `data_count` fragments.
/// Loopback links and single-packet frames always use `0` parity (zero overhead).
pub fn choose_video_parity_count(
    peer_ip: IpAddr,
    data_count: usize,
    is_key: bool,
    controller: &ParityController,
) -> u8 {
    choose_video_parity_count_with_streak(peer_ip, data_count, is_key, controller, 0)
}

/// Like [`choose_video_parity_count`], escalating proactive IDR parity when `idr_loss_streak`
/// indicates consecutive recovery keyframes were dropped over congested Wi-Fi.
pub fn choose_video_parity_count_with_streak(
    peer_ip: IpAddr,
    data_count: usize,
    is_key: bool,
    controller: &ParityController,
    idr_loss_streak: u8,
) -> u8 {
    if peer_ip.is_loopback() || data_count < 2 {
        return 0;
    }
    let dynamic = controller.parity_count(data_count);
    let proactive_floor = if is_key && data_count >= 4 {
        let (share, cap) = match idr_loss_streak {
            0 => (IDR_BASE_PARITY_SHARE, IDR_BASE_PARITY_CAP),
            1 => (0.22, 144),
            _ => (0.32, 192),
        };
        parity_for(data_count, share).min(cap)
    } else if !is_key && data_count >= LARGE_PFRAME_MIN_SHARDS {
        parity_for(data_count, LARGE_PFRAME_PARITY_SHARE).min(LARGE_PFRAME_PARITY_CAP)
    } else {
        0
    };
    let mut parity = dynamic
        .max(proactive_floor)
        .min(u8::MAX as usize)
        .min(data_count);
    while parity > 0 && parity_for(data_count, parity as f32 / data_count as f32) == 0 {
        parity -= 1;
    }
    parity as u8
}

/// Encodes `parity_count` Reed-Solomon SIMD parity shards of even length `shard_len` for `au`,
/// invoking `emit(parity_index, shard_bytes)` for each generated shard.
///
/// The final tail fragment of `au` is zero-padded in `pad_buf` (reused across frames, zero hot-path
/// allocation once warmed) so data packets stay unpadded on the wire.
pub fn encode_video_parity_shards(
    fec: &mut Fec,
    au: &[u8],
    shard_len: usize,
    parity_count: usize,
    pad_buf: &mut Vec<u8>,
    mut emit: impl FnMut(u16, &[u8]),
) -> Result<(), cranvr_proto::Error> {
    if parity_count == 0 || au.is_empty() || shard_len < 2 || !shard_len.is_multiple_of(2) {
        return Ok(());
    }
    let data_count = au.len().div_ceil(shard_len);
    if data_count < 2 {
        return Ok(());
    }
    let enc = fec.encoder(data_count, parity_count, shard_len)?;
    for idx in 0..data_count {
        let off = idx * shard_len;
        let end = (off + shard_len).min(au.len());
        let len = end - off;
        let res = if len == shard_len {
            enc.add_original_shard(&au[off..end])
        } else {
            pad_buf.clear();
            pad_buf.extend_from_slice(&au[off..end]);
            pad_buf.resize(shard_len, 0);
            enc.add_original_shard(&pad_buf[..shard_len])
        };
        if res.is_err() {
            return Err(cranvr_proto::Error::Malformed("FEC original shard"));
        }
    }
    let encoded = enc
        .encode()
        .map_err(|_| cranvr_proto::Error::Malformed("FEC encode"))?;
    for (p_idx, shard) in encoded.recovery_iter().enumerate() {
        emit(p_idx as u16, shard);
    }
    Ok(())
}

/// One reassembled video access unit returned by [`FecVideoReassembler`].
#[derive(Debug)]
pub struct CompletedVideo {
    pub au: Vec<u8>,
    /// Number of lost data packets reconstructed via RS-SIMD FEC (`0` when all data arrived intact).
    pub recovered_shards: u16,
}

/// Fixed-size O(1) ring tracking recently completed frame sequence numbers so trailing FEC parity
/// packets arriving after data completion never create phantom incomplete frames.
#[derive(Default)]
struct CompletedWindow {
    max_seq: Option<u32>,
    mask: u64,
}

impl CompletedWindow {
    fn contains(&self, seq: u32) -> bool {
        let Some(max) = self.max_seq else {
            return false;
        };
        let behind = max.wrapping_sub(seq);
        if behind < 64 {
            (self.mask & (1u64 << behind)) != 0
        } else {
            behind < 10_000
        }
    }

    fn insert(&mut self, seq: u32) {
        match self.max_seq {
            None => {
                self.max_seq = Some(seq);
                self.mask = 1;
            }
            Some(max) => {
                let ahead = seq.wrapping_sub(max);
                if ahead == 0 {
                    self.mask |= 1;
                } else if ahead < 10_000 {
                    self.mask = if ahead >= 64 {
                        1
                    } else {
                        (self.mask << ahead) | 1
                    };
                    self.max_seq = Some(seq);
                } else {
                    let behind = max.wrapping_sub(seq);
                    if behind < 64 {
                        self.mask |= 1u64 << behind;
                    }
                }
            }
        }
    }
}

struct PartialFrame {
    buf: Vec<u8>,
    data_seen: Vec<u64>,
    data_received: u16,
    data_count: u16,
    parity_count: u8,
    shard_len: usize,
    is_key: bool,
    parity_seen: Vec<u64>,
    parity_shards: Vec<(u16, Vec<u8>)>,
    created: Instant,
    last_activity: Instant,
}

impl PartialFrame {
    fn new(
        total_len: usize,
        data_count: u16,
        parity_count: u8,
        shard_len: usize,
        is_key: bool,
    ) -> Self {
        let data_words = (data_count as usize).div_ceil(64).max(1);
        let parity_words = (parity_count as usize).div_ceil(64);
        let now = Instant::now();
        Self {
            buf: vec![0u8; total_len],
            data_seen: vec![0u64; data_words],
            data_received: 0,
            data_count,
            parity_count,
            shard_len,
            is_key,
            parity_seen: vec![0u64; parity_words],
            parity_shards: Vec::new(),
            created: now,
            last_activity: now,
        }
    }

    fn has_data(&self, idx: usize) -> bool {
        let word = idx >> 6;
        let bit = 1u64 << (idx & 63);
        word < self.data_seen.len() && (self.data_seen[word] & bit) != 0
    }

    fn insert_data(&mut self, idx: u16, off: usize, data: &[u8]) {
        let i = idx as usize;
        if i >= self.data_count as usize || self.has_data(i) {
            return;
        }
        if let Some(end) = off.checked_add(data.len())
            && end <= self.buf.len()
        {
            self.buf[off..end].copy_from_slice(data);
            self.data_seen[i >> 6] |= 1u64 << (i & 63);
            self.data_received += 1;
            self.last_activity = Instant::now();
        }
    }

    fn insert_parity(&mut self, p_idx: u16, data: &[u8]) {
        let i = p_idx as usize;
        if i >= self.parity_count as usize || data.len() != self.shard_len {
            return;
        }
        let word = i >> 6;
        let bit = 1u64 << (i & 63);
        if word >= self.parity_seen.len() || (self.parity_seen[word] & bit) != 0 {
            return;
        }
        self.parity_seen[word] |= bit;
        self.parity_shards.push((p_idx, data.to_vec()));
        self.last_activity = Instant::now();
    }

    fn can_fec_recover(&self) -> bool {
        self.parity_count > 0
            && self.data_received < self.data_count
            && (self.data_received as usize) + self.parity_shards.len() >= self.data_count as usize
            && self.shard_len >= 2
            && self.shard_len.is_multiple_of(2)
    }
}

/// Reassembles fragmented UDP video frames and performs 0-RTT Reed-Solomon SIMD reconstruction
/// whenever lost data fragments are covered by accompanying parity shards.
#[derive(Default)]
pub struct FecVideoReassembler {
    partials: HashMap<u32, PartialFrame>,
    completed: CompletedWindow,
    fec: Fec,
    pad_buf: Vec<u8>,
}

impl FecVideoReassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of currently incomplete frames held in reassembly.
    pub fn pending_len(&self) -> usize {
        self.partials.len()
    }

    /// Returns `true` when at least one in-progress keyframe has received a packet within
    /// `active_window`, letting the caller avoid requesting a duplicate colliding IDR mid-flight.
    pub fn has_active_keyframe(&self, active_window: Duration) -> bool {
        self.partials
            .values()
            .any(|p| p.is_key && p.last_activity.elapsed() < active_window)
    }

    /// Feeds one decoded `VideoHeader` and its fragment/parity payload bytes.
    /// Returns `Some(CompletedVideo)` as soon as the access unit is intact or RS-FEC reconstructed.
    pub fn push(&mut self, hdr: &VideoHeader, payload: &[u8]) -> Option<CompletedVideo> {
        let total_len = hdr.total_len as usize;
        if hdr.frag_count == 0 || total_len == 0 || total_len > MAX_VIDEO_AU_LEN {
            return None;
        }
        let is_parity = (hdr.flags & video_flags::FEC_PARITY) != 0;
        if is_parity {
            if hdr.parity_count == 0 || (hdr.frag_index as usize) >= hdr.parity_count as usize {
                return None;
            }
        } else if (hdr.frag_index as usize) >= hdr.frag_count as usize {
            return None;
        }

        // Ignore duplicate packets and trailing parity shards for already completed frames.
        if self.completed.contains(hdr.frame_seq) {
            return None;
        }

        // Fast path: single-packet frame (zero HashMap lookup, zero FEC overhead).
        if !is_parity
            && hdr.frag_count == 1
            && hdr.frag_offset == 0
            && payload.len() == total_len
        {
            self.partials.remove(&hdr.frame_seq);
            self.completed.insert(hdr.frame_seq);
            if (hdr.flags & video_flags::KEYFRAME) != 0 {
                self.drop_older_partials(hdr.frame_seq);
            }
            return Some(CompletedVideo {
                au: payload.to_vec(),
                recovered_shards: 0,
            });
        }

        let shard_len = infer_shard_len(hdr, payload.len(), is_parity)?;
        let is_key = (hdr.flags & video_flags::KEYFRAME) != 0;
        let entry = self.partials.entry(hdr.frame_seq).or_insert_with(|| {
            PartialFrame::new(
                total_len,
                hdr.frag_count,
                hdr.parity_count,
                shard_len,
                is_key,
            )
        });
        entry.is_key |= is_key;
        if entry.buf.len() != total_len
            || entry.data_count != hdr.frag_count
            || entry.parity_count != hdr.parity_count
        {
            return None;
        }
        if is_parity {
            entry.insert_parity(hdr.frag_index, payload);
        } else {
            entry.insert_data(hdr.frag_index, hdr.frag_offset as usize, payload);
        }

        if entry.data_received == entry.data_count {
            let partial = self.partials.remove(&hdr.frame_seq)?;
            self.completed.insert(hdr.frame_seq);
            if partial.is_key {
                self.drop_older_partials(hdr.frame_seq);
            }
            return Some(CompletedVideo {
                au: partial.buf,
                recovered_shards: 0,
            });
        }

        if entry.can_fec_recover() {
            let mut partial = self.partials.remove(&hdr.frame_seq)?;
            if reconstruct_frame(&mut self.fec, &mut self.pad_buf, &mut partial) {
                let recovered = partial.data_count - partial.data_received;
                self.completed.insert(hdr.frame_seq);
                if partial.is_key {
                    self.drop_older_partials(hdr.frame_seq);
                }
                return Some(CompletedVideo {
                    au: partial.buf,
                    recovered_shards: recovered,
                });
            }
            // Should never happen for valid shards, but keep partial intact if decode errored.
            self.partials.insert(hdr.frame_seq, partial);
        }

        None
    }

    fn drop_older_partials(&mut self, key_seq: u32) {
        self.partials.retain(|&seq, _| {
            let behind = key_seq.wrapping_sub(seq);
            behind == 0 || behind >= 10_000
        });
    }

    /// Drops incomplete frames more than `max_behind` sequence numbers behind `max_seq`
    /// (wrapping-safe) and returns how many frames were lost.
    ///
    /// Multi-packet keyframes get extra slack (`max_behind.max(6)`) so smaller subsequent
    /// P-frames overtaking trailing RS-SIMD parity shards over Wi-Fi do not discard an
    /// in-progress IDR right before FEC reconstruction finishes.
    pub fn prune_older_than_seq(&mut self, max_seq: u32, max_behind: u32) -> usize {
        self.prune_older_than_seq_detailed(max_seq, max_behind)
            .frames
    }

    /// Like [`Self::prune_older_than_seq`], also summing missing data packets across all retired
    /// incomplete frames so the receiver reports accurate packet-loss feedback to the host.
    pub fn prune_older_than_seq_detailed(&mut self, max_seq: u32, max_behind: u32) -> PruneStats {
        let mut stats = PruneStats::default();
        self.partials.retain(|&seq, p| {
            let behind = max_seq.wrapping_sub(seq);
            let limit = if p.is_key {
                if p.last_activity.elapsed() < Duration::from_millis(80) {
                    max_behind.max(16)
                } else {
                    max_behind.max(6)
                }
            } else {
                max_behind
            };
            let keep = behind <= limit || behind >= 10_000;
            if !keep {
                stats.frames += 1;
                stats.missing_packets += (p.data_count as usize)
                    .saturating_sub(p.data_received as usize)
                    .max(1);
            }
            keep
        });
        stats
    }

    /// Drops incomplete frames that have been idle (no new shards received) for at least
    /// `max_age`, or exceeded a generous total-flight ceiling, and returns how many expired.
    pub fn prune_expired(&mut self, max_age: Duration) -> usize {
        self.prune_expired_detailed(max_age).frames
    }

    /// Like [`Self::prune_expired`], also summing missing data packets across expired frames.
    ///
    /// Measuring idle time (`last_activity`) instead of only `created` ensures a paced 500+ packet
    /// 4:4:4 Wi-Fi IDR that is actively streaming shards every millisecond is NEVER discarded
    /// mid-reception before its trailing packets and RS-SIMD parity shards arrive.
    pub fn prune_expired_detailed(&mut self, max_age: Duration) -> PruneStats {
        self.prune_expired_detailed_at(max_age, Instant::now())
    }

    fn prune_expired_detailed_at(&mut self, max_age: Duration, now: Instant) -> PruneStats {
        let mut stats = PruneStats::default();
        self.partials.retain(|_, p| {
            let max_total = if p.is_key {
                max_age.saturating_mul(12)
            } else {
                max_age.saturating_mul(5)
            };
            let keep = now.saturating_duration_since(p.last_activity) < max_age
                && now.saturating_duration_since(p.created) < max_total;
            if !keep {
                stats.frames += 1;
                stats.missing_packets += (p.data_count as usize)
                    .saturating_sub(p.data_received as usize)
                    .max(1);
            }
            keep
        });
        stats
    }
}

fn infer_shard_len(hdr: &VideoHeader, payload_len: usize, is_parity: bool) -> Option<usize> {
    let data_count = hdr.frag_count as usize;
    let total_len = hdr.total_len as usize;
    let shard_len = if is_parity {
        let sl = hdr.frag_offset as usize;
        if sl != payload_len {
            return None;
        }
        sl
    } else if hdr.frag_index == 0 {
        payload_len
    } else {
        let off = hdr.frag_offset as usize;
        let idx = hdr.frag_index as usize;
        if !off.is_multiple_of(idx) {
            return None;
        }
        off / idx
    };
    if shard_len == 0 {
        return None;
    }
    if hdr.parity_count > 0 && (shard_len < 2 || !shard_len.is_multiple_of(2)) {
        return None;
    }
    if data_count > 1 {
        let min_total = (data_count - 1).checked_mul(shard_len)?;
        let max_total = data_count.checked_mul(shard_len)?;
        if total_len <= min_total || total_len > max_total {
            return None;
        }
    }
    Some(shard_len)
}

fn reconstruct_frame(fec: &mut Fec, pad_buf: &mut Vec<u8>, partial: &mut PartialFrame) -> bool {
    let data_count = partial.data_count as usize;
    let parity_count = partial.parity_count as usize;
    let shard_len = partial.shard_len;
    let total_len = partial.buf.len();

    let Ok(dec) = fec.decoder(data_count, parity_count, shard_len) else {
        return false;
    };
    for idx in 0..data_count {
        if !partial.has_data(idx) {
            continue;
        }
        let off = idx * shard_len;
        let end = (off + shard_len).min(total_len);
        let len = end - off;
        let res = if len == shard_len {
            dec.add_original_shard(idx, &partial.buf[off..end])
        } else {
            pad_buf.clear();
            pad_buf.extend_from_slice(&partial.buf[off..end]);
            pad_buf.resize(shard_len, 0);
            dec.add_original_shard(idx, &pad_buf[..shard_len])
        };
        if res.is_err() {
            return false;
        }
    }
    for (p_idx, p_data) in &partial.parity_shards {
        if dec.add_recovery_shard(*p_idx as usize, p_data).is_err() {
            return false;
        }
    }
    let Ok(restored) = dec.decode() else {
        return false;
    };
    for (missing_idx, shard) in restored.restored_original_iter() {
        let off = missing_idx * shard_len;
        let end = (off + shard_len).min(total_len);
        if off < end {
            partial.buf[off..end].copy_from_slice(&shard[..end - off]);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crandesk_proto::message::WireVideoCodec;
    use std::net::{IpAddr, Ipv4Addr};

    fn make_packets(
        fec: &mut Fec,
        seq: u32,
        au: &[u8],
        shard_len: usize,
        parity_count: u8,
    ) -> Vec<(VideoHeader, Vec<u8>)> {
        let data_count = au.len().div_ceil(shard_len);
        let mut out = Vec::with_capacity(data_count + parity_count as usize);
        for idx in 0..data_count {
            let off = idx * shard_len;
            let end = (off + shard_len).min(au.len());
            out.push((
                VideoHeader {
                    flags: video_flags::KEYFRAME,
                    codec: WireVideoCodec::Hevc,
                    parity_count,
                    frame_seq: seq,
                    width: 3840,
                    height: 2160,
                    total_len: au.len() as u32,
                    frag_offset: off as u32,
                    ack_input_seq: 1,
                    t_capture_ns: 100,
                    t_encode_ns: 200,
                    frag_index: idx as u16,
                    frag_count: data_count as u16,
                },
                au[off..end].to_vec(),
            ));
        }
        let mut pad = Vec::new();
        encode_video_parity_shards(fec, au, shard_len, parity_count as usize, &mut pad, |p_idx, shard| {
            out.push((
                VideoHeader {
                    flags: video_flags::KEYFRAME | video_flags::FEC_PARITY,
                    codec: WireVideoCodec::Hevc,
                    parity_count,
                    frame_seq: seq,
                    width: 3840,
                    height: 2160,
                    total_len: au.len() as u32,
                    frag_offset: shard_len as u32,
                    ack_input_seq: 1,
                    t_capture_ns: 100,
                    t_encode_ns: 200,
                    frag_index: p_idx,
                    frag_count: data_count as u16,
                },
                shard.to_vec(),
            ));
        })
        .expect("fec encode");
        out
    }

    #[test]
    fn rs_simd_fec_recovers_ten_percent_idr_loss_including_first_and_tail_shards_in_zero_rtt() {
        let mut enc_fec = Fec::new();
        let mut asm = FecVideoReassembler::new();

        // 100-packet IDR with an uneven tail fragment (1316 * 99 + 517 = 130,801 bytes).
        let shard_len = 1316;
        let au: Vec<u8> = (0..(99 * shard_len + 517))
            .map(|i| ((i * 73 + 19) & 0xff) as u8)
            .collect();
        let parity_count = 12u8;
        let packets = make_packets(&mut enc_fec, 42, &au, shard_len, parity_count);
        assert_eq!(packets.len(), 112);

        // Drop 10 data packets including packet 0 AND final shorter tail packet 99!
        let dropped: [usize; 10] = [0, 7, 13, 29, 44, 58, 63, 77, 88, 99];
        let mut completed = None;
        for (i, (hdr, payload)) in packets.iter().enumerate() {
            if dropped.contains(&i) {
                continue;
            }
            if let Some(res) = asm.push(hdr, payload) {
                assert!(completed.is_none(), "frame must complete exactly once");
                completed = Some(res);
            }
        }
        let res = completed.expect("RS-SIMD FEC must recover 10 dropped data shards with 12 parity shards");
        assert_eq!(res.recovered_shards, 10);
        assert_eq!(res.au, au, "recovered IDR must be bit-exact");
        // Trailing remaining parity packets (110, 111) were already pushed after completion and
        // MUST NOT have left a phantom incomplete entry in the reassembler!
        assert_eq!(asm.pending_len(), 0);
    }

    #[test]
    fn trailing_parity_after_clean_completion_never_creates_ghost_loss() {
        let mut enc_fec = Fec::new();
        let mut asm = FecVideoReassembler::new();
        let shard_len = 1316;
        let au: Vec<u8> = (0..10_000).map(|i| (i & 0xff) as u8).collect();
        let packets = make_packets(&mut enc_fec, 100, &au, shard_len, 4);

        let mut completed = None;
        for (hdr, payload) in &packets {
            if let Some(res) = asm.push(hdr, payload) {
                assert!(completed.is_none());
                completed = Some(res);
            }
        }
        let res = completed.expect("clean frame completes");
        assert_eq!(res.recovered_shards, 0);
        assert_eq!(res.au, au);
        assert_eq!(asm.pending_len(), 0);
        assert_eq!(asm.prune_older_than_seq(105, 2), 0);
    }

    #[test]
    fn burst_loss_past_parity_never_emits_corrupt_frame_and_recovers_after_wraparound() {
        let mut enc_fec = Fec::new();
        let mut asm = FecVideoReassembler::new();
        let shard_len = 1316;
        let au1: Vec<u8> = (0..20_000).map(|i| ((i * 11) & 0xff) as u8).collect();
        let packets1 = make_packets(&mut enc_fec, u32::MAX, &au1, shard_len, 2);

        // Drop 3 data packets with only 2 parity shards -> cannot recover, must never emit corrupt AU.
        for (i, (hdr, payload)) in packets1.iter().enumerate() {
            if matches!(i, 0 | 1 | 2) {
                continue;
            }
            assert!(asm.push(hdr, payload).is_none());
        }
        assert_eq!(asm.pending_len(), 1);

        // Next frames wrap across u32::MAX -> 0 -> 1 -> 2; completing newer keyframe 2 also
        // retires obsolete older incomplete frames immediately.
        let au2: Vec<u8> = (0..12_000).map(|i| ((i * 37) & 0xff) as u8).collect();
        let packets2 = make_packets(&mut enc_fec, 2, &au2, shard_len, 2);
        let mut got = None;
        for (i, (hdr, payload)) in packets2.iter().enumerate() {
            if i == 0 || i == 5 {
                continue;
            }
            if let Some(res) = asm.push(hdr, payload) {
                got = Some(res);
            }
        }
        let res = got.expect("frame 2 recovers 2 dropped shards");
        assert_eq!(res.recovered_shards, 2);
        assert_eq!(res.au, au2);
        assert_eq!(asm.pending_len(), 0);
    }

    #[test]
    fn in_progress_idr_survives_overtaking_pframes_until_fec_parity_arrives() {
        let mut enc_fec = Fec::new();
        let mut asm = FecVideoReassembler::new();
        let shard_len = 1316;
        let idr_au: Vec<u8> = (0..64_000).map(|i| ((i * 23 + 7) & 0xff) as u8).collect();
        let idr_pkts = make_packets(&mut enc_fec, 10, &idr_au, shard_len, 4);
        let data_count = idr_au.len().div_ceil(shard_len);

        // Deliver all IDR data shards except #0 and #3 (still waiting on trailing parity shards).
        for (i, (hdr, payload)) in idr_pkts[..data_count].iter().enumerate() {
            if i == 0 || i == 3 {
                continue;
            }
            assert!(asm.push(hdr, payload).is_none());
        }
        assert_eq!(asm.pending_len(), 1);

        // 3 tiny subsequent P-frames (seq 11, 12, 13) overtake the IDR's parity shards over Wi-Fi.
        // Pruning with max_behind = 2 MUST keep the in-progress IDR alive!
        assert_eq!(asm.prune_older_than_seq(13, 2), 0);
        assert_eq!(asm.pending_len(), 1);

        // Trailing IDR parity shards arrive and reconstruct the IDR in 0 RTT.
        let mut recovered = None;
        for (hdr, payload) in &idr_pkts[data_count..] {
            if let Some(res) = asm.push(hdr, payload) {
                recovered = Some(res);
            }
        }
        let res = recovered.expect("IDR must survive 3 overtaking P-frames and finish RS-FEC");
        assert_eq!(res.recovered_shards, 2);
        assert_eq!(res.au, idr_au);
    }

    #[test]
    fn loopback_and_small_pframes_stay_zero_parity_while_wifi_idrs_escalate_on_streak() {
        let ctrl = ParityController::new(0.0, 0.30);
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let lan = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));

        assert_eq!(choose_video_parity_count(loopback, 100, true, &ctrl), 0);
        assert_eq!(choose_video_parity_count(lan, 1, true, &ctrl), 0);
        assert_eq!(choose_video_parity_count(lan, 10, false, &ctrl), 0);
        assert_eq!(choose_video_parity_count(lan, 64, false, &ctrl), 7);
        assert_eq!(choose_video_parity_count(lan, 100, true, &ctrl), 12);
        assert_eq!(choose_video_parity_count(lan, 600, true, &ctrl), 72);
        assert_eq!(choose_video_parity_count(lan, 900, true, &ctrl), 96);
        assert_eq!(
            choose_video_parity_count_with_streak(lan, 500, true, &ctrl, 1),
            110
        );
        assert_eq!(
            choose_video_parity_count_with_streak(lan, 500, true, &ctrl, 2),
            160
        );
    }

    #[test]
    fn prune_detailed_reports_missing_packet_count() {
        let mut enc_fec = Fec::new();
        let mut asm = FecVideoReassembler::new();
        let shard_len = 1316;
        let au: Vec<u8> = (0..(20 * shard_len)).map(|i| (i & 0xff) as u8).collect();
        let packets = make_packets(&mut enc_fec, 1, &au, shard_len, 2);
        // Deliver only 13 of 20 data shards (7 missing).
        for (hdr, payload) in &packets[..13] {
            assert!(asm.push(hdr, payload).is_none());
        }
        assert!(asm.has_active_keyframe(Duration::from_millis(80)));
        // Active IDR survives 10 overtaking P-frames (within 16-frame active slack), then
        // retires with exact missing packet tally once >16 frames behind.
        assert_eq!(asm.prune_older_than_seq_detailed(11, 2).frames, 0);
        let stats = asm.prune_older_than_seq_detailed(20, 2);
        assert_eq!(stats.frames, 1);
        assert_eq!(stats.missing_packets, 7);
    }

    #[test]
    fn actively_streaming_idr_survives_past_single_idle_window_then_completes() {
        let mut enc_fec = Fec::new();
        let mut asm = FecVideoReassembler::new();
        let shard_len = 1316;
        let au: Vec<u8> = (0..(12 * shard_len)).map(|i| ((i * 5) & 0xff) as u8).collect();
        let packets = make_packets(&mut enc_fec, 7, &au, shard_len, 2);

        // Push first half, then advance virtual time 200 ms past `created` while `last_activity`
        // was refreshed at +180 ms: prune_expired(150ms) MUST NOT murder the live IDR!
        for (hdr, payload) in &packets[..6] {
            assert!(asm.push(hdr, payload).is_none());
        }
        let t0 = asm.partials.get(&7).unwrap().created;
        assert!(asm.push(&packets[6].0, &packets[6].1).is_none());
        asm.partials.get_mut(&7).unwrap().last_activity = t0 + Duration::from_millis(180);
        assert_eq!(
            asm.prune_expired_detailed_at(
                Duration::from_millis(150),
                t0 + Duration::from_millis(200),
            )
            .frames,
            0
        );
        assert_eq!(asm.pending_len(), 1);

        // Remaining shards arrive and complete the IDR cleanly.
        let mut done = None;
        for (hdr, payload) in &packets[7..12] {
            if let Some(res) = asm.push(hdr, payload) {
                done = Some(res);
            }
        }
        assert_eq!(done.expect("active IDR completes cleanly").au, au);

        // Conversely, a stalled IDR with zero new shards expires once silent >= max_age.
        let packets2 = make_packets(&mut enc_fec, 8, &au, shard_len, 2);
        assert!(asm.push(&packets2[0].0, &packets2[0].1).is_none());
        let t1 = asm.partials.get(&8).unwrap().created;
        let exp = asm.prune_expired_detailed_at(
            Duration::from_millis(150),
            t1 + Duration::from_millis(180),
        );
        assert_eq!(exp.frames, 1);
        assert_eq!(exp.missing_packets, 11);
    }
}
