//! Protocol v4 cut-through QUIC DATAGRAM video router, hop-by-hop GF(2^8) RS
//! local repair, independent per-viewer adaptive FEC, and unified deadline-aware
//! downlink scheduler.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use loopcast_proto::VideoCodec;
use loopcast_proto::fec::{MAX_PARITY_SYMBOLS, encode_parity_block, recover_missing_sources};
use loopcast_proto::scheduler::{
    HopFecState, QUINN_DATAGRAM_SEND_BUF, ScheduledDatagram, VideoSendScheduler, video_quinn_buffer_cap,
};
use loopcast_proto::video_dgram::{
    HopLossEstimator, LinkFeedbackDatagram, NackDatagram, VIDEO_SYMBOL_HEADER_LEN, VideoSymbolDatagram,
    VideoSymbolHeader, block_symbol_len,
};
use parking_lot::Mutex;
use quinn::Connection;
use tokio::sync::Notify;

/// Hard per-viewer queued video bytes cap inside the application scheduler (~1.5 MiB).
const MAX_VIEWER_SCHED_BYTES: usize = 1_536 * 1024;

/// Bounded per-share block cache for hop-by-hop uplink RS repair and viewer NACK serving.
const MAX_RELAY_CACHED_FRAMES: usize = 24;

/// Short reorder grace before the relay requests an upstream NACK from the streamer.
const UPLINK_NACK_GRACE: Duration = Duration::from_millis(6);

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
        loop {
            if self.closed.load(Ordering::Acquire) || conn.close_reason().is_some() {
                break;
            }
            let notified = self.notify.notified();
            let now = Instant::now();
            let metrics = conn.congestion_state().metrics();
            let cap = video_quinn_buffer_cap(metrics.congestion_window, metrics.pacing_rate);
            let mut queued_in_quinn = QUINN_DATAGRAM_SEND_BUF.saturating_sub(conn.datagram_send_buffer_space());

            let mut sent_any = false;
            let mut waiting_for_space = false;
            let mut burst_count = 0usize;

            while burst_count < 256 {
                let pkt = {
                    let mut sched = self.sched.lock();
                    if sched.is_empty() {
                        self.queue_age_ms.store(0, Ordering::Relaxed);
                        None
                    } else if queued_in_quinn + 1156 > cap {
                        let age = sched.queue_age(now);
                        self.queue_age_ms
                            .store(age.as_millis().min(u32::MAX as u128) as u32, Ordering::Relaxed);
                        waiting_for_space = true;
                        None
                    } else {
                        let p = sched.pop_next(now);
                        let age = sched.queue_age(now);
                        self.queue_age_ms
                            .store(age.as_millis().min(u32::MAX as u128) as u32, Ordering::Relaxed);
                        p
                    }
                };
                let Some(pkt) = pkt else {
                    break;
                };
                let len = pkt.bytes.len();
                let seq = self.next_tx_seq();
                let wire = VideoSymbolDatagram::stamp_tx_seq(pkt.bytes, seq);
                if conn.send_datagram(wire).is_err() {
                    if conn.close_reason().is_some() {
                        return;
                    }
                    waiting_for_space = true;
                    break;
                }
                queued_in_quinn += len;
                sent_any = true;
                burst_count += 1;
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
    /// Raw parity payloads `(parity_idx, payload)` received from the uplink streamer.
    parities: Vec<(usize, Vec<u8>)>,
    /// Lazily generated downlink parity wire templates (`48B header + sym_len`), shared across viewers.
    dl_parities: Vec<Bytes>,
    received_sources: usize,
    completed: bool,
    dl_parity_emitted: bool,
    first_seen: Instant,
    last_symbol_at: Instant,
    highest_sym: usize,
    uplink_nacked: bool,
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
            received_sources: 0,
            completed: false,
            dl_parity_emitted: false,
            first_seen: now,
            last_symbol_at: now,
            highest_sym: 0,
            uplink_nacked: false,
        }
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

    fn ensure_dl_parities(&mut self, needed: usize, streamer_id: u32) {
        if needed <= self.dl_parities.len() || !self.completed {
            return;
        }
        let target = needed.min(MAX_PARITY_SYMBOLS);
        let src_slices: Vec<&[u8]> = self
            .sources
            .iter()
            .filter_map(|opt| opt.as_ref().map(|b| &b[VIDEO_SYMBOL_HEADER_LEN..]))
            .collect();
        if src_slices.len() != self.k {
            return;
        }
        let Ok(parities) = encode_parity_block(&src_slices, target, self.sym_len) else {
            return;
        };
        self.dl_parities.clear();
        for (p_idx, payload) in parities.into_iter().enumerate() {
            let mut hdr = self.header;
            hdr.streamer_id = streamer_id;
            hdr.symbol_id = (self.k + p_idx) as u8;
            hdr.parity = true;
            hdr.repair = false;
            let mut buf = BytesMut::with_capacity(VIDEO_SYMBOL_HEADER_LEN + payload.len());
            buf.extend_from_slice(&hdr.encode());
            buf.extend_from_slice(&payload);
            self.dl_parities.push(buf.freeze());
        }
    }
}

/// Per-streamer hop-by-hop uplink repair cache and loss estimator on the relay.
pub struct RelayShareCache {
    streamer_id: u32,
    share_id: u64,
    fec_enabled: bool,
    highest_gop_id: u32,
    highest_frame_id: u32,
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
            self.frames.clear();
            self.loss_estimator.reset(now);
            self.fec_recovered = 0;
            self.fec_unrecovered = 0;
        }
    }

    /// Processes one incoming uplink video symbol datagram from `streamer_id`:
    /// 1. Tracks uplink `tx_seq` for raw loss/burst feedback.
    /// 2. Immediately forwards new source symbols cut-through to subscribed viewers.
    /// 3. Locally repairs missing uplink source symbols via RS once `k` symbols arrive,
    ///    forwarding ONLY newly recovered source symbols to viewers.
    /// 4. Generates independent per-viewer downlink RS parity symbols once a block completes.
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
        }
        if hdr.frame_id > self.highest_frame_id {
            self.highest_frame_id = hdr.frame_id;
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
        blk.highest_sym = blk.highest_sym.max(hdr.symbol_id as usize);

        let dl_ttl = if hdr.keyframe {
            Duration::from_millis(320)
        } else {
            Duration::from_millis(200)
        };
        let deadline = now + dl_ttl;
        let interleave_depth = total_blocks.min(4);

        let mut forward_sources: Vec<(bool, Bytes)> = Vec::new();
        if !hdr.parity {
            let sym_id = hdr.symbol_id as usize;
            if sym_id < blk.k && blk.sources[sym_id].is_none() {
                blk.sources[sym_id] = Some(raw.clone());
                blk.received_sources += 1;
                forward_sources.push((is_new_gop && sym_id == 0 && block_idx == 0, raw));
                if blk.received_sources == blk.k {
                    blk.completed = true;
                    blk.parities.clear();
                }
            }
        } else if !blk.completed {
            let p_idx = (hdr.symbol_id as usize).saturating_sub(blk.k);
            if p_idx < MAX_PARITY_SYMBOLS && !blk.parities.iter().any(|(i, _)| *i == p_idx) {
                blk.parities.push((p_idx, raw[VIDEO_SYMBOL_HEADER_LEN..].to_vec()));
            }
        }

        // Local hop-by-hop uplink RS recovery!
        if !blk.completed && blk.received_sources + blk.parities.len() >= blk.k {
            let mut src_opts: Vec<Option<Vec<u8>>> = blk
                .sources
                .iter()
                .map(|opt| opt.as_ref().map(|b| b[VIDEO_SYMBOL_HEADER_LEN..].to_vec()))
                .collect();
            let p_refs: Vec<(usize, &[u8])> = blk.parities.iter().map(|(i, p)| (*i, p.as_slice())).collect();
            if let Ok(recovered_indices) = recover_missing_sources(&mut src_opts, &p_refs, sym_len) {
                for idx in recovered_indices {
                    if let Some(payload) = src_opts[idx].take() {
                        let mut sh = blk.header;
                        sh.streamer_id = self.streamer_id;
                        sh.symbol_id = idx as u8;
                        sh.parity = false;
                        sh.repair = false;
                        let mut wire = BytesMut::with_capacity(VIDEO_SYMBOL_HEADER_LEN + payload.len());
                        wire.extend_from_slice(&sh.encode());
                        wire.extend_from_slice(&payload);
                        let frozen = wire.freeze();
                        blk.sources[idx] = Some(frozen.clone());
                        forward_sources.push((false, frozen));
                    }
                }
                blk.received_sources = blk.k;
                blk.completed = true;
                blk.parities.clear();
                self.fec_recovered = self.fec_recovered.saturating_add(1);
            }
        }

        // Cut-through fanout of new/repaired source symbols to compatible viewers.
        if !forward_sources.is_empty() {
            for viewer in viewers {
                if !viewer.decode_codecs.contains(&hdr.codec) {
                    continue;
                }
                for (evict_old, src_raw) in &forward_sources {
                    if let Ok(stamped) = VideoSymbolDatagram::restamp(src_raw.clone(), self.streamer_id, 0, false, 0) {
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

        // Independent per-viewer downlink RS parity generation once block is complete.
        if self.fec_enabled && blk.completed && !blk.dl_parity_emitted && !viewers.is_empty() {
            blk.dl_parity_emitted = true;
            let mut per_viewer_m: Vec<(usize, &Arc<ViewerVideoHandle>)> = Vec::with_capacity(viewers.len());
            let mut max_m = 0usize;
            for viewer in viewers {
                if !viewer.decode_codecs.contains(&hdr.codec) {
                    continue;
                }
                let m = viewer.choose_parity_m(blk.k, total_blocks, interleave_depth, hdr.keyframe);
                if m > 0 {
                    max_m = max_m.max(m);
                    per_viewer_m.push((m, viewer));
                }
            }
            if max_m > 0 {
                blk.ensure_dl_parities(max_m, self.streamer_id);
                for (m, viewer) in per_viewer_m {
                    for p_wire in blk.dl_parities.iter().take(m) {
                        if let Ok(stamped) =
                            VideoSymbolDatagram::restamp(p_wire.clone(), self.streamer_id, m as u8, false, 0)
                        {
                            viewer.enqueue_video(
                                ScheduledDatagram {
                                    frame_id: hdr.frame_id,
                                    gop_id: hdr.gop_id,
                                    keyframe: hdr.keyframe,
                                    parity: true,
                                    enqueued: now,
                                    deadline,
                                    bytes: stamped,
                                },
                                false,
                                now,
                            );
                        }
                    }
                }
            }
        }

        // Opportunistic uplink NACK: if any recent frame still has incomplete
        // blocks past reorder grace after a newer frame started (or after parity
        // finished arriving), request missing source symbols from streamer once.
        if self.fec_enabled {
            let ul_rtt = streamer_conn.stats().path.rtt;
            let nack_min_margin = ul_rtt + Duration::from_millis(16);
            let highest_fid = self.highest_frame_id;
            for (&fid, frame_blocks) in &mut self.frames {
                for (b_idx, slot) in frame_blocks.iter_mut().enumerate() {
                    let Some(b) = slot.as_mut() else {
                        continue;
                    };
                    if b.completed || b.uplink_nacked {
                        continue;
                    }
                    let elapsed = now.saturating_duration_since(b.first_seen);
                    let idle = now.saturating_duration_since(b.last_symbol_at);
                    let dl = if b.header.keyframe {
                        Duration::from_millis(300)
                    } else {
                        Duration::from_millis(180)
                    };
                    let rem = dl.saturating_sub(elapsed);
                    let parity_done = b.header.m == 0 || b.highest_sym + 1 >= b.k + b.header.m as usize;
                    let ready = (fid < highest_fid && idle >= UPLINK_NACK_GRACE)
                        || (parity_done && idle >= Duration::from_millis(10));
                    if ready && rem > nack_min_margin {
                        let missing = b.missing_bitmap();
                        if missing != 0 {
                            b.uplink_nacked = true;
                            let nack = NackDatagram {
                                keyframe: b.header.keyframe,
                                streamer_id: 0,
                                share_id: self.share_id,
                                frame_id: fid,
                                block_id: b_idx as u8,
                                k: b.k as u8,
                                missing_bitmap: missing,
                                remaining_deadline_ms: rem.as_millis().min(u16::MAX as u128) as u16,
                            };
                            let _ = streamer_conn.send_datagram(nack.encode());
                        }
                    }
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
        if nack.share_id != self.share_id || nack.remaining_deadline_ms < 15 {
            return;
        }
        let Some(frame_blocks) = self.frames.get_mut(&nack.frame_id) else {
            return;
        };
        let Some(Some(blk)) = frame_blocks.get_mut(nack.block_id as usize) else {
            return;
        };
        let deadline = now + Duration::from_millis(u64::from(nack.remaining_deadline_ms));
        let mut missing_on_relay = 0u32;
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
            } else {
                missing_on_relay |= 1u32 << idx;
            }
        }
        if missing_on_relay != 0 && !blk.uplink_nacked {
            let ul_rtt_ms = streamer_conn.stats().path.rtt.as_millis() as u16;
            if nack.remaining_deadline_ms > ul_rtt_ms.saturating_add(20) {
                blk.uplink_nacked = true;
                let upstream = NackDatagram {
                    keyframe: blk.header.keyframe,
                    streamer_id: 0,
                    share_id: self.share_id,
                    frame_id: nack.frame_id,
                    block_id: nack.block_id,
                    k: blk.k as u8,
                    missing_bitmap: missing_on_relay,
                    remaining_deadline_ms: nack.remaining_deadline_ms.saturating_sub(ul_rtt_ms / 2),
                };
                let _ = streamer_conn.send_datagram(upstream.encode());
            }
        }
    }
}
