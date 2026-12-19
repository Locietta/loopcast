//! Bitrate-driven FPS and resolution quality ladder with hysteresis.

use std::time::{Duration, Instant};

use crate::convert::fit_size;
use crate::encoder::{VideoCodec, codec_bitrate_scale};

/// Standard lower resolution caps considered below the base encoded size.
const LOWER_CAPS: [(u32, u32); 3] = [(2560, 1440), (1920, 1080), (1280, 720)];

/// Minimum pixel reduction (20%) required before adding a lower resolution tier.
const MIN_PIXEL_REDUCTION_PCT: u64 = 20;

/// Target bitrate floor per pixel at <= 30 fps (~0.75 bps/px).
const BPS_PER_PIXEL_30: f64 = 0.75;
/// Target bitrate floor per pixel at > 30 fps (~1.55 bps/px).
const BPS_PER_PIXEL_60: f64 = 1.55;

/// Cap every downgrade threshold at 85% of the user's configured max bitrate so
/// a healthy network delivering `max_bitrate_bps` never triggers a downgrade.
const MAX_DOWNGRADE_RATIO: f64 = 0.85;

/// Upgrade hysteresis multiplier: require 135% of the next higher tier's
/// downgrade threshold (capped at `max_bitrate_bps`) before stepping back up.
const UPGRADE_MULTIPLIER_PCT: u64 = 135;

pub(super) const DOWNGRADE_HOLD: Duration = Duration::from_secs(4);
pub(super) const UPGRADE_HOLD: Duration = Duration::from_secs(10);
/// Brief deadband dips (e.g. a single 250–500 ms WAN jitter tick) do not reset
/// upgrade progress; sustained dips (>= 750 ms) still reset cleanly.
const UPGRADE_DIP_GRACE: Duration = Duration::from_millis(750);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct QualityTier {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Step down after staying continuously below this bitrate for `DOWNGRADE_HOLD`.
    /// Always `0` for the bottom tier.
    pub downgrade_below_bps: u32,
    /// Step up into this tier after staying continuously at or above this bitrate
    /// for `UPGRADE_HOLD`.
    pub upgrade_above_bps: u32,
}

#[derive(Debug)]
pub(super) struct QualityLadder {
    tiers: Vec<QualityTier>,
    current: usize,
    below_since: Option<Instant>,
    above_since: Option<Instant>,
    above_dip_since: Option<Instant>,
}

impl QualityLadder {
    #[cfg(test)]
    pub(super) fn new(base_size: (u32, u32), base_fps: u32, max_bitrate_bps: u32) -> Self {
        Self::new_for_codec(base_size, base_fps, max_bitrate_bps, VideoCodec::H264)
    }

    pub(super) fn new_for_codec(base_size: (u32, u32), base_fps: u32, max_bitrate_bps: u32, codec: VideoCodec) -> Self {
        let (base_w, base_h) = base_size;
        let mut raw = Vec::with_capacity(5);
        raw.push((base_w, base_h, base_fps));

        // FPS-only step-down first: avoids rebuilding the hardware encoder.
        if base_fps > 30 {
            raw.push((base_w, base_h, 30));
        }

        let step_fps = base_fps.min(30);
        let mut prev_pixels = u64::from(base_w) * u64::from(base_h);
        for cap in LOWER_CAPS {
            let (w, h) = fit_size((base_w, base_h), cap);
            let pixels = u64::from(w) * u64::from(h);
            if (w < base_w || h < base_h) && pixels * 100 <= prev_pixels * (100 - MIN_PIXEL_REDUCTION_PCT) {
                raw.push((w, h, step_fps));
                prev_pixels = pixels;
            }
        }

        let scale = codec_bitrate_scale(codec);
        let max_downgrade = (f64::from(max_bitrate_bps) * MAX_DOWNGRADE_RATIO) as u32;
        let last_idx = raw.len() - 1;
        let tiers = raw
            .into_iter()
            .enumerate()
            .map(|(i, (width, height, fps))| {
                let downgrade_below_bps = if i == last_idx {
                    0
                } else {
                    let pixels = (u64::from(width) * u64::from(height)) as f64;
                    let rate = (if fps > 30 { BPS_PER_PIXEL_60 } else { BPS_PER_PIXEL_30 }) * scale;
                    let raw_bps = (pixels * rate).min(f64::from(u32::MAX)) as u32;
                    raw_bps.min(max_downgrade)
                };
                let upgrade_above_bps = ((u64::from(downgrade_below_bps) * UPGRADE_MULTIPLIER_PCT) / 100)
                    .min(u64::from(max_bitrate_bps)) as u32;
                QualityTier {
                    width,
                    height,
                    fps,
                    downgrade_below_bps,
                    upgrade_above_bps,
                }
            })
            .collect();

        Self {
            tiers,
            current: 0,
            below_since: None,
            above_since: None,
            above_dip_since: None,
        }
    }

    pub(super) fn switch_codec(&mut self, max_bitrate_bps: u32, codec: VideoCodec) {
        let base = self.tiers[0];
        let current = self.current;
        *self = Self::new_for_codec((base.width, base.height), base.fps, max_bitrate_bps, codec);
        self.revert(current);
    }

    pub(super) fn current_index(&self) -> usize {
        self.current
    }

    #[cfg(test)]
    pub(super) fn current(&self) -> QualityTier {
        self.tiers[self.current]
    }

    #[cfg(test)]
    pub(super) fn tiers(&self) -> &[QualityTier] {
        &self.tiers
    }

    pub(super) fn revert(&mut self, index: usize) {
        self.current = index.min(self.tiers.len() - 1);
        self.below_since = None;
        self.above_since = None;
        self.above_dip_since = None;
    }

    /// Evaluates the ladder at `now`. Returns `Some(tier)` only when a tier
    /// transition occurs. Evaluation pauses (and clears timers) when `idle` or
    /// `target_bps == 0`.
    pub(super) fn evaluate(&mut self, now: Instant, target_bps: u32, idle: bool) -> Option<QualityTier> {
        if idle || target_bps == 0 {
            self.below_since = None;
            self.above_since = None;
            self.above_dip_since = None;
            return None;
        }

        let cur = self.tiers[self.current];
        if self.current + 1 < self.tiers.len() && target_bps < cur.downgrade_below_bps {
            self.above_since = None;
            self.above_dip_since = None;
            let since = *self.below_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= DOWNGRADE_HOLD {
                self.current += 1;
                self.below_since = None;
                return Some(self.tiers[self.current]);
            }
            return None;
        }

        if self.current > 0 && target_bps >= self.tiers[self.current - 1].upgrade_above_bps {
            self.below_since = None;
            if let Some(dip_at) = self.above_dip_since.take()
                && now.saturating_duration_since(dip_at) >= UPGRADE_DIP_GRACE
            {
                self.above_since = None;
            }
            let since = *self.above_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= UPGRADE_HOLD {
                self.current -= 1;
                self.above_since = None;
                return Some(self.tiers[self.current]);
            }
            return None;
        }

        self.below_since = None;
        if self.above_since.is_some() {
            let dip_at = *self.above_dip_since.get_or_insert(now);
            if now.saturating_duration_since(dip_at) >= UPGRADE_DIP_GRACE {
                self.above_since = None;
                self.above_dip_since = None;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(ladder: &QualityLadder) -> Vec<(u32, u32, u32)> {
        ladder.tiers().iter().map(|t| (t.width, t.height, t.fps)).collect()
    }

    #[test]
    fn codec_switch_retains_degraded_size_and_fps() {
        let mut ladder = QualityLadder::new((2560, 1440), 60, 14_000_000);
        ladder.revert(2);
        let old = ladder.current();
        ladder.switch_codec(9_100_000, VideoCodec::Av1);
        let next = ladder.current();
        assert_eq!(ladder.current_index(), 2);
        assert_eq!((old.width, old.height, old.fps), (next.width, next.height, next.fps));
        assert!(next.downgrade_below_bps < old.downgrade_below_bps);
    }

    #[test]
    fn builds_expected_tiers_for_standard_profiles() {
        // 4K60
        let l = QualityLadder::new((3840, 2160), 60, 20_000_000);
        assert_eq!(
            shape(&l),
            vec![
                (3840, 2160, 60),
                (3840, 2160, 30),
                (2560, 1440, 30),
                (1920, 1080, 30),
                (1280, 720, 30),
            ]
        );
        assert_eq!(l.tiers().last().unwrap().downgrade_below_bps, 0);
        for w in l.tiers().windows(2) {
            assert!(w[0].downgrade_below_bps > w[1].downgrade_below_bps);
        }

        // 1440p60
        let l = QualityLadder::new((2560, 1440), 60, 14_000_000);
        assert_eq!(
            shape(&l),
            vec![(2560, 1440, 60), (2560, 1440, 30), (1920, 1080, 30), (1280, 720, 30),]
        );

        // 1080p60
        let l = QualityLadder::new((1920, 1080), 60, 8_000_000);
        assert_eq!(shape(&l), vec![(1920, 1080, 60), (1920, 1080, 30), (1280, 720, 30)]);

        // 1080p30
        let l = QualityLadder::new((1920, 1080), 30, 6_000_000);
        assert_eq!(shape(&l), vec![(1920, 1080, 30), (1280, 720, 30)]);

        // 720p30 (single tier, never downgrades)
        let l = QualityLadder::new((1280, 720), 30, 3_000_000);
        assert_eq!(shape(&l), vec![(1280, 720, 30)]);
        assert_eq!(l.tiers()[0].downgrade_below_bps, 0);
    }

    #[test]
    fn builds_tiers_for_ultrawide_16_10_and_portrait() {
        // Ultrawide 3440x1440 @ 60
        let uw = QualityLadder::new((3440, 1440), 60, 20_000_000);
        assert_eq!(
            shape(&uw),
            vec![
                (3440, 1440, 60),
                (3440, 1440, 30),
                (2560, 1072, 30),
                (1920, 804, 30),
                (1280, 536, 30),
            ]
        );

        // 16:10 2560x1600 @ 60: fitting to 2560x1440 gives 2304x1440 (only 19% fewer pixels),
        // so that step is skipped in favor of 1728x1080.
        let wide1610 = QualityLadder::new((2560, 1600), 60, 14_000_000);
        assert_eq!(
            shape(&wide1610),
            vec![(2560, 1600, 60), (2560, 1600, 30), (1728, 1080, 30), (1152, 720, 30),]
        );

        // Portrait 1080x1920 @ 60
        let portrait = QualityLadder::new((1080, 1920), 60, 8_000_000);
        assert_eq!(
            shape(&portrait),
            vec![
                (1080, 1920, 60),
                (1080, 1920, 30),
                (810, 1440, 30),
                (608, 1080, 30),
                (404, 720, 30),
            ]
        );
    }

    #[test]
    fn manual_low_max_bitrate_never_triggers_false_downgrade() {
        // User manually caps 4K60 at 4 Mbps; a healthy link delivers 4 Mbps.
        let mut l = QualityLadder::new((3840, 2160), 60, 4_000_000);
        assert!(l.tiers()[0].downgrade_below_bps <= 3_400_000);
        let t0 = Instant::now();
        for secs in 0..=60 {
            assert_eq!(l.evaluate(t0 + Duration::from_secs(secs), 4_000_000, false), None);
        }
        assert_eq!(l.current(), l.tiers()[0]);

        // Even at 90% of manual cap (3.6 Mbps), it stays at tier 0.
        for secs in 61..=90 {
            assert_eq!(l.evaluate(t0 + Duration::from_secs(secs), 3_600_000, false), None);
        }
        assert_eq!(l.current(), l.tiers()[0]);

        // Only a real drop below 85% (e.g. 2 Mbps) triggers step-downs.
        let t1 = t0 + Duration::from_secs(100);
        assert_eq!(l.evaluate(t1, 2_000_000, false), None);
        let down1 = l.evaluate(t1 + DOWNGRADE_HOLD, 2_000_000, false).unwrap();
        assert_eq!((down1.width, down1.height, down1.fps), (3840, 2160, 30));

        // Full recovery to manual max_bitrate_bps climbs all the way back to tier 0.
        let t2 = t1 + Duration::from_secs(10);
        assert_eq!(l.evaluate(t2, 4_000_000, false), None);
        let up = l.evaluate(t2 + UPGRADE_HOLD, 4_000_000, false).unwrap();
        assert_eq!((up.width, up.height, up.fps), (3840, 2160, 60));
    }

    #[test]
    fn downgrade_and_upgrade_hysteresis_hold_times() {
        let mut l = QualityLadder::new((1920, 1080), 60, 8_000_000);
        let t0 = Instant::now();
        let low = l.tiers()[0].downgrade_below_bps - 1;

        // Just under 4s must not downgrade.
        assert_eq!(l.evaluate(t0, low, false), None);
        assert_eq!(
            l.evaluate(t0 + DOWNGRADE_HOLD - Duration::from_millis(10), low, false),
            None
        );

        // A brief recovery resets the downgrade timer.
        let t1 = t0 + Duration::from_secs(4);
        assert_eq!(l.evaluate(t1, 8_000_000, false), None);
        assert_eq!(l.evaluate(t1 + Duration::from_millis(100), low, false), None);
        assert_eq!(
            l.evaluate(t1 + Duration::from_millis(100) + Duration::from_secs(3), low, false),
            None
        );

        // Continuous 4s below threshold steps down to 1080p30.
        let t2 = t1 + Duration::from_millis(100) + DOWNGRADE_HOLD;
        let step1 = l.evaluate(t2, low, false).unwrap();
        assert_eq!((step1.width, step1.height, step1.fps), (1920, 1080, 30));

        // Deadband between tier 1 downgrade and tier 0 upgrade keeps tier 1 stable.
        let deadband = l.tiers()[0].downgrade_below_bps;
        assert!(deadband >= l.tiers()[1].downgrade_below_bps);
        assert!(deadband < l.tiers()[0].upgrade_above_bps);
        assert_eq!(l.evaluate(t2 + Duration::from_secs(20), deadband, false), None);
        assert_eq!(l.current().fps, 30);

        // Continuous 15s at upgrade_above_bps steps back up; 14.9s does not.
        let high = l.tiers()[0].upgrade_above_bps;
        let t3 = t2 + Duration::from_secs(25);
        assert_eq!(l.evaluate(t3, high, false), None);
        assert_eq!(
            l.evaluate(t3 + UPGRADE_HOLD - Duration::from_millis(100), high, false),
            None
        );
        // A sustained >= 1s drop into deadband resets the upgrade timer.
        let t4 = t3 + UPGRADE_HOLD;
        assert_eq!(l.evaluate(t4, deadband, false), None);
        assert_eq!(l.evaluate(t4 + Duration::from_secs(1), high, false), None);
        assert_eq!(
            l.evaluate(
                t4 + Duration::from_secs(1) + UPGRADE_HOLD - Duration::from_millis(100),
                high,
                false
            ),
            None
        );
        let back_up = l
            .evaluate(t4 + Duration::from_secs(1) + UPGRADE_HOLD, high, false)
            .unwrap();
        assert_eq!((back_up.width, back_up.height, back_up.fps), (1920, 1080, 60));
    }

    #[test]
    fn brief_deadband_jitter_does_not_reset_upgrade_progress() {
        let mut l = QualityLadder::new((1920, 1080), 60, 8_000_000);
        let t0 = Instant::now();
        let low = l.tiers()[0].downgrade_below_bps - 1;
        let deadband = l.tiers()[0].downgrade_below_bps;
        let high = l.tiers()[0].upgrade_above_bps;

        assert_eq!(l.evaluate(t0, low, false), None);
        assert!(l.evaluate(t0 + DOWNGRADE_HOLD, low, false).is_some());

        let t1 = t0 + DOWNGRADE_HOLD + Duration::from_secs(1);
        assert_eq!(l.evaluate(t1, high, false), None);
        // Transient 250 ms deadband dip midway through recovery must not reset progress.
        assert_eq!(l.evaluate(t1 + Duration::from_secs(5), deadband, false), None);
        assert_eq!(
            l.evaluate(t1 + Duration::from_secs(5) + Duration::from_millis(250), high, false),
            None
        );
        let up = l.evaluate(t1 + UPGRADE_HOLD, high, false).unwrap();
        assert_eq!((up.width, up.height, up.fps), (1920, 1080, 60));
    }

    #[test]
    fn idle_and_zero_target_pause_evaluation_and_reset_timers() {
        let mut l = QualityLadder::new((1920, 1080), 60, 8_000_000);
        let t0 = Instant::now();
        let low = l.tiers()[0].downgrade_below_bps - 1;

        // Accumulate 3s below threshold, then go idle for 10s.
        assert_eq!(l.evaluate(t0, low, false), None);
        assert_eq!(l.evaluate(t0 + Duration::from_secs(3), low, false), None);
        assert_eq!(l.evaluate(t0 + Duration::from_secs(4), low, true), None);
        assert_eq!(l.evaluate(t0 + Duration::from_secs(14), low, true), None);

        // Resuming from idle starts a fresh 4s window instead of downgrading immediately.
        let t_resume = t0 + Duration::from_secs(15);
        assert_eq!(l.evaluate(t_resume, low, false), None);
        assert_eq!(l.evaluate(t_resume + Duration::from_secs(3), low, false), None);

        // Zero target bitrate also pauses and resets timers.
        assert_eq!(
            l.evaluate(t_resume + Duration::from_secs(3) + Duration::from_millis(500), 0, false),
            None
        );
        let t_after_zero = t_resume + Duration::from_secs(10);
        assert_eq!(l.evaluate(t_after_zero, low, false), None);
        assert_eq!(l.evaluate(t_after_zero + Duration::from_secs(3), low, false), None);
        let down = l.evaluate(t_after_zero + DOWNGRADE_HOLD, low, false).unwrap();
        assert_eq!((down.width, down.height, down.fps), (1920, 1080, 30));
    }

    #[test]
    fn av1_and_hevc_ladders_hold_high_tiers_at_lower_bitrates_than_h264() {
        let h264 = QualityLadder::new_for_codec((1920, 1080), 60, 8_000_000, VideoCodec::H264);
        let hevc = QualityLadder::new_for_codec((1920, 1080), 60, 6_240_000, VideoCodec::Hevc);
        let av1 = QualityLadder::new_for_codec((1920, 1080), 60, 5_200_000, VideoCodec::Av1);
        assert!(hevc.tiers()[0].downgrade_below_bps < h264.tiers()[0].downgrade_below_bps);
        assert!(av1.tiers()[0].downgrade_below_bps < hevc.tiers()[0].downgrade_below_bps);
    }
}
