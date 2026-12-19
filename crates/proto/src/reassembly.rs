//! Bounded Protocol v4 video frame reassembler, GF(2^8) RS recovery,
//! strict reference-chain validator, and deadline-aware selective NACK / PLI state machine.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::Result;
use bytes::Bytes;

use crate::fec::{MAX_PARITY_SYMBOLS, MAX_SOURCE_SYMBOLS, recover_missing_from_slices};
use crate::video_dgram::{
    HopLossEstimator, LinkFeedbackDatagram, NackDatagram, VideoSymbolDatagram, VideoSymbolHeader, block_k,
    block_symbol_len,
};
use crate::{MAX_VIDEO_FRAME, VideoCodec};

/// Maximum concurrent in-flight frames held in the reassembly buffer (~266 ms @ 60 fps).
const MAX_ACTIVE_FRAMES: usize = 16;

/// Short reorder grace before emitting a selective NACK when a gap is detected.
const NACK_REORDER_GRACE: Duration = Duration::from_millis(2);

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
    sources: Vec<Option<Bytes>>,
    parities: Vec<(usize, Bytes)>,
    received_sources: usize,
    completed: bool,
    recovered_by_fec: bool,
    last_symbol_at: Instant,
    first_tx_seq: u32,
    last_tx_seq: u32,
    highest_symbol_seen: usize,
    /// Source symbols already requested in an initial NACK pass.
    nacked_mask: u32,
    /// Number of full-block retry passes issued after the initial NACK.
    retry_count: u8,
    last_nack_at: Option<Instant>,
}

impl BlockAssembly {
    fn new(k: usize, m_announced: usize, sym_len: usize, tx_seq: u32, now: Instant) -> Self {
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
            first_tx_seq: tx_seq,
            last_tx_seq: tx_seq,
            highest_symbol_seen: 0,
            nacked_mask: 0,
            retry_count: 0,
            last_nack_at: None,
        }
    }

    fn insert(&mut self, symbol_id: usize, parity: bool, payload: Bytes, tx_seq: u32, now: Instant) -> Result<bool> {
        if self.completed {
            return Ok(false);
        }
        if payload.len() != self.sym_len {
            return Ok(false);
        }
        self.last_symbol_at = now;
        if (tx_seq.wrapping_sub(self.last_tx_seq) as i32) > 0 {
            self.last_tx_seq = tx_seq;
        }
        self.highest_symbol_seen = self.highest_symbol_seen.max(symbol_id);
        if !parity {
            if symbol_id >= self.k || self.sources[symbol_id].is_some() {
                return Ok(false);
            }
            self.sources[symbol_id] = Some(payload);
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
            self.parities.push((p_idx, payload));
        }

        if self.received_sources + self.parities.len() >= self.k {
            let mut src_refs = [None; MAX_SOURCE_SYMBOLS];
            for (j, slot) in self.sources.iter().enumerate() {
                src_refs[j] = slot.as_deref();
            }
            let mut p_refs = [(0usize, &[][..]); MAX_PARITY_SYMBOLS];
            let p_len = self.parities.len().min(MAX_PARITY_SYMBOLS);
            for (i, (p_idx, buf)) in self.parities.iter().take(p_len).enumerate() {
                p_refs[i] = (*p_idx, buf.as_ref());
            }
            let recovered = recover_missing_from_slices(&src_refs[..self.k], &p_refs[..p_len], self.sym_len)?;
            self.recovered_by_fec = !recovered.is_empty();
            for (idx, bytes) in recovered {
                self.sources[idx] = Some(Bytes::from(bytes));
            }
            self.received_sources = self.k;
            self.completed = true;
            self.parities.clear();
            return Ok(true);
        }
        Ok(false)
    }

    /// Returns true when proactive RS parity was announced (`m_announced > 0`),
    /// yet even if every remaining unseen symbol arrives, `k` symbols cannot be reached.
    #[inline]
    fn is_unrecoverable_by_fec(&self) -> bool {
        if self.m_announced == 0 {
            return false;
        }
        let total_expected = self.k + self.m_announced;
        let remaining_unseen = total_expected.saturating_sub(self.highest_symbol_seen + 1);
        self.received_sources + self.parities.len() + remaining_unseen < self.k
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
    last_tx_seq: u32,
    highest_group_seen: usize,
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
            last_tx_seq: header.tx_seq,
            highest_group_seen: (header.block_id as usize) / 4,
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
    highest_seen_gop_id: u32,
    last_delivered_frame_id: u32,
    highest_seen_frame_id: u32,
    highest_tx_seq: u32,
    has_tx_seq: bool,
    /// Latest `tx_seq` at which an actual downlink sequence jump (`delta > 1`) was observed.
    last_tx_gap_seq: u32,
    has_tx_gap: bool,
    last_datagram_at: Instant,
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
            highest_seen_gop_id: 0,
            last_delivered_frame_id: 0,
            highest_seen_frame_id: 0,
            highest_tx_seq: 0,
            has_tx_seq: false,
            last_tx_gap_seq: 0,
            has_tx_gap: false,
            last_datagram_at: now,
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
        // Always track raw per-hop loss/burst and downlink tx_seq gaps on every valid datagram.
        self.loss_estimator.on_seq(h.tx_seq);
        self.last_datagram_at = now;
        if !self.has_tx_seq {
            self.highest_tx_seq = h.tx_seq;
            self.has_tx_seq = true;
        } else {
            let delta = h.tx_seq.wrapping_sub(self.highest_tx_seq) as i32;
            if delta > 0 {
                if delta > 1 {
                    self.last_tx_gap_seq = h.tx_seq;
                    self.has_tx_gap = true;
                }
                self.highest_tx_seq = h.tx_seq;
            }
        }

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
        if h.gop_id > self.highest_seen_gop_id {
            self.highest_seen_gop_id = h.gop_id;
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
        if (h.tx_seq.wrapping_sub(frame.last_tx_seq) as i32) > 0 {
            frame.last_tx_seq = h.tx_seq;
        }
        frame.highest_group_seen = frame.highest_group_seen.max((h.block_id as usize) / 4);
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

        let block = frame.blocks[block_idx]
            .get_or_insert_with(|| BlockAssembly::new(h.k as usize, h.m as usize, sym_len, h.tx_seq, now));
        if block.k != h.k as usize || block.sym_len != sym_len {
            return Vec::new();
        }
        block.m_announced = block.m_announced.max(h.m as usize);

        let newly_completed = block
            .insert(h.symbol_id as usize, h.parity, pkt.payload, h.tx_seq, now)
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

        self.clear_stale_tx_gap();
        ready
    }

    /// Clears `has_tx_gap` once no remaining incomplete frame still spans
    /// `last_tx_gap_seq`, restoring the O(1) fast path in `poll_nacks`.
    fn clear_stale_tx_gap(&mut self) {
        if !self.has_tx_gap {
            return;
        }
        let still_relevant = self.frames.values().any(|f| {
            f.assembled.is_none()
                && (f.blocks.iter().any(|b| b.is_none())
                    || f.blocks
                        .iter()
                        .flatten()
                        .any(|b| !b.completed && (self.last_tx_gap_seq.wrapping_sub(b.first_tx_seq) as i32) >= 0))
        });
        if !still_relevant {
            self.has_tx_gap = false;
        }
    }

    /// Emits immediate selective NACKs for incomplete blocks whose missing symbols
    /// are confirmed dropped via `tx_seq` advance, frame advance, early unrecoverable
    /// FEC exhaustion, or brief idle grace. Can be called directly after `on_datagram`
    /// for 0 ms NACK reaction time as well as from `poll_maintenance`.
    pub fn poll_nacks(&mut self, now: Instant, hop_rtt: Duration, enable_nack: bool) -> Vec<NackDatagram> {
        if !enable_nack || self.frames.is_empty() {
            return Vec::new();
        }
        let rtt_ms = hop_rtt.as_millis().clamp(10, 120) as u64;
        let p_deadline = Duration::from_millis((rtt_ms * 3 + 75).clamp(160, 230));
        let idr_deadline = Duration::from_millis((rtt_ms * 4 + 130).clamp(240, 380));
        let nack_min_margin = hop_rtt + Duration::from_millis(8);
        let nack_retry_gap = (hop_rtt + Duration::from_millis(6)).max(Duration::from_millis(12));

        let link_idle = now.saturating_duration_since(self.last_datagram_at);
        // Zero-cost hot-path short-circuit: when only one small in-flight frame is active,
        // no downlink tx_seq gap has occurred, and the link is actively receiving packets,
        // no NACK can be triggered.
        if self.frames.len() == 1
            && !self.has_tx_gap
            && link_idle < Duration::from_millis(38)
            && self
                .frames
                .values()
                .next()
                .is_some_and(|f| f.highest_group_seen == 0 && f.header.frame_id >= self.highest_seen_frame_id)
        {
            return Vec::new();
        }

        let mut nacks = Vec::new();
        let next_needed = self.last_delivered_frame_id + 1;
        let highest_seen = self.highest_seen_frame_id;
        let highest_tx_seq = self.highest_tx_seq;
        let has_tx_seq = self.has_tx_seq;
        let last_tx_gap_seq = self.last_tx_gap_seq;
        let has_tx_gap = self.has_tx_gap;

        for (&fid, frame) in &mut self.frames {
            if frame.assembled.is_some() {
                continue;
            }
            // Never NACK a frame from a superseded GOP once a newer GOP keyframe is arriving
            // (its tail was intentionally evicted by the sender's GOP eviction).
            if frame.header.gop_id < self.highest_seen_gop_id {
                continue;
            }
            // Only NACK active keyframes and the next two frames (`next_needed ..= next_needed + 1`)
            // so future frames still streaming in flight are never NACKed prematurely.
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
            // Allow 1 initial selective pass + up to 2 retries on keyframes and P-frames.
            let max_retries: u8 = 2;
            let newer_frame_started = highest_seen > fid;
            let total_blocks = frame.header.total_blocks as usize;
            let interleave_stride = total_blocks.min(4) as i32;
            let highest_group = frame.highest_group_seen;
            let frame_seq_advance = if has_tx_seq {
                highest_tx_seq.wrapping_sub(frame.last_tx_seq) as i32
            } else {
                0
            };

            for block_idx in 0..total_blocks {
                let block_group_finished = newer_frame_started || highest_group > (block_idx / 4);
                if let Some(block) = frame.blocks[block_idx].as_mut() {
                    if block.completed {
                        continue;
                    }
                    let idle = now.saturating_duration_since(block.last_symbol_at);
                    let seq_advance = if has_tx_seq {
                        highest_tx_seq.wrapping_sub(block.last_tx_seq) as i32
                    } else {
                        0
                    };
                    let all_symbols_reached = block.highest_symbol_seen + 1 >= block.k + block.m_announced;
                    let parity_done = block.m_announced == 0 || all_symbols_reached;
                    let unrecoverable = block.is_unrecoverable_by_fec();
                    // Distinguish true downlink packet loss (which creates a tx_seq jump at
                    // this receiver) from an uplink drop currently being repaired locally on
                    // the relay via uplink RS FEC (which arrives with consecutive tx_seq).
                    let has_downlink_gap = has_tx_gap && (last_tx_gap_seq.wrapping_sub(block.first_tx_seq) as i32) >= 0;

                    let candidate_missing = if !has_downlink_gap {
                        // Zero downlink packet loss observed for this block: give relay uplink RS
                        // repair (~1-2 ms) time to deliver missing symbols before sending a
                        // fallback viewer NACK, and never treat `m_announced == 0` mid-block as tail-reached.
                        if ((block_group_finished || all_symbols_reached) && idle >= Duration::from_millis(12))
                            || link_idle >= Duration::from_millis(38)
                        {
                            block.missing_bitmap()
                        } else {
                            0
                        }
                    } else if unrecoverable {
                        if block_group_finished || parity_done || block.highest_symbol_seen + 1 >= block.k {
                            block.missing_bitmap()
                        } else if block.highest_symbol_seen >= 2 {
                            // Mid-block burst already exceeded m: NACK strictly below highest_symbol_seen - 1
                            // so we never request unsent future source symbols.
                            block.missing_below_bitmap(block.highest_symbol_seen.saturating_sub(1))
                        } else {
                            0
                        }
                    } else if block.m_announced == 0 {
                        if (block_group_finished && (seq_advance > interleave_stride || idle >= NACK_REORDER_GRACE))
                            || link_idle >= Duration::from_millis(38)
                        {
                            block.missing_bitmap()
                        } else if block.highest_symbol_seen >= 2 {
                            // Internal gap strictly below highest_symbol_seen (never unsent tail symbols).
                            let limit = if idle >= Duration::from_millis(3) {
                                block.highest_symbol_seen
                            } else {
                                block.highest_symbol_seen.saturating_sub(1)
                            };
                            block.missing_below_bitmap(limit)
                        } else {
                            0
                        }
                    } else if (parity_done && (seq_advance > interleave_stride || idle >= NACK_REORDER_GRACE))
                        || (block_group_finished && idle >= Duration::from_millis(6))
                        || link_idle >= Duration::from_millis(42)
                    {
                        block.missing_bitmap()
                    } else {
                        0
                    };

                    if candidate_missing == 0 {
                        continue;
                    }

                    // 1. Immediately NACK any newly discovered missing symbols never requested yet.
                    let new_missing = candidate_missing & !block.nacked_mask;
                    let to_send = if new_missing != 0 {
                        block.nacked_mask |= new_missing;
                        block.last_nack_at = Some(now);
                        new_missing
                    } else if block.retry_count < max_retries
                        && block
                            .last_nack_at
                            .is_none_or(|prev| now.saturating_duration_since(prev) >= nack_retry_gap)
                    {
                        // 2. Fast retry for still-missing confirmed symbols after ~1 RTT.
                        block.retry_count += 1;
                        block.last_nack_at = Some(now);
                        candidate_missing
                    } else {
                        0
                    };

                    if to_send == 0 {
                        continue;
                    }
                    self.nacks_sent += 1;
                    nacks.push(NackDatagram {
                        keyframe: frame.header.keyframe,
                        streamer_id: self.streamer_id,
                        share_id: self.share_id,
                        frame_id: fid,
                        block_id: block_idx as u8,
                        k: block.k as u8,
                        missing_bitmap: to_send,
                        remaining_deadline_ms: remaining.as_millis().min(u16::MAX as u128) as u16,
                    });
                } else if block_group_finished
                    && (elapsed >= Duration::from_millis(6) || frame_seq_advance >= interleave_stride + 2)
                {
                    // Entire block missing after a newer frame already started!
                    let est_k = block_k(frame.header.frame_len as usize, block_idx, total_blocks);
                    let sym_len = block_symbol_len(frame.header.frame_len as usize, block_idx, total_blocks);
                    let mut blk = BlockAssembly::new(est_k, 0, sym_len, highest_tx_seq, now);
                    let missing = blk.missing_bitmap();
                    blk.nacked_mask = missing;
                    blk.last_nack_at = Some(now);
                    frame.blocks[block_idx] = Some(blk);
                    self.nacks_sent += 1;
                    nacks.push(NackDatagram {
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
        nacks
    }

    /// Runs periodic maintenance (~2–5 ms tick):
    /// - Expires frames past their playout deadline, invalidating broken
    ///   reference chains and triggering an immediate first-failure PLI.
    /// - Emits selective NACKs for incomplete blocks that still have enough
    ///   deadline margin (`remaining > rtt + 8 ms`).
    /// - Emits 100 ms `LinkFeedbackDatagram` for adaptive downlink/uplink FEC.
    pub fn poll_maintenance(&mut self, now: Instant, hop_rtt: Duration, enable_nack: bool) -> MaintenanceActions {
        let mut actions = MaintenanceActions::default();

        // Scale frame deadlines realistically to path RTT so 2 NACK retries fit
        // while capping worst-case tail latency on truly dead frames.
        let rtt_ms = hop_rtt.as_millis().clamp(10, 120) as u64;
        let p_deadline = Duration::from_millis((rtt_ms * 3 + 75).clamp(160, 230));
        let idr_deadline = Duration::from_millis((rtt_ms * 4 + 130).clamp(240, 380));

        // 1. Check expired frames (starting from oldest).
        let newer_gop_kf_in_flight = self
            .frames
            .values()
            .any(|f| f.header.keyframe && f.header.gop_id == self.highest_seen_gop_id && f.assembled.is_none());
        let mut expired_ids = Vec::new();
        let mut superseded_ids = Vec::new();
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
                if newer_gop_kf_in_flight && frame.header.gop_id < self.highest_seen_gop_id {
                    // This old-GOP frame's tail was intentionally evicted by the sender when
                    // the newer GOP keyframe began; drop quietly without firing a spurious PLI.
                    superseded_ids.push(fid);
                    continue;
                }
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
        for fid in superseded_ids {
            self.frames.remove(&fid);
        }
        for fid in expired_ids {
            self.frames.remove(&fid);
            actions.expired_frames += 1;
        }
        // Also detect an entire missing frame gap: if `last_delivered + 1` has
        // NEVER had a single packet arrive, while a later frame `>= last_delivered + 2`
        // has waited longer than `p_deadline`, the missing frame is lost!
        if self.chain_valid && !broke_chain && !newer_gop_kf_in_flight {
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
        self.clear_stale_tx_gap();
        actions.nacks = self.poll_nacks(now, hop_rtt, enable_nack);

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

    #[test]
    fn instant_tx_seq_gap_and_early_fec_exhaustion_nack_with_retry() {
        let mut now = Instant::now();
        let mut rx = VideoReassembler::new(5, 10, now);
        let mut seq = 0u32;

        // Establish valid chain with a small keyframe (frame 1).
        let kf = vec![0x11u8; 2_000];
        let kf_blocks = packetize_frame(
            FramePacketizeMeta {
                streamer_id: 5,
                share_id: 10,
                gop_id: 1,
                frame_id: 1,
                timestamp_us: 1_000,
                codec: VideoCodec::Av1,
                color_flags: crate::COLOR_BT709,
                width: 1920,
                height: 1080,
                fps: 60,
                keyframe: true,
            },
            &kf,
            |_, _, _| 0,
        )
        .unwrap();
        for (_, raw) in interleave_frame_packets(&kf_blocks, 5) {
            seq += 1;
            let pkt = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(raw, seq)).unwrap();
            rx.on_datagram(pkt, now);
        }
        assert!(rx.is_chain_valid());

        // Frame 2: m=0 P-frame (6 symbols). Drop symbol 1 -> when symbol 3 arrives,
        // poll_nacks fires IMMEDIATELY at 0 ms for bit 1 only!
        let p2 = vec![0x22u8; 6_000];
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
            &p2,
            |_, _, _| 0,
        )
        .unwrap();
        let p2_pkts = interleave_frame_packets(&p2_blocks, 5);
        for (i, (_, raw)) in p2_pkts.iter().enumerate() {
            seq += 1;
            if i == 1 || i == 5 {
                continue;
            }
            let pkt = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(raw.clone(), seq)).unwrap();
            rx.on_datagram(pkt, now);
            if i == 3 {
                let nacks = rx.poll_nacks(now, Duration::from_millis(25), true);
                assert_eq!(nacks.len(), 1);
                assert_eq!(nacks[0].missing_bitmap, 1 << 1);
            }
        }

        // Frame 3 starts (advances tx_seq by >= 2) -> tail symbol 5 of Frame 2 is NACKed
        // IMMEDIATELY without waiting for retry cooldown!
        let p3 = vec![0x33u8; 3_000];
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
            &p3,
            |_, _, _| 0,
        )
        .unwrap();
        for (_, raw) in interleave_frame_packets(&p3_blocks, 5) {
            seq += 1;
            let pkt = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(raw, seq)).unwrap();
            rx.on_datagram(pkt, now);
        }
        let tail_nacks = rx.poll_nacks(now, Duration::from_millis(25), true);
        assert_eq!(tail_nacks.len(), 1);
        assert_eq!(tail_nacks[0].missing_bitmap, 1 << 5);

        // After ~1 RTT (32 ms), if symbols 1 & 5 still haven't arrived, retry NACKs BOTH!
        now += Duration::from_millis(32);
        let retry_nacks = rx.poll_nacks(now, Duration::from_millis(25), true);
        assert_eq!(retry_nacks.len(), 1);
        assert_eq!(retry_nacks[0].missing_bitmap, (1 << 1) | (1 << 5));

        // Deliver the 2 repairs -> both Frame 2 and Frame 3 deliver immediately!
        for &idx in &[1usize, 5usize] {
            seq += 1;
            let pkt =
                VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(p2_pkts[idx].1.clone(), seq)).unwrap();
            let delivered = rx.on_datagram(pkt, now);
            if idx == 5 {
                assert_eq!(delivered.len(), 2);
                assert_eq!(delivered[0].frame_id, 2);
                assert_eq!(delivered[1].frame_id, 3);
            }
        }

        // Frame 4: m=2 RS parity, drop 3 consecutive source symbols (0, 1, 2).
        // As soon as symbol 3 arrives, FEC is mathematically exhausted -> 0 ms NACK for 0..2;
        // when symbol 4 arrives -> 0 ms NACK for symbol 2!
        let p4 = vec![0x44u8; 8_000];
        let p4_blocks = packetize_frame(
            FramePacketizeMeta {
                streamer_id: 5,
                share_id: 10,
                gop_id: 1,
                frame_id: 4,
                timestamp_us: 51_000,
                codec: VideoCodec::Av1,
                color_flags: crate::COLOR_BT709,
                width: 1920,
                height: 1080,
                fps: 60,
                keyframe: false,
            },
            &p4,
            |_, _, _| 2,
        )
        .unwrap();
        let p4_pkts = interleave_frame_packets(&p4_blocks, 5);
        for (i, (_, raw)) in p4_pkts.iter().take(4).enumerate() {
            seq += 1;
            if i < 3 {
                continue;
            }
            let pkt = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(raw.clone(), seq)).unwrap();
            rx.on_datagram(pkt, now);
        }
        let early1 = rx.poll_nacks(now, Duration::from_millis(40), true);
        assert_eq!(early1.len(), 1);
        assert_eq!(early1[0].frame_id, 4);
        assert_eq!(early1[0].missing_bitmap, 0b011);

        seq += 1;
        let pkt4 = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(p4_pkts[4].1.clone(), seq)).unwrap();
        rx.on_datagram(pkt4, now);
        let early2 = rx.poll_nacks(now, Duration::from_millis(40), true);
        assert_eq!(early2.len(), 1);
        assert_eq!(early2[0].frame_id, 4);
        assert_eq!(early2[0].missing_bitmap, 0b100);
    }

    #[test]
    fn slow_streaming_multi_block_idr_emits_zero_false_nacks() {
        let mut now = Instant::now();
        let mut rx = VideoReassembler::new(5, 10, now);
        let mut seq = 0u32;

        // 120 KB keyframe (4 interleaved blocks, m=0) streaming slowly at 2 ms/packet
        // (8 ms between consecutive symbols of the same block!). Must emit ZERO NACKs!
        let kf = vec![0x77u8; 120_000];
        let blocks = packetize_frame(
            FramePacketizeMeta {
                streamer_id: 5,
                share_id: 10,
                gop_id: 1,
                frame_id: 1,
                timestamp_us: 1_000,
                codec: VideoCodec::Av1,
                color_flags: crate::COLOR_BT709,
                width: 2560,
                height: 1440,
                fps: 60,
                keyframe: true,
            },
            &kf,
            |_, _, _| 0,
        )
        .unwrap();
        assert_eq!(blocks.len(), 4);
        let pkts = interleave_frame_packets(&blocks, 5);
        let mut delivered = 0usize;
        for (i, (_, raw)) in pkts.into_iter().enumerate() {
            seq += 1;
            // Include a 15 ms mid-IDR pacing pause to ensure `m=0` without downlink gaps
            // never fires premature NACKs for unsent tail symbols.
            now += if i == 40 {
                Duration::from_millis(15)
            } else {
                Duration::from_millis(2)
            };
            let pkt = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(raw, seq)).unwrap();
            delivered += rx.on_datagram(pkt, now).len();
            assert!(rx.poll_nacks(now, Duration::from_millis(25), true).is_empty());
        }
        assert_eq!(delivered, 1);
        assert_eq!(rx.nacks_sent, 0);
    }

    #[test]
    fn consecutive_tx_seq_uplink_drop_defers_viewer_nack_for_relay_rs_repair() {
        let mut now = Instant::now();
        let mut rx = VideoReassembler::new(5, 10, now);
        let mut seq = 0u32;

        // Establish valid chain with keyframe (frame 1).
        let kf = vec![0x11u8; 2_000];
        let kf_blocks = packetize_frame(
            FramePacketizeMeta {
                streamer_id: 5,
                share_id: 10,
                gop_id: 1,
                frame_id: 1,
                timestamp_us: 1_000,
                codec: VideoCodec::Av1,
                color_flags: crate::COLOR_BT709,
                width: 1920,
                height: 1080,
                fps: 60,
                keyframe: true,
            },
            &kf,
            |_, _, _| 0,
        )
        .unwrap();
        for (_, raw) in interleave_frame_packets(&kf_blocks, 5) {
            seq += 1;
            let pkt = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(raw, seq)).unwrap();
            rx.on_datagram(pkt, now);
        }

        // Frame 2: simulate an UPLINK drop of symbol 1 (relay never sent symbol 1 yet,
        // so viewer sees strictly consecutive downlink tx_seq!). Must NOT fire 0 ms NACK!
        let p2 = vec![0x22u8; 6_000];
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
            &p2,
            |_, _, _| 0,
        )
        .unwrap();
        let p2_pkts = interleave_frame_packets(&p2_blocks, 5);
        for (i, (_, raw)) in p2_pkts.iter().enumerate() {
            if i == 1 {
                // Uplink drop: relay did NOT increment viewer's tx_seq!
                continue;
            }
            seq += 1;
            let pkt = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(raw.clone(), seq)).unwrap();
            rx.on_datagram(pkt, now);
            assert!(
                rx.poll_nacks(now, Duration::from_millis(25), true).is_empty(),
                "must not fire premature 0 ms viewer NACK when downlink tx_seq has zero gaps"
            );
        }

        // Next frame starts with consecutive tx_seq; still zero NACK at 2 ms,
        // then fallback NACK fires at 12 ms if relay uplink RS never recovered symbol 1.
        let p3 = vec![0x33u8; 2_000];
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
            &p3,
            |_, _, _| 0,
        )
        .unwrap();
        for (_, raw) in interleave_frame_packets(&p3_blocks, 5) {
            seq += 1;
            let pkt = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(raw, seq)).unwrap();
            rx.on_datagram(pkt, now);
        }
        now += Duration::from_millis(2);
        assert!(rx.poll_nacks(now, Duration::from_millis(25), true).is_empty());
        now += Duration::from_millis(12);
        let fallback = rx.poll_nacks(now, Duration::from_millis(25), true);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].frame_id, 2);
        assert_eq!(fallback[0].missing_bitmap, 1 << 1);
    }

    #[test]
    fn has_tx_gap_clears_after_gapped_frame_delivers() {
        let now = Instant::now();
        let mut rx = VideoReassembler::new(5, 10, now);
        let kf = vec![0xAAu8; 2_500];
        let blocks = packetize_frame(
            FramePacketizeMeta {
                streamer_id: 5,
                share_id: 10,
                gop_id: 1,
                frame_id: 1,
                timestamp_us: 1_000,
                codec: VideoCodec::H264,
                color_flags: crate::COLOR_BT709,
                width: 1920,
                height: 1080,
                fps: 60,
                keyframe: true,
            },
            &kf,
            |_, _, _| 0,
        )
        .unwrap();
        let pkts = interleave_frame_packets(&blocks, 5);
        assert!(pkts.len() >= 3);
        // Deliver out-of-order with a tx_seq jump (delta = 2) on packet 2,
        // then arrive the missing packet 1 so the frame completes and delivers.
        let p0 = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(pkts[0].1.clone(), 1)).unwrap();
        let p2 = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(pkts[2].1.clone(), 3)).unwrap();
        let p1 = VideoSymbolDatagram::decode(VideoSymbolDatagram::stamp_tx_seq(pkts[1].1.clone(), 2)).unwrap();
        assert!(rx.on_datagram(p0, now).is_empty());
        assert!(!rx.has_tx_gap);
        assert!(rx.on_datagram(p2, now).is_empty());
        assert!(rx.has_tx_gap, "sequence jump must set has_tx_gap");
        let ready = rx.on_datagram(p1, now);
        assert_eq!(ready.len(), 1);
        assert!(
            !rx.has_tx_gap,
            "has_tx_gap must reset once the gapped frame has been delivered"
        );
    }
}
