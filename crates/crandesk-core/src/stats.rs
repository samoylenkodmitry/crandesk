//! Rolling stage-by-stage latency histogram (`p50`/`p95`/`p99`) for verifying `<5 ms` targets.

use serde::{Deserialize, Serialize};

const RING: usize = 256;

/// Summary snapshot published to the HUD and benchmark CLI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LatencySnapshot {
    pub rtt_ms: f32,
    pub encode_ms: f32,
    pub wire_ms: f32,
    pub decode_ms: f32,
    pub total_e2e_ms: f32,
    pub p95_e2e_ms: f32,
    pub p99_e2e_ms: f32,
    pub fps: f32,
    pub mbps: f32,
    pub samples: u64,
}

/// Fixed-memory ring buffer tracking stage timings in microseconds.
pub struct LatencyHistogram {
    rtt_us: [u32; RING],
    encode_us: [u32; RING],
    wire_us: [u32; RING],
    decode_us: [u32; RING],
    e2e_us: [u32; RING],
    len: usize,
    idx: usize,
    total_samples: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyHistogram {
    pub fn new() -> Self {
        Self {
            rtt_us: [0; RING],
            encode_us: [0; RING],
            wire_us: [0; RING],
            decode_us: [0; RING],
            e2e_us: [0; RING],
            len: 0,
            idx: 0,
            total_samples: 0,
        }
    }

    pub fn push(&mut self, rtt_ns: u64, encode_ns: u64, wire_ns: u64, decode_ns: u64, e2e_ns: u64) {
        let i = self.idx;
        self.rtt_us[i] = (rtt_ns / 1_000).min(u32::MAX as u64) as u32;
        self.encode_us[i] = (encode_ns / 1_000).min(u32::MAX as u64) as u32;
        self.wire_us[i] = (wire_ns / 1_000).min(u32::MAX as u64) as u32;
        self.decode_us[i] = (decode_ns / 1_000).min(u32::MAX as u64) as u32;
        self.e2e_us[i] = (e2e_ns / 1_000).min(u32::MAX as u64) as u32;
        self.idx = (i + 1) % RING;
        self.len = (self.len + 1).min(RING);
        self.total_samples += 1;
    }

    pub fn snapshot(&self, fps: f32, mbps: f32) -> LatencySnapshot {
        if self.len == 0 {
            return LatencySnapshot {
                fps,
                mbps,
                ..Default::default()
            };
        }
        LatencySnapshot {
            rtt_ms: percentile_ms(&self.rtt_us[..self.len], 50),
            encode_ms: percentile_ms(&self.encode_us[..self.len], 50),
            wire_ms: percentile_ms(&self.wire_us[..self.len], 50),
            decode_ms: percentile_ms(&self.decode_us[..self.len], 50),
            total_e2e_ms: percentile_ms(&self.e2e_us[..self.len], 50),
            p95_e2e_ms: percentile_ms(&self.e2e_us[..self.len], 95),
            p99_e2e_ms: percentile_ms(&self.e2e_us[..self.len], 99),
            fps,
            mbps,
            samples: self.total_samples,
        }
    }
}

fn percentile_ms(data: &[u32], pct: usize) -> f32 {
    let mut copy = data.to_vec();
    copy.sort_unstable();
    let idx = ((copy.len() - 1) * pct) / 100;
    copy[idx] as f32 / 1_000.0
}
