//! Shared uplink and relay downlink sampling. Counters are per QUIC connection.
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub struct Counters {
    pub at: Instant,
    pub sent: u64,
    pub lost: u64,
    pub bytes: u64,
}

#[derive(Default)]
pub struct LinkSample(Option<Counters>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub bps: u32,
    pub loss_ppm: u32,
    pub rtt_ms: u32,
}

impl LinkSample {
    pub fn update(
        &mut self,
        now: Counters,
        cwnd: u64,
        pacing_bps: Option<u64>,
        rtt: Duration,
        queue_age: Duration,
    ) -> Option<Budget> {
        let prev = self.0.replace(now)?;
        let sent = now.sent.saturating_sub(prev.sent);
        let stalled = queue_age >= Duration::from_millis(80);
        if sent == 0 {
            // A static screen may be completely idle. Only a backed-up
            // producer distinguishes a blocked upload from normal VFR.
            return stalled.then_some(Budget {
                bps: 1,
                loss_ppm: 0,
                rtt_ms: rtt.as_millis() as u32,
            });
        }
        let loss = now
            .lost
            .saturating_sub(prev.lost)
            .saturating_mul(1_000_000)
            .checked_div(sent)?;
        let dt = now.at.saturating_duration_since(prev.at).as_secs_f64().max(0.001);
        let throughput = now.bytes.saturating_sub(prev.bytes) as f64 * 8.0 / dt;
        let loss_ppm = loss.min(1_000_000) as u32;
        let window_bps = cwnd as f64 * 8.0 / rtt.as_secs_f64().max(0.005);
        // A lightly loaded encoder may be far below capacity. Use the BBR pacing
        // rate for headroom, but trust delivered traffic more under pressure.
        let pacing = pacing_bps.filter(|&p| p > 0).map_or(window_bps, |p| p as f64);
        let capacity = window_bps.min(pacing).max(throughput);
        let estimate = if stalled {
            throughput * 0.75
        } else if loss_ppm > 50_000 {
            capacity.min(throughput * 1.1) * 0.55
        } else if loss_ppm > 20_000 {
            capacity.min(throughput * 1.2) * 0.75
        } else if loss_ppm > 5_000 {
            capacity * 0.90
        } else {
            capacity
        };
        Some(Budget {
            bps: estimate.clamp(1.0, 60_000_000.0) as u32,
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
        assert_eq!(tick(c, Duration::ZERO).unwrap().bps, 10_000_000);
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
}
