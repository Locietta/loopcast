//! Bounded Protocol v4 video frame reassembler, GF(2^8) RS recovery,
//! strict reference-chain validator, and deadline-aware selective NACK / PLI state machine.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::fec::{MAX_PARITY_SYMBOLS, recover_missing_sources};
use crate::video_dgram::{
    HopLossEstimator, LinkFeedbackDatagram, NackDatagram, VideoSymbolDatagram, VideoSymbolHeader, block_k,
    block_symbol_len,
};
use crate::{MAX_VIDEO_FRAME, VideoCodec};

/// Maximum concurrent in-flight frames held in the reassembly buffer (~266 ms @ 60 fps).
const MAX_ACTIVE_FRAMES: usize = 16;

/// Short reorder grace before emitting a selective NACK when a gap is detected.
const NACK_REORDER_GRACE: Duration = Duration::from_millis(6);

/// Cooldown between repeated PLI requests while waiting for a fresh keyframe
/// (first reference-chain break emits PLI immediately with zero delay).
const REPEAT_PLI_COOLDOWN: Duration = Duration::from_millis(350);

/// A fully reassembled, reference-chain-valid video access unit ready for decode.
#[derive(Debug, Clone)]
pub struct ReassembledFrame {
    pub streamer_id: u32,
    pub share_id: u64,
    pub gop_id: u32,
    pub frame_id: u32,
    pub timestamp_us: i64,
    pub codec: VideoCodec,
    pub color_flags: u8,
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub keyframe: bool,
    pub recovered_by_fec: bool,
    pub data: Vec<u8>,
}

/// Maintenance actions emitted by [`VideoReassembler::poll_maintenance`].
#[derive(Debug, Default)]
pub struct MaintenanceActions {
    pub nacks: Vec<NackDatagram>,
    pub feedback: Option<LinkFeedbackDatagram>,
    pub request_keyframe: bool,
    pub expired_frames: u32,
    pub ready_frames: Vec<ReassembledFrame>,
}

struct BlockAssembly {
    k: usize,
    m_announced: usize,
    sym_len: usize,
    sources: Vec<Option<Vec<u8>>>,
    parities: Vec<(usize, Vec<u8>)>,
    received_sources: usize,
    completed: bool,
    recovered_by_fec: bool,
    last_symbol_at: Instant,
    highest_symbol_seen: usize,
    nack_count: u8,
    last_nack_at: Option<Instant>,
}

impl BlockAssembly {
    fn new(k: usize, m_announced: usize, sym_len: usize, now: Instant) -> Self {
        Self {
            k,
            m_announced,
            sym_len,
            sources: vec![None; k],
            parities: Vec::new(),
            received_sources: 0,
            completed: false,
            recovered_by_fec: false,
            last_symbol_at: now,
            highest_symbol_seen: 0,
            nack_count: 0,
            last_nack_at: None,
        }
    }

    fn insert(&mut self, symbol_id: usize, parity: bool, payload: &[u8], now: Instant) -> Result<bool> {
        if self.completed {
            return Ok(false);
        }
        if payload.len() != self.sym_len {
            return Ok(false);
        }
        self.last_symbol_at = now;
        self.highest_symbol_seen = self.highest_symbol_seen.max(symbol_id);
        if !parity {
            if symbol_id >= self.k || self.sources[symbol_id].is_some() {
                return Ok(false);
            }
            self.sources[symbol_id] = Some(payload.to_vec());
            self.received_sources += 1;
            if self.received_sources == self.k {
                self.completed = true;
                self.parities.clear();
                return Ok(true);
            }
        } else {
            let p_idx = symbol_id.saturating_sub(self.k);
            if p_idx >= MAX_PARITY_SYMBOLS || self.parities.iter().any(|(idx, _)| *idx == p_idx) {
                return Ok(false);
            }
            self.parities.push((p_idx, payload.to_vec()));
        }

        if self.received_sources + self.parities.len() >= self.k {
            let p_refs: Vec<(usize, &[u8])> = self.parities.iter().map(|(i, b)| (*i, b.as_slice())).collect();
            let recovered = recover_missing_sources(&mut self.sources, &p_refs, self.sym_len)?;
            self.received_sources = self.k;
            self.completed = true;
            self.recovered_by_fec = !recovered.is_empty();
            self.parities.clear();
            return Ok(true);
        }
        Ok(false)
    }

    fn missing_bitmap(&self) -> u32 {
        let mut mask = 0u32;
        for (i, slot) in self.sources.iter().enumerate() {
            if slot.is_none() && i < 32 {
                mask |= 1u32 << i;
            }
        }
        mask
    }

    fn missing_below_bitmap(&self, limit: usize) -> u32 {
        let mut mask = 0u32;
        for (i, slot) in self.sources.iter().enumerate().take(limit.min(32)) {
            if slot.is_none() {
                mask |= 1u32 << i;
            }
        }
        mask
    }
}

struct FrameAssembly {
    header: VideoSymbolHeader,
    created: Instant,
    blocks: Vec<Option<BlockAssembly>>,
    completed_blocks: usize,
    recovered_by_fec: bool,
    assembled: Option<ReassembledFrame>,
}

impl FrameAssembly {
    fn new(header: VideoSymbolHeader, now: Instant) -> Self {
        let total = header.total_blocks as usize;
        Self {
            header,
            created: now,
            blocks: (0..total).map(|_| None).collect(),
            completed_blocks: 0,
            recovered_by_fec: false,
            assembled: None,
        }
    }

    fn matches_metadata(&self, h: &VideoSymbolHeader) -> bool {
        self.header.share_id == h.share_id
            && self.header.gop_id == h.gop_id
            && self.header.frame_len == h.frame_len
            && self.header.total_blocks == h.total_blocks
            && self.header.codec == h.codec
            && self.header.keyframe == h.keyframe
    }

    fn try_finalize(&mut self) -> bool {
        if self.assembled.is_some() || self.completed_blocks < self.blocks.len() {
            return false;
        }
        let frame_len = self.header.frame_len as usize;
        let mut data = Vec::with_capacity(frame_len);
        for slot in &mut self.blocks {
            let Some(block) = slot.as_ref() else {
                return false;
            };
            for sym in &block.sources {
                let Some(bytes) = sym.as_ref() else {
                    return false;
                };
                let remain = frame_len.saturating_sub(data.len());
                if remain == 0 {
                    break;
                }
                let take = remain.min(bytes.len());
                data.extend_from_slice(&bytes[..take]);
            }
        }
        if data.len() != frame_len {
            return false;
        }
        // Free intermediate symbol buffers immediately once flattened.
        self.blocks.clear();
        self.assembled = Some(ReassembledFrame {
            streamer_id: self.header.streamer_id,
            share_id: self.header.share_id,
            gop_id: self.header.gop_id,
            frame_id: self.header.frame_id,
            timestamp_us: self.header.timestamp_us,
            codec: self.header.codec,
            color_flags: self.header.color_flags,
            width: self.header.width,
            height: self.header.height,
            fps: self.header.fps,
            keyframe: self.header.keyframe,
            recovered_by_fec: self.recovered_by_fec,
            data,
        });
        true
    }
}

/// Bounded per-stream Protocol v4 video reassembler and reference-chain state machine.
pub struct VideoReassembler {
    streamer_id: u32,
    share_id: u64,
    active_gop_id: Option<u32>,
    last_delivered_frame_id: u32,
    highest_seen_frame_id: u32,
    chain_valid: bool,
    last_pli_at: Option<Instant>,
    frames: BTreeMap<u32, FrameAssembly>,
    pub loss_estimator: HopLossEstimator,
    pub fec_recovered_blocks: u32,
    pub fec_unrecovered_blocks: u32,
    pub nacks_sent: u64,
}

impl VideoReassembler {
    pub fn new(streamer_id: u32, share_id: u64, now: Instant) -> Self {
        Self {
            streamer_id,
            share_id,
            active_gop_id: None,
            last_delivered_frame_id: 0,
            highest_seen_frame_id: 0,
            chain_valid: false,
            last_pli_at: None,
            frames: BTreeMap::new(),
            loss_estimator: HopLossEstimator::new(now),
            fec_recovered_blocks: 0,
            fec_unrecovered_blocks: 0,
            nacks_sent: 0,
        }
    }

    pub fn share_id(&self) -> u64 {
        self.share_id
    }

    pub fn is_chain_valid(&self) -> bool {
        self.chain_valid
    }

    /// Forces reference-chain invalidation (e.g. when the downstream hardware decoder overflows).
    pub fn invalidate_chain(&mut self) {
        self.chain_valid = false;
        self.frames.retain(|_, f| f.header.keyframe);
    }

    /// Ingests one video symbol datagram, returning any newly deliverable frames in strict
    /// decode order (guaranteed reference-chain valid).
    pub fn on_datagram(&mut self, pkt: VideoSymbolDatagram, now: Instant) -> Vec<ReassembledFrame> {
        let h = pkt.header;
        if h.streamer_id != self.streamer_id || h.share_id != self.share_id {
            return Vec::new();
        }
        // Always track raw per-hop loss/burst on every valid datagram for this share.
        self.loss_estimator.on_seq(h.tx_seq);

        if h.frame_len == 0 || h.frame_len as usize > MAX_VIDEO_FRAME {
            return Vec::new();
        }
        // Reject frames from superseded GOPs or already-delivered frame IDs.
        if let Some(active_gop) = self.active_gop_id
            && h.gop_id < active_gop
        {
            return Vec::new();
        }
        if h.frame_id <= self.last_delivered_frame_id {
            return Vec::new();
        }
        // While reference chain is broken, only assemble keyframes (new RAPs) so
        // we never waste CPU/RAM reassembling undecodable P-frames.
        if !self.chain_valid && !h.keyframe {
            return Vec::new();
        }
        if h.frame_id > self.highest_seen_frame_id {
            self.highest_seen_frame_id = h.frame_id;
        }

        // Evict oldest incomplete frames if active buffer exceeds strict bound.
        while self.frames.len() >= MAX_ACTIVE_FRAMES && !self.frames.contains_key(&h.frame_id) {
            if let Some((&oldest_id, _)) = self.frames.iter().next() {
                if oldest_id < h.frame_id {
                    self.frames.remove(&oldest_id);
                } else {
                    return Vec::new();
                }
            } else {
                break;
            }
        }

        let frame = self
            .frames
            .entry(h.frame_id)
            .or_insert_with(|| FrameAssembly::new(h, now));
        if !frame.matches_metadata(&h) {
            return Vec::new();
        }
        if frame.assembled.is_some() {
            return self.drain_deliverable();
        }

        let block_idx = h.block_id as usize;
        if block_idx >= frame.blocks.len() {
            return Vec::new();
        }
        let sym_len = block_symbol_len(h.frame_len as usize, block_idx, h.total_blocks as usize);
        if pkt.payload.len() != sym_len {
            return Vec::new();
        }

        let block =
            frame.blocks[block_idx].get_or_insert_with(|| BlockAssembly::new(h.k as usize, h.m as usize, sym_len, now));
        if block.k != h.k as usize || block.sym_len != sym_len {
            return Vec::new();
        }
        block.m_announced = block.m_announced.max(h.m as usize);

        let newly_completed = block
            .insert(h.symbol_id as usize, h.parity, &pkt.payload, now)
            .unwrap_or(false);
        if newly_completed {
            frame.completed_blocks += 1;
            if block.recovered_by_fec {
                frame.recovered_by_fec = true;
                self.fec_recovered_blocks = self.fec_recovered_blocks.saturating_add(1);
            }
            frame.try_finalize();
        }

        self.drain_deliverable()
    }

    /// Drains all frames whose reference chain is complete and contiguous.
    fn drain_deliverable(&mut self) -> Vec<ReassembledFrame> {
        let mut ready = Vec::new();

        // 1. If a newer complete keyframe (higher GOP or chain currently broken)
        //    is ready, jump cleanly to the newest complete keyframe!
        let latest_ready_kf = self
            .frames
            .iter()
            .rev()
            .find(|(_, f)| f.header.keyframe && f.assembled.is_some())
            .map(|(&fid, f)| (fid, f.header.gop_id));

        if let Some((kf_id, kf_gop)) = latest_ready_kf {
            let should_jump = !self.chain_valid
                || self.active_gop_id.is_none_or(|cur| kf_gop > cur)
                || kf_id == self.last_delivered_frame_id + 1;
            if should_jump {
                // Drop all older frames before this keyframe.
                self.frames.retain(|&fid, _| fid >= kf_id);
                if let Some(mut kf) = self.frames.remove(&kf_id)
                    && let Some(assembled) = kf.assembled.take()
                {
                    self.active_gop_id = Some(kf_gop);
                    self.last_delivered_frame_id = kf_id;
                    self.chain_valid = true;
                    self.last_pli_at = None;
                    ready.push(assembled);
                }
            }
        }

        // 2. Deliver contiguous subsequent P-frames in the active GOP.
        if self.chain_valid
            && let Some(active_gop) = self.active_gop_id
        {
            loop {
                let next_id = self.last_delivered_frame_id + 1;
                let can_deliver = self
                    .frames
                    .get(&next_id)
                    .is_some_and(|f| f.assembled.is_some() && (f.header.gop_id == active_gop || f.header.keyframe));
                if !can_deliver {
                    break;
                }
                if let Some(mut f) = self.frames.remove(&next_id)
                    && let Some(assembled) = f.assembled.take()
                {
                    self.active_gop_id = Some(assembled.gop_id);
                    self.last_delivered_frame_id = next_id;
                    if assembled.keyframe {
                        self.last_pli_at = None;
                    }
                    ready.push(assembled);
                }
            }
        }

        ready
    }

    /// Runs periodic maintenance (~5 ms tick):
    /// - Emits selective NACKs for incomplete blocks that still have enough
    ///   deadline margin (`remaining > rtt + 15 ms`) after brief reorder grace.
    /// - Expires frames past their playout deadline, invalidating broken
    ///   reference chains and triggering an immediate first-failure PLI.
    /// - Emits 100 ms `LinkFeedbackDatagram` for adaptive downlink/uplink FEC.
    pub fn poll_maintenance(&mut self, now: Instant, hop_rtt: Duration, enable_nack: bool) -> MaintenanceActions {
        let mut actions = MaintenanceActions::default();

        // Scale frame deadlines realistically to path RTT so NACK has time to work
        // while never allowing stale frames to build multi-hundred-ms queues.
        let rtt_ms = hop_rtt.as_millis().clamp(10, 120) as u64;
        let p_deadline = Duration::from_millis((rtt_ms * 3 + 95).clamp(155, 260));
        let idr_deadline = Duration::from_millis((rtt_ms * 4 + 140).clamp(240, 380));
        let nack_min_margin = hop_rtt + Duration::from_millis(16);
        let nack_retry_gap = hop_rtt + Duration::from_millis(10);

        // 1. Check expired frames (starting from oldest).
        let mut expired_ids = Vec::new();
        let mut broke_chain = false;
        for (&fid, frame) in &self.frames {
            if frame.assembled.is_some() {
                continue;
            }
            let deadline = if frame.header.keyframe {
                idr_deadline
            } else {
                p_deadline
            };
            if now.saturating_duration_since(frame.created) >= deadline {
                expired_ids.push(fid);
                let incomplete_blocks = frame
                    .blocks
                    .iter()
                    .filter(|b| b.as_ref().is_none_or(|blk| !blk.completed))
                    .count() as u32;
                self.fec_unrecovered_blocks = self.fec_unrecovered_blocks.saturating_add(incomplete_blocks.max(1));
                if self.chain_valid && fid == self.last_delivered_frame_id + 1 {
                    broke_chain = true;
                }
            }
        }
        for fid in expired_ids {
            self.frames.remove(&fid);
            actions.expired_frames += 1;
        }
        // Also detect an entire missing frame gap: if `last_delivered + 1` has
        // NEVER had a single packet arrive, while a later frame `>= last_delivered + 2`
        // has waited longer than `p_deadline`, the missing frame is lost!
        if self.chain_valid && !broke_chain {
            let expected = self.last_delivered_frame_id + 1;
            if !self.frames.contains_key(&expected)
                && let Some((_, next_present)) = self.frames.iter().find(|&(&fid, _)| fid > expected)
                && now.saturating_duration_since(next_present.created) >= p_deadline
            {
                broke_chain = true;
                self.fec_unrecovered_blocks = self.fec_unrecovered_blocks.saturating_add(1);
            }
        }

        if broke_chain {
            self.chain_valid = false;
            // Drop any queued dependent P-frames in the broken GOP while keeping newer keyframes.
            self.frames.retain(|_, f| f.header.keyframe);
            // Trigger immediate PLI on first chain break; throttle repeats.
            let should_pli = self
                .last_pli_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= REPEAT_PLI_COOLDOWN);
            if should_pli {
                self.last_pli_at = Some(now);
                actions.request_keyframe = true;
            }
        } else if !self.chain_valid && self.frames.is_empty() && self.highest_seen_frame_id > 0 {
            let should_pli = self
                .last_pli_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= REPEAT_PLI_COOLDOWN);
            if should_pli {
                self.last_pli_at = Some(now);
                actions.request_keyframe = true;
            }
        }

        // 2. Emit selective NACKs for incomplete blocks within deadline.
        if enable_nack {
            let next_needed = self.last_delivered_frame_id + 1;
            let highest_seen = self.highest_seen_frame_id;
            for (&fid, frame) in &mut self.frames {
                if frame.assembled.is_some() {
                    continue;
                }
                // Only NACK the next needed frame (or an active keyframe).
                if !frame.header.keyframe && (!self.chain_valid || fid > next_needed + 1) {
                    continue;
                }
                let deadline = if frame.header.keyframe {
                    idr_deadline
                } else {
                    p_deadline
                };
                let elapsed = now.saturating_duration_since(frame.created);
                let remaining = deadline.saturating_sub(elapsed);
                if remaining <= nack_min_margin {
                    continue;
                }
                let max_nacks: u8 = if frame.header.keyframe { 2 } else { 1 };
                let newer_frame_started = highest_seen > fid;
                let total_blocks = frame.header.total_blocks as usize;

                for block_idx in 0..total_blocks {
                    if let Some(block) = frame.blocks[block_idx].as_mut() {
                        if block.completed || block.nack_count >= max_nacks {
                            continue;
                        }
                        if block
                            .last_nack_at
                            .is_some_and(|prev| now.saturating_duration_since(prev) < nack_retry_gap)
                        {
                            continue;
                        }
                        let idle = now.saturating_duration_since(block.last_symbol_at);
                        // Wait for proactive RS parity when announced, and never NACK
                        // tail symbols that are still actively serializing on the wire!
                        let parity_done =
                            block.m_announced == 0 || block.highest_symbol_seen + 1 >= block.k + block.m_announced;
                        let tail_idle = if parity_done {
                            Duration::from_millis(10)
                        } else {
                            Duration::from_millis(16)
                        };
                        let missing = if (newer_frame_started && idle >= NACK_REORDER_GRACE) || idle >= tail_idle {
                            block.missing_bitmap()
                        } else if block.m_announced == 0 && idle >= NACK_REORDER_GRACE {
                            // Internal gap strictly below highest_symbol_seen (only when m==0).
                            block.missing_below_bitmap(block.highest_symbol_seen)
                        } else {
                            0
                        };
                        if missing == 0 {
                            continue;
                        }
                        block.nack_count += 1;
                        block.last_nack_at = Some(now);
                        self.nacks_sent += 1;
                        actions.nacks.push(NackDatagram {
                            keyframe: frame.header.keyframe,
                            streamer_id: self.streamer_id,
                            share_id: self.share_id,
                            frame_id: fid,
                            block_id: block_idx as u8,
                            k: block.k as u8,
                            missing_bitmap: missing,
                            remaining_deadline_ms: remaining.as_millis().min(u16::MAX as u128) as u16,
                        });
                    } else if newer_frame_started && elapsed >= Duration::from_millis(24) {
                        // Entire block missing after a newer frame already started!
                        // Use the exact deterministic `block_k` matching `packetize_frame`.
                        let est_k = block_k(frame.header.frame_len as usize, block_idx, total_blocks);
                        let sym_len = block_symbol_len(frame.header.frame_len as usize, block_idx, total_blocks);
                        let mut blk = BlockAssembly::new(est_k, 0, sym_len, now);
                        blk.nack_count = 1;
                        blk.last_nack_at = Some(now);
                        let missing = blk.missing_bitmap();
                        frame.blocks[block_idx] = Some(blk);
                        self.nacks_sent += 1;
                        actions.nacks.push(NackDatagram {
                            keyframe: frame.header.keyframe,
                            streamer_id: self.streamer_id,
                            share_id: self.share_id,
                            frame_id: fid,
                            block_id: block_idx as u8,
                            k: est_k as u8,
                            missing_bitmap: missing,
                            remaining_deadline_ms: remaining.as_millis().min(u16::MAX as u128) as u16,
                        });
                    }
                }
            }
        }

        // 3. Periodic 100 ms per-hop loss/burst feedback.
        if let Some((loss_ppm, burst_x100)) = self.loss_estimator.maybe_sample(now, Duration::from_millis(100)) {
            actions.feedback = Some(LinkFeedbackDatagram {
                streamer_id: self.streamer_id,
                share_id: self.share_id,
                raw_loss_ppm: loss_ppm,
                avg_burst_x100: burst_x100,
                fec_recovered: self.fec_recovered_blocks,
                fec_unrecovered: self.fec_unrecovered_blocks,
            });
        }

        actions.ready_frames = self.drain_deliverable();
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video_dgram::{FramePacketizeMeta, interleave_frame_packets, packetize_frame};

    #[test]
    fn reassembler_recovers_burst_losses_via_rs_and_enforces_reference_chain() {
        let mut now = Instant::now();
        let mut rx = VideoReassembler::new(5, 10, now);
        let mut seq = 0u32;

        // Frame 1: 70 KB Keyframe (3 blocks) with m=4 parity per block.
        let kf_data: Vec<u8> = (0..70_000usize).map(|i| ((i * 17 + 3) & 0xff) as u8).collect();
        let kf_blocks = packetize_frame(
            FramePacketizeMeta {
                streamer_id: 5,
                share_id: 10,
                gop_id: 1,
                frame_id: 1,
                timestamp_us: 1000,
                codec: VideoCodec::Av1,
                color_flags: crate::COLOR_BT709,
                width: 1920,
                height: 1080,
                fps: 60,
                keyframe: true,
            },
            &kf_data,
            |_, _, _| 4,
        )
        .unwrap();
        let kf_pkts = interleave_frame_packets(&kf_blocks, 5);

        // Drop a 6-packet consecutive burst right in the middle of the interleaved keyframe!
        let mut delivered = Vec::new();
        for (i, (_, raw)) in kf_pkts.into_iter().enumerate() {
            seq += 1;
            if (10..16).contains(&i) {
                continue;
            }
            let pkt = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(raw, seq)).unwrap();
            delivered.extend(rx.on_datagram(pkt, now));
        }
        assert_eq!(delivered.len(), 1);
        assert!(delivered[0].keyframe);
        assert!(delivered[0].recovered_by_fec);
        assert_eq!(delivered[0].data, kf_data);
        assert!(rx.is_chain_valid());

        // Frame 2: P-frame missing 2 source symbols with m=0 -> triggers NACK, then expires & breaks chain.
        let p2_data = vec![0x22u8; 5_000];
        let p2_blocks = packetize_frame(
            FramePacketizeMeta {
                streamer_id: 5,
                share_id: 10,
                gop_id: 1,
                frame_id: 2,
                timestamp_us: 17_666,
                codec: VideoCodec::Av1,
                color_flags: crate::COLOR_BT709,
                width: 1920,
                height: 1080,
                fps: 60,
                keyframe: false,
            },
            &p2_data,
            |_, _, _| 0,
        )
        .unwrap();
        let p2_pkts = interleave_frame_packets(&p2_blocks, 5);
        for (i, (_, raw)) in p2_pkts.into_iter().enumerate() {
            seq += 1;
            if i == 1 || i == 3 {
                continue;
            }
            let pkt = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(raw, seq)).unwrap();
            assert!(rx.on_datagram(pkt, now).is_empty());
        }

        // Frame 3 arrives completely while Frame 2 is still missing -> must NOT be delivered out of order!
        let p3_data = vec![0x33u8; 2_000];
        let p3_blocks = packetize_frame(
            FramePacketizeMeta {
                streamer_id: 5,
                share_id: 10,
                gop_id: 1,
                frame_id: 3,
                timestamp_us: 34_333,
                codec: VideoCodec::Av1,
                color_flags: crate::COLOR_BT709,
                width: 1920,
                height: 1080,
                fps: 60,
                keyframe: false,
            },
            &p3_data,
            |_, _, _| 0,
        )
        .unwrap();
        for (_, raw) in interleave_frame_packets(&p3_blocks, 5) {
            seq += 1;
            let pkt = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(raw, seq)).unwrap();
            assert!(rx.on_datagram(pkt, now).is_empty());
        }

        // After 10 ms reorder grace -> emits NACK for Frame 2 bits 1 & 3!
        now += Duration::from_millis(10);
        let m1 = rx.poll_maintenance(now, Duration::from_millis(25), true);
        assert_eq!(m1.nacks.len(), 1);
        assert_eq!(m1.nacks[0].frame_id, 2);
        assert_eq!(m1.nacks[0].missing_bitmap, (1 << 1) | (1 << 3));
        assert!(!m1.request_keyframe);

        // If NACK never arrives and Frame 2 expires -> chain breaks, Frame 3 dropped, instant PLI emitted!
        now += Duration::from_millis(200);
        let m2 = rx.poll_maintenance(now, Duration::from_millis(25), true);
        assert_eq!(m2.expired_frames, 1);
        assert!(m2.request_keyframe);
        assert!(!rx.is_chain_valid());
        assert!(m2.ready_frames.is_empty());
    }
}
