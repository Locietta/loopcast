//! Protocol v4 cut-through QUIC DATAGRAM video router, hop-by-hop GF(2^8) RS
//! local repair, independent per-viewer adaptive FEC, and unified deadline-aware
//! downlink scheduler.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use loopcast_proto::VideoCodec;
use loopcast_proto::fec::{MAX_PARITY_SYMBOLS, MAX_SOURCE_SYMBOLS, encode_parity_symbol, recover_missing_from_slices};
use loopcast_proto::scheduler::{
    HopFecState, QUINN_DATAGRAM_SEND_BUF, ScheduledDatagram, VideoSendScheduler, video_quinn_buffer_cap,
};
use loopcast_proto::video_dgram::{
    HopLossEstimator, LinkFeedbackDatagram, MAX_VIDEO_DATAGRAM, NackDatagram, VIDEO_SYMBOL_HEADER_LEN,
    VideoSymbolDatagram, VideoSymbolHeader, block_symbol_len,
};
use parking_lot::Mutex;
use quinn::Connection;
use tokio::sync::Notify;

/// Hard per-viewer queued video bytes cap inside the application scheduler (~3 MiB).
const MAX_VIEWER_SCHED_BYTES: usize = 3 * 1024 * 1024;

/// Bounded per-share block cache for hop-by-hop uplink RS repair and viewer NACK serving.
const MAX_RELAY_CACHED_FRAMES: usize = 24;

/// Short reorder grace before the relay requests an upstream NACK from the streamer.
const UPLINK_NACK_GRACE: Duration = Duration::from_millis(2);

/// Per-viewer unified outbound video datagram scheduler & adaptive downlink FEC state.
pub struct ViewerVideoHandle {
    pub viewer_id: u32,
    pub decode_codecs: Vec<VideoCodec>,
    sched: Mutex<VideoSendScheduler>,
    fec: Mutex<HopFecState>,
    tx_seq: AtomicU32,
    queue_age_ms: AtomicU32,
    overflow_events: AtomicU64,
    closed: AtomicBool,
    notify: Notify,
}

impl ViewerVideoHandle {
    pub fn spawn(
        viewer_id: u32,
        conn: Connection,
        decode_codecs: Vec<VideoCodec>,
        fec_enabled: bool,
    ) -> (Arc<Self>, tokio::task::JoinHandle<()>) {
        let handle = Arc::new(Self {
            viewer_id,
            decode_codecs,
            sched: Mutex::new(VideoSendScheduler::new(MAX_VIEWER_SCHED_BYTES)),
            fec: Mutex::new(HopFecState::new(fec_enabled)),
            tx_seq: AtomicU32::new(0),
            queue_age_ms: AtomicU32::new(0),
            overflow_events: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            notify: Notify::new(),
        });
        let worker = handle.clone();
        let task = tokio::spawn(async move {
            worker.drive_sender(conn).await;
        });
        (handle, task)
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.sched.lock().clear();
        self.queue_age_ms.store(0, Ordering::Relaxed);
        self.notify.notify_waiters();
    }

    pub fn queue_age(&self) -> Duration {
        Duration::from_millis(u64::from(self.queue_age_ms.load(Ordering::Relaxed)))
    }

    pub fn take_overflows(&self) -> u64 {
        self.overflow_events.swap(0, Ordering::AcqRel)
    }

    pub fn on_link_feedback(&self, fb: &LinkFeedbackDatagram, now: Instant) {
        self.fec.lock().on_feedback(fb, now);
    }

    pub fn on_local_path_sample(&self, loss_rate: f64, queueing_congested: bool, now: Instant) {
        self.fec.lock().on_local_path_sample(loss_rate, queueing_congested, now);
    }

    pub fn fec_overhead_ratio(&self) -> f64 {
        self.fec.lock().overhead_ratio()
    }

    pub fn choose_parity_m(&self, k: usize, total_blocks: usize, interleave_depth: usize, is_keyframe: bool) -> usize {
        self.fec
            .lock()
            .choose_parity_m(k, total_blocks, interleave_depth, is_keyframe)
    }

    pub fn next_tx_seq(&self) -> u32 {
        self.tx_seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    pub fn enqueue_video(&self, pkt: ScheduledDatagram, evict_old_gop: bool, now: Instant) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut sched = self.sched.lock();
        if evict_old_gop {
            sched.evict_older_gop(pkt.gop_id);
        }
        let ok = sched.push_video(pkt, now);
        if !ok {
            self.overflow_events.fetch_add(1, Ordering::Relaxed);
        }
        let age = sched.queue_age(now);
        self.queue_age_ms
            .store(age.as_millis().min(u32::MAX as u128) as u32, Ordering::Relaxed);
        drop(sched);
        self.notify.notify_one();
    }

    pub fn enqueue_repair(
        &self,
        frame_id: u32,
        gop_id: u32,
        keyframe: bool,
        deadline: Instant,
        bytes: Bytes,
        now: Instant,
    ) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut sched = self.sched.lock();
        sched.push_repair(
            ScheduledDatagram {
                frame_id,
                gop_id,
                keyframe,
                parity: false,
                enqueued: now,
                deadline,
                bytes,
            },
            now,
        );
        drop(sched);
        self.notify.notify_one();
    }

    async fn drive_sender(self: Arc<Self>, conn: Connection) {
        let mut wait_spins = 0u8;
        let mut batch: Vec<ScheduledDatagram> = Vec::with_capacity(96);
        loop {
            if self.closed.load(Ordering::Acquire) || conn.close_reason().is_some() {
                break;
            }
            let notified = self.notify.notified();
            let now = Instant::now();
            let metrics = conn.congestion_state().metrics();
            let cap = video_quinn_buffer_cap(metrics.congestion_window, metrics.pacing_rate);
            let queued_in_quinn = QUINN_DATAGRAM_SEND_BUF.saturating_sub(conn.datagram_send_buffer_space());
            let avail_bytes = cap.saturating_sub(queued_in_quinn);

            batch.clear();
            let waiting_for_space = {
                let mut sched = self.sched.lock();
                if sched.is_empty() {
                    self.queue_age_ms.store(0, Ordering::Relaxed);
                    false
                } else if avail_bytes < MAX_VIDEO_DATAGRAM {
                    let age = sched.queue_age(now);
                    self.queue_age_ms
                        .store(age.as_millis().min(u32::MAX as u128) as u32, Ordering::Relaxed);
                    true
                } else {
                    sched.pop_batch(now, avail_bytes, 96, &mut batch);
                    let age = sched.queue_age(now);
                    self.queue_age_ms
                        .store(age.as_millis().min(u32::MAX as u128) as u32, Ordering::Relaxed);
                    !sched.is_empty() && batch.len() < 96
                }
            };

            let mut sent_any = false;
            let max_dgram = conn.max_datagram_size();
            for pkt in batch.drain(..) {
                if max_dgram.is_some_and(|max| pkt.bytes.len() > max) {
                    continue;
                }
                let seq = self.next_tx_seq();
                let wire = VideoSymbolDatagram::stamp_tx_seq(pkt.bytes, seq);
                if conn.send_datagram(wire).is_err() {
                    if conn.close_reason().is_some() {
                        self.queue_age_ms.store(0, Ordering::Relaxed);
                        return;
                    }
                    continue;
                }
                sent_any = true;
            }

            if waiting_for_space {
                if sent_any || wait_spins < 4 {
                    wait_spins = if sent_any { 0 } else { wait_spins + 1 };
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            } else if sent_any {
                wait_spins = 0;
                tokio::task::yield_now().await;
            } else {
                wait_spins = 0;
                // Idle: wait until new packets arrive or periodic expiry cleanup.
                let _ = tokio::time::timeout(Duration::from_millis(20), notified).await;
            }
        }
        self.queue_age_ms.store(0, Ordering::Relaxed);
    }
}

struct RelayBlock {
    header: VideoSymbolHeader,
    k: usize,
    sym_len: usize,
    /// Full wire datagrams (`48B header + sym_len`) for each received/recovered source symbol.
    sources: Vec<Option<Bytes>>,
    /// Zero-copy parity payloads `(parity_idx, payload)` received from the uplink streamer.
    parities: Vec<(usize, Bytes)>,
    /// Lazily generated downlink parity wire templates (`48B header + sym_len`), shared across viewers.
    dl_parities: Vec<Bytes>,
    /// Cached per-viewer planned downlink parity count `(viewer_id, m)` chosen once per block
    /// so cut-through source symbols carry each viewer's true `m_announced`.
    planned_dl_m: Vec<(u32, u8)>,
    received_sources: usize,
    completed: bool,
    completed_at: Option<Instant>,
    dl_parity_emitted: bool,
    first_seen: Instant,
    last_symbol_at: Instant,
    first_tx_seq: u32,
    last_tx_seq: u32,
    highest_sym: usize,
    uplink_nacked_mask: u32,
    uplink_retry_count: u8,
    last_uplink_nack_at: Option<Instant>,
}

impl RelayBlock {
    fn new(header: VideoSymbolHeader, sym_len: usize, now: Instant) -> Self {
        let k = header.k as usize;
        Self {
            header,
            k,
            sym_len,
            sources: vec![None; k],
            parities: Vec::new(),
            dl_parities: Vec::new(),
            planned_dl_m: Vec::new(),
            received_sources: 0,
            completed: false,
            completed_at: None,
            dl_parity_emitted: false,
            first_seen: now,
            last_symbol_at: now,
            first_tx_seq: header.tx_seq,
            last_tx_seq: header.tx_seq,
            highest_sym: 0,
            uplink_nacked_mask: 0,
            uplink_retry_count: 0,
            last_uplink_nack_at: None,
        }
    }

    fn planned_m_for_viewer(
        &mut self,
        viewer: &ViewerVideoHandle,
        fec_enabled: bool,
        total_blocks: usize,
        interleave_depth: usize,
    ) -> u8 {
        if !fec_enabled {
            return 0;
        }
        if let Some(&(_, m)) = self.planned_dl_m.iter().find(|&&(vid, _)| vid == viewer.viewer_id) {
            return m;
        }
        let m = viewer
            .choose_parity_m(self.k, total_blocks, interleave_depth, self.header.keyframe)
            .min(MAX_PARITY_SYMBOLS) as u8;
        self.planned_dl_m.push((viewer.viewer_id, m));
        m
    }

    #[inline]
    fn is_unrecoverable_by_fec(&self) -> bool {
        let m_ann = self.header.m as usize;
        if m_ann == 0 {
            return false;
        }
        let remaining_unseen = (self.k + m_ann).saturating_sub(self.highest_sym + 1);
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

    fn ensure_dl_parities(&mut self, needed: usize, streamer_id: u32) {
        if needed <= self.dl_parities.len() || !self.completed {
            return;
        }
        let target = needed.min(MAX_PARITY_SYMBOLS);
        let mut src_slices: [&[u8]; MAX_SOURCE_SYMBOLS] = [&[]; MAX_SOURCE_SYMBOLS];
        let mut count = 0usize;
        for opt in &self.sources {
            let Some(b) = opt.as_ref() else {
                return;
            };
            if count >= MAX_SOURCE_SYMBOLS {
                return;
            }
            src_slices[count] = &b[VIDEO_SYMBOL_HEADER_LEN..];
            count += 1;
        }
        if count != self.k {
            return;
        }
        let wire_len = VIDEO_SYMBOL_HEADER_LEN + self.sym_len;
        let mut hdr = self.header;
        hdr.streamer_id = streamer_id;
        hdr.m = target as u8;
        hdr.parity = true;
        hdr.repair = false;
        hdr.tx_seq = 0;
        let mut hdr_bytes = hdr.encode();

        let start_idx = self.dl_parities.len();
        self.dl_parities.reserve(target - start_idx);
        for p_idx in start_idx..target {
            hdr_bytes[36] = (self.k + p_idx) as u8;
            let mut buf = BytesMut::with_capacity(wire_len);
            buf.extend_from_slice(&hdr_bytes);
            buf.resize(wire_len, 0);
            if encode_parity_symbol(&src_slices[..self.k], p_idx, &mut buf[VIDEO_SYMBOL_HEADER_LEN..]).is_err() {
                return;
            }
            self.dl_parities.push(buf.freeze());
        }
    }
}

#[derive(Clone, Copy)]
struct UplinkNackCtx {
    share_id: u64,
    highest_fid: u32,
    highest_tx_seq: u32,
    has_tx_seq: bool,
    last_tx_gap_seq: u32,
    has_tx_gap: bool,
    ul_rtt: Duration,
    now: Instant,
}

/// Per-streamer hop-by-hop uplink repair cache and loss estimator on the relay.
pub struct RelayShareCache {
    streamer_id: u32,
    share_id: u64,
    fec_enabled: bool,
    highest_gop_id: u32,
    highest_frame_id: u32,
    highest_tx_seq: u32,
    has_tx_seq: bool,
    last_tx_gap_seq: u32,
    has_tx_gap: bool,
    cached_ul_rtt: Duration,
    last_rtt_sample: Instant,
    last_nack_scan: Instant,
    frames: BTreeMap<u32, Vec<Option<RelayBlock>>>,
    loss_estimator: HopLossEstimator,
    fec_recovered: u32,
    fec_unrecovered: u32,
}

impl RelayShareCache {
    pub fn new(streamer_id: u32, share_id: u64, fec_enabled: bool, now: Instant) -> Self {
        Self {
            streamer_id,
            share_id,
            fec_enabled,
            highest_gop_id: 0,
            highest_frame_id: 0,
            highest_tx_seq: 0,
            has_tx_seq: false,
            last_tx_gap_seq: 0,
            has_tx_gap: false,
            cached_ul_rtt: Duration::from_millis(30),
            last_rtt_sample: now - Duration::from_secs(1),
            last_nack_scan: now,
            frames: BTreeMap::new(),
            loss_estimator: HopLossEstimator::new(now),
            fec_recovered: 0,
            fec_unrecovered: 0,
        }
    }

    pub fn reset_if_share_changed(&mut self, share_id: u64, now: Instant) {
        if self.share_id != share_id {
            self.share_id = share_id;
            self.highest_gop_id = 0;
            self.highest_frame_id = 0;
            self.highest_tx_seq = 0;
            self.has_tx_seq = false;
            self.last_tx_gap_seq = 0;
            self.has_tx_gap = false;
            self.frames.clear();
            self.loss_estimator.reset(now);
            self.fec_recovered = 0;
            self.fec_unrecovered = 0;
        }
    }

    #[inline]
    fn ul_rtt(&mut self, streamer_conn: &Connection, now: Instant) -> Duration {
        if now.saturating_duration_since(self.last_rtt_sample) >= Duration::from_millis(50) {
            self.cached_ul_rtt = streamer_conn.stats().path.rtt;
            self.last_rtt_sample = now;
        }
        self.cached_ul_rtt
    }

    /// Emits round-robin interleaved downlink RS parity for a slice of completed
    /// blocks within one 4-block group.
    fn emit_group_dl_parities(
        streamer_id: u32,
        fec_enabled: bool,
        total_blocks: usize,
        interleave_depth: usize,
        group: &mut [Option<RelayBlock>],
        viewers: &[Arc<ViewerVideoHandle>],
        now: Instant,
    ) {
        if !fec_enabled || viewers.is_empty() {
            return;
        }
        // First ensure each completed, un-emitted block in this group has its parities encoded.
        let mut any_ready = false;
        let mut max_par_overall = 0usize;
        for blk in group.iter_mut().flatten() {
            if !blk.completed || blk.dl_parity_emitted {
                continue;
            }
            let mut max_m = 0usize;
            for viewer in viewers {
                if !viewer.decode_codecs.contains(&blk.header.codec) {
                    continue;
                }
                let m = blk.planned_m_for_viewer(viewer, fec_enabled, total_blocks, interleave_depth) as usize;
                max_m = max_m.max(m);
            }
            if max_m > 0 {
                blk.ensure_dl_parities(max_m, streamer_id);
                max_par_overall = max_par_overall.max(max_m);
                any_ready = true;
            } else {
                blk.dl_parity_emitted = true;
            }
        }
        if !any_ready {
            return;
        }

        // Round-robin interleave parity index `p = 0..max_par_overall` across ready blocks
        // so consecutive downlink burst losses spread across independent RS blocks!
        for viewer in viewers {
            for p_idx in 0..max_par_overall {
                for blk in group.iter().flatten() {
                    if !blk.completed || blk.dl_parity_emitted {
                        continue;
                    }
                    if !viewer.decode_codecs.contains(&blk.header.codec) {
                        continue;
                    }
                    let m = blk
                        .planned_dl_m
                        .iter()
                        .find(|&&(vid, _)| vid == viewer.viewer_id)
                        .map_or(0usize, |&(_, m)| m as usize);
                    if p_idx < m
                        && let Some(p_wire) = blk.dl_parities.get(p_idx)
                        && let Ok(stamped) =
                            VideoSymbolDatagram::restamp(p_wire.clone(), streamer_id, m as u8, false, 0)
                    {
                        let dl_ttl = if blk.header.keyframe {
                            Duration::from_millis(320)
                        } else {
                            Duration::from_millis(200)
                        };
                        viewer.enqueue_video(
                            ScheduledDatagram {
                                frame_id: blk.header.frame_id,
                                gop_id: blk.header.gop_id,
                                keyframe: blk.header.keyframe,
                                parity: true,
                                enqueued: now,
                                deadline: now + dl_ttl,
                                bytes: stamped,
                            },
                            false,
                            now,
                        );
                    }
                }
            }
        }

        for blk in group.iter_mut().flatten() {
            if blk.completed {
                blk.dl_parity_emitted = true;
            }
        }
    }

    fn maybe_send_block_uplink_nack(
        ctx: UplinkNackCtx,
        fid: u32,
        b_idx: usize,
        total_blocks: usize,
        highest_group: usize,
        b: &mut RelayBlock,
        streamer_conn: &Connection,
    ) {
        if b.completed {
            return;
        }
        let elapsed = ctx.now.saturating_duration_since(b.first_seen);
        let dl = if b.header.keyframe {
            Duration::from_millis(300)
        } else {
            Duration::from_millis(180)
        };
        let rem = dl.saturating_sub(elapsed);
        let nack_min_margin = ctx.ul_rtt + Duration::from_millis(8);
        if rem <= nack_min_margin {
            return;
        }
        let idle = ctx.now.saturating_duration_since(b.last_symbol_at);
        let seq_advance = if ctx.has_tx_seq {
            ctx.highest_tx_seq.wrapping_sub(b.last_tx_seq) as i32
        } else {
            0
        };
        let interleave_stride = total_blocks.min(4) as i32;
        let m_ann = b.header.m as usize;
        let parity_done = m_ann == 0 || b.highest_sym + 1 >= b.k + m_ann;
        let block_group_finished = fid < ctx.highest_fid || highest_group > (b_idx / 4);
        let unrecoverable = b.is_unrecoverable_by_fec();
        let has_uplink_gap = ctx.has_tx_gap && (ctx.last_tx_gap_seq.wrapping_sub(b.first_tx_seq) as i32) >= 0;

        let candidate_missing = if !has_uplink_gap {
            // No uplink tx_seq gap observed for this block — never fire premature uplink NACKs
            // on clean links (fallback only after 14 ms if a frame finished incomplete).
            if block_group_finished && idle >= Duration::from_millis(14) {
                b.missing_bitmap()
            } else {
                0
            }
        } else if unrecoverable {
            if block_group_finished || parity_done || b.highest_sym + 1 >= b.k {
                b.missing_bitmap()
            } else if b.highest_sym >= 2 {
                b.missing_below_bitmap(b.highest_sym.saturating_sub(1))
            } else {
                0
            }
        } else if m_ann == 0 {
            if block_group_finished && (seq_advance > interleave_stride || idle >= UPLINK_NACK_GRACE) {
                b.missing_bitmap()
            } else if b.highest_sym >= 2 {
                // Internal gap strictly below highest_sym (never request unsent future tail symbols).
                let limit = if idle >= Duration::from_millis(3) {
                    b.highest_sym
                } else {
                    b.highest_sym.saturating_sub(1)
                };
                b.missing_below_bitmap(limit)
            } else {
                0
            }
        } else if (parity_done && (seq_advance > interleave_stride || idle >= UPLINK_NACK_GRACE))
            || (block_group_finished && idle >= Duration::from_millis(4))
        {
            b.missing_bitmap()
        } else {
            0
        };

        if candidate_missing == 0 {
            return;
        }

        let max_retries: u8 = 2;
        let retry_gap = (ctx.ul_rtt + Duration::from_millis(6)).max(Duration::from_millis(12));
        let new_missing = candidate_missing & !b.uplink_nacked_mask;
        let to_send = if new_missing != 0 {
            b.uplink_nacked_mask |= new_missing;
            b.last_uplink_nack_at = Some(ctx.now);
            new_missing
        } else if b.uplink_retry_count < max_retries
            && b.last_uplink_nack_at
                .is_none_or(|prev| ctx.now.saturating_duration_since(prev) >= retry_gap)
        {
            b.uplink_retry_count += 1;
            b.last_uplink_nack_at = Some(ctx.now);
            candidate_missing
        } else {
            0
        };

        if to_send != 0 {
            let nack = NackDatagram {
                keyframe: b.header.keyframe,
                streamer_id: 0,
                share_id: ctx.share_id,
                frame_id: fid,
                block_id: b_idx as u8,
                k: b.k as u8,
                missing_bitmap: to_send,
                remaining_deadline_ms: rem.as_millis().min(u16::MAX as u128) as u16,
            };
            let _ = streamer_conn.send_datagram(nack.encode());
        }
    }

    /// Processes one incoming uplink video symbol datagram from `streamer_id`:
    /// 1. Tracks uplink `tx_seq` for raw loss/burst feedback.
    /// 2. Immediately forwards new source symbols cut-through to subscribed viewers
    ///    with each viewer's true planned downlink `m`.
    /// 3. Locally repairs missing uplink source symbols via RS once `k` symbols arrive,
    ///    forwarding ONLY newly recovered source symbols to viewers.
    /// 4. Generates independent per-viewer downlink RS parity symbols, interleaved
    ///    across 4-block groups once completed.
    pub fn on_uplink_symbol(
        &mut self,
        raw: Bytes,
        hdr: VideoSymbolHeader,
        viewers: &[Arc<ViewerVideoHandle>],
        streamer_conn: &Connection,
        now: Instant,
    ) {
        self.reset_if_share_changed(hdr.share_id, now);
        self.loss_estimator.on_seq(hdr.tx_seq);
        if !self.has_tx_seq {
            self.highest_tx_seq = hdr.tx_seq;
            self.has_tx_seq = true;
        } else {
            let delta = hdr.tx_seq.wrapping_sub(self.highest_tx_seq) as i32;
            if delta > 0 {
                if delta > 1 {
                    self.last_tx_gap_seq = hdr.tx_seq;
                    self.has_tx_gap = true;
                }
                self.highest_tx_seq = hdr.tx_seq;
            }
        }

        // Emit periodic 100 ms uplink loss/burst feedback back to the streamer.
        if let Some((loss_ppm, burst_x100)) = self.loss_estimator.maybe_sample(now, Duration::from_millis(100)) {
            let fb = LinkFeedbackDatagram {
                streamer_id: 0,
                share_id: hdr.share_id,
                raw_loss_ppm: loss_ppm,
                avg_burst_x100: burst_x100,
                fec_recovered: self.fec_recovered,
                fec_unrecovered: self.fec_unrecovered,
            };
            let _ = streamer_conn.send_datagram(fb.encode());
        }

        if hdr.gop_id < self.highest_gop_id {
            return;
        }
        let is_new_gop = hdr.keyframe && hdr.gop_id > self.highest_gop_id;
        if is_new_gop {
            self.highest_gop_id = hdr.gop_id;
            // Drop superseded GOP frames immediately so we never NACK their evicted tails.
            let min_gop = self.highest_gop_id;
            self.frames
                .retain(|_, blks| blks.iter().flatten().any(|b| b.header.gop_id >= min_gop));
        }
        let frame_advanced = hdr.frame_id > self.highest_frame_id;
        if frame_advanced {
            self.highest_frame_id = hdr.frame_id;
            // Flush any completed blocks' pending downlink parity from older frames BEFORE
            // forwarding the new frame's cut-through symbols so parity arrives in order
            // ahead of the next frame (avoiding premature viewer NACKs).
            if self.fec_enabled && !viewers.is_empty() {
                let min_flush_fid = self.highest_frame_id.saturating_sub(6);
                let cur_highest = self.highest_frame_id;
                for (&fid, frame_blocks) in self.frames.range_mut(min_flush_fid..cur_highest) {
                    let tb = frame_blocks.len();
                    let depth = tb.min(4);
                    for group in frame_blocks.chunks_mut(4) {
                        if group.iter().flatten().any(|b| b.completed && !b.dl_parity_emitted) {
                            let _ = fid;
                            Self::emit_group_dl_parities(
                                self.streamer_id,
                                self.fec_enabled,
                                tb,
                                depth,
                                group,
                                viewers,
                                now,
                            );
                        }
                    }
                }
            }
        }

        // Keep frame cache strictly bounded.
        while self.frames.len() >= MAX_RELAY_CACHED_FRAMES && !self.frames.contains_key(&hdr.frame_id) {
            if let Some((&oldest, _)) = self.frames.iter().next() {
                if oldest < hdr.frame_id {
                    if let Some(evicted) = self.frames.remove(&oldest) {
                        for blk in evicted.into_iter().flatten() {
                            if !blk.completed {
                                self.fec_unrecovered = self.fec_unrecovered.saturating_add(1);
                            }
                        }
                    }
                } else {
                    return;
                }
            } else {
                break;
            }
        }

        let total_blocks = hdr.total_blocks as usize;
        let block_idx = hdr.block_id as usize;
        if block_idx >= total_blocks {
            return;
        }
        let sym_len = block_symbol_len(hdr.frame_len as usize, block_idx, total_blocks);
        if raw.len() != VIDEO_SYMBOL_HEADER_LEN + sym_len {
            return;
        }

        let blocks = self
            .frames
            .entry(hdr.frame_id)
            .or_insert_with(|| (0..total_blocks).map(|_| None).collect());
        if blocks.len() != total_blocks {
            return;
        }

        let blk = blocks[block_idx].get_or_insert_with(|| RelayBlock::new(hdr, sym_len, now));
        if blk.k != hdr.k as usize || blk.sym_len != sym_len {
            return;
        }
        blk.last_symbol_at = now;
        if (hdr.tx_seq.wrapping_sub(blk.last_tx_seq) as i32) > 0 {
            blk.last_tx_seq = hdr.tx_seq;
        }
        blk.highest_sym = blk.highest_sym.max(hdr.symbol_id as usize);
        blk.header.m = blk.header.m.max(hdr.m);

        let dl_ttl = if hdr.keyframe {
            Duration::from_millis(320)
        } else {
            Duration::from_millis(200)
        };
        let deadline = now + dl_ttl;
        let interleave_depth = total_blocks.min(4);

        let mut single_forward: Option<(bool, Bytes)> = None;
        let mut extra_forwards: Vec<(bool, Bytes)> = Vec::new();
        if !hdr.parity {
            let sym_id = hdr.symbol_id as usize;
            if sym_id < blk.k && blk.sources[sym_id].is_none() {
                // Restamp uniquely-owned incoming datagram in-place once with the first
                // compatible viewer's planned `m` so fanout across viewers with identical
                // downlink `m` (e.g., S5 3x fanout) hits `restamp`'s zero-copy fast path.
                let first_m = viewers
                    .iter()
                    .find(|v| v.decode_codecs.contains(&hdr.codec))
                    .map_or(0, |v| {
                        blk.planned_m_for_viewer(v, self.fec_enabled, total_blocks, interleave_depth)
                    });
                let prepared = VideoSymbolDatagram::restamp(raw, self.streamer_id, first_m, false, 0)
                    .unwrap_or_else(|_| Bytes::new());
                if !prepared.is_empty() {
                    blk.sources[sym_id] = Some(prepared.clone());
                    blk.received_sources += 1;
                    single_forward = Some((is_new_gop && sym_id == 0 && block_idx == 0, prepared));
                    if blk.received_sources == blk.k {
                        blk.completed = true;
                        blk.completed_at = Some(now);
                        blk.parities.clear();
                    }
                }
            }
        } else if !blk.completed {
            let p_idx = (hdr.symbol_id as usize).saturating_sub(blk.k);
            if p_idx < MAX_PARITY_SYMBOLS && !blk.parities.iter().any(|(i, _)| *i == p_idx) {
                blk.parities.push((p_idx, raw.slice(VIDEO_SYMBOL_HEADER_LEN..)));
            }
        }

        // Local hop-by-hop uplink RS recovery (zero-copy over present sources)!
        if !blk.completed && blk.received_sources + blk.parities.len() >= blk.k {
            let mut src_refs = [None; MAX_SOURCE_SYMBOLS];
            for (j, slot) in blk.sources.iter().enumerate() {
                src_refs[j] = slot.as_deref().map(|b| &b[VIDEO_SYMBOL_HEADER_LEN..]);
            }
            let mut p_refs = [(0usize, &[][..]); MAX_PARITY_SYMBOLS];
            let p_len = blk.parities.len().min(MAX_PARITY_SYMBOLS);
            for (i, (p_idx, buf)) in blk.parities.iter().take(p_len).enumerate() {
                p_refs[i] = (*p_idx, buf.as_ref());
            }
            if let Ok(recovered) = recover_missing_from_slices(&src_refs[..blk.k], &p_refs[..p_len], sym_len) {
                let mut sh = blk.header;
                sh.streamer_id = self.streamer_id;
                sh.parity = false;
                sh.repair = false;
                sh.tx_seq = 0;
                let mut hdr_bytes = sh.encode();
                for (idx, payload) in recovered {
                    hdr_bytes[36] = idx as u8;
                    let mut wire = BytesMut::with_capacity(VIDEO_SYMBOL_HEADER_LEN + payload.len());
                    wire.extend_from_slice(&hdr_bytes);
                    wire.extend_from_slice(&payload);
                    let frozen = wire.freeze();
                    blk.sources[idx] = Some(frozen.clone());
                    if single_forward.is_none() {
                        single_forward = Some((false, frozen));
                    } else {
                        extra_forwards.push((false, frozen));
                    }
                }
                blk.received_sources = blk.k;
                blk.completed = true;
                blk.completed_at = Some(now);
                blk.parities.clear();
                self.fec_recovered = self.fec_recovered.saturating_add(1);
            }
        }

        // Cut-through fanout of new/repaired source symbols to compatible viewers,
        // stamping each viewer's true planned downlink `m` so viewer NACK knows whether
        // downlink RS parity is coming.
        if single_forward.is_some() || !extra_forwards.is_empty() {
            for viewer in viewers {
                if !viewer.decode_codecs.contains(&hdr.codec) {
                    continue;
                }
                let planned_m = blk.planned_m_for_viewer(viewer, self.fec_enabled, total_blocks, interleave_depth);
                for (evict_old, src_raw) in single_forward.iter().chain(extra_forwards.iter()) {
                    if let Ok(stamped) =
                        VideoSymbolDatagram::restamp(src_raw.clone(), self.streamer_id, planned_m, false, 0)
                    {
                        viewer.enqueue_video(
                            ScheduledDatagram {
                                frame_id: hdr.frame_id,
                                gop_id: hdr.gop_id,
                                keyframe: hdr.keyframe,
                                parity: false,
                                enqueued: now,
                                deadline,
                                bytes: stamped,
                            },
                            *evict_old,
                            now,
                        );
                    }
                }
            }
        }

        let current_completed = blk.completed;
        let current_unrecoverable = !blk.completed && blk.is_unrecoverable_by_fec();

        // Independent per-viewer downlink RS parity generation:
        // - Single-block frames emit immediately on completion.
        // - Multi-block frames wait until their 4-block group completes so parity
        //   symbols are emitted round-robin interleaved (or flushed within ~2ms).
        if self.fec_enabled && current_completed && !viewers.is_empty() {
            let g_start = (block_idx / 4) * 4;
            let g_end = (g_start + 4).min(total_blocks);
            let group_ready = blocks[g_start..g_end]
                .iter()
                .all(|slot| slot.as_ref().is_some_and(|b| b.completed));
            if total_blocks == 1 || group_ready || hdr.frame_id < self.highest_frame_id {
                Self::emit_group_dl_parities(
                    self.streamer_id,
                    self.fec_enabled,
                    total_blocks,
                    interleave_depth,
                    &mut blocks[g_start..g_end],
                    viewers,
                    now,
                );
            }
        }

        // Fast-path immediate uplink NACK on the current block if burst already exceeded `m`.
        if self.fec_enabled && current_unrecoverable {
            let ctx = UplinkNackCtx {
                share_id: self.share_id,
                highest_fid: self.highest_frame_id,
                highest_tx_seq: self.highest_tx_seq,
                has_tx_seq: self.has_tx_seq,
                last_tx_gap_seq: self.last_tx_gap_seq,
                has_tx_gap: self.has_tx_gap,
                ul_rtt: self.ul_rtt(streamer_conn, now),
                now,
            };
            if let Some(frame_blocks) = self.frames.get_mut(&hdr.frame_id) {
                let tb = frame_blocks.len();
                let highest_group = frame_blocks
                    .iter()
                    .enumerate()
                    .rev()
                    .find_map(|(i, s)| s.as_ref().map(|_| i / 4))
                    .unwrap_or(0);
                if let Some(Some(b)) = frame_blocks.get_mut(block_idx) {
                    Self::maybe_send_block_uplink_nack(
                        ctx,
                        hdr.frame_id,
                        block_idx,
                        tb,
                        highest_group,
                        b,
                        streamer_conn,
                    );
                }
            }
        }

        // Periodic (every >= 3 ms) or frame-boundary scan:
        // 1. Flush any completed blocks whose sibling in a 4-block group is delayed (>= 2 ms or older frame).
        // 2. Emit selective uplink NACKs / retries for incomplete recent frames.
        if self.fec_enabled
            && (frame_advanced || now.saturating_duration_since(self.last_nack_scan) >= Duration::from_millis(3))
        {
            self.last_nack_scan = now;
            let ctx = UplinkNackCtx {
                share_id: self.share_id,
                highest_fid: self.highest_frame_id,
                highest_tx_seq: self.highest_tx_seq,
                has_tx_seq: self.has_tx_seq,
                last_tx_gap_seq: self.last_tx_gap_seq,
                has_tx_gap: self.has_tx_gap,
                ul_rtt: self.ul_rtt(streamer_conn, now),
                now,
            };
            let min_scan_fid = ctx.highest_fid.saturating_sub(6);

            for (&fid, frame_blocks) in self.frames.range_mut(min_scan_fid..) {
                let tb = frame_blocks.len();
                let depth = tb.min(4);
                let highest_group = frame_blocks
                    .iter()
                    .enumerate()
                    .rev()
                    .find_map(|(i, s)| s.as_ref().map(|_| i / 4))
                    .unwrap_or(0);
                // Flush pending completed blocks' downlink parity interleaved if older frame or >= 2ms old.
                for group in frame_blocks.chunks_mut(4) {
                    let should_flush = group.iter().flatten().any(|b| {
                        b.completed
                            && !b.dl_parity_emitted
                            && (fid < ctx.highest_fid
                                || b.completed_at
                                    .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_millis(2)))
                    });
                    if should_flush {
                        Self::emit_group_dl_parities(
                            self.streamer_id,
                            self.fec_enabled,
                            tb,
                            depth,
                            group,
                            viewers,
                            now,
                        );
                    }
                }
                for (b_idx, slot) in frame_blocks.iter_mut().enumerate() {
                    let Some(b) = slot.as_mut() else {
                        continue;
                    };
                    if b.completed {
                        continue;
                    }
                    Self::maybe_send_block_uplink_nack(ctx, fid, b_idx, tb, highest_group, b, streamer_conn);
                }
            }
        }
    }

    /// Serves a viewer's selective NACK from the relay's block cache, forwarding
    /// any still-missing symbols upstream to the streamer if enough deadline remains.
    pub fn on_viewer_nack(
        &mut self,
        nack: &NackDatagram,
        viewer: &ViewerVideoHandle,
        streamer_conn: &Connection,
        now: Instant,
    ) {
        if nack.share_id != self.share_id || nack.remaining_deadline_ms < 12 {
            return;
        }
        let ul_rtt = self.ul_rtt(streamer_conn, now);
        let Some(frame_blocks) = self.frames.get_mut(&nack.frame_id) else {
            return;
        };
        let Some(Some(blk)) = frame_blocks.get_mut(nack.block_id as usize) else {
            return;
        };
        if blk.header.gop_id < self.highest_gop_id {
            return;
        }
        let deadline = now + Duration::from_millis(u64::from(nack.remaining_deadline_ms));
        let mut missing_on_relay = 0u32;
        let frame_past_head = nack.frame_id < self.highest_frame_id;
        let blk_idle_past_tail = now.saturating_duration_since(blk.last_symbol_at) >= Duration::from_millis(24);
        let ul_m = blk.header.m as usize;
        let ul_parity_done = ul_m == 0 || blk.highest_sym + 1 >= blk.k + ul_m;
        let ul_rs_in_flight =
            ul_m > 0 && !blk.is_unrecoverable_by_fec() && !ul_parity_done && !frame_past_head && !blk_idle_past_tail;
        for idx in 0..blk.k.min(32) {
            if ((nack.missing_bitmap >> idx) & 1) == 0 {
                continue;
            }
            if let Some(src_raw) = &blk.sources[idx] {
                if let Ok(stamped) = VideoSymbolDatagram::restamp(src_raw.clone(), self.streamer_id, 0, true, 0) {
                    viewer.enqueue_repair(
                        nack.frame_id,
                        blk.header.gop_id,
                        blk.header.keyframe,
                        deadline,
                        stamped,
                        now,
                    );
                }
            } else if !ul_rs_in_flight && (frame_past_head || idx < blk.highest_sym || blk_idle_past_tail) {
                // Only forward upstream if uplink RS parity is not already in flight to repair
                // this block locally and the requested symbol has already passed on the uplink.
                missing_on_relay |= 1u32 << idx;
            }
        }
        if missing_on_relay != 0 {
            let ul_rtt_ms = ul_rtt.as_millis() as u16;
            let retry_gap = (ul_rtt + Duration::from_millis(6)).max(Duration::from_millis(12));
            let new_missing = missing_on_relay & !blk.uplink_nacked_mask;
            let can_retry = blk.uplink_retry_count < 2
                && blk
                    .last_uplink_nack_at
                    .is_none_or(|prev| now.saturating_duration_since(prev) >= retry_gap);
            if (new_missing != 0 || can_retry) && nack.remaining_deadline_ms > ul_rtt_ms.saturating_add(12) {
                let to_send = if new_missing != 0 {
                    blk.uplink_nacked_mask |= new_missing;
                    new_missing
                } else {
                    blk.uplink_retry_count += 1;
                    missing_on_relay
                };
                blk.last_uplink_nack_at = Some(now);
                let upstream = NackDatagram {
                    keyframe: blk.header.keyframe,
                    streamer_id: 0,
                    share_id: self.share_id,
                    frame_id: nack.frame_id,
                    block_id: nack.block_id,
                    k: blk.k as u8,
                    missing_bitmap: to_send,
                    remaining_deadline_ms: nack.remaining_deadline_ms.saturating_sub(ul_rtt_ms / 2),
                };
                let _ = streamer_conn.send_datagram(upstream.encode());
            }
        }
    }
}
