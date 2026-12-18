//! Delivery-rate BBRv2-style QUIC congestion controller for Loopcast.
//!
//! Replaces `quinn-proto`'s experimental BBRv1 controller to fix two issues
//! observed under EasyTier WAN loss (0.5–5%) and ACK coalescing:
//! 1. True per-round delivery-rate estimation (`delivered / max(ack_dt, send_dt)`)
//!    with a properly expiring 10-round `MinMax` filter, immune to ACK batching
//!    and GSO burst division artifacts.
//! 2. BBRv2-style random-loss resilience: isolated random UDP loss (<8–10%)
//!    does not exit Startup prematurely or trap `cwnd` in conservation, while
//!    RTT inflation, ECN, persistent congestion, or sustained high loss (>10%)
//!    strictly clamp `inflight_hi` to prevent bufferbloat and standing loss on
//!    constrained / shallow-buffer links.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn_proto::RttEstimator;
use quinn_proto::congestion::{Controller, ControllerFactory, ControllerMetrics};

const BASE_DATAGRAM_SIZE: u64 = 1200;
/// 48 MTU (~57.6 KB) stays below a 10 Mbps / 25 ms shallow router queue cliff
/// (~62.5 KB BDP + queue) while keeping enough packets in flight on 40 ms / 5%
/// GE loss paths so a 3–4 packet burst does not starve ACKs into persistent congestion.
const DEFAULT_INITIAL_WINDOW: u64 = 48 * BASE_DATAGRAM_SIZE;
const MAX_CWND: u64 = 4 * 1024 * 1024;
const MIN_SAMPLE_INTERVAL: Duration = Duration::from_millis(4);
const MIN_RTT_FLOOR: Duration = Duration::from_millis(2);
/// Minimum RTT horizon used in `bdp()` so sub-millisecond loopback paths keep
/// enough `cwnd` to absorb Quinn's 5 ms `max_ack_delay` + OS timer jitter.
const MIN_BDP_RTT_FLOOR: Duration = Duration::from_millis(6);
const MIN_RTT_BUCKET_SPAN: Duration = Duration::from_secs(5);
const PROBE_RTT_INTERVAL: Duration = Duration::from_secs(10);
const PROBE_RTT_DURATION_CAP: Duration = Duration::from_millis(120);
const PROBE_RTT_DURATION_MIN: Duration = Duration::from_millis(40);
/// 24 rounds (~0.6 s at 25 ms RTT, ~1.0 s at 40 ms RTT) preserves peak bandwidth
/// estimates across 60 fps P-frame valleys while `inflight_hi` still clamps immediately
/// on real queueing or loss.
const BW_WINDOW_ROUNDS: u64 = 24;

const STARTUP_GAIN: f32 = 2.885;
const STARTUP_GROWTH_TARGET: f64 = 1.25;
const STARTUP_FULL_BW_ROUNDS: u8 = 3;
/// Quinn's pacer paces solely from `1.25 * Controller::window() / SRTT`
/// (ignoring `ControllerMetrics::pacing_rate`), so cwnd gains must account
/// for Quinn's built-in 1.25x multiplier to avoid 2.3x+ bursts into shallow
/// router queues.
const DRAIN_CWND_GAIN: f32 = 0.90;
const DRAIN_MAX_ROUNDS: u8 = 3;
const PROBE_DOWN_CWND_GAIN: f32 = 1.05;
const CRUISE_CWND_GAIN: f32 = 1.65;
const PROBE_UP_CWND_GAIN: f32 = 1.90;
/// BBRv2-style headroom factor below `inflight_hi` during Cruise so shallow-buffer
/// bottlenecks stay below the tail-drop cliff without double-discounting LinkSample.
const INFLIGHT_HEADROOM: f64 = 0.90;
/// Clean rounds to cruise below `inflight_hi` before probing upward again.
const INFLIGHT_HI_PROBE_ROUNDS: u32 = 10;
const PROBE_BW_GAINS: [f32; 6] = [1.25, 0.75, 1.0, 1.0, 1.0, 1.0];

/// Kathleen Nichols' 3-sample windowed maximum filter over round numbers.
#[derive(Clone, Copy, Debug)]
struct MinMax {
    window: u64,
    samples: [(u64, u64); 3],
}

impl MinMax {
    fn new(window: u64) -> Self {
        Self {
            window,
            samples: [(0, 0); 3],
        }
    }

    fn get(&self) -> u64 {
        self.samples[0].1
    }

    fn update_max(&mut self, round: u64, value: u64) {
        let sample = (round, value);
        if self.samples[0].1 == 0 || value >= self.samples[0].1 || round.saturating_sub(self.samples[2].0) > self.window
        {
            self.samples = [sample; 3];
            return;
        }
        if value >= self.samples[1].1 {
            self.samples[2] = sample;
            self.samples[1] = sample;
        } else if value >= self.samples[2].1 {
            self.samples[2] = sample;
        }

        let dt = round.saturating_sub(self.samples[0].0);
        if dt > self.window {
            self.samples[0] = self.samples[1];
            self.samples[1] = self.samples[2];
            self.samples[2] = sample;
            if round.saturating_sub(self.samples[0].0) > self.window {
                self.samples[0] = self.samples[1];
                self.samples[1] = self.samples[2];
                self.samples[2] = sample;
            }
        } else if self.samples[1].0 == self.samples[0].0 && dt > self.window / 4 {
            self.samples[2] = sample;
            self.samples[1] = sample;
        } else if self.samples[2].0 == self.samples[1].0 && dt > self.window / 2 {
            self.samples[2] = sample;
        }
    }
}

/// Configuration factory for [`DeliveryBbr`].
#[derive(Clone, Debug)]
pub struct DeliveryBbrConfig {
    initial_window: u64,
}

impl DeliveryBbrConfig {
    pub fn initial_window(&mut self, value: u64) -> &mut Self {
        self.initial_window = value;
        self
    }
}

impl Default for DeliveryBbrConfig {
    fn default() -> Self {
        Self {
            initial_window: DEFAULT_INITIAL_WINDOW,
        }
    }
}

impl ControllerFactory for DeliveryBbrConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(DeliveryBbr::new(self, now, current_mtu))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Startup,
    Drain,
    ProbeBw,
    ProbeRtt,
}

/// Delivery-rate BBRv2-style congestion controller implementing [`Controller`].
#[derive(Clone, Debug)]
pub struct DeliveryBbr {
    config: Arc<DeliveryBbrConfig>,
    current_mtu: u64,
    init_cwnd: u64,
    min_cwnd: u64,
    cwnd: u64,
    mode: Mode,
    cycle_idx: usize,
    cycle_start: Option<Instant>,

    // Bandwidth estimation (bytes/sec) over a sliding 10-round window.
    max_bw: MinMax,
    total_delivered: u64,
    round_count: u64,
    max_sent_pn: u64,
    max_acked_pn: u64,
    round_end_pn: u64,
    round_start_delivered: u64,
    prev_round_end_time: Option<Instant>,
    prev_round_last_sent: Option<Instant>,
    round_first_ack: Option<(Instant, u64)>,
    round_first_sent: Option<Instant>,
    round_last_sent: Option<Instant>,
    round_non_app_limited_bytes: u64,
    round_lost_bytes: u64,
    round_ecn_events: u64,
    round_in_flight_peak: u64,
    batch_acked_bytes: u64,

    // Startup full-bandwidth detection and Drain safety cap.
    bw_at_last_round: u64,
    rounds_without_bw_gain: u8,
    drain_rounds: u8,

    // Rolling 5s+5s min-RTT window so EasyTier route changes expire cleanly.
    smoothed_rtt: Duration,
    rtt_bucket_start: Option<Instant>,
    rtt_curr_min: Option<Duration>,
    rtt_prev_min: Option<Duration>,
    probe_rtt_last_started: Instant,
    probe_rtt_exit_at: Option<Instant>,

    // BBRv2 safety ceiling against queue buildup & shallow-buffer standing loss.
    loss_ewma: f64,
    high_loss_rounds: u8,
    inflight_hi: Option<u64>,
    inflight_hi_from_loss: bool,
    clean_rounds: u32,
    next_backoff_round: u64,
}

impl DeliveryBbr {
    pub fn new(config: Arc<DeliveryBbrConfig>, now: Instant, current_mtu: u16) -> Self {
        let mtu = u64::from(current_mtu).max(BASE_DATAGRAM_SIZE);
        let min_cwnd = 4 * mtu;
        let init_cwnd = config.initial_window.clamp(min_cwnd, MAX_CWND);
        Self {
            config,
            current_mtu: mtu,
            init_cwnd,
            min_cwnd,
            cwnd: init_cwnd,
            mode: Mode::Startup,
            cycle_idx: 2,
            cycle_start: None,
            max_bw: MinMax::new(BW_WINDOW_ROUNDS),
            total_delivered: 0,
            round_count: 0,
            max_sent_pn: 0,
            max_acked_pn: 0,
            round_end_pn: 0,
            round_start_delivered: 0,
            prev_round_end_time: None,
            prev_round_last_sent: None,
            round_first_ack: None,
            round_first_sent: None,
            round_last_sent: None,
            round_non_app_limited_bytes: 0,
            round_lost_bytes: 0,
            round_ecn_events: 0,
            round_in_flight_peak: 0,
            batch_acked_bytes: 0,
            bw_at_last_round: 0,
            rounds_without_bw_gain: 0,
            drain_rounds: 0,
            smoothed_rtt: Duration::ZERO,
            rtt_bucket_start: None,
            rtt_curr_min: None,
            rtt_prev_min: None,
            probe_rtt_last_started: now,
            probe_rtt_exit_at: None,
            loss_ewma: 0.0,
            high_loss_rounds: 0,
            inflight_hi: None,
            inflight_hi_from_loss: false,
            clean_rounds: 0,
            next_backoff_round: 0,
        }
    }

    fn update_min_rtt(&mut self, now: Instant, sample: Duration) {
        if sample.is_zero() {
            return;
        }
        let prev_min = self.min_rtt();
        let mut rotated = false;
        match self.rtt_bucket_start {
            None => {
                self.rtt_bucket_start = Some(now);
                self.rtt_curr_min = Some(sample);
                self.rtt_prev_min = None;
            }
            Some(start) => {
                let elapsed = now.saturating_duration_since(start);
                if elapsed >= MIN_RTT_BUCKET_SPAN * 2 {
                    self.rtt_bucket_start = Some(now);
                    self.rtt_prev_min = None;
                    self.rtt_curr_min = Some(sample);
                    rotated = true;
                } else if elapsed >= MIN_RTT_BUCKET_SPAN {
                    self.rtt_bucket_start = Some(now);
                    self.rtt_prev_min = self.rtt_curr_min;
                    self.rtt_curr_min = Some(sample);
                    rotated = true;
                } else {
                    self.rtt_curr_min = Some(self.rtt_curr_min.map_or(sample, |m| m.min(sample)));
                }
            }
        }
        // When a rotating min-RTT bucket expires and baseline RTT shifts upward
        // (e.g. EasyTier P2P -> relayed route shift), clear stale RTT-only caps
        // that were calibrated against the smaller previous RTT.
        if rotated
            && !prev_min.is_zero()
            && self.min_rtt() > prev_min
            && !self.inflight_hi_from_loss
            && self.loss_ewma < 0.04
        {
            self.inflight_hi = None;
        }
    }

    fn min_rtt(&self) -> Duration {
        match (self.rtt_prev_min, self.rtt_curr_min) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => self.smoothed_rtt,
        }
    }

    fn bdp(&self) -> u64 {
        let bw = self.max_bw.get();
        if bw == 0 {
            return 0;
        }
        let min_rtt = self.min_rtt();
        // On sub-5 ms loopback paths, ACK coalescing (5 ms) + OS timer jitter
        // push actual SRTT to 6–15 ms during bursts; floor BDP RTT against
        // smoothed RTT (clamped 6..15 ms) so loopback cwnd never starves.
        let rtt = if min_rtt < Duration::from_millis(5) {
            self.smoothed_rtt.clamp(MIN_BDP_RTT_FLOOR, Duration::from_millis(15))
        } else {
            min_rtt.max(MIN_BDP_RTT_FLOOR)
        };
        ((bw as u128 * rtt.as_micros()) / 1_000_000) as u64
    }

    fn target_cwnd(&self, gain: f32) -> u64 {
        let bdp = self.bdp();
        if bdp == 0 {
            return self.init_cwnd;
        }
        let target = (bdp as f64 * f64::from(gain)) as u64;
        target.clamp(self.min_cwnd, MAX_CWND)
    }

    fn pacing_rate_bps(&self) -> Option<u64> {
        let min_rtt = self.min_rtt();
        let bw_bytes_s = self.max_bw.get();
        if bw_bytes_s > 0 {
            let mut bps = bw_bytes_s.saturating_mul(8);
            // If a hard safety ceiling is active on a constrained/shallow-buffer link,
            // reflect the ceiling honestly without double-discounting LinkSample.
            if let Some(hi) = self.inflight_hi {
                let rtt_s = min_rtt.max(MIN_RTT_FLOOR).as_secs_f64();
                let hi_bps = (hi as f64 * 0.95 * 8.0 / rtt_s) as u64;
                bps = bps.min(hi_bps.max(1));
            }
            return Some(bps);
        }
        if !min_rtt.is_zero() {
            let init_bps = (self.init_cwnd as f64 * 8.0 / min_rtt.max(Duration::from_millis(5)).as_secs_f64()) as u64;
            return Some(init_bps);
        }
        None
    }

    /// Core ACK handler separated from `RttEstimator` for deterministic unit testing.
    fn record_ack(&mut self, now: Instant, sent: Instant, bytes: u64, app_limited: bool, smoothed_rtt: Duration) {
        let delivered_before = self.total_delivered;
        self.total_delivered = self.total_delivered.saturating_add(bytes);
        self.batch_acked_bytes = self.batch_acked_bytes.saturating_add(bytes);
        if !app_limited {
            self.round_non_app_limited_bytes = self.round_non_app_limited_bytes.saturating_add(bytes);
        }
        if self.round_first_ack.is_none() {
            self.round_first_ack = Some((now, delivered_before));
        }
        self.round_first_sent = Some(self.round_first_sent.map_or(sent, |prev| prev.min(sent)));
        self.round_last_sent = Some(self.round_last_sent.map_or(sent, |prev| prev.max(sent)));
        if !smoothed_rtt.is_zero() {
            self.smoothed_rtt = smoothed_rtt;
            self.update_min_rtt(now, smoothed_rtt);
        }
    }

    fn finish_acks(&mut self, now: Instant, in_flight: u64, app_limited: bool, largest_acked: Option<u64>) {
        let batch_acked = self.batch_acked_bytes;
        self.batch_acked_bytes = 0;

        if let Some(pn) = largest_acked {
            self.max_acked_pn = self.max_acked_pn.max(pn);
        }
        self.round_in_flight_peak = self.round_in_flight_peak.max(in_flight.saturating_add(batch_acked));

        if batch_acked == 0 {
            return;
        }

        let Some(prev_end_time) = self.prev_round_end_time else {
            self.prev_round_end_time = Some(now);
            self.prev_round_last_sent = self.round_last_sent;
            self.round_start_delivered = self.total_delivered;
            self.round_end_pn = self.max_sent_pn;
            self.reset_round_accumulators(in_flight);
            return;
        };

        let raw_ack_elapsed = now.saturating_duration_since(prev_end_time);
        let min_round_span = (self.min_rtt() / 2).max(MIN_SAMPLE_INTERVAL);
        let round_ready = self.max_acked_pn > self.round_end_pn && raw_ack_elapsed >= min_round_span;

        if round_ready {
            self.round_count = self.round_count.saturating_add(1);
            let delivered_in_round = self.total_delivered.saturating_sub(self.round_start_delivered);
            let idle_gap_limit = self.smoothed_rtt.saturating_mul(2) + Duration::from_millis(25);

            let (sample_bytes, sample_elapsed) = if raw_ack_elapsed <= idle_gap_limit {
                let send_elapsed = match (self.prev_round_last_sent, self.round_last_sent) {
                    (Some(prev_s), Some(last_s)) => last_s.saturating_duration_since(prev_s),
                    _ => Duration::ZERO,
                };
                (delivered_in_round, raw_ack_elapsed.max(send_elapsed))
            } else if let Some((first_ack_t, first_ack_deliv)) = self.round_first_ack {
                let ack_elapsed = now.saturating_duration_since(first_ack_t);
                let send_elapsed = match (self.round_first_sent, self.round_last_sent) {
                    (Some(first_s), Some(last_s)) => last_s.saturating_duration_since(first_s),
                    _ => Duration::ZERO,
                };
                (
                    self.total_delivered.saturating_sub(first_ack_deliv),
                    ack_elapsed.max(send_elapsed),
                )
            } else {
                (0, Duration::ZERO)
            };

            let round_app_limited = self.round_non_app_limited_bytes < delivered_in_round / 2;
            if sample_bytes > 0 && sample_elapsed >= MIN_SAMPLE_INTERVAL {
                let bw = ((u128::from(sample_bytes) * 1_000_000_000) / sample_elapsed.as_nanos()) as u64;
                if !round_app_limited || bw >= self.max_bw.get() {
                    self.max_bw.update_max(self.round_count, bw);
                }
            }

            let total_round_bytes = delivered_in_round.saturating_add(self.round_lost_bytes);
            let round_loss = if total_round_bytes > 0 {
                self.round_lost_bytes as f64 / total_round_bytes as f64
            } else {
                0.0
            };
            // Weight EWMA alpha by round packet count so a single 3-4 packet
            // Gilbert-Elliott burst during a low-rate round (~10 pkts) cannot
            // spike `loss_ewma` and trap `inflight_hi` near `min_cwnd`.
            let round_pkts = (total_round_bytes as f64 / self.current_mtu as f64).max(1.0);
            let loss_alpha = (round_pkts / (round_pkts + 40.0)).clamp(0.05, 0.35);
            self.loss_ewma = self.loss_ewma * (1.0 - loss_alpha) + round_loss * loss_alpha;

            if self.round_lost_bytes >= 4 * self.current_mtu && round_loss >= 0.15 {
                self.high_loss_rounds = self.high_loss_rounds.saturating_add(1);
            } else {
                self.high_loss_rounds = 0;
            }

            let min_rtt = self.min_rtt();
            let queue_delay = self.smoothed_rtt.saturating_sub(min_rtt);
            // Keep queueing threshold safely above WAN jitter (±4 ms) + peer
            // ACK delay (5 ms, ~14 ms / 1.44x max trough-to-SRTT on S4), while
            // catching 25 ms shallow router queues (S6) before tail-drop hits.
            let rtt_inflated = min_rtt >= Duration::from_millis(5)
                && queue_delay >= Duration::from_millis(18)
                && self.smoothed_rtt.as_secs_f64() >= min_rtt.as_secs_f64() * 1.50;
            let severe_rtt = min_rtt >= Duration::from_millis(5)
                && queue_delay >= Duration::from_millis(35)
                && self.smoothed_rtt.as_secs_f64() >= min_rtt.as_secs_f64() * 1.75;
            // Distinguish zero-queueing GE burst loss (flat RTT, ~5% mean) from
            // real shallow-buffer tail-drop: RTT inflation triggers immediately
            // (and escalates with >=5% co-loss), while flat-RTT loss-only backoff
            // requires unmistakable cliff loss (>=12 MSS & >=30%) or 3 consecutive
            // rounds of >=15% loss with >=15% packet-weighted EWMA.
            let rtt_plus_loss = rtt_inflated && self.round_lost_bytes >= 3 * self.current_mtu && round_loss >= 0.05;
            let severe_loss = rtt_plus_loss || (self.round_lost_bytes >= 12 * self.current_mtu && round_loss >= 0.30);
            let sustained_high_loss =
                self.high_loss_rounds >= 3 && self.loss_ewma >= 0.15 && self.round_lost_bytes >= 4 * self.current_mtu;
            let ecn_congested = self.round_ecn_events > 0;
            let congested = rtt_inflated || severe_loss || sustained_high_loss || ecn_congested;

            if congested {
                self.clean_rounds = 0;
                let loss_or_ecn = severe_loss || sustained_high_loss || ecn_congested;
                if self.round_count >= self.next_backoff_round || loss_or_ecn {
                    let beta = if severe_loss || severe_rtt || ecn_congested {
                        0.75
                    } else {
                        0.85
                    };
                    let bdp = self.bdp();
                    let anchor = self.round_in_flight_peak.max(bdp).max(self.min_cwnd);
                    let floor = if loss_or_ecn {
                        self.min_cwnd
                    } else {
                        // RTT-only inflation drains standing queue smoothly toward
                        // ~1.0 BDP (`1.10 * INFLIGHT_HEADROOM`) without collapsing
                        // below 1 BDP during healthy IDR bursts or route RTT shifts.
                        (bdp.saturating_mul(11) / 10).max(self.min_cwnd)
                    };
                    let cap = ((anchor as f64 * beta) as u64).clamp(floor, MAX_CWND);
                    self.inflight_hi = Some(self.inflight_hi.map_or(cap, |prev| prev.min(cap).max(floor)));
                    self.inflight_hi_from_loss |= loss_or_ecn;
                    self.next_backoff_round = self.round_count.saturating_add(2);
                }
                if self.mode == Mode::ProbeBw && self.cycle_idx == 0 {
                    // Abort ProbeUp immediately and drain the built queue.
                    self.cycle_idx = 1;
                    self.cycle_start = Some(now);
                }
            } else {
                self.clean_rounds = self.clean_rounds.saturating_add(1);
                if let Some(hi) = self.inflight_hi {
                    // Cruise below `inflight_hi` before probing upward. When RTT shows
                    // no queueing (`queue_delay < 18ms`) and smoothed loss is below 11%,
                    // recover rapidly even if app-limited so transient 5% GE bursts or
                    // an early PTO never pin `inflight_hi` on an 80M WAN path.
                    let flat_rtt_low_loss = queue_delay < Duration::from_millis(18) && self.loss_ewma < 0.11;
                    let needed_rounds = if flat_rtt_low_loss && self.inflight_hi_from_loss {
                        3
                    } else {
                        INFLIGHT_HI_PROBE_ROUNDS
                    };
                    let ready_to_probe = self.clean_rounds >= needed_rounds
                        && (flat_rtt_low_loss
                            || (self.mode == Mode::ProbeBw && self.cycle_idx == 0 && !round_app_limited));
                    if ready_to_probe {
                        let growth = if flat_rtt_low_loss && self.inflight_hi_from_loss {
                            1.50
                        } else {
                            // Gentle probing after queueing-induced caps avoids
                            // cyclic re-overflow on shallow-buffer links.
                            1.15
                        };
                        let grown = ((hi as f64 * growth) as u64).max(hi + 2 * self.current_mtu);
                        if grown >= self.target_cwnd(CRUISE_CWND_GAIN) {
                            self.inflight_hi = None;
                            self.inflight_hi_from_loss = false;
                        } else {
                            self.inflight_hi = Some(grown);
                        }
                        self.clean_rounds = 0;
                    }
                }
            }

            // Advance Startup -> Drain -> ProbeBw.
            if self.mode == Mode::Startup {
                if !round_app_limited {
                    let bw = self.max_bw.get();
                    if bw as f64 >= self.bw_at_last_round as f64 * STARTUP_GROWTH_TARGET {
                        self.bw_at_last_round = bw;
                        self.rounds_without_bw_gain = 0;
                    } else {
                        self.rounds_without_bw_gain = self.rounds_without_bw_gain.saturating_add(1);
                    }
                }
                if self.rounds_without_bw_gain >= STARTUP_FULL_BW_ROUNDS || congested {
                    self.mode = Mode::Drain;
                    self.drain_rounds = 0;
                }
            } else if self.mode == Mode::Drain {
                self.drain_rounds = self.drain_rounds.saturating_add(1);
                if in_flight <= self.target_cwnd(1.0) || self.drain_rounds >= DRAIN_MAX_ROUNDS {
                    self.enter_probe_bw(now);
                }
            } else if self.mode == Mode::ProbeBw {
                self.advance_probe_bw(now, in_flight);
            }

            self.maybe_probe_rtt(now, in_flight, app_limited, true);

            self.prev_round_end_time = Some(now);
            self.prev_round_last_sent = self.round_last_sent;
            self.round_start_delivered = self.total_delivered;
            self.round_end_pn = self.max_sent_pn;
            self.reset_round_accumulators(in_flight);
        } else {
            if self.mode == Mode::Drain && in_flight <= self.target_cwnd(1.0) {
                self.enter_probe_bw(now);
            }
            self.maybe_probe_rtt(now, in_flight, app_limited, false);
        }

        self.update_cwnd(batch_acked);
    }

    fn reset_round_accumulators(&mut self, in_flight: u64) {
        self.round_first_ack = None;
        self.round_first_sent = None;
        self.round_last_sent = None;
        self.round_non_app_limited_bytes = 0;
        self.round_lost_bytes = 0;
        self.round_ecn_events = 0;
        self.round_in_flight_peak = in_flight;
    }

    fn enter_probe_bw(&mut self, now: Instant) {
        self.mode = Mode::ProbeBw;
        self.cycle_idx = 2; // Start cruising cleanly before first probe-up.
        self.cycle_start = Some(now);
    }

    fn advance_probe_bw(&mut self, now: Instant, in_flight: u64) {
        let min_rtt = self.min_rtt().max(MIN_RTT_FLOOR);
        let phase_elapsed = self
            .cycle_start
            .is_some_and(|start| now.saturating_duration_since(start) >= min_rtt);
        let gain = PROBE_BW_GAINS[self.cycle_idx];
        let drain_done = gain < 1.0 && in_flight <= self.target_cwnd(1.0);
        if phase_elapsed || drain_done {
            self.cycle_idx = (self.cycle_idx + 1) % PROBE_BW_GAINS.len();
            self.cycle_start = Some(now);
        }
    }

    fn maybe_probe_rtt(&mut self, now: Instant, in_flight: u64, app_limited: bool, is_round_start: bool) {
        if !app_limited
            && self.mode != Mode::ProbeRtt
            && now.saturating_duration_since(self.probe_rtt_last_started) >= PROBE_RTT_INTERVAL
            && self.max_bw.get() > 0
        {
            self.mode = Mode::ProbeRtt;
            self.probe_rtt_last_started = now;
            self.probe_rtt_exit_at = None;
        }
        if self.mode == Mode::ProbeRtt {
            let probe_cwnd = self.probe_rtt_cwnd();
            match self.probe_rtt_exit_at {
                None => {
                    if in_flight <= probe_cwnd.saturating_add(self.current_mtu) {
                        let dur = self
                            .min_rtt()
                            .saturating_mul(2)
                            .clamp(PROBE_RTT_DURATION_MIN, PROBE_RTT_DURATION_CAP);
                        self.probe_rtt_exit_at = Some(now + dur);
                    }
                }
                Some(exit_at) if is_round_start && now >= exit_at => {
                    self.probe_rtt_exit_at = None;
                    self.enter_probe_bw(now);
                }
                Some(_) => {}
            }
        }
    }

    fn probe_rtt_cwnd(&self) -> u64 {
        let mut target = self.target_cwnd(0.75);
        if let Some(hi) = self.inflight_hi {
            target = target.min(hi);
        }
        target.clamp(self.min_cwnd, MAX_CWND)
    }

    fn update_cwnd(&mut self, batch_acked: u64) {
        if self.mode == Mode::ProbeRtt {
            self.cwnd = self.probe_rtt_cwnd();
            return;
        }

        let gain = match self.mode {
            Mode::Startup => STARTUP_GAIN,
            Mode::Drain => DRAIN_CWND_GAIN,
            Mode::ProbeBw => match self.cycle_idx {
                0 => PROBE_UP_CWND_GAIN,
                1 => {
                    // Only shrink cwnd during ProbeDown when a queue cap is active
                    // or measurable WAN queueing delay exists; never starve loopback
                    // or uncongested app-limited WAN paths.
                    let min_rtt = self.min_rtt();
                    let q_delay = self.smoothed_rtt.saturating_sub(min_rtt);
                    if self.inflight_hi.is_some()
                        || (min_rtt >= Duration::from_millis(5) && q_delay >= Duration::from_millis(10))
                    {
                        PROBE_DOWN_CWND_GAIN
                    } else {
                        CRUISE_CWND_GAIN
                    }
                }
                _ => CRUISE_CWND_GAIN,
            },
            Mode::ProbeRtt => 0.75,
        };

        let mut target = self.target_cwnd(gain);
        if self.mode == Mode::Startup {
            target = target.max(self.init_cwnd);
        }
        if let Some(hi) = self.inflight_hi {
            let cap =
                if self.mode == Mode::ProbeBw && self.cycle_idx == 0 && self.clean_rounds >= INFLIGHT_HI_PROBE_ROUNDS {
                    (hi as f64 * 1.10) as u64
                } else {
                    (hi as f64 * INFLIGHT_HEADROOM) as u64
                };
            target = target.min(cap.max(self.min_cwnd));
        }

        if self.cwnd < target {
            self.cwnd = self.cwnd.saturating_add(batch_acked).min(target);
        } else {
            self.cwnd = target;
        }
        self.cwnd = self.cwnd.clamp(self.min_cwnd, MAX_CWND);
    }

    fn record_congestion(&mut self, is_persistent_congestion: bool, lost_bytes: u64) {
        if is_persistent_congestion {
            // Follow RFC 9002 by collapsing cwnd to min_cwnd immediately, but do
            // not pin `inflight_hi = min_cwnd` during Startup (when bdp == 0),
            // which would trap a 5% GE-loss path at ~0.4 Mbps after an early PTO.
            self.cwnd = self.min_cwnd;
            let base = if self.bdp() > 0 {
                self.bdp() / 2
            } else {
                self.init_cwnd / 2
            };
            let cap = base.max(16 * self.current_mtu);
            self.inflight_hi = Some(self.inflight_hi.map_or(cap, |prev| prev.min(cap)));
            self.inflight_hi_from_loss = true;
            return;
        }
        if lost_bytes == 0 {
            self.round_ecn_events = self.round_ecn_events.saturating_add(1);
        } else {
            self.round_lost_bytes = self.round_lost_bytes.saturating_add(lost_bytes);
        }
    }
}

impl Controller for DeliveryBbr {
    fn on_sent(&mut self, _now: Instant, _bytes: u64, last_packet_number: u64) {
        self.max_sent_pn = self.max_sent_pn.max(last_packet_number);
    }

    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, app_limited: bool, rtt: &RttEstimator) {
        self.record_ack(now, sent, bytes, app_limited, rtt.get());
    }

    fn on_end_acks(&mut self, now: Instant, in_flight: u64, app_limited: bool, largest_packet_num_acked: Option<u64>) {
        self.finish_acks(now, in_flight, app_limited, largest_packet_num_acked);
    }

    fn on_congestion_event(&mut self, _now: Instant, _sent: Instant, is_persistent_congestion: bool, lost_bytes: u64) {
        self.record_congestion(is_persistent_congestion, lost_bytes);
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.current_mtu = u64::from(new_mtu).max(BASE_DATAGRAM_SIZE);
        self.min_cwnd = 4 * self.current_mtu;
        self.init_cwnd = self.config.initial_window.clamp(self.min_cwnd, MAX_CWND);
        self.cwnd = self.cwnd.clamp(self.min_cwnd, MAX_CWND);
    }

    fn window(&self) -> u64 {
        self.cwnd
    }

    fn metrics(&self) -> ControllerMetrics {
        let mut metrics = ControllerMetrics::default();
        metrics.congestion_window = self.cwnd;
        metrics.pacing_rate = self.pacing_rate_bps();
        metrics
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.init_cwnd
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simulates one RTT round of batched ACKs (each ACK batch covering `pkts_per_ack` packets).
    #[allow(clippy::too_many_arguments)]
    fn run_batched_round(
        bbr: &mut DeliveryBbr,
        t: &mut Instant,
        pn: &mut u64,
        rtt: Duration,
        rate_bps: u64,
        loss_ratio: f64,
        pkts_per_ack: u64,
        mtu: u64,
    ) {
        let round_bytes = ((rate_bps as f64 / 8.0) * rtt.as_secs_f64()) as u64;
        let total_pkts = (round_bytes / mtu).max(pkts_per_ack);
        let lost_pkts = (total_pkts as f64 * loss_ratio).round() as u64;
        let acked_pkts = total_pkts.saturating_sub(lost_pkts);
        let batches = (acked_pkts / pkts_per_ack).max(1);
        let step = rtt / batches as u32;
        let in_flight = round_bytes.min(bbr.window());

        // Pre-send the next RTT's packets so `max_sent_pn` leads `max_acked_pn` by 1 RTT,
        // matching real pipelined QUIC transmission.
        let round_ack_start_pn = *pn;
        for _ in 0..total_pkts {
            *pn += 1;
            bbr.on_sent(*t, mtu, *pn);
        }
        let mut acked_pn = round_ack_start_pn;
        for batch in 0..batches {
            *t += step;
            let sent_t = t.checked_sub(rtt).unwrap_or(*t);
            for _ in 0..pkts_per_ack {
                acked_pn += 1;
                // All packets in this ACK batch share the exact same `now` timestamp.
                bbr.record_ack(*t, sent_t, mtu, false, rtt);
            }
            if batch == batches / 2 && lost_pkts > 0 {
                bbr.record_congestion(false, lost_pkts * mtu);
            }
            bbr.finish_acks(*t, in_flight, false, Some(acked_pn));
        }
    }

    #[test]
    fn batched_acks_measure_true_80m_delivery_rate() {
        let start = Instant::now();
        let mut t = start;
        let mut bbr = DeliveryBbr::new(Arc::new(DeliveryBbrConfig::default()), start, 1320);
        let mut pn = 0;

        // 8 packets per ACK batch at 80 Mbps, 25 ms RTT — stock quinn-proto BBR
        // would underestimate this by ~8x due to single-packet delta division.
        for _ in 0..12 {
            run_batched_round(
                &mut bbr,
                &mut t,
                &mut pn,
                Duration::from_millis(25),
                80_000_000,
                0.0,
                8,
                1320,
            );
        }

        let pacing = bbr.pacing_rate_bps().unwrap();
        assert!(
            (65_000_000..=95_000_000).contains(&pacing),
            "expected ~80 Mbps delivery rate with 8-pkt ACK batching, got {pacing}"
        );
        assert!(bbr.window() >= 300_000, "expected >=300 KB cwnd, got {}", bbr.window());
    }

    #[test]
    fn random_five_percent_loss_does_not_collapse_cwnd() {
        let start = Instant::now();
        let mut t = start;
        let mut bbr = DeliveryBbr::new(Arc::new(DeliveryBbrConfig::default()), start, 1320);
        let mut pn = 0;

        for _ in 0..30 {
            run_batched_round(
                &mut bbr,
                &mut t,
                &mut pn,
                Duration::from_millis(40),
                80_000_000,
                0.05,
                4,
                1320,
            );
        }

        let pacing = bbr.pacing_rate_bps().unwrap();
        assert!(
            pacing >= 60_000_000,
            "expected >=60 Mbps under 5% random non-congestive loss, got {pacing}"
        );
        assert!(
            bbr.window() >= 400_000,
            "cwnd collapsed under 5% random loss: {}",
            bbr.window()
        );
        assert!(bbr.inflight_hi.is_none(), "random 5% loss should not clamp inflight_hi");
    }

    #[test]
    fn shallow_buffer_3m_bottleneck_converges_without_standing_loss() {
        let start = Instant::now();
        let mut t = start;
        let mut bbr = DeliveryBbr::new(Arc::new(DeliveryBbrConfig::default()), start, 1320);
        let mut pn = 0;
        let rtt = Duration::from_millis(80);
        let pipe_bps = 3_000_000_u64;

        for _ in 0..25 {
            let offered_bps = (bbr.window() as f64 * 8.0 / rtt.as_secs_f64()) as u64;
            let delivered_bps = offered_bps.min(pipe_bps);
            let drop_ratio = if offered_bps > pipe_bps {
                (offered_bps - pipe_bps) as f64 / offered_bps as f64
            } else {
                0.0
            };
            run_batched_round(
                &mut bbr,
                &mut t,
                &mut pn,
                rtt,
                delivered_bps.max(500_000),
                drop_ratio,
                2,
                1320,
            );
        }

        let pacing = bbr.pacing_rate_bps().unwrap();
        assert!(
            pacing <= 4_500_000,
            "expected shallow-buffer 3 Mbps bottleneck pacing <=4.5 Mbps, got {pacing}"
        );
        assert!(
            bbr.window() <= 80_000,
            "expected bounded cwnd on 3 Mbps pipe (30 KB BDP), got {}",
            bbr.window()
        );
    }

    #[test]
    fn rtt_inflation_triggers_backoff_and_route_shift_expires_min_rtt() {
        let start = Instant::now();
        let mut t = start;
        let mut bbr = DeliveryBbr::new(Arc::new(DeliveryBbrConfig::default()), start, 1320);
        let mut pn = 0;

        // Clean 25 ms baseline at 60 Mbps.
        for _ in 0..10 {
            run_batched_round(
                &mut bbr,
                &mut t,
                &mut pn,
                Duration::from_millis(25),
                60_000_000,
                0.0,
                4,
                1320,
            );
        }
        let clean_cwnd = bbr.window();

        // Queue buildup inflates RTT 25 ms -> 75 ms (+50 ms, 3x).
        for _ in 0..3 {
            run_batched_round(
                &mut bbr,
                &mut t,
                &mut pn,
                Duration::from_millis(75),
                30_000_000,
                0.0,
                4,
                1320,
            );
        }
        assert!(
            bbr.inflight_hi.is_some(),
            "RTT inflation must set inflight_hi safety cap"
        );
        assert!(
            bbr.window() < clean_cwnd,
            "RTT inflation must shrink cwnd: {} vs {clean_cwnd}",
            bbr.window()
        );

        // Simulate permanent EasyTier route shift to 50 ms over >10 seconds.
        let shift_end = t + Duration::from_secs(12);
        while t < shift_end {
            run_batched_round(
                &mut bbr,
                &mut t,
                &mut pn,
                Duration::from_millis(50),
                60_000_000,
                0.0,
                4,
                1320,
            );
        }
        assert_eq!(
            bbr.min_rtt(),
            Duration::from_millis(50),
            "rotating min_rtt must adopt 50 ms route"
        );
        assert!(
            bbr.pacing_rate_bps().unwrap() >= 50_000_000,
            "should recover full 60 Mbps after route shift"
        );
    }

    #[test]
    fn persistent_congestion_drops_to_min_cwnd() {
        let start = Instant::now();
        let mut bbr = DeliveryBbr::new(Arc::new(DeliveryBbrConfig::default()), start, 1320);
        bbr.record_congestion(true, 10_000);
        assert_eq!(bbr.window(), 4 * 1320);
    }

    #[test]
    fn shallow_buffer_10m_s6_keeps_low_loss_and_bounded_cwnd() {
        let start = Instant::now();
        let mut t = start;
        let mut bbr = DeliveryBbr::new(Arc::new(DeliveryBbrConfig::default()), start, 1320);
        let mut pn = 0;
        let base_rtt = Duration::from_millis(25);
        let pipe_bps = 10_000_000_u64;
        let bdp_bytes = 31_250_u64; // 10 Mbps * 25 ms
        let max_q_bytes = 31_250_u64; // 25 ms tail-drop queue

        let mut steady_loss_sum = 0.0;
        let mut steady_rounds = 0;
        for round in 0..40 {
            let in_flight = bbr.window();
            let q_bytes = in_flight.saturating_sub(bdp_bytes).min(max_q_bytes);
            let q_delay_ms = (q_bytes as f64 * 8.0 / pipe_bps as f64 * 1000.0) as u64;
            let rtt = base_rtt + Duration::from_millis(q_delay_ms);
            let drop_ratio = if in_flight > bdp_bytes + max_q_bytes {
                (in_flight - (bdp_bytes + max_q_bytes)) as f64 / in_flight as f64
            } else {
                0.0
            };
            if round >= 10 {
                steady_loss_sum += drop_ratio;
                steady_rounds += 1;
            }
            run_batched_round(&mut bbr, &mut t, &mut pn, rtt, pipe_bps, drop_ratio, 4, 1320);
        }

        let avg_loss = steady_loss_sum / f64::from(steady_rounds);
        assert!(
            avg_loss < 0.05,
            "S6 shallow-buffer steady loss should stay <5%, got {:.1}%",
            avg_loss * 100.0
        );
        assert!(
            bbr.window() <= 68_000,
            "S6 cwnd should stay near BDP + headroom, got {}",
            bbr.window()
        );
    }

    #[test]
    fn saturated_link_transitions_startup_drain_probebw_within_three_rounds() {
        let start = Instant::now();
        let mut t = start;
        let mut bbr = DeliveryBbr::new(Arc::new(DeliveryBbrConfig::default()), start, 1320);
        let mut pn = 0;
        let rtt = Duration::from_millis(25);
        let mtu = 1320_u64;

        let mut entered_drain_at = None;
        let mut entered_probe_bw_at = None;
        for round in 0..16 {
            // Simulate a fully saturated QUIC sender keeping `in_flight == bbr.window()`.
            let round_bytes = ((60_000_000.0 / 8.0) * rtt.as_secs_f64()) as u64;
            let total_pkts = (round_bytes / mtu).max(4);
            let batches = (total_pkts / 4).max(1);
            let step = rtt / batches as u32;
            let ack_start = pn;
            for _ in 0..total_pkts {
                pn += 1;
                bbr.on_sent(t, mtu, pn);
            }
            let mut acked_pn = ack_start;
            for _ in 0..batches {
                t += step;
                let sent_t = t.checked_sub(rtt).unwrap_or(t);
                for _ in 0..4 {
                    acked_pn += 1;
                    bbr.record_ack(t, sent_t, mtu, false, rtt);
                }
                let saturated_in_flight = bbr.window();
                bbr.finish_acks(t, saturated_in_flight, false, Some(acked_pn));
                if bbr.mode == Mode::Drain && entered_drain_at.is_none() {
                    entered_drain_at = Some(round);
                }
                if bbr.mode == Mode::ProbeBw && entered_probe_bw_at.is_none() {
                    entered_probe_bw_at = Some(round);
                }
            }
        }

        let drain_round = entered_drain_at.expect("must enter Drain after Startup reaches full bandwidth");
        let probe_bw_round = entered_probe_bw_at.expect("must exit Drain into ProbeBw on a saturated link");
        assert!(
            probe_bw_round - drain_round <= usize::from(DRAIN_MAX_ROUNDS),
            "Drain must complete within {DRAIN_MAX_ROUNDS} rounds (entered {drain_round}, exited {probe_bw_round})"
        );
    }

    #[test]
    fn s4_five_percent_gilbert_elliott_burst_loss_does_not_trap_cwnd() {
        let start = Instant::now();
        let mut t = start;
        let mut bbr = DeliveryBbr::new(Arc::new(DeliveryBbrConfig::default()), start, 1320);
        let mut pn = 0;
        let rtt = Duration::from_millis(40);
        let mtu = 1320_u64;

        // Deterministic Gilbert-Elliott 5% average burst loss (mean burst ~2.5 pkts):
        // p_bad = 0.0211, p_good = 0.40 -> stationary loss ~ 5.0%.
        let mut rng: u64 = 0x5EED_5404_u64;
        let mut next_f64 = || {
            rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            ((z ^ (z >> 31)) >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
        };
        let mut in_burst = false;

        // Start from a low app-limited rate (~3 Mbps, ~11 pkts/round) where a single
        // 3-4 pkt GE burst exceeds 25% of the round, then ramp up toward an 80 Mbps pipe.
        let mut app_rate_bps = 3_000_000_u64;
        for round in 0..80 {
            let max_pipe_bps = ((bbr.window() as f64 * 8.0) / rtt.as_secs_f64()) as u64;
            let offered_bps = app_rate_bps.min(max_pipe_bps).clamp(1_000_000, 80_000_000);
            let total_pkts = (((offered_bps as f64 / 8.0) * rtt.as_secs_f64()) / mtu as f64).round() as u64;
            let total_pkts = total_pkts.max(8);

            let mut lost_pkts = 0u64;
            for _ in 0..total_pkts {
                if in_burst {
                    lost_pkts += 1;
                    if next_f64() < 0.40 {
                        in_burst = false;
                    }
                } else if next_f64() < 0.0211 {
                    in_burst = true;
                    lost_pkts += 1;
                }
            }
            let acked_pkts = total_pkts.saturating_sub(lost_pkts).max(1);
            let batches = acked_pkts.div_ceil(4).max(1);
            let step = rtt / batches as u32;
            let ack_start = pn;
            for _ in 0..total_pkts {
                pn += 1;
                bbr.on_sent(t, mtu, pn);
            }
            let mut acked_pn = ack_start;
            let mut remaining_acked = acked_pkts;
            let app_limited = round < 10;
            for batch in 0..batches {
                t += step;
                let sent_t = t.checked_sub(rtt).unwrap_or(t);
                let count = remaining_acked.min(4);
                remaining_acked -= count;
                for _ in 0..count {
                    acked_pn += 1;
                    bbr.record_ack(t, sent_t, mtu, app_limited, rtt);
                }
                if batch == batches / 2 && lost_pkts > 0 {
                    bbr.record_congestion(false, lost_pkts * mtu);
                }
                bbr.finish_acks(t, bbr.window().min(total_pkts * mtu), app_limited, Some(acked_pn));
            }
            if round >= 10 {
                app_rate_bps = (app_rate_bps.saturating_mul(115) / 100).min(80_000_000);
            }
        }

        let pacing = bbr.pacing_rate_bps().unwrap();
        assert!(
            pacing >= 45_000_000,
            "S4 5% GE burst loss must not trap DeliveryBbr at low rate, got {pacing} bps (cwnd={})",
            bbr.window()
        );
    }

    #[test]
    fn s4_jittered_five_percent_gilbert_elliott_burst_does_not_trap_cwnd() {
        let start = Instant::now();
        let mut t = start;
        let mut bbr = DeliveryBbr::new(Arc::new(DeliveryBbrConfig::default()), start, 1320);
        let mut pn = 0;
        let mtu = 1320_u64;

        // Model real S4 WAN jitter + 5 ms ACK delay: initial trough dips to 32 ms
        // while steady zero-queueing smoothed RTT sits at 44-46 ms (+12..14 ms above min_rtt).
        let mut rng: u64 = 0x5EED_5405_u64;
        let mut next_f64 = || {
            rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            ((z ^ (z >> 31)) >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
        };
        let mut in_burst = false;
        let mut app_rate_bps = 4_000_000_u64;

        for round in 0..80 {
            let rtt = if round == 0 {
                Duration::from_millis(32)
            } else {
                Duration::from_millis(44 + (round % 3) as u64)
            };
            let max_pipe_bps = ((bbr.window() as f64 * 8.0) / rtt.as_secs_f64()) as u64;
            let offered_bps = app_rate_bps.min(max_pipe_bps).clamp(1_000_000, 80_000_000);
            let total_pkts = (((offered_bps as f64 / 8.0) * rtt.as_secs_f64()) / mtu as f64).round() as u64;
            let total_pkts = total_pkts.max(8);

            let mut lost_pkts = 0u64;
            for _ in 0..total_pkts {
                if in_burst {
                    lost_pkts += 1;
                    if next_f64() < 0.40 {
                        in_burst = false;
                    }
                } else if next_f64() < 0.0211 {
                    in_burst = true;
                    lost_pkts += 1;
                }
            }
            let acked_pkts = total_pkts.saturating_sub(lost_pkts).max(1);
            let batches = acked_pkts.div_ceil(4).max(1);
            let step = rtt / batches as u32;
            let ack_start = pn;
            for _ in 0..total_pkts {
                pn += 1;
                bbr.on_sent(t, mtu, pn);
            }
            let mut acked_pn = ack_start;
            let mut remaining_acked = acked_pkts;
            let app_limited = round < 8;
            for batch in 0..batches {
                t += step;
                let sent_t = t.checked_sub(rtt).unwrap_or(t);
                let count = remaining_acked.min(4);
                remaining_acked -= count;
                for _ in 0..count {
                    acked_pn += 1;
                    bbr.record_ack(t, sent_t, mtu, app_limited, rtt);
                }
                if batch == batches / 2 && lost_pkts > 0 {
                    bbr.record_congestion(false, lost_pkts * mtu);
                }
                bbr.finish_acks(t, bbr.window().min(total_pkts * mtu), app_limited, Some(acked_pn));
            }
            if round >= 8 {
                app_rate_bps = (app_rate_bps.saturating_mul(115) / 100).min(80_000_000);
            }
        }

        let pacing = bbr.pacing_rate_bps().unwrap();
        assert!(
            pacing >= 45_000_000,
            "jittered S4 (32ms trough -> 45ms srtt + 5% GE) must not false-trigger RTT inflation, got {pacing} bps (cwnd={})",
            bbr.window()
        );
    }
}
