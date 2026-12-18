//! Zero-transcode QUIC room router and video GOP fan-out server.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use log::{debug, info};
use loopcast_proto::link::{Budget, Counters, LinkSample};
use loopcast_proto::{
    AudioDatagram, AudioKind, ClientMsg, GOP_HEADER_LEN, GOP_RESET_CODE, GopHeader, MAX_CONTROL_FRAME,
    PRIORITY_CONTROL, PRIORITY_VIDEO_ACTIVE, PRIORITY_VIDEO_DRAINING, PROTOCOL_VERSION, PeerSnapshot, ServerMsg,
    UNSUBSCRIBED_RESET_CODE, VIDEO_FRAME_HEADER_LEN, VideoCodec, VideoFrameHeader, decode_control, encode_control,
    negotiate_video_codec,
};
use parking_lot::{Mutex, RwLock};
use quinn::{Connection, Endpoint, RecvStream, SendStream, VarInt};
use tokio::sync::mpsc;

use crate::health::HealthServer;
use crate::tls::{bind_server_endpoint, build_server_config, load_or_generate_identity};

/// Bounded per-viewer cut-through chunk queue depth.
const VIEWER_CHUNK_QUEUE: usize = 256;
/// Maximum raw chunk size read per cut-through forward iteration.
const CUT_THROUGH_CHUNK_SIZE: usize = 64 * 1024;
/// Hard per-viewer in-queue byte bound (shared ref-counted `Bytes` across viewers).
const MAX_VIEWER_QUEUED_BYTES: usize = 2 * 1024 * 1024;
const MIN_QUEUE_AGE: Duration = Duration::from_millis(160);
const MAX_QUEUE_AGE: Duration = Duration::from_millis(280);
const WRITE_TIMEOUT: Duration = Duration::from_millis(400);
const MAX_WRITE_BATCH: usize = 16;
/// Minimum unsent Quinn send-buffer backlog before hidden-bufferbloat detection
/// triggers (`cwnd.max(128 KiB)` absorbs healthy IDR/P-frame bursts while still
/// catching slow/stalled 1–3 Mbps links well below multi-second bufferbloat).
const MIN_QUINN_BACKLOG_BYTES: u64 = 128 * 1024;
/// Initial grace window at the start of every GOP so normal 6.5x IDR frame
/// serialization never feeds false stalls into `LinkSample` or kills a GOP mid-IDR.
const IDR_BURST_GRACE: Duration = Duration::from_millis(400);
/// Require sustained hidden Quinn send-buffer excess before resetting a GOP so
/// brief bursts never trigger false resets on healthy links.
const SUSTAINED_BACKLOG_RESET_HOLD: Duration = Duration::from_millis(200);
/// Maximum outgoing GOP queue age eligible for graceful finish on scheduled GOP handover.
const GRACEFUL_HANDOVER_MAX_AGE: Duration = Duration::from_millis(40);
/// Bounded grace window for a superseded healthy GOP to flush its tail and send clean FIN.
const DRAIN_GRACE: Duration = Duration::from_millis(40);

struct QueuedChunk {
    enqueued: Instant,
    bytes: Bytes,
}

#[derive(Default)]
struct ViewerQueueTelemetry {
    /// Latest combined `rx` + unsent Quinn send-buffer queueing delay in ms.
    queue_age_ms: AtomicU32,
    /// Bytes currently buffered in this viewer's cut-through `mpsc` queue.
    queued_bytes: AtomicUsize,
}

impl ViewerQueueTelemetry {
    fn set_age(&self, age: Duration) {
        self.queue_age_ms
            .store(age.as_millis().min(u32::MAX as u128) as u32, Ordering::Relaxed);
    }

    fn age(&self) -> Duration {
        Duration::from_millis(u64::from(self.queue_age_ms.load(Ordering::Relaxed)))
    }
}

fn viewer_queue_age_limit(rtt: Duration) -> Duration {
    (rtt.saturating_mul(4) + Duration::from_millis(80)).clamp(MIN_QUEUE_AGE, MAX_QUEUE_AGE)
}

fn estimate_quinn_backlog_delay(
    buffered_bytes: u64,
    cwnd: u64,
    pacing_bps: Option<u64>,
    observed_tx_bps: f64,
    rtt: Duration,
) -> Duration {
    if buffered_bytes == 0 {
        return Duration::ZERO;
    }
    let window_bps = cwnd as f64 * 8.0 / rtt.as_secs_f64().max(0.005);
    let rate_bps = pacing_bps
        .filter(|&p| p > 0)
        .map_or(window_bps, |p| (p as f64).max(window_bps))
        .max(observed_tx_bps)
        .max(100_000.0);
    Duration::from_secs_f64((buffered_bytes as f64 * 8.0) / rate_bps)
}

/// Zero-buffer streaming validator that verifies `VideoFrameHeader` boundaries
/// and `MAX_VIDEO_FRAME` limits across arbitrary cut-through QUIC chunks without
/// copying or delaying payload bytes.
#[derive(Default)]
struct FrameBoundaryValidator {
    hdr_buf: [u8; VIDEO_FRAME_HEADER_LEN],
    hdr_len: usize,
    remaining_payload: usize,
}

impl FrameBoundaryValidator {
    fn feed(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            if self.remaining_payload > 0 {
                let take = data.len().min(self.remaining_payload);
                self.remaining_payload -= take;
                data = &data[take..];
                continue;
            }
            let need = VIDEO_FRAME_HEADER_LEN - self.hdr_len;
            let take = data.len().min(need);
            self.hdr_buf[self.hdr_len..self.hdr_len + take].copy_from_slice(&data[..take]);
            self.hdr_len += take;
            data = &data[take..];
            if self.hdr_len == VIDEO_FRAME_HEADER_LEN {
                let hdr = VideoFrameHeader::decode(&self.hdr_buf)?;
                self.hdr_len = 0;
                self.remaining_payload = hdr.payload_len as usize;
            }
        }
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        ensure!(
            self.hdr_len == 0 && self.remaining_payload == 0,
            "truncated video frame at stream EOF (hdr={}, remaining={})",
            self.hdr_len,
            self.remaining_payload
        );
        Ok(())
    }
}

/// Per-step saturating leaky-bucket estimator of unsent video bytes buffered
/// inside Quinn's stream send window. Clamping at zero each step prevents both
/// cumulative framing drift on 60+ Mbps links and stored negative-credit masking
/// on slow/stalled links.
struct VideoBacklogTracker {
    prev_udp_tx: u64,
    prev_lost_bytes: u64,
    prev_audio_bytes: u64,
    estimated_buffered: u64,
    total_net_video_tx: u64,
}

impl VideoBacklogTracker {
    fn new(udp_tx: u64, lost_bytes: u64, audio_bytes: u64) -> Self {
        Self {
            prev_udp_tx: udp_tx,
            prev_lost_bytes: lost_bytes,
            prev_audio_bytes: audio_bytes,
            estimated_buffered: 0,
            total_net_video_tx: 0,
        }
    }

    fn record_write(&mut self, bytes: u64) {
        self.estimated_buffered = self.estimated_buffered.saturating_add(bytes);
    }

    fn sample(&mut self, udp_tx: u64, lost_bytes: u64, audio_bytes: u64) -> (u64, u64) {
        let step_udp_tx = udp_tx.saturating_sub(self.prev_udp_tx);
        let step_lost = lost_bytes.saturating_sub(self.prev_lost_bytes);
        let step_audio = audio_bytes.saturating_sub(self.prev_audio_bytes);
        self.prev_udp_tx = udp_tx;
        self.prev_lost_bytes = lost_bytes;
        self.prev_audio_bytes = audio_bytes;
        let step_net_video_tx = step_udp_tx.saturating_sub(step_lost).saturating_sub(step_audio);
        self.total_net_video_tx = self.total_net_video_tx.saturating_add(step_net_video_tx);
        self.estimated_buffered = self.estimated_buffered.saturating_sub(step_net_video_tx);
        (self.estimated_buffered, self.total_net_video_tx)
    }
}

#[derive(Clone)]
struct AudioTarget {
    conn: Connection,
    tx_bytes: Arc<AtomicU64>,
}

#[derive(Default)]
struct AudioRouteSnapshot {
    peers: Arc<[(u32, AudioTarget)]>,
    /// `streamer_id -> (active share_id when stream_audio is enabled, subscribed viewer targets)`.
    screen_audio: HashMap<u32, (u64, Arc<[AudioTarget]>)>,
}

/// Minimum interval between PLI keyframe requests on a single-viewer stream.
const OVERFLOW_PLI_COOLDOWN_SINGLE: Duration = Duration::from_millis(750);
/// Longer shared per-streamer PLI cooldown with 2+ viewers so independent
/// transient viewer losses never multiply into a room-wide IDR storm.
const OVERFLOW_PLI_COOLDOWN_MULTI: Duration = Duration::from_millis(1500);

/// Interval at which the relay samples real `relay -> viewer` QUIC path stats
/// and pushes aggregated downlink bitrate feedback to active streamers.
const FEEDBACK_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

/// Bounded per-peer control outbound queue.
const CONTROL_QUEUE: usize = 128;

pub struct RelayConfig {
    pub listen: SocketAddr,
    pub health_listen: Option<SocketAddr>,
    pub state_dir: PathBuf,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
}

pub struct RelayMetrics {
    started: Instant,
    cert_sha256: String,
    rooms: AtomicU64,
    peers: AtomicU64,
}

impl RelayMetrics {
    pub fn health_json(&self) -> String {
        serde_json::json!({
            "status": "ok",
            "uptime_secs": self.started.elapsed().as_secs(),
            "rooms": self.rooms.load(Ordering::Relaxed),
            "peers": self.peers.load(Ordering::Relaxed),
            "cert_sha256": self.cert_sha256,
        })
        .to_string()
    }
}

struct PeerHandle {
    snapshot: PeerSnapshot,
    hello_encode_codecs: Vec<VideoCodec>,
    conn: Connection,
    control_tx: mpsc::Sender<ServerMsg>,
    link: LinkSample,
    /// Exact audio datagram payload bytes queued onto `conn` (voice + screen audio).
    audio_tx_bytes: Arc<AtomicU64>,
}

impl PeerHandle {
    fn control(&self, msg: ServerMsg) {
        // Continuing after a lost state transition would desynchronize the room.
        if self.control_tx.try_send(msg).is_err() {
            self.conn.close(1u32.into(), b"control channel stalled");
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewerCancel {
    /// Immediately reset the QUIC stream with the given application error code.
    Reset(u32),
    /// Superseded by a newer scheduled GOP on a healthy viewer: demote priority
    /// and flush any trailing bytes within `DRAIN_GRACE` before sending FIN.
    Drain,
}

struct ViewerGopSlot {
    share_id: u64,
    gop_id: u64,
    cancel: mpsc::Sender<ViewerCancel>,
    telemetry: Arc<ViewerQueueTelemetry>,
}

#[derive(Default)]
struct Room {
    secret: String,
    peers: HashMap<u32, PeerHandle>,
    /// `streamer_id -> set of viewer_ids`
    watchers: HashMap<u32, HashSet<u32>>,
    /// `(streamer_id, viewer_id) -> (estimated_bps, loss_ppm, rtt_ms)`
    feedback: HashMap<(u32, u32), (u32, u32, u32)>,
    /// `(streamer_id, viewer_id) -> active outbound GOP stream writer`
    viewer_gops: HashMap<(u32, u32), ViewerGopSlot>,
    /// `(streamer_id, viewer_id) -> recently superseded healthy GOPs finishing their tail`
    draining_gops: HashMap<(u32, u32), Vec<mpsc::Sender<ViewerCancel>>>,
    /// Last overflow-triggered PLI sent per streamer (prevents keyframe storms).
    last_overflow_pli: HashMap<u32, Instant>,
    slow_ticks: HashMap<(u32, u32), u8>,
    /// Read-optimized audio datagram routing snapshot synced under `state.rooms`.
    audio_routes: Arc<RwLock<AudioRouteSnapshot>>,
}

impl Room {
    fn sync_audio_routes(&self) {
        let peers: Arc<[(u32, AudioTarget)]> = self
            .peers
            .iter()
            .map(|(&id, p)| {
                (
                    id,
                    AudioTarget {
                        conn: p.conn.clone(),
                        tx_bytes: p.audio_tx_bytes.clone(),
                    },
                )
            })
            .collect::<Vec<_>>()
            .into();
        let mut screen_audio = HashMap::new();
        for (&sid, viewer_ids) in &self.watchers {
            let Some(streamer) = self.peers.get(&sid) else {
                continue;
            };
            if !streamer.snapshot.sharing || streamer.snapshot.share_id == 0 || !streamer.snapshot.stream_audio {
                continue;
            }
            let targets: Arc<[AudioTarget]> = viewer_ids
                .iter()
                .filter_map(|vid| {
                    self.peers.get(vid).map(|p| AudioTarget {
                        conn: p.conn.clone(),
                        tx_bytes: p.audio_tx_bytes.clone(),
                    })
                })
                .collect::<Vec<_>>()
                .into();
            if !targets.is_empty() {
                screen_audio.insert(sid, (streamer.snapshot.share_id, targets));
            }
        }
        let mut routes = self.audio_routes.write();
        routes.peers = peers;
        routes.screen_audio = screen_audio;
    }

    fn is_isolated_slow_viewer(&self, streamer_id: u32, viewer_id: u32) -> bool {
        if self.slow_ticks.get(&(streamer_id, viewer_id)).copied().unwrap_or(0) < 4 {
            return false;
        }
        let Some(viewers) = self.watchers.get(&streamer_id) else {
            return false;
        };
        let other_healthy = viewers
            .iter()
            .filter(|&&vid| vid != viewer_id && self.slow_ticks.get(&(streamer_id, vid)).copied().unwrap_or(0) < 4)
            .count();
        other_healthy >= 2
    }

    fn record_viewer_overflow(&mut self, streamer_id: u32, viewer_id: u32, now: Instant) {
        let other_healthy = self.watchers.get(&streamer_id).map_or(0, |viewers| {
            viewers
                .iter()
                .filter(|&&vid| vid != viewer_id && self.slow_ticks.get(&(streamer_id, vid)).copied().unwrap_or(0) < 4)
                .count()
        });
        if other_healthy >= 2 {
            let ticks = self.slow_ticks.entry((streamer_id, viewer_id)).or_default();
            *ticks = ticks.saturating_add(1);
        }
        if !self.is_isolated_slow_viewer(streamer_id, viewer_id) {
            self.request_overflow_keyframe(streamer_id, now);
        }
    }

    fn viewer_queue_age(&self, viewer_id: u32) -> Duration {
        self.viewer_gops
            .iter()
            .filter(|&(&(_, vid), _)| vid == viewer_id)
            .map(|(_, slot)| slot.telemetry.age())
            .max()
            .unwrap_or(Duration::ZERO)
    }
    fn active(&self, id: u32, share_id: u64) -> bool {
        self.peers
            .get(&id)
            .is_some_and(|p| p.snapshot.sharing && share_id != 0 && p.snapshot.share_id == share_id)
    }

    fn clear_share(&mut self, id: u32) {
        self.last_overflow_pli.remove(&id);
        self.watchers.remove(&id);
        self.feedback.retain(|&(sid, _), _| sid != id);
        self.slow_ticks.retain(|&(sid, _), _| sid != id);
        let targets: HashSet<_> = self
            .viewer_gops
            .keys()
            .chain(self.draining_gops.keys())
            .filter(|&&(sid, _)| sid == id)
            .copied()
            .collect();
        for (sid, vid) in targets {
            self.reset_viewer_gop(sid, vid, UNSUBSCRIBED_RESET_CODE);
        }
        self.sync_audio_routes();
        self.notify_watchers_changed(id, false);
    }

    fn negotiated_codec(&self, streamer_id: u32) -> Option<VideoCodec> {
        let streamer = self.peers.get(&streamer_id)?;
        let viewer_ids = self.watchers.get(&streamer_id)?;
        if viewer_ids.is_empty() {
            return None;
        }
        let decoder_sets: Vec<&[VideoCodec]> = viewer_ids
            .iter()
            .filter_map(|vid| self.peers.get(vid).map(|p| p.snapshot.decode_codecs.as_slice()))
            .collect();
        negotiate_video_codec(&streamer.snapshot.encode_codecs, &decoder_sets)
    }

    fn notify_watchers_changed(&self, streamer_id: u32, request_keyframe: bool) {
        let Some(streamer) = self.peers.get(&streamer_id) else {
            return;
        };
        let count = self.watchers.get(&streamer_id).map_or(0, HashSet::len) as u32;
        let negotiated_codec = self.negotiated_codec(streamer_id);
        streamer.control(ServerMsg::WatchersChanged {
            share_id: streamer.snapshot.share_id,
            count,
            negotiated_codec,
        });
        if request_keyframe && count > 0 {
            streamer.control(ServerMsg::RequestKeyframe {
                share_id: streamer.snapshot.share_id,
            });
        }
    }

    fn pli_cooldown(&self, streamer_id: u32) -> Duration {
        let watchers = self.watchers.get(&streamer_id).map_or(0, HashSet::len);
        if watchers >= 2 {
            OVERFLOW_PLI_COOLDOWN_MULTI
        } else {
            OVERFLOW_PLI_COOLDOWN_SINGLE
        }
    }

    fn request_overflow_keyframe(&mut self, streamer_id: u32, now: Instant) {
        let cooldown = self.pli_cooldown(streamer_id);
        if self
            .last_overflow_pli
            .get(&streamer_id)
            .is_some_and(|prev| now.saturating_duration_since(*prev) < cooldown)
        {
            return;
        }
        if let Some(streamer) = self.peers.get(&streamer_id) {
            self.last_overflow_pli.insert(streamer_id, now);
            streamer.control(ServerMsg::RequestKeyframe {
                share_id: streamer.snapshot.share_id,
            });
        }
    }

    fn reset_viewer_gop(&mut self, streamer_id: u32, viewer_id: u32, code: u32) {
        if let Some(slot) = self.viewer_gops.remove(&(streamer_id, viewer_id)) {
            let _ = slot.cancel.try_send(ViewerCancel::Reset(code));
        }
        if let Some(draining) = self.draining_gops.remove(&(streamer_id, viewer_id)) {
            for cancel in draining {
                let _ = cancel.try_send(ViewerCancel::Reset(code));
            }
        }
    }

    fn supersede_viewer_gop(&mut self, streamer_id: u32, viewer_id: u32) {
        let Some(slot) = self.viewer_gops.remove(&(streamer_id, viewer_id)) else {
            return;
        };
        let healthy = slot.telemetry.queued_bytes.load(Ordering::Relaxed) == 0
            && slot.telemetry.age() < GRACEFUL_HANDOVER_MAX_AGE;
        if healthy {
            if slot.cancel.try_send(ViewerCancel::Drain).is_ok() {
                let entry = self.draining_gops.entry((streamer_id, viewer_id)).or_default();
                entry.retain(|tx| !tx.is_closed());
                entry.push(slot.cancel);
            }
        } else {
            let _ = slot.cancel.try_send(ViewerCancel::Reset(GOP_RESET_CODE));
            if let Some(draining) = self.draining_gops.remove(&(streamer_id, viewer_id)) {
                for cancel in draining {
                    let _ = cancel.try_send(ViewerCancel::Reset(GOP_RESET_CODE));
                }
            }
        }
    }
}

// Sample a connection exactly once even if the viewer watches multiple streams.
fn viewer_budgets(
    watchers: &HashMap<u32, HashSet<u32>>,
    mut sample: impl FnMut(u32) -> Option<Budget>,
) -> HashMap<u32, Budget> {
    let mut counts = HashMap::<u32, u32>::new();
    for &vid in watchers.values().flatten() {
        *counts.entry(vid).or_default() += 1;
    }
    counts
        .into_iter()
        .filter_map(|(vid, count)| {
            let mut budget = sample(vid)?;
            budget.bps = (budget.bps / count).max(1);
            Some((vid, budget))
        })
        .collect()
}

fn aggregate(sid: u32, mut budgets: Vec<(u32, Budget)>, slow: &mut HashMap<(u32, u32), u8>) -> Option<Budget> {
    budgets.sort_unstable_by_key(|(_, b)| b.bps);
    let median = budgets.get(budgets.len() / 2)?.1.bps;
    let healthy = budgets.iter().filter(|(_, b)| b.bps >= median * 2 / 5).count();
    let mut result = Budget {
        bps: u32::MAX,
        loss_ppm: 0,
        rtt_ms: 0,
    };
    for (vid, budget) in budgets {
        let ticks = slow.entry((sid, vid)).or_default();
        if healthy >= 2 && budget.bps < median * 2 / 5 {
            *ticks = ticks.saturating_add(1);
            // After one second of persistent congestion, rely on the viewer's
            // bounded queue and throttled resync instead of penalizing the room.
            if *ticks >= 4 {
                continue;
            }
        } else {
            *ticks = 0;
        }
        result.bps = result.bps.min(budget.bps);
        result.loss_ppm = result.loss_ppm.max(budget.loss_ppm);
        result.rtt_ms = result.rtt_ms.max(budget.rtt_ms);
    }
    Some(result)
}

async fn drive_congestion_feedback(state: Arc<RelayState>) {
    let mut ticker = tokio::time::interval(FEEDBACK_SAMPLE_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        let now = Instant::now();
        for room in state.rooms.lock().values_mut() {
            let queue_ages: HashMap<u32, Duration> = room
                .watchers
                .values()
                .flatten()
                .copied()
                .map(|vid| (vid, room.viewer_queue_age(vid)))
                .collect();
            let samples = viewer_budgets(&room.watchers, |vid| {
                let viewer = room.peers.get_mut(&vid)?;
                let st = viewer.conn.stats();
                let metrics = viewer.conn.congestion_state().metrics();
                let queue_age = queue_ages.get(&vid).copied().unwrap_or(Duration::ZERO);
                viewer.link.update(
                    Counters {
                        at: now,
                        sent: st.path.sent_packets,
                        lost: st.path.lost_packets,
                        bytes: st.udp_tx.bytes,
                    },
                    metrics.congestion_window,
                    metrics.pacing_rate,
                    st.path.rtt,
                    queue_age,
                )
            });
            for (&sid, viewers) in &room.watchers {
                let budgets = viewers
                    .iter()
                    .filter_map(|&vid| {
                        let mut budget = *samples.get(&vid)?;
                        if let Some(&(bps, loss, rtt)) = room.feedback.get(&(sid, vid)) {
                            if bps > 0 {
                                budget.bps = budget.bps.min(bps);
                            }
                            budget.loss_ppm = budget.loss_ppm.max(loss);
                            budget.rtt_ms = budget.rtt_ms.max(rtt);
                        }
                        Some((vid, budget))
                    })
                    .collect();
                if let Some(budget) = aggregate(sid, budgets, &mut room.slow_ticks)
                    && let Some(streamer) = room.peers.get(&sid)
                {
                    let _ = streamer.control_tx.try_send(ServerMsg::BitrateFeedback {
                        share_id: streamer.snapshot.share_id,
                        min_target_bps: budget.bps,
                        max_loss_ppm: budget.loss_ppm,
                        max_rtt_ms: budget.rtt_ms,
                    });
                }
            }
        }
    }
}

struct RelayState {
    next_peer_id: AtomicU32,
    rooms: Mutex<HashMap<String, Room>>,
    metrics: Arc<RelayMetrics>,
}

impl RelayState {
    fn sync_metrics(&self, rooms: &HashMap<String, Room>) {
        self.metrics.rooms.store(rooms.len() as u64, Ordering::Relaxed);
        let peers: usize = rooms.values().map(|r| r.peers.len()).sum();
        self.metrics.peers.store(peers as u64, Ordering::Relaxed);
    }
}

pub struct RelayServer {
    endpoint: Endpoint,
    local_addr: SocketAddr,
    health: Option<HealthServer>,
    cert_sha256: String,
    accept_task: tokio::task::JoinHandle<()>,
    feedback_task: tokio::task::JoinHandle<()>,
}

impl RelayServer {
    pub async fn start(config: RelayConfig) -> Result<Self> {
        let identity = load_or_generate_identity(
            &config.state_dir,
            config.cert.as_deref(),
            config.key.as_deref(),
            config.listen.ip(),
        )?;
        let cert_sha256 = identity.sha256_hex.clone();
        let server_config = build_server_config(identity)?;
        let endpoint = bind_server_endpoint(server_config, config.listen)
            .with_context(|| format!("bind QUIC server {}", config.listen))?;
        let local_addr = endpoint.local_addr()?;

        let metrics = Arc::new(RelayMetrics {
            started: Instant::now(),
            cert_sha256: cert_sha256.clone(),
            rooms: AtomicU64::new(0),
            peers: AtomicU64::new(0),
        });
        let health = match config.health_listen {
            Some(addr) => Some(HealthServer::start(addr, metrics.clone()).await?),
            None => None,
        };

        info!(
            "loopcast-relay listening on udp://{} (cert SHA-256: {})",
            local_addr, cert_sha256
        );
        if let Some(h) = &health {
            info!("loopcast-relay health endpoint http://{}/healthz", h.local_addr());
        }

        let state = Arc::new(RelayState {
            next_peer_id: AtomicU32::new(1),
            rooms: Mutex::new(HashMap::new()),
            metrics,
        });
        let feedback_task = tokio::spawn(drive_congestion_feedback(state.clone()));
        let ep = endpoint.clone();
        let accept_task = tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                let state = state.clone();
                tokio::spawn(async move {
                    match incoming.await {
                        Ok(conn) => {
                            let remote = conn.remote_address();
                            debug!("QUIC connection from {remote}");
                            if let Err(e) = handle_connection(conn, state).await {
                                debug!("peer {remote} ended: {e:#}");
                            }
                        }
                        Err(e) => debug!("incoming QUIC handshake failed: {e}"),
                    }
                });
            }
        });

        Ok(Self {
            endpoint,
            local_addr,
            health,
            cert_sha256,
            accept_task,
            feedback_task,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn health_addr(&self) -> Option<SocketAddr> {
        self.health.as_ref().map(HealthServer::local_addr)
    }

    pub fn cert_sha256(&self) -> &str {
        &self.cert_sha256
    }

    pub fn close(self) {
        self.accept_task.abort();
        self.feedback_task.abort();
        self.endpoint.close(VarInt::from_u32(0), b"shutdown");
    }
}

impl Drop for RelayServer {
    fn drop(&mut self) {
        self.accept_task.abort();
        self.feedback_task.abort();
        self.endpoint.close(VarInt::from_u32(0), b"drop");
    }
}

async fn read_control_msg<T: for<'de> serde::Deserialize<'de>>(recv: &mut RecvStream) -> Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    match recv.read_exact(&mut len_buf).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    ensure!(len <= MAX_CONTROL_FRAME, "control frame {len} exceeds limit");
    let mut payload = vec![0u8; len];
    recv.read_exact(&mut payload).await?;
    Ok(Some(decode_control(&payload)?))
}

async fn write_control_msg(send: &mut SendStream, msg: &ServerMsg) -> Result<()> {
    let bytes = encode_control(msg)?;
    tokio::time::timeout(Duration::from_secs(10), send.write_all(&bytes))
        .await
        .context("control write stalled")??;
    Ok(())
}

async fn handle_connection(conn: Connection, state: Arc<RelayState>) -> Result<()> {
    // First bidirectional stream is the room control channel.
    let (mut ctrl_send, mut ctrl_recv) = tokio::time::timeout(Duration::from_secs(10), conn.accept_bi())
        .await
        .context("timed out waiting for control stream")??;
    let _ = ctrl_send.set_priority(PRIORITY_CONTROL);

    let Some(first) = tokio::time::timeout(Duration::from_secs(10), read_control_msg::<ClientMsg>(&mut ctrl_recv))
        .await
        .context("timed out waiting for Hello")??
    else {
        bail!("connection closed before Hello");
    };

    let (room_name, room_secret, display_name, encode_codecs, decode_codecs) = match first {
        ClientMsg::Hello {
            protocol_version,
            room,
            room_secret,
            display_name,
            encode_codecs,
            decode_codecs,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                let _ = write_control_msg(
                    &mut ctrl_send,
                    &ServerMsg::Error {
                        message: format!("不支持的协议版本 {protocol_version}"),
                    },
                )
                .await;
                bail!("unsupported protocol version {protocol_version}");
            }
            if room.trim().is_empty()
                || room.len() > loopcast_proto::MAX_ROOM_BYTES
                || display_name.trim().is_empty()
                || display_name.len() > loopcast_proto::MAX_DISPLAY_NAME_BYTES
            {
                let _ = write_control_msg(
                    &mut ctrl_send,
                    &ServerMsg::Error {
                        message: "房间名或昵称无效".into(),
                    },
                )
                .await;
                bail!("invalid room or display name");
            }
            (room, room_secret, display_name, encode_codecs, decode_codecs)
        }
        _ => {
            let _ = write_control_msg(
                &mut ctrl_send,
                &ServerMsg::Error {
                    message: "首条消息必须是 Hello".into(),
                },
            )
            .await;
            bail!("first control message was not Hello");
        }
    };

    let peer_id = state.next_peer_id.fetch_add(1, Ordering::Relaxed);
    let snapshot = PeerSnapshot {
        peer_id,
        display_name,
        mic: false,
        muted: true,
        deafened: false,
        sharing: false,
        share_id: 0,
        stream_audio: false,
        active_codec: None,
        encode_codecs,
        decode_codecs,
    };

    let (control_tx, mut control_rx) = mpsc::channel::<ServerMsg>(CONTROL_QUEUE);

    // Join room and broadcast PeerJoined.
    let join_result = {
        let mut rooms = state.rooms.lock();
        let room = rooms.entry(room_name.clone()).or_insert_with(|| Room {
            secret: room_secret.clone(),
            ..Default::default()
        });
        if !room.secret.is_empty() && room.secret != room_secret {
            Err(())
        } else {
            let existing: Vec<PeerSnapshot> = room.peers.values().map(|p| p.snapshot.clone()).collect();
            for peer in room.peers.values() {
                peer.control(ServerMsg::PeerJoined(snapshot.clone()));
            }
            room.peers.insert(
                peer_id,
                PeerHandle {
                    hello_encode_codecs: snapshot.encode_codecs.clone(),
                    snapshot: snapshot.clone(),
                    conn: conn.clone(),
                    control_tx: control_tx.clone(),
                    link: LinkSample::default(),
                    audio_tx_bytes: Arc::new(AtomicU64::new(0)),
                },
            );
            room.sync_audio_routes();
            let audio_routes = room.audio_routes.clone();
            state.sync_metrics(&rooms);
            Ok((existing, audio_routes))
        }
    };
    let Ok((existing_peers, audio_routes)) = join_result else {
        let _ = write_control_msg(
            &mut ctrl_send,
            &ServerMsg::Error {
                message: "房间密钥不匹配".into(),
            },
        )
        .await;
        bail!("room secret mismatch for {room_name}");
    };

    struct Membership<'a>(u32, &'a str, &'a Arc<RelayState>);
    impl Drop for Membership<'_> {
        fn drop(&mut self) {
            cleanup_peer(self.0, self.1, self.2);
        }
    }
    let _membership = Membership(peer_id, &room_name, &state);

    info!(
        "peer {peer_id} ({}) joined room '{room_name}' from {}",
        snapshot.display_name,
        conn.remote_address()
    );

    // Send Welcome immediately on control stream, then spawn control writer.
    write_control_msg(
        &mut ctrl_send,
        &ServerMsg::Welcome {
            peer_id,
            room: room_name.clone(),
            peers: existing_peers,
            relay_mode: true,
        },
    )
    .await?;

    let writer_conn = conn.clone();
    let ctrl_writer = tokio::spawn(async move {
        while let Some(msg) = control_rx.recv().await {
            if write_control_msg(&mut ctrl_send, &msg).await.is_err() {
                writer_conn.close(1u32.into(), b"control write failed");
                break;
            }
        }
        let _ = ctrl_send.finish();
    });

    // Spawn audio datagram forwarder for this peer (lock-free w.r.t. global room mutex).
    let dgram_task = {
        let conn = conn.clone();
        tokio::spawn(async move {
            while let Ok(raw) = conn.read_datagram().await {
                let Ok(hdr) = AudioDatagram::parse_header(&raw) else {
                    continue;
                };
                let Ok(stamped) = AudioDatagram::stamp_sender_bytes(raw, peer_id) else {
                    continue;
                };
                let dgram_len = stamped.len() as u64;
                match hdr.kind {
                    AudioKind::Voice => {
                        let peers = audio_routes.read().peers.clone();
                        if !peers.iter().any(|(id, _)| *id == peer_id) {
                            break;
                        }
                        for (id, target) in peers.iter() {
                            if *id != peer_id && target.conn.send_datagram(stamped.clone()).is_ok() {
                                target.tx_bytes.fetch_add(dgram_len, Ordering::Relaxed);
                            }
                        }
                    }
                    AudioKind::ScreenAudio => {
                        let targets = {
                            let routes = audio_routes.read();
                            routes
                                .screen_audio
                                .get(&peer_id)
                                .filter(|(active_share, _)| hdr.share_id != 0 && *active_share == hdr.share_id)
                                .map(|(_, conns)| conns.clone())
                        };
                        if let Some(targets) = targets {
                            for target in targets.iter() {
                                if target.conn.send_datagram(stamped.clone()).is_ok() {
                                    target.tx_bytes.fetch_add(dgram_len, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                }
            }
        })
    };

    // Spawn incoming video GOP stream acceptor for this peer.
    let video_task = {
        let conn = conn.clone();
        let state = state.clone();
        let room_name = room_name.clone();
        tokio::spawn(async move {
            while let Ok(recv) = conn.accept_uni().await {
                let state = state.clone();
                let room_name = room_name.clone();
                tokio::spawn(async move {
                    if let Err(e) = forward_gop_stream(peer_id, room_name, recv, state).await {
                        debug!("GOP stream from peer {peer_id} ended: {e:#}");
                    }
                });
            }
        })
    };

    // Drive control reader loop until disconnect.
    while let Ok(Some(msg)) = read_control_msg::<ClientMsg>(&mut ctrl_recv).await {
        handle_client_msg(peer_id, &room_name, msg, &state);
    }

    // Cleanup on disconnect.
    ctrl_writer.abort();
    dgram_task.abort();
    video_task.abort();
    info!("peer {peer_id} left room '{room_name}'");
    Ok(())
}

fn handle_client_msg(peer_id: u32, room_name: &str, msg: ClientMsg, state: &Arc<RelayState>) {
    let mut rooms = state.rooms.lock();
    let Some(room) = rooms.get_mut(room_name) else {
        return;
    };
    match msg {
        ClientMsg::Hello { .. } => {}
        ClientMsg::Presence {
            mic,
            muted,
            deafened,
            sharing,
            share_id,
            stream_audio,
            active_codec,
            encode_codecs,
        } => {
            let sharing = sharing && share_id != 0;
            if let Some(peer) = room.peers.get(&peer_id)
                && peer.snapshot.sharing
                && (!sharing || peer.snapshot.share_id != share_id)
            {
                // Tag the final zero count with the outgoing generation.
                room.clear_share(peer_id);
            }
            let has_codecs = encode_codecs.is_some();
            let updated = room.peers.get_mut(&peer_id).map(|peer| {
                peer.snapshot.mic = mic;
                peer.snapshot.muted = muted;
                peer.snapshot.deafened = deafened;
                peer.snapshot.sharing = sharing;
                peer.snapshot.share_id = if sharing { share_id } else { 0 };
                peer.snapshot.stream_audio = sharing && stream_audio;
                peer.snapshot.active_codec = active_codec.filter(|_| sharing);
                if sharing {
                    if let Some(codecs) = encode_codecs.filter(|c| !c.is_empty()) {
                        peer.snapshot.encode_codecs = codecs;
                    }
                } else {
                    peer.snapshot.encode_codecs = peer.hello_encode_codecs.clone();
                }
                peer.snapshot.clone()
            });
            if let Some(snap) = updated {
                for (&id, peer) in &room.peers {
                    if id != peer_id {
                        peer.control(ServerMsg::PeerUpdated(snap.clone()));
                    }
                }
                // If an active share's encoder set narrowed mid-stream, eject any
                // viewers that no longer have a common codec and renegotiate.
                if snap.sharing && room.watchers.get(&peer_id).is_some_and(|w| !w.is_empty()) {
                    let mut dropped = Vec::new();
                    if let Some(viewers) = room.watchers.get(&peer_id) {
                        for &vid in viewers {
                            let compatible = room.peers.get(&vid).is_some_and(|v| {
                                negotiate_video_codec(&snap.encode_codecs, &[&v.snapshot.decode_codecs]).is_some()
                            });
                            if !compatible {
                                dropped.push(vid);
                            }
                        }
                    }
                    let mut changed = !dropped.is_empty();
                    for vid in dropped {
                        if let Some(set) = room.watchers.get_mut(&peer_id) {
                            set.remove(&vid);
                        }
                        room.reset_viewer_gop(peer_id, vid, UNSUBSCRIBED_RESET_CODE);
                        room.feedback.remove(&(peer_id, vid));
                        room.slow_ticks.remove(&(peer_id, vid));
                        if let Some(viewer) = room.peers.get(&vid) {
                            viewer.control(ServerMsg::WatchRejected {
                                streamer_id: peer_id,
                                share_id: snap.share_id,
                                message: "没有共同支持的视频编码格式".into(),
                            });
                        }
                    }
                    // Even if each remaining viewer shares some codec, check the joint intersection.
                    if room.watchers.get(&peer_id).is_some_and(|w| !w.is_empty())
                        && room.negotiated_codec(peer_id).is_none()
                    {
                        let all: Vec<u32> = room
                            .watchers
                            .remove(&peer_id)
                            .map(|s| s.into_iter().collect())
                            .unwrap_or_default();
                        for vid in all {
                            room.reset_viewer_gop(peer_id, vid, UNSUBSCRIBED_RESET_CODE);
                            room.feedback.remove(&(peer_id, vid));
                            room.slow_ticks.remove(&(peer_id, vid));
                            if let Some(viewer) = room.peers.get(&vid) {
                                viewer.control(ServerMsg::WatchRejected {
                                    streamer_id: peer_id,
                                    share_id: snap.share_id,
                                    message: "没有共同支持的视频编码格式".into(),
                                });
                            }
                        }
                        changed = true;
                    }
                    if changed || has_codecs {
                        room.notify_watchers_changed(peer_id, false);
                    }
                }
                room.sync_audio_routes();
            }
        }
        ClientMsg::Chat { id, text } => {
            if text.is_empty() || text.len() > 8192 {
                if let Some(peer) = room.peers.get(&peer_id) {
                    peer.control(ServerMsg::Error {
                        message: "聊天消息为空或超过 8192 字节上限".into(),
                    });
                }
                return;
            }
            for (&pid, peer) in &room.peers {
                if pid == peer_id {
                    peer.control(ServerMsg::ChatAck { id });
                } else {
                    peer.control(ServerMsg::Chat {
                        from_peer_id: peer_id,
                        id,
                        text: text.clone(),
                    });
                }
            }
        }
        ClientMsg::Watch {
            streamer_id,
            share_id,
            subscribe,
        } => {
            let active = room.active(streamer_id, share_id);
            if streamer_id == peer_id || !active {
                if subscribe && let Some(viewer) = room.peers.get(&peer_id) {
                    viewer.control(ServerMsg::WatchRejected {
                        streamer_id,
                        share_id,
                        message: "共享已结束或已更换".into(),
                    });
                }
                return;
            }
            if subscribe {
                if room.watchers.entry(streamer_id).or_default().insert(peer_id) {
                    if room.negotiated_codec(streamer_id).is_none() {
                        room.watchers.get_mut(&streamer_id).unwrap().remove(&peer_id);
                        if let Some(viewer) = room.peers.get(&peer_id) {
                            viewer.control(ServerMsg::WatchRejected {
                                streamer_id,
                                share_id,
                                message: "没有共同支持的视频编码格式".into(),
                            });
                        }
                        return;
                    }
                    room.sync_audio_routes();
                    room.notify_watchers_changed(streamer_id, true);
                }
            } else {
                let removed = room
                    .watchers
                    .get_mut(&streamer_id)
                    .is_some_and(|set| set.remove(&peer_id));
                room.reset_viewer_gop(streamer_id, peer_id, UNSUBSCRIBED_RESET_CODE);
                room.feedback.remove(&(streamer_id, peer_id));
                room.slow_ticks.remove(&(streamer_id, peer_id));
                room.sync_audio_routes();
                if removed {
                    room.notify_watchers_changed(streamer_id, false);
                }
            }
        }
        ClientMsg::RequestKeyframe { streamer_id, share_id } => {
            let subscribed = room.active(streamer_id, share_id)
                && room
                    .watchers
                    .get(&streamer_id)
                    .is_some_and(|set| set.contains(&peer_id));
            if subscribed && !room.is_isolated_slow_viewer(streamer_id, peer_id) {
                // Share the per-streamer PLI cooldown across all viewers so
                // multi-viewer rooms never multiply independent client PLIs into
                // room-wide IDR storms.
                room.request_overflow_keyframe(streamer_id, Instant::now());
            }
        }
        ClientMsg::ReceiverFeedback {
            share_id,
            streamer_id,
            estimated_bps,
            loss_ppm,
            rtt_ms,
        } => {
            let subscribed = room.active(streamer_id, share_id)
                && room
                    .watchers
                    .get(&streamer_id)
                    .is_some_and(|set| set.contains(&peer_id));
            if subscribed {
                room.feedback
                    .insert((streamer_id, peer_id), (estimated_bps, loss_ppm, rtt_ms));
            }
        }
    }
}

fn cleanup_peer(peer_id: u32, room_name: &str, state: &Arc<RelayState>) {
    let mut rooms = state.rooms.lock();
    let Some(room) = rooms.get_mut(room_name) else {
        return;
    };
    room.peers.remove(&peer_id);

    room.clear_share(peer_id);
    room.slow_ticks.retain(|&(_, vid), _| vid != peer_id);

    // Clean up streams this peer was watching.
    let mut affected_streamers = Vec::new();
    for (&streamer_id, viewers) in &mut room.watchers {
        if viewers.remove(&peer_id) {
            affected_streamers.push(streamer_id);
        }
    }
    for streamer_id in affected_streamers {
        room.reset_viewer_gop(streamer_id, peer_id, UNSUBSCRIBED_RESET_CODE);
        room.feedback.remove(&(streamer_id, peer_id));
        room.notify_watchers_changed(streamer_id, false);
    }

    for peer in room.peers.values() {
        peer.control(ServerMsg::PeerLeft { peer_id });
    }
    room.sync_audio_routes();
    if room.peers.is_empty() {
        rooms.remove(room_name);
    }
    state.sync_metrics(&rooms);
}

async fn write_all_chunks(send: &mut SendStream, mut chunks: &mut [Bytes]) -> Result<()> {
    while !chunks.is_empty() {
        let written = send.write_chunks(chunks).await?;
        chunks = &mut chunks[written.chunks..];
    }
    Ok(())
}

/// Reads one incoming video GOP stream from `streamer_id` and forwards raw
/// QUIC chunks cut-through (zero-copy, zero frame reassembly buffering) to all
/// currently subscribed viewers while validating `VideoFrameHeader` limits.
async fn forward_gop_stream(
    streamer_id: u32,
    room_name: String,
    mut recv: RecvStream,
    state: Arc<RelayState>,
) -> Result<()> {
    let mut hdr_buf = [0u8; GOP_HEADER_LEN];
    recv.read_exact(&mut hdr_buf).await?;
    let mut header = GopHeader::decode(&hdr_buf)?;
    header.streamer_id = streamer_id;
    let encoded_hdr = Bytes::copy_from_slice(&header.encode());

    // Open a dedicated outbound GOP writer per subscribed viewer, resetting any
    // older in-flight GOP stream so slow viewers never accumulate stale latency.
    let mut targets: Vec<(u32, mpsc::Sender<QueuedChunk>, Arc<ViewerQueueTelemetry>)> = Vec::new();
    {
        let mut rooms = state.rooms.lock();
        let Some(room) = rooms.get_mut(&room_name) else {
            return Ok(());
        };
        if !room.active(streamer_id, header.share_id) {
            let _ = recv.stop(UNSUBSCRIBED_RESET_CODE.into());
            return Ok(());
        }
        let viewer_ids: Vec<u32> = room
            .watchers
            .get(&streamer_id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default();
        for vid in viewer_ids {
            let Some((viewer_conn, viewer_audio_tx_bytes)) = room
                .peers
                .get(&vid)
                .filter(|p| p.snapshot.decode_codecs.contains(&header.codec))
                .map(|p| (p.conn.clone(), p.audio_tx_bytes.clone()))
            else {
                continue;
            };
            // Skip if a newer GOP has already started for this viewer.
            if let Some(existing) = room.viewer_gops.get(&(streamer_id, vid))
                && existing.gop_id >= header.gop_id
            {
                continue;
            }
            room.supersede_viewer_gop(streamer_id, vid);
            let (tx, rx) = mpsc::channel::<QueuedChunk>(VIEWER_CHUNK_QUEUE);
            let (cancel_tx, cancel_rx) = mpsc::channel::<ViewerCancel>(2);
            let telemetry = Arc::new(ViewerQueueTelemetry::default());
            let writer_telemetry = telemetry.clone();
            let target_telemetry = telemetry.clone();
            let hdr = encoded_hdr.clone();
            let state = state.clone();
            let name = room_name.clone();
            tokio::spawn(async move {
                if drive_viewer_gop_stream(viewer_conn, hdr, rx, cancel_rx, writer_telemetry, viewer_audio_tx_bytes)
                    .await
                    .is_err()
                    && let Some(room) = state.rooms.lock().get_mut(&name)
                    && room
                        .viewer_gops
                        .get(&(streamer_id, vid))
                        .is_some_and(|slot| slot.share_id == header.share_id && slot.gop_id == header.gop_id)
                {
                    room.reset_viewer_gop(streamer_id, vid, GOP_RESET_CODE);
                    room.record_viewer_overflow(streamer_id, vid, Instant::now());
                }
            });
            room.viewer_gops.insert(
                (streamer_id, vid),
                ViewerGopSlot {
                    share_id: header.share_id,
                    gop_id: header.gop_id,
                    cancel: cancel_tx,
                    telemetry,
                },
            );
            targets.push((vid, tx, target_telemetry));
        }
    }

    if targets.is_empty() {
        let _ = recv.stop(VarInt::from_u32(UNSUBSCRIBED_RESET_CODE));
        return Ok(());
    }

    // Cut-through zero-copy chunk fan-out: validate frame headers on the fly
    // without buffering full frames, pipelining streamer -> relay -> viewer.
    let mut validator = FrameBoundaryValidator::default();
    while let Some(chunk) = recv.read_chunk(CUT_THROUGH_CHUNK_SIZE, true).await? {
        if chunk.bytes.is_empty() {
            continue;
        }
        validator.feed(&chunk.bytes)?;
        let chunk_len = chunk.bytes.len();

        let mut dropped_viewers = Vec::new();
        let enqueued = Instant::now();
        targets.retain(|(vid, tx, telemetry)| {
            let prev = telemetry.queued_bytes.fetch_add(chunk_len, Ordering::AcqRel);
            if prev.saturating_add(chunk_len) > MAX_VIEWER_QUEUED_BYTES {
                telemetry.queued_bytes.fetch_sub(chunk_len, Ordering::AcqRel);
                dropped_viewers.push(*vid);
                return false;
            }
            match tx.try_send(QueuedChunk {
                enqueued,
                bytes: chunk.bytes.clone(),
            }) {
                Ok(()) => true,
                Err(_) => {
                    telemetry.queued_bytes.fetch_sub(chunk_len, Ordering::AcqRel);
                    dropped_viewers.push(*vid);
                    false
                }
            }
        });
        if !dropped_viewers.is_empty() {
            let now = Instant::now();
            let mut rooms = state.rooms.lock();
            if let Some(room) = rooms.get_mut(&room_name) {
                for vid in dropped_viewers {
                    if room
                        .viewer_gops
                        .get(&(streamer_id, vid))
                        .is_some_and(|slot| slot.share_id == header.share_id && slot.gop_id == header.gop_id)
                    {
                        room.reset_viewer_gop(streamer_id, vid, GOP_RESET_CODE);
                        room.record_viewer_overflow(streamer_id, vid, now);
                    }
                }
            }
        }
        if targets.is_empty() {
            let _ = recv.stop(VarInt::from_u32(GOP_RESET_CODE));
            break;
        }
    }
    if !targets.is_empty() {
        validator.finish()?;
    }

    // Dropping `targets` closes each viewer's `rx`, finishing their GOP streams cleanly.
    Ok(())
}

async fn drive_viewer_gop_stream(
    conn: Connection,
    header: Bytes,
    mut rx: mpsc::Receiver<QueuedChunk>,
    mut cancel_rx: mpsc::Receiver<ViewerCancel>,
    telemetry: Arc<ViewerQueueTelemetry>,
    audio_tx_bytes: Arc<AtomicU64>,
) -> Result<()> {
    let mut send = tokio::select! {
        biased;
        _ = cancel_rx.recv() => return Ok(()),
        result = tokio::time::timeout(WRITE_TIMEOUT, conn.open_uni()) => result??,
    };
    let _ = send.set_priority(PRIORITY_VIDEO_ACTIVE);
    let gop_started = Instant::now();
    let start_stats = conn.stats();
    let mut backlog = VideoBacklogTracker::new(
        start_stats.udp_tx.bytes,
        start_stats.path.lost_bytes,
        audio_tx_bytes.load(Ordering::Relaxed),
    );
    let mut backlog_exceeded_since: Option<Instant> = None;
    let mut batch: Vec<Bytes> = Vec::with_capacity(MAX_WRITE_BATCH + 1);

    // Cancellation covers the entire write loop, including partial writes.
    enum LoopExit {
        Done(Result<()>),
        Drain,
    }
    let exit: LoopExit = tokio::select! {
        biased;
        signal = cancel_rx.recv() => {
            match signal {
                Some(ViewerCancel::Drain) => LoopExit::Drain,
                Some(ViewerCancel::Reset(code)) => {
                    let _ = send.reset(code.into());
                    return Ok(());
                }
                None => {
                    let _ = send.reset(GOP_RESET_CODE.into());
                    return Ok(());
                }
            }
        }
        result = async {
            // Coalesce GopHeader with any already-queued initial chunk(s), while
            // still flushing the header immediately for header-only streams.
            batch.clear();
            batch.push(header);
            let mut disconnected = false;
            let mut batch_bytes = batch[0].len() as u64;
            while batch.len() < MAX_WRITE_BATCH + 1 {
                match rx.try_recv() {
                    Ok(chunk) => {
                        let len = chunk.bytes.len();
                        telemetry.queued_bytes.fetch_sub(len, Ordering::AcqRel);
                        let age_limit = viewer_queue_age_limit(conn.stats().path.rtt);
                        let rx_age = chunk.enqueued.elapsed();
                        telemetry.set_age(rx_age);
                        ensure!(rx_age <= age_limit, "viewer GOP queue expired");
                        batch_bytes += len as u64;
                        batch.push(chunk.bytes);
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            tokio::time::timeout(WRITE_TIMEOUT, write_all_chunks(&mut send, &mut batch)).await??;
            backlog.record_write(batch_bytes);
            if disconnected {
                send.finish()?;
                return Ok(());
            }

            while let Some(first) = rx.recv().await {
                let first_len = first.bytes.len();
                telemetry.queued_bytes.fetch_sub(first_len, Ordering::AcqRel);
                let oldest_enqueued = first.enqueued;
                let now = Instant::now();
                let st = conn.stats();
                let metrics = conn.congestion_state().metrics();
                let age_limit = viewer_queue_age_limit(st.path.rtt);
                let rx_age = now.saturating_duration_since(oldest_enqueued);
                let (quinn_buffered, total_net_video_tx) = backlog.sample(
                    st.udp_tx.bytes,
                    st.path.lost_bytes,
                    audio_tx_bytes.load(Ordering::Relaxed),
                );
                let gop_elapsed = now.saturating_duration_since(gop_started);
                let elapsed_secs = gop_elapsed.as_secs_f64().max(0.01);
                let observed_tx_bps = total_net_video_tx as f64 * 8.0 / elapsed_secs;
                let quinn_threshold = metrics.congestion_window.max(MIN_QUINN_BACKLOG_BYTES);
                let quinn_delay = if gop_elapsed >= IDR_BURST_GRACE && quinn_buffered > quinn_threshold {
                    estimate_quinn_backlog_delay(
                        quinn_buffered,
                        metrics.congestion_window,
                        metrics.pacing_rate,
                        observed_tx_bps,
                        st.path.rtt,
                    )
                } else {
                    Duration::ZERO
                };
                let effective_age = rx_age.max(quinn_delay);
                telemetry.set_age(effective_age);
                ensure!(rx_age <= age_limit, "viewer GOP queue expired");
                if quinn_delay > age_limit {
                    let since = *backlog_exceeded_since.get_or_insert(now);
                    ensure!(
                        now.saturating_duration_since(since) < SUSTAINED_BACKLOG_RESET_HOLD,
                        "viewer QUIC send buffer expired"
                    );
                } else {
                    backlog_exceeded_since = None;
                }

                batch.clear();
                batch_bytes = first_len as u64;
                batch.push(first.bytes);
                while batch.len() < MAX_WRITE_BATCH {
                    match rx.try_recv() {
                        Ok(next) => {
                            let len = next.bytes.len();
                            telemetry.queued_bytes.fetch_sub(len, Ordering::AcqRel);
                            batch_bytes += len as u64;
                            batch.push(next.bytes);
                        }
                        Err(_) => break,
                    }
                }
                tokio::time::timeout(WRITE_TIMEOUT, write_all_chunks(&mut send, &mut batch)).await??;
                backlog.record_write(batch_bytes);
                telemetry.set_age(quinn_delay);
            }
            send.finish()?;
            Ok(())
        } => LoopExit::Done(result),
    };
    telemetry.set_age(Duration::ZERO);
    match exit {
        LoopExit::Done(result) => {
            if result.is_err() {
                let _ = send.reset(GOP_RESET_CODE.into());
            }
            result
        }
        LoopExit::Drain => {
            // Healthy GOP superseded by a scheduled new GOP: demote priority
            // and flush any trailing bytes within `DRAIN_GRACE` to finish cleanly,
            // while still honoring an immediate hard reset on unwatch/clear_share.
            let _ = send.set_priority(PRIORITY_VIDEO_DRAINING);
            let drain_fut = async {
                // Cancel-safety: if `Drain` interrupted an in-progress `write_all_chunks`,
                // finish writing any non-empty remainder left in `batch` first.
                batch.retain(|b| !b.is_empty());
                if !batch.is_empty() {
                    write_all_chunks(&mut send, &mut batch).await?;
                }
                while let Some(first) = rx.recv().await {
                    telemetry.queued_bytes.fetch_sub(first.bytes.len(), Ordering::AcqRel);
                    batch.clear();
                    batch.push(first.bytes);
                    while batch.len() < MAX_WRITE_BATCH {
                        match rx.try_recv() {
                            Ok(next) => {
                                telemetry.queued_bytes.fetch_sub(next.bytes.len(), Ordering::AcqRel);
                                batch.push(next.bytes);
                            }
                            Err(_) => break,
                        }
                    }
                    write_all_chunks(&mut send, &mut batch).await?;
                }
                send.finish()?;
                Ok::<(), anyhow::Error>(())
            };
            tokio::select! {
                biased;
                signal = cancel_rx.recv() => {
                    let code = match signal {
                        Some(ViewerCancel::Reset(c)) => c,
                        _ => GOP_RESET_CODE,
                    };
                    let _ = send.reset(code.into());
                }
                res = tokio::time::timeout(DRAIN_GRACE, drain_fut) => {
                    if !matches!(res, Ok(Ok(()))) {
                        let _ = send.reset(GOP_RESET_CODE.into());
                    }
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quinn::crypto::rustls::QuicClientConfig;
    use rustls::DigitallySignedStruct;
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug)]
    struct AcceptPinned(String);

    impl ServerCertVerifier for AcceptPinned {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> std::result::Result<ServerCertVerified, rustls::Error> {
            let actual = crate::tls::cert_sha256_hex(end_entity);
            if actual == self.0 {
                Ok(ServerCertVerified::assertion())
            } else {
                Err(rustls::Error::General(format!(
                    "fingerprint mismatch: {actual} != {}",
                    self.0
                )))
            }
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        #[allow(deprecated)]
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    #[allow(deprecated)]
    async fn connect_client(addr: SocketAddr, sha256: &str) -> Connection {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptPinned(sha256.to_owned())))
            .with_no_client_auth();
        tls.alpn_protocols = vec![loopcast_proto::ALPN.to_vec()];
        let mut client_cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap()));
        let mut transport = quinn::TransportConfig::default();
        transport.datagram_receive_buffer_size(Some(256 * 1024));
        client_cfg.transport_config(Arc::new(transport));

        let mut ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        ep.set_default_client_config(client_cfg);
        ep.connect(addr, "localhost").unwrap().await.unwrap()
    }

    async fn send_ctrl(send: &mut SendStream, msg: &ClientMsg) {
        send.write_all(&encode_control(msg).unwrap()).await.unwrap();
    }

    async fn recv_ctrl(recv: &mut RecvStream) -> ServerMsg {
        tokio::time::timeout(Duration::from_secs(3), read_control_msg::<ServerMsg>(recv))
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn relay_health_codec_negotiation_gop_fanout_and_audio_scoping() {
        let dir = tempfile::tempdir().unwrap();
        let server = RelayServer::start(RelayConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            health_listen: Some("127.0.0.1:0".parse().unwrap()),
            state_dir: dir.path().to_path_buf(),
            cert: None,
            key: None,
        })
        .await
        .unwrap();

        // 1. Verify /healthz returns 200 OK with cert SHA-256.
        let mut health_sock = tokio::net::TcpStream::connect(server.health_addr().unwrap())
            .await
            .unwrap();
        health_sock
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        health_sock.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
        assert!(resp.contains(server.cert_sha256()), "{resp}");

        // 2. Connect broadcaster (AV1/HEVC/H264), viewer1 (AV1/HEVC/H264), viewer2 (H264 only).
        let c_host = connect_client(server.local_addr(), server.cert_sha256()).await;
        let (mut host_tx, mut host_rx) = c_host.open_bi().await.unwrap();
        send_ctrl(
            &mut host_tx,
            &ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
                room: "test-room".into(),
                room_secret: "pw".into(),
                display_name: "Host".into(),
                encode_codecs: vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
                decode_codecs: vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
            },
        )
        .await;
        let host_id = match recv_ctrl(&mut host_rx).await {
            ServerMsg::Welcome { peer_id, .. } => peer_id,
            other => panic!("unexpected {other:?}"),
        };

        let incompatible = connect_client(server.local_addr(), server.cert_sha256()).await;
        let (mut bad_tx, mut bad_rx) = incompatible.open_bi().await.unwrap();
        send_ctrl(
            &mut bad_tx,
            &ClientMsg::Hello {
                protocol_version: 3,
                room: "test-room".into(),
                room_secret: "pw".into(),
                display_name: "No decoder".into(),
                encode_codecs: vec![],
                decode_codecs: vec![],
            },
        )
        .await;
        assert!(matches!(recv_ctrl(&mut bad_rx).await, ServerMsg::Welcome { .. }));
        assert!(matches!(recv_ctrl(&mut host_rx).await, ServerMsg::PeerJoined(_)));

        let c_v1 = connect_client(server.local_addr(), server.cert_sha256()).await;
        let (mut v1_tx, mut v1_rx) = c_v1.open_bi().await.unwrap();
        send_ctrl(
            &mut v1_tx,
            &ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
                room: "test-room".into(),
                room_secret: "pw".into(),
                display_name: "Viewer1".into(),
                encode_codecs: vec![VideoCodec::H264],
                decode_codecs: vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
            },
        )
        .await;
        assert!(matches!(recv_ctrl(&mut v1_rx).await, ServerMsg::Welcome { .. }));
        assert!(matches!(recv_ctrl(&mut host_rx).await, ServerMsg::PeerJoined(_)));

        let presence = |share_id| ClientMsg::Presence {
            mic: true,
            muted: false,
            deafened: false,
            sharing: share_id != 0,
            share_id,
            stream_audio: share_id != 0,
            active_codec: None,
            encode_codecs: None,
        };
        let watch = |share_id| ClientMsg::Watch {
            streamer_id: host_id,
            share_id,
            subscribe: true,
        };
        send_ctrl(&mut v1_tx, &watch(0)).await;
        assert!(matches!(
            recv_ctrl(&mut v1_rx).await,
            ServerMsg::WatchRejected {
                streamer_id,
                share_id: 0,
                ..
            } if streamer_id == host_id
        ));
        send_ctrl(&mut host_tx, &presence(7)).await;
        assert!(matches!(recv_ctrl(&mut v1_rx).await, ServerMsg::PeerUpdated(p) if p.share_id == 7));

        assert!(matches!(recv_ctrl(&mut bad_rx).await, ServerMsg::PeerJoined(_)));
        assert!(matches!(recv_ctrl(&mut bad_rx).await, ServerMsg::PeerUpdated(_)));
        send_ctrl(&mut bad_tx, &watch(7)).await;
        assert!(matches!(
            recv_ctrl(&mut bad_rx).await,
            ServerMsg::WatchRejected {
                streamer_id,
                share_id: 7,
                message,
            } if streamer_id == host_id && message.contains("编码")
        ));

        // Viewer 1 subscribes -> negotiated codec is AV1 + PLI requested.
        send_ctrl(
            &mut v1_tx,
            &ClientMsg::Watch {
                streamer_id: host_id,
                share_id: 7,
                subscribe: true,
            },
        )
        .await;
        assert_eq!(
            recv_ctrl(&mut host_rx).await,
            ServerMsg::WatchersChanged {
                share_id: 7,
                count: 1,
                negotiated_codec: Some(VideoCodec::Av1),
            }
        );
        assert_eq!(
            recv_ctrl(&mut host_rx).await,
            ServerMsg::RequestKeyframe { share_id: 7 }
        );

        // Viewer 2 joins (H.264 only) and does NOT watch yet.
        let c_v2 = connect_client(server.local_addr(), server.cert_sha256()).await;
        let (mut v2_tx, mut v2_rx) = c_v2.open_bi().await.unwrap();
        send_ctrl(
            &mut v2_tx,
            &ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
                room: "test-room".into(),
                room_secret: "pw".into(),
                display_name: "Viewer2".into(),
                encode_codecs: vec![VideoCodec::H264],
                decode_codecs: vec![VideoCodec::H264],
            },
        )
        .await;
        assert!(matches!(recv_ctrl(&mut v2_rx).await, ServerMsg::Welcome { .. }));
        assert!(matches!(recv_ctrl(&mut host_rx).await, ServerMsg::PeerJoined(_)));

        // 3. Broadcaster sends a GOP stream -> Viewer 1 receives it; Viewer 2 does not.
        let mut gop_send = c_host.open_uni().await.unwrap();
        let gop_hdr = GopHeader {
            streamer_id: 0,
            gop_id: 1,
            share_id: 7,
            color_flags: loopcast_proto::COLOR_BT709,
            codec: VideoCodec::Av1,
            width: 1920,
            height: 1080,
            fps: 60,
            flags: 0,
        };
        gop_send.write_all(&gop_hdr.encode()).await.unwrap();
        let payload = b"fake-av1-keyframe";
        let frame_hdr = VideoFrameHeader {
            timestamp_us: 1000,
            flags: loopcast_proto::FRAME_FLAG_KEYFRAME,
            payload_len: payload.len() as u32,
        };
        gop_send.write_all(&frame_hdr.encode()).await.unwrap();
        gop_send.write_all(payload).await.unwrap();
        gop_send.finish().unwrap();

        let mut v1_gop = tokio::time::timeout(Duration::from_secs(3), c_v1.accept_uni())
            .await
            .unwrap()
            .unwrap();
        let mut got_hdr = [0u8; GOP_HEADER_LEN];
        v1_gop.read_exact(&mut got_hdr).await.unwrap();
        let decoded_gop = GopHeader::decode(&got_hdr).unwrap();
        assert_eq!(decoded_gop.streamer_id, host_id);
        assert_eq!(decoded_gop.codec, VideoCodec::Av1);
        let mut got_fhdr = [0u8; VIDEO_FRAME_HEADER_LEN];
        v1_gop.read_exact(&mut got_fhdr).await.unwrap();
        let decoded_frame = VideoFrameHeader::decode(&got_fhdr).unwrap();
        let mut got_payload = vec![0u8; decoded_frame.payload_len as usize];
        v1_gop.read_exact(&mut got_payload).await.unwrap();
        assert_eq!(got_payload, payload);

        // Screen audio goes ONLY to subscribed viewer1; voice goes to both.
        let screen_audio = AudioDatagram {
            header: loopcast_proto::AudioDatagramHeader {
                kind: AudioKind::ScreenAudio,
                codec: loopcast_proto::AudioCodec::Opus,
                channels: 2,
                sender_id: 0,
                seq: 1,
                share_id: 7,
                timestamp_ms: 10,
            },
            payload: Bytes::from_static(b"game-sfx"),
        };
        c_host.send_datagram(screen_audio.encode().unwrap()).unwrap();
        let v1_dgram = tokio::time::timeout(Duration::from_secs(2), c_v1.read_datagram())
            .await
            .unwrap()
            .unwrap();
        let decoded_sa = AudioDatagram::decode(v1_dgram).unwrap();
        assert_eq!(decoded_sa.header.sender_id, host_id);
        assert_eq!(decoded_sa.header.kind, AudioKind::ScreenAudio);

        let voice = AudioDatagram {
            header: loopcast_proto::AudioDatagramHeader {
                kind: AudioKind::Voice,
                codec: loopcast_proto::AudioCodec::Opus,
                channels: 1,
                sender_id: 0,
                seq: 2,
                share_id: 0,
                timestamp_ms: 20,
            },
            payload: Bytes::from_static(b"hello-mic"),
        };
        c_host.send_datagram(voice.encode().unwrap()).unwrap();
        let v2_dgram = tokio::time::timeout(Duration::from_secs(2), c_v2.read_datagram())
            .await
            .unwrap()
            .unwrap();
        let decoded_v2 = AudioDatagram::decode(v2_dgram).unwrap();
        // Viewer 2 did NOT receive screen_audio, only voice!
        assert_eq!(decoded_v2.header.kind, AudioKind::Voice);
        assert_eq!(decoded_v2.header.sender_id, host_id);

        // 4. Viewer 2 subscribes -> negotiated codec dynamically drops to H.264!
        send_ctrl(
            &mut v2_tx,
            &ClientMsg::Watch {
                streamer_id: host_id,
                share_id: 7,
                subscribe: true,
            },
        )
        .await;
        // Skip any periodic BitrateFeedback messages emitted by the 250 ms sampler.
        let watchers_msg = loop {
            match recv_ctrl(&mut host_rx).await {
                ServerMsg::BitrateFeedback { .. } => continue,
                other => break other,
            }
        };
        assert_eq!(
            watchers_msg,
            ServerMsg::WatchersChanged {
                share_id: 7,
                count: 2,
                negotiated_codec: Some(VideoCodec::H264),
            }
        );
        let pli_msg = loop {
            match recv_ctrl(&mut host_rx).await {
                ServerMsg::BitrateFeedback { .. } => continue,
                other => break other,
            }
        };
        assert_eq!(pli_msg, ServerMsg::RequestKeyframe { share_id: 7 });

        send_ctrl(&mut host_tx, &presence(8)).await;
        loop {
            match recv_ctrl(&mut host_rx).await {
                ServerMsg::BitrateFeedback { .. } => continue,
                ServerMsg::WatchersChanged {
                    share_id: 7,
                    count: 0,
                    negotiated_codec: None,
                } => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(matches!(recv_ctrl(&mut v2_rx).await, ServerMsg::PeerUpdated(p) if p.share_id == 8));
        send_ctrl(&mut v2_tx, &watch(7)).await;
        assert!(matches!(
            recv_ctrl(&mut v2_rx).await,
            ServerMsg::WatchRejected {
                streamer_id,
                share_id: 7,
                ..
            } if streamer_id == host_id
        ));
        // v3 strictly requires exact nonzero share_id; 0 is never a wildcard.
        send_ctrl(&mut v2_tx, &watch(0)).await;
        assert!(matches!(
            recv_ctrl(&mut v2_rx).await,
            ServerMsg::WatchRejected {
                streamer_id,
                share_id: 0,
                ..
            } if streamer_id == host_id
        ));
        send_ctrl(&mut v2_tx, &watch(8)).await;
        assert!(matches!(
            recv_ctrl(&mut host_rx).await,
            ServerMsg::WatchersChanged {
                share_id: 8,
                count: 1,
                ..
            }
        ));
        assert_eq!(
            recv_ctrl(&mut host_rx).await,
            ServerMsg::RequestKeyframe { share_id: 8 }
        );
        c_host.send_datagram(screen_audio.encode().unwrap()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), c_v2.read_datagram())
                .await
                .is_err()
        );
        // A delayed GOP for the previous share must never create a viewer stream,
        // even if it uses the newly negotiated codec and a higher GOP number.
        let mut stale = c_host.open_uni().await.unwrap();
        stale
            .write_all(
                &GopHeader {
                    codec: VideoCodec::H264,
                    gop_id: 99,
                    ..gop_hdr
                }
                .encode(),
            )
            .await
            .unwrap();
        let stopped = tokio::time::timeout(Duration::from_secs(2), stale.stopped())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stopped, Some(UNSUBSCRIBED_RESET_CODE.into()));

        let mut live = c_host.open_uni().await.unwrap();
        live.write_all(
            &GopHeader {
                share_id: 8,
                codec: VideoCodec::H264,
                ..gop_hdr
            }
            .encode(),
        )
        .await
        .unwrap();
        let mut forwarded = tokio::time::timeout(Duration::from_secs(2), c_v2.accept_uni())
            .await
            .unwrap()
            .unwrap();
        forwarded.read_exact(&mut got_hdr).await.unwrap();
        assert_eq!(GopHeader::decode(&got_hdr).unwrap().share_id, 8);
        send_ctrl(&mut host_tx, &presence(0)).await;
        loop {
            match recv_ctrl(&mut host_rx).await {
                ServerMsg::BitrateFeedback { .. } => continue,
                ServerMsg::WatchersChanged {
                    share_id: 8,
                    count: 0,
                    negotiated_codec: None,
                } => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        let reset = tokio::time::timeout(Duration::from_secs(2), forwarded.read_chunk(1, true))
            .await
            .unwrap();
        assert!(matches!(reset, Err(quinn::ReadError::Reset(code)) if code == UNSUBSCRIBED_RESET_CODE.into()));
        server.close();
    }

    #[test]
    fn stop_clears_only_that_streamers_feedback_pli_and_queue_state() {
        let mut room = Room::default();
        let (cancel, mut cancelled) = mpsc::channel(2);
        room.viewer_gops.insert(
            (1, 2),
            ViewerGopSlot {
                share_id: 9,
                gop_id: 1,
                cancel,
                telemetry: Arc::default(),
            },
        );
        room.watchers.insert(1, HashSet::from([2]));
        room.feedback.insert((1, 2), (500_000, 0, 1));
        room.feedback.insert((2, 1), (800_000, 0, 1));
        room.slow_ticks.insert((1, 2), 4);
        room.last_overflow_pli.insert(1, Instant::now());
        room.clear_share(1);
        assert_eq!(
            cancelled.try_recv().unwrap(),
            ViewerCancel::Reset(UNSUBSCRIBED_RESET_CODE)
        );
        assert!(room.watchers.is_empty() && room.viewer_gops.is_empty() && room.draining_gops.is_empty());
        assert_eq!(room.feedback, HashMap::from([((2, 1), (800_000, 0, 1))]));
        assert!(room.last_overflow_pli.is_empty() && room.slow_ticks.is_empty());
    }

    #[test]
    fn graceful_gop_handover_drains_only_healthy_slots_and_still_hard_resets_on_unwatch() {
        let mut room = Room::default();
        // Healthy slot (queued_bytes == 0, age < 40ms) receives Drain on supersede,
        // and still receives Reset(UNSUBSCRIBED_RESET_CODE) if clear_share runs during drain.
        let (healthy_tx, mut healthy_rx) = mpsc::channel(2);
        room.viewer_gops.insert(
            (1, 2),
            ViewerGopSlot {
                share_id: 9,
                gop_id: 1,
                cancel: healthy_tx,
                telemetry: Arc::default(),
            },
        );
        room.supersede_viewer_gop(1, 2);
        assert_eq!(healthy_rx.try_recv().unwrap(), ViewerCancel::Drain);
        room.clear_share(1);
        assert_eq!(
            healthy_rx.try_recv().unwrap(),
            ViewerCancel::Reset(UNSUBSCRIBED_RESET_CODE)
        );
        assert!(room.draining_gops.is_empty());

        // Backed-up slot (queued_bytes > 0 or age >= 40ms) immediately hard-resets on supersede.
        let (slow_tx, mut slow_rx) = mpsc::channel(2);
        let slow_tel = Arc::new(ViewerQueueTelemetry::default());
        slow_tel.set_age(Duration::from_millis(50));
        room.viewer_gops.insert(
            (1, 3),
            ViewerGopSlot {
                share_id: 9,
                gop_id: 2,
                cancel: slow_tx,
                telemetry: slow_tel,
            },
        );
        room.supersede_viewer_gop(1, 3);
        assert_eq!(slow_rx.try_recv().unwrap(), ViewerCancel::Reset(GOP_RESET_CODE));
        assert!(room.draining_gops.is_empty());
    }

    #[test]
    fn rtt_scaled_queue_age_and_quinn_backlog_delay_bounds() {
        assert_eq!(viewer_queue_age_limit(Duration::from_millis(1)), MIN_QUEUE_AGE);
        assert_eq!(
            viewer_queue_age_limit(Duration::from_millis(25)),
            Duration::from_millis(180)
        );
        assert_eq!(
            viewer_queue_age_limit(Duration::from_millis(40)),
            Duration::from_millis(240)
        );
        assert_eq!(viewer_queue_age_limit(Duration::from_millis(100)), MAX_QUEUE_AGE);

        assert_eq!(
            estimate_quinn_backlog_delay(0, 100_000, Some(3_000_000), 0.0, Duration::from_millis(40)),
            Duration::ZERO
        );
        // 150 KB unsent at 3 Mbps pacing/window/observed = 400 ms hidden send-buffer backlog.
        let slow_delay =
            estimate_quinn_backlog_delay(150_000, 30_000, Some(3_000_000), 3_000_000.0, Duration::from_millis(80));
        assert_eq!(slow_delay, Duration::from_millis(400));
        // Underestimated pacing_rate does NOT fool backlog delay when window_bps or observed_tx_bps is high.
        let fast_window =
            estimate_quinn_backlog_delay(150_000, 400_000, Some(5_000_000), 0.0, Duration::from_millis(25));
        assert!(fast_window <= Duration::from_millis(10));
        let fast_observed = estimate_quinn_backlog_delay(
            150_000,
            50_000,
            Some(5_000_000),
            60_000_000.0,
            Duration::from_millis(25),
        );
        assert_eq!(fast_observed, Duration::from_millis(20));

        // Per-step saturating leaky bucket:
        // (a) Healthy 60 Mbps streaming with ~2% QUIC overhead clamps to 0 every step (zero phantom stalls).
        let mut healthy = VideoBacklogTracker::new(0, 0, 0);
        let (mut udp, mut audio) = (0u64, 0u64);
        for _ in 0..240 {
            healthy.record_write(125_000);
            udp += 127_500 + 530; // ~2% QUIC framing + 32 KB/s audio per 16.7ms frame
            audio += 530;
            let (buffered, _) = healthy.sample(udp, 0, audio);
            assert_eq!(buffered, 0);
        }

        // (b) Late-GOP stall on a 3 Mbps link with 5% retransmits + 32 KB/s audio:
        // zero negative credit means the first stalled frames immediately register real backlog.
        healthy.record_write(100_000);
        udp += 40_000; // 32 KB wire + 8 KB retransmit/audio
        let (buffered, _) = healthy.sample(udp, 5_000, audio + 3_000);
        assert_eq!(buffered, 68_000);
        let delay = estimate_quinn_backlog_delay(
            buffered,
            25_000,
            Some(2_500_000),
            2_400_000.0,
            Duration::from_millis(80),
        );
        assert!(delay > Duration::from_millis(200), "delay={delay:?}");
    }

    #[test]
    fn cut_through_frame_boundary_validator_checks_splits_oversize_and_truncation() {
        let mut wire = Vec::new();
        for (ts, payload) in [(100, b"hello".as_slice()), (200, b"world!".as_slice())] {
            let hdr = VideoFrameHeader {
                timestamp_us: ts,
                flags: 0,
                payload_len: payload.len() as u32,
            };
            wire.extend_from_slice(&hdr.encode());
            wire.extend_from_slice(payload);
        }
        // Arbitrary odd chunk splits across headers and payloads succeed.
        let mut v = FrameBoundaryValidator::default();
        for chunk in wire.chunks(3) {
            v.feed(chunk).unwrap();
        }
        v.finish().unwrap();

        // Truncated stream fails finish().
        let mut trunc = FrameBoundaryValidator::default();
        trunc.feed(&wire[..wire.len() - 1]).unwrap();
        assert!(trunc.finish().is_err());

        // Oversized payload_len is rejected immediately on the header chunk.
        let bad = VideoFrameHeader {
            timestamp_us: 0,
            flags: 0,
            payload_len: (loopcast_proto::MAX_VIDEO_FRAME + 1) as u32,
        };
        let mut bad_v = FrameBoundaryValidator::default();
        assert!(bad_v.feed(&bad.encode()).is_err());
    }

    #[test]
    fn multi_viewer_pli_cooldown_scales_above_single_viewer() {
        let mut room = Room::default();
        room.watchers.insert(1, HashSet::from([10]));
        assert_eq!(room.pli_cooldown(1), OVERFLOW_PLI_COOLDOWN_SINGLE);
        room.watchers.get_mut(&1).unwrap().insert(11);
        assert_eq!(room.pli_cooldown(1), OVERFLOW_PLI_COOLDOWN_MULTI);
    }

    #[test]
    fn isolated_slow_viewer_policy_requires_two_other_healthy_viewers() {
        let mut room = Room::default();
        room.watchers.insert(1, HashSet::from([10, 11, 12]));
        room.slow_ticks.insert((1, 12), 3);
        assert!(!room.is_isolated_slow_viewer(1, 12));
        room.slow_ticks.insert((1, 12), 4);
        assert!(room.is_isolated_slow_viewer(1, 12));

        // Dropping to only one healthy viewer disables isolation so viewers never stall.
        room.watchers.get_mut(&1).unwrap().remove(&11);
        assert!(!room.is_isolated_slow_viewer(1, 12));

        // Lone slow viewer is never isolated.
        room.watchers.get_mut(&1).unwrap().remove(&10);
        assert!(!room.is_isolated_slow_viewer(1, 12));
    }

    #[test]
    fn samples_once_per_viewer_and_divides_budget_across_streams() {
        let watchers = HashMap::from([(1, HashSet::from([3, 4])), (2, HashSet::from([3]))]);
        let mut calls = HashSet::new();
        let samples = viewer_budgets(&watchers, |vid| {
            assert!(calls.insert(vid));
            Some(Budget {
                bps: 8_000_000,
                loss_ppm: 10_000,
                rtt_ms: 30,
            })
        });
        assert_eq!(samples[&3].bps, 4_000_000);
        assert_eq!(samples[&4].bps, 8_000_000);
        assert_eq!(samples[&3].loss_ppm, 10_000);
    }

    #[test]
    fn isolates_only_persistent_outliers_with_two_healthy_viewers() {
        let mut slow = HashMap::new();
        let healthy = Budget {
            bps: 8_000_000,
            loss_ppm: 0,
            rtt_ms: 30,
        };
        let poor = Budget {
            bps: 1_000_000,
            loss_ppm: 100_000,
            rtt_ms: 300,
        };
        let budgets = vec![(1, healthy), (2, healthy), (3, poor)];
        for _ in 0..3 {
            assert_eq!(aggregate(9, budgets.clone(), &mut slow), Some(poor));
        }
        assert_eq!(aggregate(9, budgets, &mut slow), Some(healthy));
        assert_eq!(aggregate(9, vec![(1, healthy), (3, poor)], &mut slow), Some(poor));
    }
}
