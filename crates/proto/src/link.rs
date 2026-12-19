//! Shared uplink and relay downlink sampling. Counters are per QUIC connection.
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Compact network quality snapshot for UI display (signal bars + tooltip).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NetworkStats {
    pub rtt_ms: u32,
    pub loss_ppm: u32,
}

/// 4-step signal quality classification for voice & screen sharing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalLevel {
    /// 4 bars: RTT <= 60 ms and loss <= 1%.
    Excellent,
    /// 3 bars: RTT <= 120 ms and loss <= 3%.
    Good,
    /// 2 bars: RTT <= 220 ms and loss <= 8%.
    Fair,
    /// 1 bar: RTT > 220 ms or loss > 8%.
    Poor,
}

impl NetworkStats {
    pub fn signal_level(self) -> SignalLevel {
        if self.rtt_ms <= 60 && self.loss_ppm <= 10_000 {
            SignalLevel::Excellent
        } else if self.rtt_ms <= 120 && self.loss_ppm <= 30_000 {
            SignalLevel::Good
        } else if self.rtt_ms <= 220 && self.loss_ppm <= 80_000 {
            SignalLevel::Fair
        } else {
            SignalLevel::Poor
        }
    }

    pub fn bars(self) -> u8 {
        match self.signal_level() {
            SignalLevel::Excellent => 4,
            SignalLevel::Good => 3,
            SignalLevel::Fair => 2,
            SignalLevel::Poor => 1,
        }
    }

    /// Returns `true` when the change from `prev` is large enough to warrant
    /// broadcasting a peer network update across the room or redrawing the UI.
    /// Applies a small deadband around tier boundaries so `60 <-> 61 ms` jitter
    /// cannot oscillate indefinitely, while always reporting clean recovery to 0% loss.
    pub fn changed_significantly(prev: Option<Self>, next: Self) -> bool {
        match prev {
            None => true,
            Some(old) => {
                let rtt_diff = old.rtt_ms.abs_diff(next.rtt_ms);
                let loss_diff = old.loss_ppm.abs_diff(next.loss_ppm);
                let tier_changed = old.signal_level() != next.signal_level() && (rtt_diff >= 6 || loss_diff >= 3_000);
                let loss_cleared = old.loss_ppm > 0 && next.loss_ppm == 0;
                tier_changed || loss_cleared || rtt_diff >= 15 || loss_diff >= 10_000
            }
        }
    }
}

/// Smooth per-connection RTT and packet-loss sampler for user-facing signal bars.
#[derive(Debug, Default)]
pub struct LinkHealthTracker {
    prev_sent: u64,
    prev_lost: u64,
    pending_lost: u64,
    loss_ewma: f64,
    initialized: bool,
}

impl LinkHealthTracker {
    pub fn new(sent: u64, lost: u64) -> Self {
        Self {
            prev_sent: sent,
            prev_lost: lost,
            pending_lost: 0,
            loss_ewma: 0.0,
            initialized: true,
        }
    }

    pub fn sample(&mut self, sent: u64, lost: u64, rtt: Duration) -> NetworkStats {
        let rtt_ms = rtt.as_millis().min(u32::MAX as u128) as u32;
        if !self.initialized {
            self.prev_sent = sent;
            self.prev_lost = lost;
            self.pending_lost = 0;
            self.loss_ewma = 0.0;
            self.initialized = true;
            return NetworkStats { rtt_ms, loss_ppm: 0 };
        }
        let d_sent = sent.saturating_sub(self.prev_sent);
        let d_lost = lost.saturating_sub(self.prev_lost);
        self.prev_sent = sent;
        self.prev_lost = lost;
        if d_sent > 0 {
            let total_lost = d_lost.saturating_add(self.pending_lost);
            self.pending_lost = 0;
            // Floor the denominator at 5 packets and avoid a fixed alpha floor so
            // a single lost keepalive on an idle link cannot spike to 15% (Poor).
            let inst = (total_lost as f64 / d_sent.max(5) as f64).clamp(0.0, 1.0);
            let alpha = (d_sent as f64 / (d_sent as f64 + 20.0)).min(0.50);
            self.loss_ewma = self.loss_ewma * (1.0 - alpha) + inst * alpha;
        } else if d_lost > 0 {
            // Delayed loss declared during a quiet tick: carry to the next active tick.
            self.pending_lost = self.pending_lost.saturating_add(d_lost).min(20);
        } else {
            // Decay stale loss when the connection is quiet between voice bursts.
            self.loss_ewma *= 0.7;
        }
        if self.loss_ewma < 0.0005 {
            self.loss_ewma = 0.0;
        }
        let loss_ppm = (self.loss_ewma * 1_000_000.0).round().clamp(0.0, 1_000_000.0) as u32;
        NetworkStats { rtt_ms, loss_ppm }
    }
}

/// Upper bound on reported link capacity budget (250 Mbps).
const MAX_BUDGET_BPS: f64 = 250_000_000.0;

/// Reserved wire headroom for voice + screen audio + reliable control channel.
const AUDIO_CTRL_RESERVE_BPS: f64 = 250_000.0;
/// Safety margin below bottleneck pacing rate to keep standing router queues empty
/// without double-discounting BBR's `inflight_hi` headroom.
const CONSTRAINED_SAFETY_FACTOR: f64 = 0.92;

/// Send-queue age thresholds indicating local or relay backpressure.
const STALL_QUEUE_AGE: Duration = Duration::from_millis(60);
const SEVERE_QUEUE_AGE: Duration = Duration::from_millis(120);

/// Each min-RTT bucket spans 5 s, giving a 5–10 s sliding baseline so EasyTier
/// route shifts expire cleanly instead of sticking for the connection lifetime.
const MIN_RTT_BUCKET_SPAN: Duration = Duration::from_secs(5);
const MIN_RTT_FLOOR: Duration = Duration::from_millis(2);

/// Queueing-delay thresholds (both absolute and relative to baseline min-RTT)
/// kept safely above WAN jitter (±4 ms) + peer ACK delay (5 ms) so zero-queueing
/// WAN links never false-trigger while 25 ms shallow queues (S6) back off before drop.
const QUEUE_DELAY_MODERATE: Duration = Duration::from_millis(18);
const RTT_RATIO_MODERATE: f64 = 1.50;
const QUEUE_DELAY_SEVERE: Duration = Duration::from_millis(35);
const RTT_RATIO_SEVERE: f64 = 1.75;

#[derive(Clone, Copy)]
pub struct Counters {
    pub at: Instant,
    pub sent: u64,
    pub lost: u64,
    pub bytes: u64,
}

#[derive(Default)]
pub struct LinkSample {
    prev: Option<Counters>,
    rtt_bucket_start: Option<Instant>,
    rtt_curr_min: Option<Duration>,
    rtt_prev_min: Option<Duration>,
    loss_ewma: f64,
    smooth_bps: Option<f64>,
    /// Remaining 250 ms cooldown ticks after a queueing/stall backoff during
    /// which probing stays strictly bounded below BBR pacing to prevent
    /// cyclic overshoot on shallow-buffer links.
    recent_congestion_ticks: u8,
    /// Leaky congestion score (+2 on real queueing/stall, -2 on clean or -1 on
    /// marginal ticks, max 8): isolated route-flip RTT spikes or flat-RTT random
    /// loss bursts stay below 4 (keeping FEC active on lossy WAN links), while
    /// recurring shallow-buffer queueing (S6) reaches >= 4 and keeps FEC off.
    congestion_score: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub bps: u32,
    pub loss_ppm: u32,
    pub rtt_ms: u32,
}

impl LinkSample {
    /// Returns `true` when this hop is experiencing recurring router queueing
    /// so adaptive FEC stays disabled on shallow-buffer links without disabling
    /// FEC during isolated IDR bursts, route-flip RTT blips, or flat-RTT random loss.
    pub fn is_queueing_congested(&self) -> bool {
        self.congestion_score >= 4
    }

    fn update_min_rtt(&mut self, now: Instant, rtt: Duration) -> Duration {
        if rtt.is_zero() {
            return self
                .rtt_prev_min
                .into_iter()
                .chain(self.rtt_curr_min)
                .min()
                .unwrap_or(MIN_RTT_FLOOR)
                .max(MIN_RTT_FLOOR);
        }
        match self.rtt_bucket_start {
            None => {
                self.rtt_bucket_start = Some(now);
                self.rtt_curr_min = Some(rtt);
                self.rtt_prev_min = None;
            }
            Some(start) => {
                let elapsed = now.saturating_duration_since(start);
                if elapsed >= MIN_RTT_BUCKET_SPAN * 2 {
                    self.rtt_bucket_start = Some(now);
                    self.rtt_prev_min = None;
                    self.rtt_curr_min = Some(rtt);
                } else if elapsed >= MIN_RTT_BUCKET_SPAN {
                    self.rtt_bucket_start = Some(now);
                    self.rtt_prev_min = self.rtt_curr_min;
                    self.rtt_curr_min = Some(rtt);
                } else {
                    self.rtt_curr_min = Some(self.rtt_curr_min.map_or(rtt, |m| m.min(rtt)));
                }
            }
        }
        let baseline = match (self.rtt_prev_min, self.rtt_curr_min) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => rtt,
        };
        baseline.max(MIN_RTT_FLOOR)
    }

    pub fn update(
        &mut self,
        now: Counters,
        cwnd: u64,
        pacing_bps: Option<u64>,
        rtt: Duration,
        queue_age: Duration,
    ) -> Option<Budget> {
        let prev = self.prev.replace(now)?;
        let sent = now.sent.saturating_sub(prev.sent);
        let stalled = queue_age >= STALL_QUEUE_AGE;
        if sent == 0 {
            // A static screen may be completely idle. Only a backed-up
            // producer distinguishes a blocked upload from normal VFR.
            return stalled.then_some(Budget {
                bps: 1,
                loss_ppm: 0,
                rtt_ms: rtt.as_millis() as u32,
            });
        }

        let lost = now.lost.saturating_sub(prev.lost);
        let loss_ppm = lost.saturating_mul(1_000_000).checked_div(sent)?.min(1_000_000) as u32;
        let inst_loss = (lost as f64 / sent as f64).clamp(0.0, 1.0);
        // Weight EWMA alpha by sample packet count so tiny VFR intervals do not
        // turn 1 lost packet into a false congestion collapse.
        let loss_alpha = (sent as f64 / (sent as f64 + 64.0)).clamp(0.05, 0.50);
        self.loss_ewma = self.loss_ewma * (1.0 - loss_alpha) + inst_loss * loss_alpha;

        let dt = now.at.saturating_duration_since(prev.at).as_secs_f64().max(0.001);
        let throughput = now.bytes.saturating_sub(prev.bytes) as f64 * 8.0 / dt;
        // Discount retransmissions when estimating delivered goodput.
        let goodput = throughput * (1.0 - inst_loss).max(0.1);
        // Align RTT floor with DeliveryBbr's 2 ms floor so loopback is not
        // artificially capped at 0.66x while keeping true SRTT for WAN paths.
        let window_bps = cwnd as f64 * 8.0 / rtt.as_secs_f64().max(0.002);
        let pacing = pacing_bps.filter(|&p| p > 0).map(|p| p as f64);

        let baseline_rtt = self.update_min_rtt(now.at, rtt);
        let queue_delay = rtt.saturating_sub(baseline_rtt);
        let rtt_ratio = rtt.as_secs_f64() / baseline_rtt.as_secs_f64();
        let severe_rtt = queue_delay >= QUEUE_DELAY_SEVERE && rtt_ratio >= RTT_RATIO_SEVERE;
        let moderate_rtt = queue_delay >= QUEUE_DELAY_MODERATE && rtt_ratio >= RTT_RATIO_MODERATE;
        let severe_stall = queue_age >= SEVERE_QUEUE_AGE;

        // Separate true queueing congestion (send-queue stall, RTT inflation,
        // or heavy sustained tail-drop loss) from isolated random UDP loss.
        let estimate = if severe_stall || severe_rtt || self.loss_ewma > 0.14 {
            self.recent_congestion_ticks = 6;
            if severe_stall || severe_rtt || self.loss_ewma > 0.16 || queue_delay >= Duration::from_millis(12) {
                self.congestion_score = (self.congestion_score + 2).min(8);
            }
            let target = (goodput * 0.70).max(1.0);
            self.smooth_bps.map_or(target, |prev_bps| prev_bps.min(target))
        } else if stalled {
            self.recent_congestion_ticks = 6;
            self.congestion_score = (self.congestion_score + 2).min(8);
            let target = (goodput * 0.75).max(1.0);
            self.smooth_bps.map_or(target, |prev_bps| prev_bps.min(target))
        } else if moderate_rtt {
            self.recent_congestion_ticks = 6;
            self.congestion_score = (self.congestion_score + 2).min(8);
            let target = (goodput * 0.85).max(1.0);
            self.smooth_bps.map_or(target, |prev_bps| prev_bps.min(target))
        } else if self.loss_ewma > 0.105 {
            self.recent_congestion_ticks = 7;
            // Only treat 10.5-14% loss as queueing congestion when accompanied by
            // measurable RTT/queue growth; flat-RTT random loss bursts keep FEC active.
            if queue_delay >= Duration::from_millis(12) || queue_age >= Duration::from_millis(25) {
                self.congestion_score = (self.congestion_score + 2).min(8);
            } else {
                self.congestion_score = self.congestion_score.saturating_sub(1);
            }
            // Sustained high loss without RTT inflation (e.g. shallow-buffer policer):
            // back off smoothly without a multiplicative death spiral to zero.
            let factor = (1.0 - self.loss_ewma).clamp(0.65, 0.90);
            let target = (goodput * factor).max(1.0);
            self.smooth_bps.map_or(target, |prev_bps| prev_bps.min(target))
        } else {
            self.recent_congestion_ticks = self.recent_congestion_ticks.saturating_sub(1);
            // Discount gross wire-rate ceilings ONCE by smoothed loss; `goodput`
            // already excludes retransmissions and must not be double-discounted.
            let net_scale = (1.0 - self.loss_ewma).max(0.5);
            let net_window = window_bps * net_scale;
            let net_pacing = pacing.map(|p| p * net_scale);
            let clean_uncongested = queue_delay < Duration::from_millis(10) && queue_age < Duration::from_millis(25);
            self.congestion_score = self
                .congestion_score
                .saturating_sub(if clean_uncongested { 2 } else { 1 });
            let target = if self.loss_ewma > 0.080 {
                // Elevated-loss hold band (8.0-10.5%): taper probing to 1.0x goodput
                // so shallow-buffer bottlenecks stabilize without standing loss.
                let probe = 1.0 + 0.04 * ((0.105 - self.loss_ewma) / 0.025).clamp(0.0, 1.0);
                (goodput * probe).min(net_window).max(1.0)
            } else if self.recent_congestion_ticks > 0 {
                // Recently saw queueing/stall: keep total media demand safely below
                // bottleneck delivery rate (minus audio/control reserve) so standing
                // router queues stay empty instead of ramming the 100% cliff.
                let cap = match net_pacing {
                    Some(p) => (p * CONSTRAINED_SAFETY_FACTOR).min(net_window * 0.92),
                    None => net_window * 0.92,
                };
                let video_cap = (cap - AUDIO_CTRL_RESERVE_BPS).max(cap * 0.78).max(1.0);
                (goodput * 1.05).min(video_cap).max(1.0)
            } else {
                // Uncongested path or isolated random UDP/GE loss (<=8.0%): keep
                // brisk probe so app-limited VFR streams discover WAN headroom fast
                // and 5-6% GE burst variance never spirals downward.
                let probe = if self.loss_ewma <= 0.05 {
                    if clean_uncongested { 1.25 } else { 1.15 }
                } else {
                    1.10 + 0.12 * ((0.080 - self.loss_ewma) / 0.030).clamp(0.0, 1.0)
                };
                match net_pacing {
                    Some(p) => (p * 0.94).max(goodput * probe).min(net_window),
                    None => net_window.max(goodput),
                }
                .max(1.0)
            };
            match self.smooth_bps {
                None => target,
                Some(prev_bps) if target > prev_bps => {
                    if self.recent_congestion_ticks > 0 {
                        (prev_bps * 0.80 + target * 0.20).min(prev_bps * 1.12 + 200_000.0)
                    } else if clean_uncongested {
                        (prev_bps * 0.55 + target * 0.45).min(prev_bps * 1.40 + 500_000.0)
                    } else {
                        (prev_bps * 0.65 + target * 0.35).min(prev_bps * 1.35 + 250_000.0)
                    }
                }
                Some(prev_bps) => prev_bps * 0.70 + target * 0.30,
            }
        };

        let clamped = estimate.clamp(1.0, MAX_BUDGET_BPS);
        self.smooth_bps = Some(clamped);
        Some(Budget {
            bps: clamped as u32,
            loss_ppm,
            rtt_ms: rtt.as_millis() as u32,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_is_unsampled_and_stalled_queues_can_pause_video() {
        let mut link = LinkSample::default();
        let mut c = Counters {
            at: Instant::now(),
            sent: 0,
            lost: 0,
            bytes: 0,
        };
        let mut tick = |c, age| link.update(c, 60_000, Some(10_000_000), Duration::from_millis(20), age);
        assert_eq!(tick(c, Duration::ZERO), None);
        c.at += Duration::from_millis(250);
        assert_eq!(tick(c, Duration::ZERO), None);
        c.at += Duration::from_millis(250);
        assert_eq!(tick(c, Duration::from_millis(100)).unwrap().bps, 1);
        c.at += Duration::from_millis(250);
        c.sent = 10;
        c.bytes = 10_000;
        assert_eq!(tick(c, Duration::ZERO).unwrap().bps, 9_400_000);
        c.at += Duration::from_millis(250);
        c.sent += 10;
        c.bytes += 10_000;
        assert_eq!(tick(c, Duration::from_millis(90)).unwrap().bps, 240_000);
        c.at += Duration::from_millis(250);
        c.sent += 100;
        c.lost += 8;
        c.bytes += 100_000;
        let congested = tick(c, Duration::ZERO).unwrap();
        assert_eq!(congested.loss_ppm, 80_000);
        assert!(congested.bps < 3_200_000);
    }

    #[test]
    fn random_three_percent_loss_without_queueing_does_not_death_spiral() {
        let mut link = LinkSample::default();
        let mut c = Counters {
            at: Instant::now(),
            sent: 0,
            lost: 0,
            bytes: 0,
        };
        assert_eq!(
            link.update(c, 400_000, Some(60_000_000), Duration::from_millis(35), Duration::ZERO),
            None
        );

        let mut last = 0;
        for _ in 0..32 {
            c.at += Duration::from_millis(250);
            c.sent += 600;
            c.lost += 18; // 3% random non-congestive UDP loss
            c.bytes += 750_000; // 24 Mbps delivered
            let b = link
                .update(c, 400_000, Some(60_000_000), Duration::from_millis(35), Duration::ZERO)
                .unwrap();
            last = b.bps;
        }
        // Must stay near link headroom instead of ratcheting 0.9^32 -> <1 Mbps.
        assert!(last > 50_000_000, "unexpected collapse under 3% random loss: {last}");
    }

    #[test]
    fn rtt_inflation_triggers_fast_backoff_and_route_shift_recovers() {
        let mut link = LinkSample::default();
        let mut c = Counters {
            at: Instant::now(),
            sent: 0,
            lost: 0,
            bytes: 0,
        };
        link.update(c, 500_000, Some(80_000_000), Duration::from_millis(25), Duration::ZERO);

        // Establish 25 ms baseline at ~40 Mbps.
        for _ in 0..4 {
            c.at += Duration::from_millis(250);
            c.sent += 1_000;
            c.bytes += 1_250_000;
            link.update(c, 500_000, Some(80_000_000), Duration::from_millis(25), Duration::ZERO);
        }

        // Queueing delay pushes RTT from 25 ms -> 70 ms (+45 ms, 2.8x): must back off immediately.
        c.at += Duration::from_millis(250);
        c.sent += 1_000;
        c.bytes += 1_250_000; // 40 Mbps
        let backed_off = link
            .update(c, 500_000, Some(80_000_000), Duration::from_millis(70), Duration::ZERO)
            .unwrap();
        assert!(
            backed_off.bps <= 29_000_000,
            "expected fast queueing backoff below 29 Mbps, got {}",
            backed_off.bps
        );

        // Simulate permanent EasyTier route shift to 50 ms RTT over >10 s:
        // rotating 5s+5s min-RTT buckets adopt 50 ms as the new baseline and recover.
        let mut recovered = 0;
        for _ in 0..56 {
            c.at += Duration::from_millis(250);
            c.sent += 1_000;
            c.bytes += 1_250_000;
            let b = link
                .update(c, 600_000, Some(80_000_000), Duration::from_millis(50), Duration::ZERO)
                .unwrap();
            recovered = b.bps;
        }
        assert!(
            recovered > 70_000_000,
            "expected recovery after 10s min-RTT window shift, got {recovered}"
        );
    }

    #[test]
    fn app_limited_pacing_unlocks_and_exceeds_legacy_60m_ceiling() {
        let mut link = LinkSample::default();
        let mut c = Counters {
            at: Instant::now(),
            sent: 0,
            lost: 0,
            bytes: 0,
        };
        link.update(c, 600_000, Some(10_000_000), Duration::from_millis(25), Duration::ZERO);

        // BBR pacing_bps is stuck app-limited at 10 Mbps while cwnd supports 192 Mbps
        // and the encoder smoothly ramps delivered goodput up to 100 Mbps.
        let mut rate_bps = 12_000_000.0_f64;
        for _ in 0..40 {
            c.at += Duration::from_millis(250);
            let delta_bytes = (rate_bps * 0.25 / 8.0) as u64;
            c.sent += (delta_bytes / 1200).max(1);
            c.bytes += delta_bytes;
            let b = link
                .update(c, 600_000, Some(10_000_000), Duration::from_millis(25), Duration::ZERO)
                .unwrap();
            rate_bps = (b.bps as f64).min(120_000_000.0);
        }
        assert!(
            rate_bps > 100_000_000.0,
            "expected ramp past legacy 60 Mbps cap to >100 Mbps, got {rate_bps}"
        );
    }

    #[test]
    fn shallow_buffer_bottleneck_stabilizes_without_loss_explosion() {
        let mut link = LinkSample::default();
        let mut c = Counters {
            at: Instant::now(),
            sent: 0,
            lost: 0,
            bytes: 0,
        };
        let pipe_bps = 3_000_000.0_f64;
        let mut send_bps = 6_000_000.0_f64;
        link.update(c, 40_000, Some(6_000_000), Duration::from_millis(30), Duration::ZERO);

        // Shallow tail-drop router: zero RTT inflation, all excess above 3 Mbps is dropped.
        for _ in 0..32 {
            c.at += Duration::from_millis(250);
            let sent_bytes = (send_bps * 0.25 / 8.0) as u64;
            let sent_pkts = (sent_bytes / 1200).max(1);
            let drop_ratio = ((send_bps - pipe_bps) / send_bps).clamp(0.0, 0.9);
            let lost_pkts = (sent_pkts as f64 * drop_ratio).round() as u64;
            c.sent += sent_pkts;
            c.lost += lost_pkts;
            c.bytes += sent_bytes;
            let b = link
                .update(c, 40_000, Some(6_000_000), Duration::from_millis(30), Duration::ZERO)
                .unwrap();
            send_bps = (b.bps as f64).max(300_000.0);
        }
        assert!(
            (1_500_000.0..=3_500_000.0).contains(&send_bps),
            "expected shallow-buffer 3 Mbps bottleneck to stabilize near 3 Mbps, got {send_bps}"
        );
    }

    #[test]
    fn five_point_eight_percent_ge_loss_does_not_double_discount_spiral() {
        let mut link = LinkSample::default();
        let mut c = Counters {
            at: Instant::now(),
            sent: 0,
            lost: 0,
            bytes: 0,
        };
        link.update(c, 500_000, Some(6_000_000), Duration::from_millis(40), Duration::ZERO);

        // Closed-loop 40 ticks (10 s) at 5.8% flat-RTT loss starting from 6 Mbps
        // with low app-limited pacing (6 Mbps) while cwnd supports 100 Mbps:
        // must never double-discount into a downward spiral, and must climb cleanly.
        let mut send_bps = 6_000_000.0_f64;
        for _ in 0..40 {
            c.at += Duration::from_millis(250);
            let delta_bytes = (send_bps * 0.25 / 8.0) as u64;
            let sent_pkts = (delta_bytes / 1200).max(50);
            let lost_pkts = (sent_pkts as f64 * 0.058).round() as u64;
            c.sent += sent_pkts;
            c.lost += lost_pkts;
            c.bytes += delta_bytes;
            let b = link
                .update(c, 500_000, Some(6_000_000), Duration::from_millis(40), Duration::ZERO)
                .unwrap();
            send_bps = (b.bps as f64).min(60_000_000.0);
        }
        assert!(
            send_bps >= 12_000_000.0,
            "5.8% flat-RTT loss must not double-discount spiral even with stuck pacing; expected >=12 Mbps, got {send_bps}"
        );

        // And with healthy DeliveryBbr pacing (50 Mbps), must converge near net pacing (~47 Mbps).
        for _ in 0..20 {
            c.at += Duration::from_millis(250);
            let delta_bytes = (send_bps * 0.25 / 8.0) as u64;
            let sent_pkts = (delta_bytes / 1200).max(50);
            let lost_pkts = (sent_pkts as f64 * 0.058).round() as u64;
            c.sent += sent_pkts;
            c.lost += lost_pkts;
            c.bytes += delta_bytes;
            let b = link
                .update(c, 500_000, Some(50_000_000), Duration::from_millis(40), Duration::ZERO)
                .unwrap();
            send_bps = (b.bps as f64).min(60_000_000.0);
        }
        assert!(
            send_bps >= 42_000_000.0,
            "5.8% flat-RTT loss with 50 Mbps pacing should reach >=42 Mbps, got {send_bps}"
        );
    }

    #[test]
    fn isolated_rtt_blip_and_flat_loss_burst_keep_fec_enabled_while_queueing_disables_it() {
        let mut link = LinkSample::default();
        let mut c = Counters {
            at: Instant::now(),
            sent: 0,
            lost: 0,
            bytes: 0,
        };
        link.update(c, 400_000, Some(40_000_000), Duration::from_millis(25), Duration::ZERO);

        // Baseline clean ticks establish 25 ms min-RTT.
        for _ in 0..3 {
            c.at += Duration::from_millis(250);
            c.sent += 200;
            c.bytes += 240_000;
            link.update(c, 400_000, Some(40_000_000), Duration::from_millis(25), Duration::ZERO);
        }
        assert!(!link.is_queueing_congested());

        // Single route-flip RTT spike (+25 ms) must not disable FEC.
        c.at += Duration::from_millis(250);
        c.sent += 200;
        c.bytes += 240_000;
        link.update(c, 400_000, Some(40_000_000), Duration::from_millis(50), Duration::ZERO);
        assert!(!link.is_queueing_congested());

        // Flat-RTT 12% random loss bursts must also keep FEC enabled.
        for _ in 0..6 {
            c.at += Duration::from_millis(250);
            c.sent += 200;
            c.lost += 24;
            c.bytes += 240_000;
            link.update(c, 400_000, Some(40_000_000), Duration::from_millis(25), Duration::ZERO);
            assert!(!link.is_queueing_congested());
        }

        // Sustained queueing delay (2+ consecutive ticks) must trigger queueing_congested.
        for _ in 0..2 {
            c.at += Duration::from_millis(250);
            c.sent += 200;
            c.bytes += 240_000;
            link.update(c, 400_000, Some(40_000_000), Duration::from_millis(55), Duration::ZERO);
        }
        assert!(link.is_queueing_congested());

        // Clean ticks recover rapidly.
        c.at += Duration::from_millis(250);
        c.sent += 200;
        c.bytes += 240_000;
        link.update(c, 400_000, Some(40_000_000), Duration::from_millis(25), Duration::ZERO);
        assert!(!link.is_queueing_congested());
    }

    #[test]
    fn signal_levels_and_change_thresholds() {
        let excellent = NetworkStats {
            rtt_ms: 28,
            loss_ppm: 5_000,
        };
        assert_eq!(excellent.signal_level(), SignalLevel::Excellent);
        assert_eq!(excellent.bars(), 4);

        let good_by_rtt = NetworkStats {
            rtt_ms: 95,
            loss_ppm: 0,
        };
        assert_eq!(good_by_rtt.signal_level(), SignalLevel::Good);
        assert_eq!(good_by_rtt.bars(), 3);

        let good_by_loss = NetworkStats {
            rtt_ms: 20,
            loss_ppm: 25_000,
        };
        assert_eq!(good_by_loss.signal_level(), SignalLevel::Good);

        let fair = NetworkStats {
            rtt_ms: 180,
            loss_ppm: 50_000,
        };
        assert_eq!(fair.signal_level(), SignalLevel::Fair);
        assert_eq!(fair.bars(), 2);

        let poor_by_rtt = NetworkStats {
            rtt_ms: 260,
            loss_ppm: 0,
        };
        assert_eq!(poor_by_rtt.signal_level(), SignalLevel::Poor);
        assert_eq!(poor_by_rtt.bars(), 1);

        let poor_by_loss = NetworkStats {
            rtt_ms: 30,
            loss_ppm: 100_000,
        };
        assert_eq!(poor_by_loss.signal_level(), SignalLevel::Poor);

        // First reading always triggers; tiny jitter within the same level does not.
        assert!(NetworkStats::changed_significantly(None, excellent));
        assert!(!NetworkStats::changed_significantly(
            Some(excellent),
            NetworkStats {
                rtt_ms: 35,
                loss_ppm: 8_000,
            }
        ));
        // Crossing signal tier or >=15 ms RTT shift triggers.
        assert!(NetworkStats::changed_significantly(
            Some(excellent),
            NetworkStats {
                rtt_ms: 45,
                loss_ppm: 5_000,
            }
        ));
        assert!(NetworkStats::changed_significantly(Some(excellent), good_by_loss));
    }

    #[test]
    fn link_health_tracker_smooths_loss_and_decays_when_idle() {
        let mut tracker = LinkHealthTracker::default();
        let first = tracker.sample(100, 10, Duration::from_millis(32));
        assert_eq!(
            first,
            NetworkStats {
                rtt_ms: 32,
                loss_ppm: 0,
            }
        );

        // 10% loss over 100 packets raises EWMA smoothly.
        let s1 = tracker.sample(200, 20, Duration::from_millis(40));
        assert_eq!(s1.rtt_ms, 40);
        assert!(s1.loss_ppm >= 40_000 && s1.loss_ppm <= 60_000);

        // Quiet idle intervals decay stale loss toward zero.
        let mut last = s1;
        for _ in 0..20 {
            last = tracker.sample(200, 20, Duration::from_millis(30));
        }
        assert_eq!(last.loss_ppm, 0);
    }

    #[test]
    fn link_health_tracker_handles_keepalive_loss_delayed_loss_and_active_recovery() {
        // Production constructor starts initialized from current QUIC counters.
        let mut tracker = LinkHealthTracker::new(500, 5);

        // Single lost keepalive (d_sent=1, d_lost=1) must not spike to Poor (>8%).
        let keepalive = tracker.sample(501, 6, Duration::from_millis(25));
        assert_eq!(keepalive.signal_level(), SignalLevel::Excellent);
        assert!(keepalive.loss_ppm < 20_000, "loss_ppm={}", keepalive.loss_ppm);

        // Delayed loss reported on a quiet tick (d_sent=0, d_lost=2) is carried
        // to the next active tick rather than discarded.
        let _quiet = tracker.sample(501, 8, Duration::from_millis(25));
        let carried = tracker.sample(511, 8, Duration::from_millis(25));
        assert!(carried.loss_ppm > keepalive.loss_ppm, "carried={carried:?}");

        // Sustained active zero-loss traffic decays and snaps cleanly to 0 ppm.
        let mut sent = 511u64;
        let mut cur = carried;
        for _ in 0..20 {
            sent += 50;
            cur = tracker.sample(sent, 8, Duration::from_millis(25));
        }
        assert_eq!(cur.loss_ppm, 0);
    }

    #[test]
    fn changed_significantly_applies_tier_deadband_and_reports_zero_recovery() {
        let edge_lo = NetworkStats {
            rtt_ms: 60,
            loss_ppm: 0,
        };
        let edge_hi = NetworkStats {
            rtt_ms: 61,
            loss_ppm: 0,
        };
        // 60 <-> 61 ms jitter crosses the nominal tier cutoff but stays within deadband.
        assert!(!NetworkStats::changed_significantly(Some(edge_lo), edge_hi));
        // Real movement across the boundary still triggers.
        assert!(NetworkStats::changed_significantly(
            Some(NetworkStats {
                rtt_ms: 58,
                loss_ppm: 0,
            }),
            NetworkStats {
                rtt_ms: 66,
                loss_ppm: 0,
            }
        ));
        // Sub-1% loss recovering to exact 0% always publishes recovery.
        assert!(NetworkStats::changed_significantly(
            Some(NetworkStats {
                rtt_ms: 25,
                loss_ppm: 6_000,
            }),
            NetworkStats {
                rtt_ms: 25,
                loss_ppm: 0,
            }
        ));
    }
}
