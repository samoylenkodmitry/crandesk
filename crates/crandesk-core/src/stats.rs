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
    /// Pure processing + transport latency (`encode + wire + decode`), independent of display vsync wait.
    pub pipeline_ms: f32,
    pub total_e2e_ms: f32,
    pub p95_e2e_ms: f32,
    pub p99_e2e_ms: f32,
    pub fps: f32,
    pub mbps: f32,
    pub avg_frame_kb: f32,
    pub idr_count: u64,
    pub dropped_frames: u64,
    pub samples: u64,
}

/// Fixed-memory ring buffer tracking stage timings in microseconds.
pub struct LatencyHistogram {
    rtt_us: [u32; RING],
    encode_us: [u32; RING],
    wire_us: [u32; RING],
    decode_us: [u32; RING],
    pipeline_us: [u32; RING],
    e2e_us: [u32; RING],
    frame_bytes: [u32; RING],
    len: usize,
    idx: usize,
    total_samples: u64,
    idr_count: u64,
    dropped_frames: u64,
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
            pipeline_us: [0; RING],
            e2e_us: [0; RING],
            frame_bytes: [0; RING],
            len: 0,
            idx: 0,
            total_samples: 0,
            idr_count: 0,
            dropped_frames: 0,
        }
    }

    pub fn push(&mut self, rtt_ns: u64, encode_ns: u64, wire_ns: u64, decode_ns: u64, e2e_ns: u64) {
        self.push_frame(rtt_ns, encode_ns, wire_ns, decode_ns, e2e_ns, 0, false);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_frame(
        &mut self,
        rtt_ns: u64,
        encode_ns: u64,
        wire_ns: u64,
        decode_ns: u64,
        e2e_ns: u64,
        bytes: usize,
        is_idr: bool,
    ) {
        let i = self.idx;
        let enc_u = (encode_ns / 1_000).min(u32::MAX as u64) as u32;
        let wire_u = (wire_ns / 1_000).min(u32::MAX as u64) as u32;
        let dec_u = (decode_ns / 1_000).min(u32::MAX as u64) as u32;
        self.rtt_us[i] = (rtt_ns / 1_000).min(u32::MAX as u64) as u32;
        self.encode_us[i] = enc_u;
        self.wire_us[i] = wire_u;
        self.decode_us[i] = dec_u;
        self.pipeline_us[i] = enc_u.saturating_add(wire_u).saturating_add(dec_u);
        self.e2e_us[i] = (e2e_ns / 1_000).min(u32::MAX as u64) as u32;
        self.frame_bytes[i] = bytes.min(u32::MAX as usize) as u32;
        self.idx = (i + 1) % RING;
        self.len = (self.len + 1).min(RING);
        self.total_samples += 1;
        if is_idr {
            self.idr_count += 1;
        }
    }

    pub fn record_dropped(&mut self, count: u64) {
        self.dropped_frames = self.dropped_frames.saturating_add(count);
    }

    pub fn snapshot(&self, fps: f32, mbps: f32) -> LatencySnapshot {
        if self.len == 0 {
            return LatencySnapshot {
                fps,
                mbps,
                idr_count: self.idr_count,
                dropped_frames: self.dropped_frames,
                ..Default::default()
            };
        }
        let sum_bytes: u64 = self.frame_bytes[..self.len].iter().map(|&b| b as u64).sum();
        let avg_frame_kb = (sum_bytes as f32 / self.len as f32) / 1024.0;
        LatencySnapshot {
            rtt_ms: percentile_ms(&self.rtt_us[..self.len], 50),
            encode_ms: percentile_ms(&self.encode_us[..self.len], 50),
            wire_ms: percentile_ms(&self.wire_us[..self.len], 50),
            decode_ms: percentile_ms(&self.decode_us[..self.len], 50),
            pipeline_ms: percentile_ms(&self.pipeline_us[..self.len], 50),
            total_e2e_ms: percentile_ms(&self.e2e_us[..self.len], 50),
            p95_e2e_ms: percentile_ms(&self.e2e_us[..self.len], 95),
            p99_e2e_ms: percentile_ms(&self.e2e_us[..self.len], 99),
            fps,
            mbps,
            avg_frame_kb,
            idr_count: self.idr_count,
            dropped_frames: self.dropped_frames,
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
