//! Bitrate-driven FPS and resolution quality ladder with hysteresis.
//!
//! Tier construction, threshold bounds, codec ordering, and hysteresis timing
//! invariants are formally proved in `proofs/LoopcastProofs/VideoLadder.lean`.

use std::time::{Duration, Instant};

use crate::convert::fit_size;
use crate::encoder::{VideoCodec, codec_bitrate_scale_pct};

/// Standard lower resolution caps considered below the base encoded size.
const LOWER_CAPS: [(u32, u32); 3] = [(2560, 1440), (1920, 1080), (1280, 720)];

/// Minimum pixel reduction (20%) required before adding a lower resolution tier.
const MIN_PIXEL_REDUCTION_PCT: u64 = 20;

/// Target bitrate floor per pixel at <= 30 fps (0.75 bps/px, scaled x100).
const BPS_PER_PIXEL_30_X100: u128 = 75;
/// Target bitrate floor per pixel at > 30 fps (1.55 bps/px, scaled x100).
const BPS_PER_PIXEL_60_X100: u128 = 155;

/// Cap every downgrade threshold at 85% of the user's configured max bitrate so
/// a healthy network delivering `max_bitrate_bps` never triggers a downgrade.
const MAX_DOWNGRADE_PCT: u64 = 85;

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

        let scale_pct = u128::from(codec_bitrate_scale_pct(codec));
        let max_downgrade = ((u64::from(max_bitrate_bps) * MAX_DOWNGRADE_PCT) / 100) as u32;
        let last_idx = raw.len() - 1;
        let tiers = raw
            .into_iter()
            .enumerate()
            .map(|(i, (width, height, fps))| {
                let downgrade_below_bps = if i == last_idx {
                    0
                } else {
                    let pixels = u128::from(width) * u128::from(height);
                    let rate_x100 = if fps > 30 {
                        BPS_PER_PIXEL_60_X100
                    } else {
                        BPS_PER_PIXEL_30_X100
                    };
                    let raw_bps = ((pixels * rate_x100 * scale_pct) / 10_000).min(u128::from(u32::MAX)) as u32;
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

    pub(super) fn current(&self) -> QualityTier {
        self.tiers[self.current]
    }

    pub(super) fn current_index(&self) -> usize {
        self.current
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
