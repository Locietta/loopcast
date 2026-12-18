//! Unified deadline-aware video datagram scheduler, NACK repair cache, and
//! per-hop adaptive FEC policy shared by clients and `loopcast-relay`.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::fec::{AdaptiveFecInput, compute_adaptive_parity};
use crate::video_dgram::{LinkFeedbackDatagram, MAX_VIDEO_DATAGRAM, NackDatagram, VideoSymbolDatagram};

/// Configured Quinn datagram send buffer size (`1 MiB`) on both client and relay.
pub const QUINN_DATAGRAM_SEND_BUF: usize = 1024 * 1024;

/// Maximum video bytes allowed inside Quinn's datagram send buffer at once.
/// Caps video FIFO residency in Quinn to ~10 ms of pacing rate (within
/// `8..96` packets, ~`9.2 KiB .. 111 KiB`, and at most `0.75 * cwnd`), so Opus
/// voice and screen audio stay low-latency while preventing 1–3 ms OS timer
/// wakes from starving 80–100 Mbps pipes.
#[inline]
pub fn video_quinn_buffer_cap(cwnd: u64, pacing_bps: Option<u64>) -> usize {
    const MIN_CAP: u64 = 8 * MAX_VIDEO_DATAGRAM as u64;
    const MAX_CAP: u64 = 96 * MAX_VIDEO_DATAGRAM as u64;
    let cwnd_cap = (cwnd * 3 / 4).max(MIN_CAP);
    let time_cap = pacing_bps
        .filter(|&p| p > 0)
        .map_or(cwnd_cap, |bps| (bps / 8) * 10 / 1000);
    cwnd_cap.min(time_cap.max(MIN_CAP)).clamp(MIN_CAP, MAX_CAP) as usize
}

/// Per-hop adaptive FEC controller driven by receiver `LinkFeedbackDatagram`s
/// and local queueing congestion signals.
#[derive(Debug, Clone)]
pub struct HopFecState {
    enabled: bool,
    loss_rate: f64,
    avg_burst: f64,
    queueing_congested: bool,
    last_feedback_at: Option<Instant>,
    overhead_ewma: f64,
}

impl HopFecState {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            loss_rate: 0.0,
            avg_burst: 1.0,
            queueing_congested: false,
            last_feedback_at: None,
            overhead_ewma: 0.0,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.overhead_ewma = 0.0;
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Updates loss/burst telemetry from a receiver's `LinkFeedbackDatagram`.
    pub fn on_feedback(&mut self, fb: &LinkFeedbackDatagram, now: Instant) {
        self.loss_rate = (f64::from(fb.raw_loss_ppm) / 1_000_000.0).clamp(0.0, 0.5);
        self.avg_burst = (f64::from(fb.avg_burst_x100) / 100.0).clamp(1.0, 16.0);
        self.last_feedback_at = Some(now);
    }

    /// Bootstraps or updates loss/congestion state from local QUIC path telemetry
    /// before the first receiver feedback arrives (or when queueing occurs).
    pub fn on_local_path_sample(&mut self, loss_rate: f64, queueing_congested: bool, now: Instant) {
        self.queueing_congested = queueing_congested;
        // If no fresh receiver feedback arrived in the last 500 ms, fall back to
        // local QUIC path loss so adaptive FEC activates immediately on warmup.
        let stale = self
            .last_feedback_at
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(500));
        if stale {
            self.loss_rate = loss_rate.clamp(0.0, 0.5);
        }
    }

    /// Computes adaptive parity symbol count `m` for one block on this hop.
    pub fn choose_parity_m(
        &mut self,
        k: usize,
        total_blocks: usize,
        interleave_depth: usize,
        is_keyframe: bool,
    ) -> usize {
        if !self.enabled {
            self.overhead_ewma = 0.0;
            return 0;
        }
        let m = compute_adaptive_parity(AdaptiveFecInput {
            k,
            total_blocks,
            interleave_depth,
            loss_rate: self.loss_rate,
            avg_burst: self.avg_burst,
            is_keyframe,
            queueing_congested: self.queueing_congested,
        });
        let ratio = m as f64 / k.max(1) as f64;
        self.overhead_ewma = self.overhead_ewma * 0.85 + ratio * 0.15;
        m
    }

    /// Smoothed FEC parity overhead ratio (`m / k`, e.g. `0.15` = 15% overhead).
    /// Used to deduct FEC bandwidth from source video encoder bitrate budget.
    pub fn overhead_ratio(&self) -> f64 {
        if self.enabled { self.overhead_ewma } else { 0.0 }
    }

    pub fn loss_rate(&self) -> f64 {
        self.loss_rate
    }

    pub fn avg_burst(&self) -> f64 {
        self.avg_burst
    }
}

/// Deducts adaptive FEC and framing overhead from total available video wire budget
/// so `source_video * (1 + fec_overhead) <= wire_budget`.
#[inline]
pub fn deduct_fec_budget(wire_budget_bps: u32, fec_overhead_ratio: f64) -> u32 {
    if wire_budget_bps == 0 {
        return 0;
    }
    let scale = 1.0 + fec_overhead_ratio.clamp(0.0, 0.60);
    ((f64::from(wire_budget_bps) / scale).round() as u32).max(1)
}

/// Bounded sender-side cache of recent source symbol wire datagrams for instant
/// selective NACK repair (keeps up to `MAX_CACHED_FRAMES` recent frames).
pub struct SenderBlockCache {
    max_frames: usize,
    /// `frame_id -> (block_id -> Vec<source wire Bytes>)`
    frames: BTreeMap<u32, Vec<Vec<Bytes>>>,
}

impl SenderBlockCache {
    pub fn new(max_frames: usize) -> Self {
        Self {
            max_frames: max_frames.max(4),
            frames: BTreeMap::new(),
        }
    }

    pub fn insert_frame(&mut self, frame_id: u32, blocks_sources: Vec<Vec<Bytes>>) {
        while self.frames.len() >= self.max_frames {
            if let Some((&oldest, _)) = self.frames.iter().next() {
                self.frames.remove(&oldest);
            } else {
                break;
            }
        }
        self.frames.insert(frame_id, blocks_sources);
    }

    pub fn clear(&mut self) {
        self.frames.clear();
    }

    /// Resolves missing source symbols requested by `nack`, re-stamping `repair = true`
    /// (`tx_seq` is stamped at actual wire transmission time).
    pub fn resolve_nack(&self, nack: &NackDatagram, streamer_id: u32) -> Vec<Bytes> {
        let Some(blocks) = self.frames.get(&nack.frame_id) else {
            return Vec::new();
        };
        let Some(sources) = blocks.get(nack.block_id as usize) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (idx, raw) in sources.iter().enumerate() {
            if idx < 32
                && ((nack.missing_bitmap >> idx) & 1) != 0
                && let Ok(stamped) = VideoSymbolDatagram::restamp(raw.clone(), streamer_id, 0, true, 0)
            {
                out.push(stamped);
            }
        }
        out
    }
}

/// One queued video datagram inside [`VideoSendScheduler`].
#[derive(Clone, Debug)]
pub struct ScheduledDatagram {
    pub frame_id: u32,
    pub gop_id: u32,
    pub keyframe: bool,
    pub parity: bool,
    pub enqueued: Instant,
    pub deadline: Instant,
    pub bytes: Bytes,
}

/// Deadline-aware priority scheduler for one outbound video link.
///
/// Strict priority order:
/// 1. Selective NACK repairs (smallest remaining deadline first, bounded)
/// 2. Keyframe / RAP symbols (evicts superseded stale GOP frames)
/// 3. P-frame source & parity symbols (expired frames dropped before Quinn)
pub struct VideoSendScheduler {
    max_queued_bytes: usize,
    queued_bytes: usize,
    repairs: VecDeque<ScheduledDatagram>,
    keyframes: VecDeque<ScheduledDatagram>,
    deltas: VecDeque<ScheduledDatagram>,
    last_keyframe_enqueued: Option<Instant>,
    pub dropped_expired: u64,
    pub dropped_overflow: u64,
}

impl VideoSendScheduler {
    pub fn new(max_queued_bytes: usize) -> Self {
        Self {
            // Keep at least 3 MiB so a 100 Mbps 6.5x IDR (~1.35 MiB) + queued
            // P-frames never suffer byte-cap overflow on clean high-rate paths
            // (slow links remain strictly bounded by per-packet playout deadlines).
            max_queued_bytes: max_queued_bytes.max(3 * 1024 * 1024),
            queued_bytes: 0,
            repairs: VecDeque::with_capacity(64),
            keyframes: VecDeque::with_capacity(256),
            deltas: VecDeque::with_capacity(512),
            last_keyframe_enqueued: None,
            dropped_expired: 0,
            dropped_overflow: 0,
        }
    }

    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes
    }

    pub fn is_empty(&self) -> bool {
        self.repairs.is_empty() && self.keyframes.is_empty() && self.deltas.is_empty()
    }

    pub fn clear(&mut self) {
        self.repairs.clear();
        self.keyframes.clear();
        self.deltas.clear();
        self.last_keyframe_enqueued = None;
        self.queued_bytes = 0;
    }

    /// Evicts any queued frames older than `new_gop_id` when a fresh keyframe starts.
    pub fn evict_older_gop(&mut self, new_gop_id: u32) {
        let mut removed_bytes = 0usize;
        self.repairs.retain(|p| {
            let keep = p.gop_id >= new_gop_id;
            if !keep {
                removed_bytes += p.bytes.len();
            }
            keep
        });
        self.keyframes.retain(|p| {
            let keep = p.gop_id >= new_gop_id;
            if !keep {
                removed_bytes += p.bytes.len();
            }
            keep
        });
        self.deltas.retain(|p| {
            let keep = p.gop_id >= new_gop_id;
            if !keep {
                removed_bytes += p.bytes.len();
            }
            keep
        });
        self.queued_bytes = self.queued_bytes.saturating_sub(removed_bytes);
    }

    /// Pushes a high-priority NACK repair packet (dropped if already past deadline).
    pub fn push_repair(&mut self, pkt: ScheduledDatagram, now: Instant) -> bool {
        if now >= pkt.deadline || self.repairs.len() >= 128 {
            return false;
        }
        self.queued_bytes += pkt.bytes.len();
        self.repairs.push_back(pkt);
        true
    }

    /// Enqueues a video symbol datagram. Returns `false` if dropped due to overflow.
    pub fn push_video(&mut self, pkt: ScheduledDatagram, now: Instant) -> bool {
        self.prune_expired(now);
        if now >= pkt.deadline {
            self.dropped_expired += 1;
            return false;
        }
        if pkt.keyframe {
            self.last_keyframe_enqueued = Some(
                self.last_keyframe_enqueued
                    .map_or(pkt.enqueued, |prev| prev.max(pkt.enqueued)),
            );
            // Keyframe always makes room by evicting older queued deltas first.
            while self.queued_bytes + pkt.bytes.len() > self.max_queued_bytes {
                if let Some(old) = self.deltas.pop_front() {
                    self.queued_bytes = self.queued_bytes.saturating_sub(old.bytes.len());
                    self.dropped_overflow += 1;
                } else {
                    break;
                }
            }
            self.queued_bytes += pkt.bytes.len();
            self.keyframes.push_back(pkt);
            true
        } else {
            if self.queued_bytes + pkt.bytes.len() > self.max_queued_bytes {
                // Drop oldest queued parity/delta frame on overflow.
                self.dropped_overflow += 1;
                return false;
            }
            self.queued_bytes += pkt.bytes.len();
            self.deltas.push_back(pkt);
            true
        }
    }

    /// Drops expired packets from the front of every queue.
    pub fn prune_expired(&mut self, now: Instant) {
        for q in [&mut self.repairs, &mut self.keyframes, &mut self.deltas] {
            while let Some(front) = q.front() {
                if now >= front.deadline {
                    let old = q.pop_front().unwrap();
                    self.queued_bytes = self.queued_bytes.saturating_sub(old.bytes.len());
                    self.dropped_expired += 1;
                } else {
                    break;
                }
            }
        }
    }

    /// Pops the highest-priority non-expired datagram ready to transmit.
    pub fn pop_next(&mut self, now: Instant) -> Option<ScheduledDatagram> {
        self.prune_expired(now);
        self.pop_next_unpruned()
    }

    #[inline]
    fn pop_next_unpruned(&mut self) -> Option<ScheduledDatagram> {
        for q in [&mut self.repairs, &mut self.keyframes, &mut self.deltas] {
            if let Some(pkt) = q.pop_front() {
                self.queued_bytes = self.queued_bytes.saturating_sub(pkt.bytes.len());
                return Some(pkt);
            }
        }
        None
    }

    /// Pops up to `max_packets` / `max_bytes` highest-priority non-expired datagrams
    /// in a single call, pruning expired entries once to minimize lock overhead.
    pub fn pop_batch(
        &mut self,
        now: Instant,
        max_bytes: usize,
        max_packets: usize,
        out: &mut Vec<ScheduledDatagram>,
    ) -> usize {
        self.prune_expired(now);
        let mut bytes = 0usize;
        let mut count = 0usize;
        while count < max_packets {
            let next_len = self
                .repairs
                .front()
                .or_else(|| self.keyframes.front())
                .or_else(|| self.deltas.front())
                .map(|p| p.bytes.len());
            let Some(len) = next_len else {
                break;
            };
            if bytes + len > max_bytes {
                break;
            }
            if let Some(pkt) = self.pop_next_unpruned() {
                bytes += pkt.bytes.len();
                count += 1;
                out.push(pkt);
            } else {
                break;
            }
        }
        bytes
    }

    /// Computes IDR burst grace active at `now`: full 120 ms while a healthy 6.5x
    /// IDR serializes (`0..120 ms`), tapering linearly to 0 over `120..240 ms`
    /// while P-frames temporarily queued behind the IDR drain.
    fn idr_burst_grace(&self, now: Instant) -> Duration {
        const FULL_GRACE_MS: u64 = 120;
        const DECAY_END_MS: u64 = 240;
        let Some(kf_at) = self.last_keyframe_enqueued else {
            return Duration::ZERO;
        };
        let since_ms = now.saturating_duration_since(kf_at).as_millis() as u64;
        if since_ms <= FULL_GRACE_MS {
            Duration::from_millis(FULL_GRACE_MS)
        } else if since_ms < DECAY_END_MS {
            let rem = DECAY_END_MS - since_ms;
            let span = DECAY_END_MS - FULL_GRACE_MS;
            Duration::from_millis(FULL_GRACE_MS * rem / span)
        } else {
            Duration::ZERO
        }
    }

    /// Congestion-relevant queue age reported to `LinkSample`.
    ///
    /// A healthy 6.5x IDR naturally takes 60–110 ms to serialize at target rate,
    /// temporarily holding subsequent P-frames in `deltas` behind the strictly
    /// prioritized `keyframes` queue. Applying the decaying IDR burst grace to
    /// both queues prevents healthy periodic IDRs from false-triggering `LinkSample`
    /// stall backoff, while genuine sustained P-frame backlog still reports immediately.
    pub fn queue_age(&self, now: Instant) -> Duration {
        let grace = self.idr_burst_grace(now);
        let delta_age = self
            .deltas
            .front()
            .filter(|f| now < f.deadline)
            .map_or(Duration::ZERO, |f| {
                now.saturating_duration_since(f.enqueued).saturating_sub(grace)
            });
        let kf_excess = self
            .keyframes
            .front()
            .filter(|f| now < f.deadline)
            .map_or(Duration::ZERO, |f| {
                now.saturating_duration_since(f.enqueued)
                    .saturating_sub(Duration::from_millis(120))
            });
        delta_age.max(kf_excess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduler_prioritizes_repairs_over_keyframes_over_deltas_and_expires_stale() {
        let now = Instant::now();
        let mut sched = VideoSendScheduler::new(128 * 1024);
        let mk = |fid: u32, kf: bool, ttl_ms: u64, tag: u8| ScheduledDatagram {
            frame_id: fid,
            gop_id: 1,
            keyframe: kf,
            parity: false,
            enqueued: now,
            deadline: now + Duration::from_millis(ttl_ms),
            bytes: Bytes::from(vec![tag; 100]),
        };

        assert!(sched.push_video(mk(2, false, 100, 2), now));
        assert!(sched.push_video(mk(1, true, 200, 1), now));
        assert!(sched.push_repair(mk(3, false, 80, 3), now));

        assert_eq!(sched.pop_next(now).unwrap().bytes[0], 3);
        assert_eq!(sched.pop_next(now).unwrap().bytes[0], 1);
        // Advance past delta's 100 ms deadline -> expired cleanly before transmission!
        assert!(sched.pop_next(now + Duration::from_millis(120)).is_none());
        assert_eq!(sched.dropped_expired, 1);
        assert_eq!(sched.queued_bytes(), 0);
    }

    #[test]
    fn fec_budget_deduction_scales_source_bitrate() {
        assert_eq!(deduct_fec_budget(10_000_000, 0.0), 10_000_000);
        assert_eq!(deduct_fec_budget(10_000_000, 0.25), 8_000_000);
    }

    #[test]
    fn idr_grace_prevents_false_stall_while_reporting_real_delta_backlog() {
        let t0 = Instant::now();
        let mut sched = VideoSendScheduler::new(256 * 1024);
        let mk = |fid: u32, kf: bool, enq: Instant, ttl_ms: u64| ScheduledDatagram {
            frame_id: fid,
            gop_id: 1,
            keyframe: kf,
            parity: false,
            enqueued: enq,
            deadline: enq + Duration::from_millis(ttl_ms),
            bytes: Bytes::from(vec![0u8; 1000]),
        };

        sched.push_video(mk(1, true, t0, 320), t0);
        sched.push_video(
            mk(2, false, t0 + Duration::from_millis(17), 200),
            t0 + Duration::from_millis(17),
        );

        // 100 ms into IDR serialization, P-frame queued behind IDR must not false-stall.
        assert_eq!(sched.queue_age(t0 + Duration::from_millis(100)), Duration::ZERO);

        // After IDR grace expires (>240 ms), sustained P-frame backlog is reported verbatim.
        let t_late = t0 + Duration::from_millis(300);
        sched.clear();
        sched.push_video(mk(10, false, t_late, 200), t_late);
        assert_eq!(
            sched.queue_age(t_late + Duration::from_millis(75)),
            Duration::from_millis(75)
        );
    }

    #[test]
    fn quinn_buffer_cap_keeps_low_audio_fifo_and_high_throughput_headroom() {
        let cap_10m = video_quinn_buffer_cap(40_000, Some(10_000_000));
        assert!(
            (8 * MAX_VIDEO_DATAGRAM..=12 * MAX_VIDEO_DATAGRAM).contains(&cap_10m),
            "cap_10m={cap_10m}"
        );
        let cap_80m = video_quinn_buffer_cap(300_000, Some(80_000_000));
        assert!((90_000..=112_000).contains(&cap_80m), "cap_80m={cap_80m}");
    }
}
