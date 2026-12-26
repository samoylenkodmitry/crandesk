//! Multi-path candidate scorer that races LAN, Thunderbolt, Wi-Fi, and Tailscale direct routes
//! and pins traffic to the lowest-RTT reachable path with hysteresis to prevent flapping.

use crandesk_proto::message::{CandidateAddr, PathKind};
use std::collections::HashMap;
use std::net::SocketAddr;

/// Minimum RTT improvement (microseconds) before switching away from an active healthy path.
const SWITCH_MARGIN_US: u64 = 1_000;
/// Consider a candidate stale after this many nanoseconds without an ack.
const STALE_AFTER_NS: u64 = 5_000_000_000;

/// One RTT probe observation for a candidate address.
#[derive(Clone, Copy, Debug)]
pub struct PathSample {
    pub addr: SocketAddr,
    pub kind: PathKind,
    pub rtt_ns: u64,
    pub observed_ns: u64,
}

/// Active best direct route chosen by [`PathSelector`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectedPath {
    pub addr: SocketAddr,
    pub kind: PathKind,
    pub srtt_ns: u64,
    pub min_rtt_ns: u64,
}

struct Entry {
    kind: PathKind,
    srtt_ns: u64,
    min_rtt_ns: u64,
    last_seen_ns: u64,
    samples: u32,
}

/// Tracks all candidate peer addresses and chooses the fastest direct path.
#[derive(Default)]
pub struct PathSelector {
    entries: HashMap<SocketAddr, Entry>,
    active: Option<SocketAddr>,
}

impl PathSelector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers candidates reported by discovery or handshake.
    pub fn add_candidates(&mut self, candidates: &[CandidateAddr]) {
        for c in candidates {
            let addr = SocketAddr::new(c.ip, c.port);
            self.entries.entry(addr).or_insert(Entry {
                kind: c.kind,
                srtt_ns: u64::MAX / 4,
                min_rtt_ns: u64::MAX / 4,
                last_seen_ns: 0,
                samples: 0,
            });
        }
    }

    /// Lists all candidate addresses to probe.
    pub fn candidates(&self) -> Vec<(SocketAddr, PathKind)> {
        self.entries.iter().map(|(&a, e)| (a, e.kind)).collect()
    }

    /// Records a probe response and recomputes the best path.
    /// Returns `Some(SelectedPath)` when the chosen active route changed.
    pub fn record(&mut self, sample: PathSample) -> Option<SelectedPath> {
        let entry = self.entries.entry(sample.addr).or_insert(Entry {
            kind: sample.kind,
            srtt_ns: sample.rtt_ns,
            min_rtt_ns: sample.rtt_ns,
            last_seen_ns: sample.observed_ns,
            samples: 0,
        });
        entry.kind = sample.kind;
        entry.last_seen_ns = sample.observed_ns;
        if entry.samples == 0 {
            entry.srtt_ns = sample.rtt_ns;
            entry.min_rtt_ns = sample.rtt_ns;
        } else {
            // Fast-reacting EWMA (favoring recent lower latency while smoothing Wi-Fi spikes).
            entry.srtt_ns = (entry.srtt_ns * 3 + sample.rtt_ns) / 4;
            entry.min_rtt_ns = entry.min_rtt_ns.min(sample.rtt_ns);
        }
        entry.samples += 1;

        let best = self.pick_best(sample.observed_ns)?;
        let prev = self.active;
        if prev != Some(best.addr) {
            self.active = Some(best.addr);
            return Some(best);
        }
        None
    }

    /// Returns the currently selected path if any reachable route exists.
    pub fn active(&self) -> Option<SelectedPath> {
        let addr = self.active?;
        let e = self.entries.get(&addr)?;
        if e.samples == 0 {
            return None;
        }
        Some(SelectedPath {
            addr,
            kind: e.kind,
            srtt_ns: e.srtt_ns,
            min_rtt_ns: e.min_rtt_ns,
        })
    }

    fn pick_best(&self, now_ns: u64) -> Option<SelectedPath> {
        let current_score = self.active.and_then(|addr| {
            let e = self.entries.get(&addr)?;
            if e.samples == 0 || now_ns.saturating_sub(e.last_seen_ns) > STALE_AFTER_NS {
                return None;
            }
            Some((addr, score(e)))
        });

        let mut best: Option<(SocketAddr, &Entry, u64)> = None;
        for (&addr, e) in &self.entries {
            if e.samples == 0 || now_ns.saturating_sub(e.last_seen_ns) > STALE_AFTER_NS {
                continue;
            }
            let s = score(e);
            if best.is_none_or(|(_, _, bs)| s < bs) {
                best = Some((addr, e, s));
            }
        }
        let (best_addr, best_entry, best_score) = best?;

        if let Some((cur_addr, cur_score)) = current_score
            && cur_addr != best_addr
            && cur_score.saturating_sub(best_score) < SWITCH_MARGIN_US * 1_000
            && let Some(cur_entry) = self.entries.get(&cur_addr)
        {
            return Some(SelectedPath {
                addr: cur_addr,
                kind: cur_entry.kind,
                srtt_ns: cur_entry.srtt_ns,
                min_rtt_ns: cur_entry.min_rtt_ns,
            });
        }

        Some(SelectedPath {
            addr: best_addr,
            kind: best_entry.kind,
            srtt_ns: best_entry.srtt_ns,
            min_rtt_ns: best_entry.min_rtt_ns,
        })
    }
}

/// Scores lower = better: prefer direct physical links (Thunderbolt / LAN / Wi-Fi) over
/// WireGuard/Tailscale overlays so normal Wi-Fi jitter never flaps a LAN session onto Tailscale
/// (which adds WireGuard overhead and a smaller MTU), while still failing over cleanly if the
/// local route becomes unreachable or significantly degraded.
fn score(e: &Entry) -> u64 {
    let bias = match e.kind {
        PathKind::Thunderbolt => 0,
        PathKind::Lan => 200_000,
        PathKind::Wifi => 400_000,
        PathKind::Tailscale => 25_000_000,
        PathKind::Other => 26_000_000,
    };
    e.srtt_ns.saturating_add(bias)
}
