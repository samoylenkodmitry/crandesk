//! Bidirectional link-adaptive bitrate, pacing, resolution, chroma, and FPS controller.
//!
//! Reacts immediately to Wi-Fi / WAN congestion (frame loss, packet loss, queuing delay above
//! sliding minimum RTT, or local `ENOBUFS` backpressure) to keep mouse control and video latency
//! low, and smoothly ramps back up to peak quality (`Yuv444_8`, native resolution, `max_qp` text
//! crispness, full bitrate) whenever link speed improves (e.g. moving from 2.4 GHz to 5 GHz or
//! plugging in Thunderbolt).

use crandesk_proto::message::PathKind;
use std::net::IpAddr;
use std::time::{Duration, Instant};

/// Lowest target bitrate floor (`1.2 Mbps` — still legible 720p/900p HEVC 4:2:0 desktop).
pub const MIN_ABR_BITRATE_BPS: u64 = 1_200_000;
/// Above this bitrate ceiling, fast-path burst pacing stays unlocked for sub-millisecond LAN/5 GHz.
const PACING_UNLOCK_BPS: u64 = 35_000_000;

/// Quality/responsiveness tier chosen with asymmetric hysteresis to prevent encoder flapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AbrTier {
    /// Full native resolution, negotiated full chroma (`Yuv444_8`/`Yuv420_10`), `max_qp` text cap,
    /// and unrestricted frame rate.
    Ultra = 0,
    /// Full native resolution and full chroma, but `max_qp` cap released so the hardware encoder
    /// strictly honors reduced `AverageBitRate` targets.
    Balanced = 1,
    /// Hardware-downscaled (~0.60x -> `1920x1080` from `3200x1800`) `Yuv420_8` at up to 40 fps
    /// for heavy Wi-Fi congestion (e.g. crowded 2.4 GHz links).
    Responsive = 2,
    /// Severe congestion / low-bandwidth survival (`~0.45x`, `Yuv420_8`, 30 fps) to keep pointer
    /// and UI interaction responsive under `< 3 Mbps` links.
    Survival = 3,
}

impl AbrTier {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ultra => "Ultra",
            Self::Balanced => "Balanced",
            Self::Responsive => "Responsive",
            Self::Survival => "Survival",
        }
    }

    pub const fn resolution_scale(self) -> f32 {
        match self {
            Self::Ultra | Self::Balanced => 1.0,
            Self::Responsive => 0.60,
            Self::Survival => 0.45,
        }
    }

    pub const fn prefer_full_chroma(self) -> bool {
        matches!(self, Self::Ultra | Self::Balanced)
    }

    pub const fn allow_max_qp_cap(self) -> bool {
        matches!(self, Self::Ultra)
    }

    pub const fn fps_cap(self) -> Option<u32> {
        match self {
            Self::Ultra | Self::Balanced => None,
            Self::Responsive => Some(40),
            Self::Survival => Some(30),
        }
    }
}

/// Real-time link telemetry observation fed into [`LinkAbrController`].
#[derive(Clone, Copy, Debug, Default)]
pub struct AbrSample {
    /// Latest active-path RTT in microseconds (`None` or `Some(0)` if unavailable).
    pub rtt_us: Option<u32>,
    /// Receiver-measured media throughput in kbps (`None` or `Some(0)` if idle/unavailable).
    pub recv_kbps: Option<u32>,
    /// Host-measured transmitted media rate in bps over the recent interval.
    pub sent_bps: u64,
    /// Packets expected in this feedback window (for loss ratio calculation).
    pub packets_expected: u32,
    /// Packets lost (including FEC-recovered) in this feedback window.
    pub packets_lost: u32,
    /// True when the viewer dropped an incomplete frame / requested keyframe recovery.
    pub frame_lost: bool,
    /// True when the host's local UDP TX ring hit `ENOBUFS` / `WouldBlock`.
    pub tx_enobufs: bool,
}

/// Current encoder & network pacing directives emitted by [`LinkAbrController`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AbrDecision {
    pub tier: AbrTier,
    pub target_bps: u64,
    /// Optional wire pacing rate for P-frames (`None` = unlocked fast path).
    pub pframe_pacing_bps: Option<u64>,
    /// Optional wire pacing rate for IDR keyframes (`None` = unlocked fast path).
    pub keyframe_pacing_bps: Option<u64>,
    pub resolution_scale: f32,
    pub prefer_full_chroma: bool,
    pub allow_max_qp_cap: bool,
    pub fps_cap: Option<u32>,
    pub bypass: bool,
}

/// Scales `(raw_w, raw_h)` by `scale` using even dimensions while preserving aspect ratio and
/// keeping already-small zoomed crops / viewports (`<= 1280` wide) at 1:1 native sharpness.
pub fn scale_stream_size(raw_w: u32, raw_h: u32, scale: f32) -> (u32, u32) {
    let rw = raw_w.max(16);
    let rh = raw_h.max(16);
    if scale >= 0.995 || rw <= 1280 {
        return (rw, rh);
    }
    let min_w = 960u32.min(rw);
    let eff = scale.clamp(min_w as f32 / rw as f32, 1.0);
    let sw = (((rw as f32 * eff).round() as u32) & !1).clamp(16, rw);
    let sh = (((rh as f32 * eff).round() as u32) & !1).clamp(16, rh);
    (sw, sh)
}

/// Bidirectional congestion and quality controller.
pub struct LinkAbrController {
    max_bitrate_bps: u64,
    target_bps: u64,
    tier: AbrTier,
    bypass: bool,
    started_at: Instant,
    cold_start_checked: bool,

    // Two-bucket 10-second sliding minimum RTT tracker (detects both queuing spikes and
    // instant network upgrades like 2.4 GHz -> 5 GHz).
    min_rtt_cur_us: u32,
    min_rtt_prev_us: u32,
    min_rtt_bucket_at: Instant,
    ewma_rtt_us: f64,
    last_rtt_us: u32,

    loss_streak: u32,
    last_decrease: Option<Instant>,
    last_increase: Option<Instant>,
    last_congestion: Option<Instant>,
    last_tier_demote: Option<Instant>,
    clean_since: Option<Instant>,
    below_tier_since: Option<Instant>,
    above_tier_since: Option<Instant>,
}

impl LinkAbrController {
    pub fn new(max_bitrate_bps: u64, now: Instant) -> Self {
        let max_bps = max_bitrate_bps.clamp(2_000_000, 160_000_000);
        Self {
            max_bitrate_bps: max_bps,
            target_bps: max_bps,
            tier: AbrTier::Ultra,
            bypass: false,
            started_at: now,
            cold_start_checked: false,
            min_rtt_cur_us: 0,
            min_rtt_prev_us: 0,
            min_rtt_bucket_at: now,
            ewma_rtt_us: 0.0,
            last_rtt_us: 0,
            loss_streak: 0,
            last_decrease: None,
            last_increase: None,
            last_congestion: None,
            last_tier_demote: None,
            clean_since: None,
            below_tier_since: None,
            above_tier_since: None,
        }
    }

    /// Updates the user-requested maximum bitrate ceiling (e.g. via `ControlMsg::Preferences`).
    pub fn set_max_bitrate(&mut self, max_bitrate_bps: u64) {
        self.max_bitrate_bps = max_bitrate_bps.clamp(2_000_000, 160_000_000);
        if self.bypass || self.target_bps > self.max_bitrate_bps {
            self.target_bps = self.max_bitrate_bps;
        }
    }

    /// Updates path classification; loopback and Thunderbolt Bridge (`169.254.x.x`) bypass
    /// congestion throttling and immediately unlock full `Ultra` quality.
    pub fn set_path(&mut self, peer_ip: IpAddr, now: Instant) {
        let is_unconstrained =
            peer_ip.is_loopback() || PathKind::classify_ip(peer_ip) == PathKind::Thunderbolt;
        if is_unconstrained == self.bypass {
            return;
        }
        self.bypass = is_unconstrained;
        if is_unconstrained {
            self.target_bps = self.max_bitrate_bps;
            self.tier = AbrTier::Ultra;
            self.loss_streak = 0;
            self.last_tier_demote = None;
            self.below_tier_since = None;
            self.above_tier_since = None;
        } else {
            self.started_at = now;
            self.cold_start_checked = false;
            self.min_rtt_cur_us = 0;
            self.min_rtt_prev_us = 0;
            self.min_rtt_bucket_at = now;
            self.ewma_rtt_us = 0.0;
        }
    }

    pub fn decision(&self) -> AbrDecision {
        if self.bypass {
            return AbrDecision {
                tier: AbrTier::Ultra,
                target_bps: self.max_bitrate_bps,
                pframe_pacing_bps: None,
                keyframe_pacing_bps: None,
                resolution_scale: 1.0,
                prefer_full_chroma: true,
                allow_max_qp_cap: true,
                fps_cap: None,
                bypass: true,
            };
        }
        let (pframe_pacing_bps, keyframe_pacing_bps) = if self.target_bps < PACING_UNLOCK_BPS {
            (
                Some((self.target_bps.saturating_mul(2)).max(5_000_000)),
                Some((self.target_bps.saturating_mul(3) / 2).max(4_000_000)),
            )
        } else {
            (None, None)
        };
        AbrDecision {
            tier: self.tier,
            target_bps: self.target_bps,
            pframe_pacing_bps,
            keyframe_pacing_bps,
            resolution_scale: self.tier.resolution_scale(),
            prefer_full_chroma: self.tier.prefer_full_chroma(),
            allow_max_qp_cap: self.tier.allow_max_qp_cap(),
            fps_cap: self.tier.fps_cap(),
            bypass: false,
        }
    }

    pub fn min_rtt_us(&self) -> u32 {
        match (self.min_rtt_cur_us, self.min_rtt_prev_us) {
            (0, p) => p,
            (c, 0) => c,
            (c, p) => c.min(p),
        }
    }

    pub fn ewma_rtt_ms(&self) -> f64 {
        self.ewma_rtt_us / 1000.0
    }

    /// Processes a new link telemetry observation and returns the updated [`AbrDecision`].
    pub fn on_sample(&mut self, sample: AbrSample, now: Instant) -> AbrDecision {
        if self.bypass {
            return self.decision();
        }

        // 1. Update RTT baseline & queuing delay estimate.
        let mut rtt_ms = 0.0f64;
        let mut queue_delay_ms = 0.0f64;
        if let Some(rtt_us) = sample.rtt_us.filter(|&v| v > 0) {
            self.update_rtt(rtt_us, now);
            rtt_ms = rtt_us as f64 / 1000.0;
            let base_us = self.min_rtt_us();
            queue_delay_ms = rtt_us.saturating_sub(base_us) as f64 / 1000.0;

            // Cold-start guard: if initial probes already show high RTT/jitter (e.g. crowded
            // 2.4 GHz or distant WAN), trim initial target before blasting a 400 KB IDR.
            if !self.cold_start_checked && now.duration_since(self.started_at) <= Duration::from_secs(1)
            {
                self.cold_start_checked = true;
                if rtt_ms >= 80.0 {
                    self.target_bps = self.target_bps.min(6_000_000).max(MIN_ABR_BITRATE_BPS);
                    self.tier = AbrTier::Responsive;
                    self.last_congestion = Some(now);
                } else if rtt_ms >= 35.0 {
                    self.target_bps = self.target_bps.min(14_000_000).max(MIN_ABR_BITRATE_BPS);
                    self.tier = AbrTier::Balanced;
                    self.last_congestion = Some(now);
                }
            }
        }

        let loss_ratio = if sample.packets_expected >= 4 {
            sample.packets_lost as f64 / sample.packets_expected as f64
        } else {
            0.0
        };
        let recv_bps = u64::from(sample.recv_kbps.unwrap_or(0)) * 1_000;

        // 2. Classify congestion vs clean link.
        let hard_loss = sample.frame_lost || sample.tx_enobufs;
        let severe_pkt_loss = sample.packets_expected >= 8 && loss_ratio >= 0.04;
        let severe_queue = queue_delay_ms >= 45.0 || (rtt_ms >= 100.0 && queue_delay_ms >= 18.0);
        let moderate_queue = queue_delay_ms >= 22.0 || (rtt_ms >= 70.0 && queue_delay_ms >= 14.0);
        let mild_pkt_loss = sample.packets_expected >= 12 && loss_ratio >= 0.015;

        if hard_loss || severe_pkt_loss || severe_queue || moderate_queue || mild_pkt_loss {
            self.clean_since = None;
            self.above_tier_since = None;
            if hard_loss {
                self.loss_streak = self.loss_streak.saturating_add(1);
            }

            let (factor, cooldown_ms, anchor_mult) = if hard_loss {
                let f = if self.loss_streak >= 3 { 0.55 } else { 0.65 };
                (f, 220u64, 0.85)
            } else if severe_pkt_loss {
                (0.75, 250u64, 0.88)
            } else if severe_queue {
                (0.72, 250u64, 0.88)
            } else if moderate_queue {
                (0.86, 300u64, 0.92)
            } else {
                (0.92, 350u64, 0.95)
            };

            let cooldown_ok = self
                .last_decrease
                .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(cooldown_ms));
            if cooldown_ok {
                let mut next = (self.target_bps as f64 * factor) as u64;
                // Anchor to receiver's actual achieved throughput when media is actively flowing
                // so bitrate converges rapidly onto the true bottleneck without multi-second lag.
                if recv_bps >= 1_500_000
                    && (sample.sent_bps >= 1_500_000 || hard_loss)
                    && recv_bps < self.target_bps
                {
                    let anchor = ((recv_bps as f64 * anchor_mult) as u64).max(MIN_ABR_BITRATE_BPS);
                    next = next.min(anchor);
                }
                self.target_bps = next.clamp(MIN_ABR_BITRATE_BPS, self.max_bitrate_bps);
                self.last_decrease = Some(now);
            }
            self.last_congestion = Some(now);
        } else {
            // Clean observation: reset streak and ramp bitrate back up when headroom exists.
            self.loss_streak = 0;
            let clean_start = *self.clean_since.get_or_insert(now);
            let clean_dur = now.duration_since(clean_start);
            let past_holdoff = self
                .last_congestion
                .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(600));
            let step_ready = self
                .last_increase
                .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(250));

            let ewma_ms = self.ewma_rtt_ms();
            let fast_upgrade = clean_dur >= Duration::from_millis(1200)
                && ewma_ms > 0.0
                && ewma_ms < 14.0
                && queue_delay_ms < 6.0;

            if past_holdoff && step_ready && self.target_bps < self.max_bitrate_bps {
                let active_flow = sample.sent_bps >= self.target_bps / 3 || recv_bps >= self.target_bps / 3;
                if fast_upgrade {
                    // Link clearly upgraded (e.g. switched 2.4 GHz -> 5 GHz): ramp swiftly back to
                    // full quality even on an idle desktop.
                    let next = (self.target_bps.saturating_mul(122) / 100)
                        .saturating_add(1_200_000);
                    self.target_bps = next.min(self.max_bitrate_bps);
                    self.last_increase = Some(now);
                } else if active_flow {
                    // Actively streaming cleanly: AIMD multiplicative + additive probe upward.
                    let next = (self.target_bps.saturating_mul(110) / 100)
                        .saturating_add(400_000);
                    self.target_bps = next.min(self.max_bitrate_bps);
                    self.last_increase = Some(now);
                } else if ewma_ms > 0.0 && ewma_ms < 25.0 && queue_delay_ms < 8.0 {
                    // Quiet desktop on a moderate link: recover gently up to 14 Mbps so we don't
                    // stay stuck at 2 Mbps after an isolated burst, without over-probing 2.4 GHz.
                    let idle_cap = 14_000_000u64.min(self.max_bitrate_bps);
                    if self.target_bps < idle_cap {
                        let next = (self.target_bps.saturating_mul(108) / 100)
                            .saturating_add(300_000);
                        self.target_bps = next.min(idle_cap);
                        self.last_increase = Some(now);
                    }
                }
            }
        }

        // 3. Hysteretic tier transitions (fast demotion on congestion, clean promotion on headroom).
        self.update_tier(now, rtt_ms, queue_delay_ms);
        self.decision()
    }

    fn update_rtt(&mut self, rtt_us: u32, now: Instant) {
        self.last_rtt_us = rtt_us;
        if self.ewma_rtt_us <= 0.0 {
            self.ewma_rtt_us = rtt_us as f64;
        } else {
            // React quickly to both sudden spikes and sudden drops (e.g. Wi-Fi band switch).
            let alpha = if (rtt_us as f64) < self.ewma_rtt_us * 0.5 {
                0.55
            } else {
                0.35
            };
            self.ewma_rtt_us = self.ewma_rtt_us * (1.0 - alpha) + (rtt_us as f64) * alpha;
        }

        if now.duration_since(self.min_rtt_bucket_at) >= Duration::from_secs(5) {
            self.min_rtt_prev_us = self.min_rtt_cur_us;
            self.min_rtt_cur_us = rtt_us;
            self.min_rtt_bucket_at = now;
        } else if self.min_rtt_cur_us == 0 || rtt_us < self.min_rtt_cur_us {
            self.min_rtt_cur_us = rtt_us;
        }

        // If RTT dropped sharply below the previous bucket's minimum (e.g. switched 2.4 GHz -> 5 GHz),
        // reset both buckets immediately so queue_delay uses the new fast link baseline.
        if self.min_rtt_prev_us > 0 && rtt_us.saturating_mul(3) < self.min_rtt_prev_us.saturating_mul(2)
        {
            self.min_rtt_prev_us = rtt_us;
        }
    }

    fn update_tier(&mut self, now: Instant, rtt_ms: f64, queue_delay_ms: f64) {
        let ewma_ms = self.ewma_rtt_ms();
        let fast_upgrade = self
            .clean_since
            .is_some_and(|t| now.duration_since(t) >= Duration::from_millis(1200))
            && ewma_ms > 0.0
            && ewma_ms < 14.0
            && queue_delay_ms < 6.0;

        // Check demotion (allow jumping straight from Ultra -> Responsive when bitrate drops
        // directly below 10 Mbps so we don't emit a wasted intermediate 4:4:4 IDR, and enforce a
        // 1.2 s post-demotion drain window so stale AP-queue RTT from the heavier tier does not
        // cascade straight into Survival).
        let post_demote_cooldown_ok = self
            .last_tier_demote
            .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(1200));

        let (demote_thresh, demote_dwell_ms, urgent_demote, next_down) = match self.tier {
            AbrTier::Ultra => {
                let target_tier = if self.target_bps < 10_000_000 {
                    AbrTier::Responsive
                } else {
                    AbrTier::Balanced
                };
                (
                    18_000_000u64,
                    350u64,
                    self.loss_streak >= 2 || self.target_bps < 10_000_000,
                    Some(target_tier),
                )
            }
            AbrTier::Balanced => (
                10_000_000u64,
                600u64,
                self.loss_streak >= 2 && (queue_delay_ms >= 35.0 || rtt_ms >= 80.0),
                Some(AbrTier::Responsive),
            ),
            AbrTier::Responsive => (
                2_800_000u64,
                900u64,
                self.loss_streak >= 4 && self.target_bps <= 2_500_000,
                Some(AbrTier::Survival),
            ),
            AbrTier::Survival => (0, 0, false, None),
        };

        if let Some(lower) = next_down
            && self.clean_since.is_none()
            && post_demote_cooldown_ok
            && self.target_bps < demote_thresh
        {
            self.above_tier_since = None;
            let since = *self.below_tier_since.get_or_insert(now);
            if urgent_demote || now.duration_since(since) >= Duration::from_millis(demote_dwell_ms) {
                self.tier = lower;
                self.last_tier_demote = Some(now);
                self.below_tier_since = None;
                return;
            }
        } else {
            self.below_tier_since = None;
        }

        // Check promotion (hysteretic headroom + clean dwell time so tiers never flap).
        let (promote_thresh, promote_dwell_ms, next_up) = match self.tier {
            AbrTier::Survival => (
                4_200_000u64,
                if fast_upgrade { 1200 } else { 2000 },
                Some(AbrTier::Responsive),
            ),
            AbrTier::Responsive => (
                14_000_000u64,
                if fast_upgrade { 1400 } else { 2500 },
                Some(AbrTier::Balanced),
            ),
            AbrTier::Balanced => (
                24_000_000u64,
                if fast_upgrade { 1400 } else { 2500 },
                Some(AbrTier::Ultra),
            ),
            AbrTier::Ultra => (u64::MAX, 0, None),
        };

        if let Some(higher) = next_up
            && self.clean_since.is_some()
            && self.target_bps >= promote_thresh
        {
            let since = *self.above_tier_since.get_or_insert(now);
            if now.duration_since(since) >= Duration::from_millis(promote_dwell_ms) {
                self.tier = higher;
                self.above_tier_since = None;
            }
        } else {
            self.above_tier_since = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn loopback_and_thunderbolt_bypass_keep_full_ultra_quality() {
        let t0 = Instant::now();
        let mut abr = LinkAbrController::new(60_000_000, t0);
        abr.set_path(IpAddr::V4(Ipv4Addr::new(169, 254, 12, 34)), t0);
        let d = abr.on_sample(
            AbrSample {
                rtt_us: Some(120_000),
                frame_lost: true,
                packets_expected: 50,
                packets_lost: 20,
                ..Default::default()
            },
            t0 + Duration::from_millis(300),
        );
        assert!(d.bypass);
        assert_eq!(d.tier, AbrTier::Ultra);
        assert_eq!(d.target_bps, 60_000_000);
        assert_eq!(d.pframe_pacing_bps, None);
        assert!(d.prefer_full_chroma);
        assert!(d.allow_max_qp_cap);
    }

    #[test]
    fn congested_24ghz_drops_bitrate_and_tier_then_switching_to_5ghz_recovers_to_ultra() {
        let mut now = Instant::now();
        let mut abr = LinkAbrController::new(60_000_000, now);
        abr.set_path(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)), now);

        // Initial fast sample sets baseline RTT = 8 ms (2.4 GHz idle).
        abr.on_sample(
            AbrSample {
                rtt_us: Some(8_000),
                ..Default::default()
            },
            now,
        );

        // Simulate active streaming over a saturated 2.4 GHz link (only ~7 Mbps received,
        // RTT balloons to 140 ms, frames drop).
        for _ in 0..8 {
            now += Duration::from_millis(300);
            abr.on_sample(
                AbrSample {
                    rtt_us: Some(140_000),
                    recv_kbps: Some(7_000),
                    sent_bps: 15_000_000,
                    packets_expected: 60,
                    packets_lost: 12,
                    frame_lost: true,
                    tx_enobufs: false,
                },
                now,
            );
        }
        let d_slow = abr.decision();
        assert!(
            d_slow.target_bps <= 7_000_000,
            "expected bitrate to adapt down to <=7 Mbps, got {}",
            d_slow.target_bps
        );
        assert!(
            d_slow.tier >= AbrTier::Responsive,
            "expected tier Responsive or Survival under heavy 2.4GHz loss, got {:?}",
            d_slow.tier
        );
        assert!(!d_slow.prefer_full_chroma);
        assert!(!d_slow.allow_max_qp_cap);
        assert!(d_slow.pframe_pacing_bps.is_some());

        // Now user switches Mac to 5 GHz (RTT drops cleanly to 2.5 ms, 0 loss) — even on an
        // idle desktop, Fast Upgrade mode must smoothly ramp back up all the way to Ultra 60 Mbps!
        for _ in 0..35 {
            now += Duration::from_millis(250);
            abr.on_sample(
                AbrSample {
                    rtt_us: Some(2_500),
                    recv_kbps: Some(0),
                    sent_bps: 200_000,
                    packets_expected: 10,
                    packets_lost: 0,
                    frame_lost: false,
                    tx_enobufs: false,
                },
                now,
            );
        }
        let d_fast = abr.decision();
        assert_eq!(d_fast.tier, AbrTier::Ultra);
        assert_eq!(d_fast.target_bps, 60_000_000);
        assert!(d_fast.prefer_full_chroma);
        assert!(d_fast.allow_max_qp_cap);
        assert_eq!(d_fast.pframe_pacing_bps, None);
    }

    #[test]
    fn clean_high_base_rtt_wan_does_not_collapse_without_queuing_or_loss() {
        let mut now = Instant::now();
        let mut abr = LinkAbrController::new(60_000_000, now);
        abr.set_path(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 20)), now);

        // Steady 45 ms WAN RTT with 2 ms jitter and zero packet loss while streaming 25 Mbps.
        for _ in 0..25 {
            now += Duration::from_millis(250);
            abr.on_sample(
                AbrSample {
                    rtt_us: Some(46_000),
                    recv_kbps: Some(25_000),
                    sent_bps: 25_000_000,
                    packets_expected: 40,
                    packets_lost: 0,
                    frame_lost: false,
                    tx_enobufs: false,
                },
                now,
            );
        }
        let d = abr.decision();
        assert!(
            d.target_bps >= 25_000_000,
            "clean low-jitter WAN should ramp smoothly above 25 Mbps, got {}",
            d.target_bps
        );
        assert_eq!(d.tier, AbrTier::Ultra);
    }

    #[test]
    fn severe_initial_drop_jumps_directly_to_responsive_and_honors_drain_grace() {
        let mut now = Instant::now();
        let mut abr = LinkAbrController::new(60_000_000, now);
        abr.set_path(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)), now);

        // Baseline probe
        abr.on_sample(
            AbrSample {
                rtt_us: Some(8_000),
                ..Default::default()
            },
            now,
        );
        // Single severe loss with low receiver throughput drops target below 10 Mbps:
        // must jump straight Ultra -> Responsive (skipping wasted Balanced 4:4:4 IDR).
        now += Duration::from_millis(300);
        let d1 = abr.on_sample(
            AbrSample {
                rtt_us: Some(150_000),
                recv_kbps: Some(4_000),
                sent_bps: 15_000_000,
                packets_expected: 60,
                packets_lost: 15,
                frame_lost: true,
                tx_enobufs: false,
            },
            now,
        );
        assert_eq!(d1.tier, AbrTier::Responsive);

        // Within the 1.2 s post-demotion drain grace window, stale queue RTT must NOT cascade
        // immediately into Survival.
        now += Duration::from_millis(400);
        let d2 = abr.on_sample(
            AbrSample {
                rtt_us: Some(300_000),
                recv_kbps: Some(2_000),
                sent_bps: 4_000_000,
                packets_expected: 30,
                packets_lost: 6,
                frame_lost: true,
                tx_enobufs: false,
            },
            now,
        );
        assert_eq!(d2.tier, AbrTier::Responsive);

        // Once the link clears after Responsive takes effect (clean RTT, 0 loss), it must NEVER
        // demote into Survival even after the drain grace expires while target_bps is still low.
        for _ in 0..8 {
            now += Duration::from_millis(300);
            let d_clean = abr.on_sample(
                AbrSample {
                    rtt_us: Some(18_000),
                    recv_kbps: Some(200),
                    sent_bps: 200_000,
                    packets_expected: 12,
                    packets_lost: 0,
                    frame_lost: false,
                    tx_enobufs: false,
                },
                now,
            );
            assert!(
                d_clean.tier <= AbrTier::Responsive,
                "clean link must not demote to Survival, got {:?}",
                d_clean.tier
            );
        }
    }

    #[test]
    fn scale_stream_size_keeps_exact_aspect_and_preserves_small_crops() {
        assert_eq!(scale_stream_size(3200, 1800, 1.0), (3200, 1800));
        assert_eq!(scale_stream_size(3200, 1800, 0.60), (1920, 1080));
        assert_eq!(scale_stream_size(3200, 1800, 0.45), (1440, 810));
        assert_eq!(scale_stream_size(3840, 2160, 0.60), (2304, 1296));
        // Zoomed-in crops <= 1280 px wide remain sharp at 1:1.
        assert_eq!(scale_stream_size(1280, 720, 0.60), (1280, 720));
        assert_eq!(scale_stream_size(1008, 928, 0.45), (1008, 928));
    }
}
