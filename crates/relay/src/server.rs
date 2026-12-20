//! Zero-transcode QUIC v4 room router and cut-through DATAGRAM SFU server.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use log::{debug, info};
use loopcast_proto::link::{Budget, Counters, LinkHealthTracker, LinkSample, NetworkStats};
use loopcast_proto::scheduler::deduct_fec_budget;
use loopcast_proto::video_dgram::{
    LINK_FB_DATAGRAM_MAGIC, LinkFeedbackDatagram, NACK_DATAGRAM_MAGIC, NackDatagram, VIDEO_DATAGRAM_MAGIC,
    VideoSymbolHeader,
};
use loopcast_proto::{
    AUDIO_DATAGRAM_MAGIC, AudioDatagram, AudioKind, ClientMsg, MAX_CONTROL_FRAME, PRIORITY_CONTROL, PROTOCOL_VERSION,
    PeerSnapshot, ServerMsg, VideoCodec, decode_control, encode_control, negotiate_video_codec,
};
use parking_lot::{Mutex, RwLock};
use quinn::{Connection, Endpoint, RecvStream, SendStream, VarInt};
use tokio::sync::mpsc;

use crate::health::HealthServer;
use crate::tls::{bind_server_endpoint, build_server_config, load_or_generate_identity};
use crate::video_relay::{RelayShareCache, ViewerVideoHandle};

#[derive(Clone)]
struct AudioTarget {
    conn: Connection,
}

#[derive(Default)]
struct AudioRouteSnapshot {
    peers: Arc<[(u32, AudioTarget)]>,
    /// `streamer_id -> (active share_id when stream_audio is enabled, subscribed viewer targets)`.
    screen_audio: HashMap<u32, (u64, Arc<[AudioTarget]>)>,
}

#[derive(Clone)]
struct VideoShareRoute {
    share_id: u64,
    streamer_conn: Connection,
    share_cache: Arc<Mutex<RelayShareCache>>,
    viewers: Arc<[Arc<ViewerVideoHandle>]>,
}

#[derive(Default)]
struct VideoRouteSnapshot {
    /// `streamer_id -> active video share routing snapshot`.
    shares: HashMap<u32, VideoShareRoute>,
}

/// Minimum interval between PLI keyframe requests on a single-viewer stream.
const OVERFLOW_PLI_COOLDOWN_SINGLE: Duration = Duration::from_millis(250);
/// Longer shared per-streamer PLI cooldown with 2+ viewers so independent
/// transient viewer losses never multiply into a room-wide IDR storm.
const OVERFLOW_PLI_COOLDOWN_MULTI: Duration = Duration::from_millis(450);

/// Interval at which the relay samples real `relay -> viewer` QUIC path stats
/// and pushes aggregated downlink bitrate feedback to active streamers.
const FEEDBACK_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

/// Sample and (when changed) broadcast per-peer signal quality every 8 feedback ticks (2 s).
const PEER_HEALTH_TICKS: u32 = 8;

/// Bounded per-peer control outbound queue.
const CONTROL_QUEUE: usize = 128;

fn fec_enabled_from_env() -> bool {
    std::env::var("LOOPCAST_DISABLE_FEC")
        .map(|v| v != "1" && !v.eq_ignore_ascii_case("true"))
        .unwrap_or(true)
}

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
    // None until this client opts in to photo messages.
    photo: Option<String>,
    snapshot: PeerSnapshot,
    hello_encode_codecs: Vec<VideoCodec>,
    conn: Connection,
    control_tx: mpsc::Sender<ServerMsg>,
    link: LinkSample,
    health: LinkHealthTracker,
    video: Arc<ViewerVideoHandle>,
    share_cache: Arc<Mutex<RelayShareCache>>,
}

impl PeerHandle {
    fn control(&self, msg: ServerMsg) {
        // Continuing after a lost state transition would desynchronize the room.
        if self.control_tx.try_send(msg).is_err() {
            self.conn.close(1u32.into(), b"control channel stalled");
        }
    }

    /// Best-effort control send for optional periodic telemetry (such as signal
    /// bars) that must never disconnect a congested peer or starve state updates.
    fn try_control(&self, msg: ServerMsg) {
        // Leave headroom in the bounded control channel for essential room events.
        if self.control_tx.capacity() > 16 {
            let _ = self.control_tx.try_send(msg);
        }
    }
}

#[derive(Default)]
struct Room {
    secret: String,
    peers: HashMap<u32, PeerHandle>,
    /// `streamer_id -> set of viewer_ids`
    watchers: HashMap<u32, HashSet<u32>>,
    /// `(streamer_id, viewer_id) -> (estimated_bps, loss_ppm, rtt_ms)`
    feedback: HashMap<(u32, u32), (u32, u32, u32)>,
    /// Last overflow-triggered PLI sent per streamer (prevents keyframe storms).
    last_overflow_pli: HashMap<u32, Instant>,
    slow_ticks: HashMap<(u32, u32), u8>,
    /// Read-optimized audio datagram routing snapshot synced under `state.rooms`.
    audio_routes: Arc<RwLock<AudioRouteSnapshot>>,
    /// Read-optimized video datagram routing snapshot synced under `state.rooms`.
    video_routes: Arc<RwLock<VideoRouteSnapshot>>,
}

fn check_password(expected: &str, supplied: &str) -> Result<(), &'static str> {
    if expected == supplied {
        Ok(())
    } else if expected.is_empty() {
        Err("房间未设置密码")
    } else {
        Err("房间密钥不匹配")
    }
}

impl Room {
    fn sync_media_routes(&self) {
        let peers: Arc<[(u32, AudioTarget)]> = self
            .peers
            .iter()
            .map(|(&id, p)| (id, AudioTarget { conn: p.conn.clone() }))
            .collect::<Vec<_>>()
            .into();
        let mut screen_audio = HashMap::new();
        let mut video_shares = HashMap::new();

        for (&sid, viewer_ids) in &self.watchers {
            let Some(streamer) = self.peers.get(&sid) else {
                continue;
            };
            if !streamer.snapshot.sharing || streamer.snapshot.share_id == 0 {
                continue;
            }
            if streamer.snapshot.stream_audio {
                let targets: Arc<[AudioTarget]> = viewer_ids
                    .iter()
                    .filter_map(|vid| self.peers.get(vid).map(|p| AudioTarget { conn: p.conn.clone() }))
                    .collect::<Vec<_>>()
                    .into();
                if !targets.is_empty() {
                    screen_audio.insert(sid, (streamer.snapshot.share_id, targets));
                }
            }
            let viewers: Arc<[Arc<ViewerVideoHandle>]> = viewer_ids
                .iter()
                .filter_map(|vid| self.peers.get(vid).map(|p| p.video.clone()))
                .collect::<Vec<_>>()
                .into();
            if !viewers.is_empty() {
                video_shares.insert(
                    sid,
                    VideoShareRoute {
                        share_id: streamer.snapshot.share_id,
                        streamer_conn: streamer.conn.clone(),
                        share_cache: streamer.share_cache.clone(),
                        viewers,
                    },
                );
            }
        }
        {
            let mut routes = self.audio_routes.write();
            routes.peers = peers;
            routes.screen_audio = screen_audio;
        }
        {
            let mut vroutes = self.video_routes.write();
            vroutes.shares = video_shares;
        }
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
        if let Some(streamer) = self.peers.get(&id) {
            streamer.share_cache.lock().reset_if_share_changed(0, Instant::now());
        }
        self.sync_media_routes();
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
        let mut viewer_ids: Vec<_> = self.watchers.get(&streamer_id).into_iter().flatten().copied().collect();
        viewer_ids.sort_unstable();
        let count = viewer_ids.len() as u32;
        let negotiated_codec = self.negotiated_codec(streamer_id);
        streamer.control(ServerMsg::WatchersChanged {
            share_id: streamer.snapshot.share_id,
            count,
            viewer_ids,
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
            // bounded scheduler and deadline expiry instead of penalizing the room.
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
    let mut health_tick: u32 = 0;
    loop {
        ticker.tick().await;
        health_tick += 1;
        let sample_health = if health_tick >= PEER_HEALTH_TICKS {
            health_tick = 0;
            true
        } else {
            false
        };
        let now = Instant::now();
        for room in state.rooms.lock().values_mut() {
            let mut cached_stats: HashMap<u32, quinn::ConnectionStats> = HashMap::new();
            if sample_health {
                let mut changed: Vec<(u32, PeerSnapshot)> = Vec::new();
                for (&pid, peer) in &mut room.peers {
                    let st = peer.conn.stats();
                    let next = peer
                        .health
                        .sample(st.path.sent_packets, st.path.lost_packets, st.path.rtt);
                    cached_stats.insert(pid, st);
                    let prev = peer.snapshot.network_stats();
                    if NetworkStats::changed_significantly(prev, next) {
                        peer.snapshot.rtt_ms = Some(next.rtt_ms);
                        peer.snapshot.loss_ppm = Some(next.loss_ppm);
                        changed.push((pid, peer.snapshot.clone()));
                    }
                }
                for (pid, snap) in changed {
                    for (&other_id, other) in &room.peers {
                        if other_id != pid {
                            other.try_control(ServerMsg::PeerUpdated(snap.clone()));
                        }
                    }
                }
            }
            let mut overflow_pairs: Vec<(u32, u32)> = Vec::new();
            let samples = viewer_budgets(&room.watchers, |vid| {
                let viewer = room.peers.get_mut(&vid)?;
                let st = cached_stats.remove(&vid).unwrap_or_else(|| viewer.conn.stats());
                let metrics = viewer.conn.congestion_state().metrics();
                let queue_age = viewer.video.queue_age();
                let mut budget = viewer.link.update(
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
                )?;
                let loss_rate = f64::from(budget.loss_ppm) / 1_000_000.0;
                let congested = viewer.link.is_queueing_congested();
                viewer.video.on_local_path_sample(loss_rate, congested, now);
                // Deduct this viewer's downlink FEC overhead from the video source budget.
                budget.bps = deduct_fec_budget(budget.bps, viewer.video.fec_overhead_ratio());
                Some(budget)
            });

            for (&sid, viewers) in &room.watchers {
                for &vid in viewers {
                    if let Some(viewer) = room.peers.get(&vid)
                        && viewer.video.take_overflows() > 0
                    {
                        overflow_pairs.push((sid, vid));
                    }
                }
            }
            for (sid, vid) in overflow_pairs {
                room.record_viewer_overflow(sid, vid, now);
            }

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
    fec_enabled: bool,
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

        let fec_enabled = fec_enabled_from_env();
        info!(
            "loopcast-relay v{} listening on udp://{} (fec={}, cert SHA-256: {})",
            PROTOCOL_VERSION, local_addr, fec_enabled, cert_sha256
        );
        if let Some(h) = &health {
            info!("loopcast-relay health endpoint http://{}/healthz", h.local_addr());
        }

        let state = Arc::new(RelayState {
            next_peer_id: AtomicU32::new(1),
            rooms: Mutex::new(HashMap::new()),
            metrics,
            fec_enabled,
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
                        message: format!("不支持的协议版本 {protocol_version}（需要 v{PROTOCOL_VERSION}）"),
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
    let init_stats = conn.stats();
    let init_rtt_ms = init_stats.path.rtt.as_millis().min(u32::MAX as u128) as u32;
    let snapshot = PeerSnapshot {
        avatar: 0,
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
        decode_codecs: decode_codecs.clone(),
        rtt_ms: Some(init_rtt_ms),
        loss_ppm: Some(0),
    };

    let (control_tx, mut control_rx) = mpsc::channel::<ServerMsg>(CONTROL_QUEUE);
    let (video_handle, video_sender_task) =
        ViewerVideoHandle::spawn(peer_id, conn.clone(), decode_codecs, state.fec_enabled);
    let share_cache = Arc::new(Mutex::new(RelayShareCache::new(
        peer_id,
        0,
        state.fec_enabled,
        Instant::now(),
    )));

    // Join room and broadcast PeerJoined.
    let join_result = {
        let mut rooms = state.rooms.lock();
        let room = rooms.entry(room_name.clone()).or_insert_with(|| Room {
            secret: room_secret.clone(),
            ..Default::default()
        });
        if let Err(error) = check_password(&room.secret, &room_secret) {
            Err(error)
        } else {
            let existing: Vec<PeerSnapshot> = room.peers.values().map(|p| p.snapshot.clone()).collect();
            for peer in room.peers.values() {
                peer.control(ServerMsg::PeerJoined(snapshot.clone()));
            }
            room.peers.insert(
                peer_id,
                PeerHandle {
                    hello_encode_codecs: snapshot.encode_codecs.clone(),
                    photo: None,
                    snapshot: snapshot.clone(),
                    conn: conn.clone(),
                    control_tx: control_tx.clone(),
                    link: LinkSample::default(),
                    health: LinkHealthTracker::new(init_stats.path.sent_packets, init_stats.path.lost_packets),
                    video: video_handle.clone(),
                    share_cache: share_cache.clone(),
                },
            );
            room.sync_media_routes();
            let audio_routes = room.audio_routes.clone();
            let video_routes = room.video_routes.clone();
            state.sync_metrics(&rooms);
            Ok((existing, audio_routes, video_routes))
        }
    };
    let (existing_peers, audio_routes, video_routes) = match join_result {
        Ok(data) => data,
        Err(message) => {
            video_handle.close();
            video_sender_task.abort();
            let _ = write_control_msg(
                &mut ctrl_send,
                &ServerMsg::Error {
                    message: message.into(),
                },
            )
            .await;
            bail!("room secret mismatch for {room_name}");
        }
    };

    struct Membership<'a>(u32, &'a str, &'a Arc<RelayState>, Arc<ViewerVideoHandle>);
    impl Drop for Membership<'_> {
        fn drop(&mut self) {
            self.3.close();
            cleanup_peer(self.0, self.1, self.2);
        }
    }
    let _membership = Membership(peer_id, &room_name, &state, video_handle.clone());

    info!(
        "peer {peer_id} ({}) joined room '{room_name}' from {}",
        snapshot.display_name,
        conn.remote_address()
    );

    // Send Welcome immediately on control stream, then spawn control writer.
    write_control_msg(
        &mut ctrl_send,
        &ServerMsg::Welcome {
            protected: Some(!room_secret.is_empty()),
            profiles: true,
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

    // Unified QUIC datagram router for this peer (audio, video symbols, selective NACK, link feedback).
    let dgram_task = {
        let conn = conn.clone();
        let my_video = video_handle.clone();
        let my_share_cache = share_cache.clone();
        tokio::spawn(async move {
            while let Ok(raw) = conn.read_datagram().await {
                let Some(&magic) = raw.first() else {
                    continue;
                };
                let now = Instant::now();
                match magic {
                    AUDIO_DATAGRAM_MAGIC => {
                        let Ok(hdr) = AudioDatagram::parse_header(&raw) else {
                            continue;
                        };
                        let Ok(stamped) = AudioDatagram::stamp_sender_bytes(raw, peer_id) else {
                            continue;
                        };
                        match hdr.kind {
                            AudioKind::Voice => {
                                let peers = audio_routes.read().peers.clone();
                                if !peers.iter().any(|(id, _)| *id == peer_id) {
                                    break;
                                }
                                for (id, target) in peers.iter() {
                                    if *id != peer_id {
                                        let _ = target.conn.send_datagram(stamped.clone());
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
                                        let _ = target.conn.send_datagram(stamped.clone());
                                    }
                                }
                            }
                        }
                    }
                    VIDEO_DATAGRAM_MAGIC => {
                        let Ok(hdr) = VideoSymbolHeader::decode(&raw) else {
                            continue;
                        };
                        let viewers = {
                            let routes = video_routes.read();
                            routes
                                .shares
                                .get(&peer_id)
                                .filter(|r| r.share_id == hdr.share_id)
                                .map(|r| r.viewers.clone())
                        };
                        if let Some(viewers) = viewers {
                            my_share_cache.lock().on_uplink_symbol(raw, hdr, &viewers, &conn, now);
                        }
                    }
                    NACK_DATAGRAM_MAGIC => {
                        let Ok(nack) = NackDatagram::decode(&raw) else {
                            continue;
                        };
                        let route = {
                            let routes = video_routes.read();
                            routes
                                .shares
                                .get(&nack.streamer_id)
                                .filter(|r| {
                                    r.share_id == nack.share_id && r.viewers.iter().any(|v| v.viewer_id == peer_id)
                                })
                                .map(|r| (r.share_cache.clone(), r.streamer_conn.clone()))
                        };
                        if let Some((cache, streamer_conn)) = route {
                            cache.lock().on_viewer_nack(&nack, &my_video, &streamer_conn, now);
                        }
                    }
                    LINK_FB_DATAGRAM_MAGIC => {
                        if let Ok(fb) = LinkFeedbackDatagram::decode(&raw) {
                            my_video.on_link_feedback(&fb, now);
                        }
                    }
                    _ => {}
                }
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
    video_handle.close();
    video_sender_task.abort();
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
        ClientMsg::Profile {
            display_name,
            avatar,
            photo,
        } => {
            let name = display_name.trim();
            if !loopcast_proto::valid_photo(&photo)
                || name.is_empty()
                || name.len() > loopcast_proto::MAX_DISPLAY_NAME_BYTES
                || name.chars().any(char::is_control)
            {
                return;
            }
            let Some(peer) = room.peers.get_mut(&peer_id) else {
                return;
            };
            let initial = peer.photo.is_none();
            let changed = peer.snapshot.display_name != name || peer.snapshot.avatar != avatar;
            let photo_changed = peer.photo.as_deref().unwrap_or_default() != photo;
            peer.snapshot.display_name = name.to_owned();
            peer.snapshot.avatar = avatar;
            peer.photo = Some(photo);
            let sender = &room.peers[&peer_id];
            for (&id, other) in &room.peers {
                if id == peer_id {
                    continue;
                }
                if changed {
                    other.control(ServerMsg::PeerUpdated(sender.snapshot.clone()));
                }
                if let Some(existing) = &other.photo {
                    if initial && !existing.is_empty() {
                        sender.control(ServerMsg::Photo {
                            peer_id: id,
                            photo: existing.clone(),
                        });
                    }
                    if photo_changed {
                        other.control(ServerMsg::Photo {
                            peer_id,
                            photo: sender.photo.clone().unwrap_or_default(),
                        });
                    }
                }
            }
        }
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
                    if room.watchers.get(&peer_id).is_some_and(|w| !w.is_empty())
                        && room.negotiated_codec(peer_id).is_none()
                    {
                        let all: Vec<u32> = room
                            .watchers
                            .remove(&peer_id)
                            .map(|s| s.into_iter().collect())
                            .unwrap_or_default();
                        for vid in all {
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
                room.sync_media_routes();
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
                    room.sync_media_routes();
                    room.notify_watchers_changed(streamer_id, true);
                }
            } else {
                let removed = room
                    .watchers
                    .get_mut(&streamer_id)
                    .is_some_and(|set| set.remove(&peer_id));
                room.feedback.remove(&(streamer_id, peer_id));
                room.slow_ticks.remove(&(streamer_id, peer_id));
                room.sync_media_routes();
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

    let mut affected_streamers = Vec::new();
    for (&streamer_id, viewers) in &mut room.watchers {
        if viewers.remove(&peer_id) {
            affected_streamers.push(streamer_id);
        }
    }
    for streamer_id in affected_streamers {
        room.feedback.remove(&(streamer_id, peer_id));
        room.notify_watchers_changed(streamer_id, false);
    }

    for peer in room.peers.values() {
        peer.control(ServerMsg::PeerLeft { peer_id });
    }
    room.sync_media_routes();
    if room.peers.is_empty() {
        rooms.remove(room_name);
    }
    state.sync_metrics(&rooms);
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use loopcast_proto::reassembly::VideoReassembler;
    use loopcast_proto::video_dgram::{
        FramePacketizeMeta, VideoSymbolDatagram, interleave_frame_packets, packetize_frame,
    };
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
        transport.datagram_receive_buffer_size(Some(512 * 1024));
        transport.datagram_send_buffer_size(512 * 1024);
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

    async fn join_client(
        server: &RelayServer,
        name: &str,
        encode_codecs: Vec<VideoCodec>,
        decode_codecs: Vec<VideoCodec>,
    ) -> (Connection, SendStream, RecvStream, u32) {
        let conn = connect_client(server.local_addr(), server.cert_sha256()).await;
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        send_ctrl(
            &mut tx,
            &ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
                room: "test-room".into(),
                room_secret: "pw".into(),
                display_name: name.into(),
                encode_codecs,
                decode_codecs,
            },
        )
        .await;
        match recv_ctrl(&mut rx).await {
            ServerMsg::Welcome {
                peer_id,
                protected: Some(true),
                profiles: true,
                ..
            } => (conn, tx, rx, peer_id),
            other => panic!("{name}: unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn relay_health_codec_negotiation_datagram_fanout_and_audio_scoping() {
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

        // 2. Connect broadcaster, incompatible viewer, viewer1 (AV1/HEVC/H264), viewer2 (H264 only).
        let all = vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264];
        let h264 = vec![VideoCodec::H264];
        let (c_host, mut host_tx, mut host_rx, host_id) = join_client(&server, "Host", all.clone(), all.clone()).await;
        let (_incompatible, mut bad_tx, mut bad_rx, _) = join_client(&server, "No decoder", vec![], vec![]).await;
        assert!(matches!(recv_ctrl(&mut host_rx).await, ServerMsg::PeerJoined(_)));

        let (c_v1, mut v1_tx, mut v1_rx, v1_id) = join_client(&server, "Viewer1", h264.clone(), all).await;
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
        let pixels = "ff".repeat((loopcast_proto::AVATAR_SIDE.pow(2) * 4) as usize);
        for name in ["   ", "Updated"] {
            send_ctrl(
                &mut host_tx,
                &ClientMsg::Profile {
                    photo: pixels.clone(),
                    display_name: name.into(),
                    avatar: 3,
                },
            )
            .await;
        }
        for rx in [&mut v1_rx, &mut bad_rx] {
            assert!(
                matches!(recv_ctrl(rx).await, ServerMsg::PeerUpdated(p) if p.display_name=="Updated" && p.avatar==3 && p.share_id==7 && p.sharing)
            );
        }
        // Opting in after the streamer sends a photo replays it without changing the subscription.
        send_ctrl(
            &mut v1_tx,
            &ClientMsg::Profile {
                display_name: "Viewer1".into(),
                avatar: 0,
                photo: String::new(),
            },
        )
        .await;
        assert!(
            matches!(recv_ctrl(&mut v1_rx).await,ServerMsg::Photo{peer_id,photo} if peer_id==host_id && photo==pixels)
        );
        send_ctrl(
            &mut host_tx,
            &ClientMsg::Profile {
                display_name: "Updated".into(),
                avatar: 3,
                photo: String::new(),
            },
        )
        .await;
        assert!(
            matches!(recv_ctrl(&mut v1_rx).await,ServerMsg::Photo{peer_id,photo} if peer_id==host_id && photo.is_empty())
        );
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
        send_ctrl(&mut v1_tx, &watch(7)).await;
        let watchers_1 = loop {
            match recv_ctrl(&mut host_rx).await {
                ServerMsg::PeerUpdated(_) => continue,
                other => break other,
            }
        };
        assert_eq!(
            watchers_1,
            ServerMsg::WatchersChanged {
                share_id: 7,
                count: 1,
                viewer_ids: vec![v1_id],
                negotiated_codec: Some(VideoCodec::Av1),
            }
        );
        let kf_req = loop {
            match recv_ctrl(&mut host_rx).await {
                ServerMsg::PeerUpdated(_) => continue,
                other => break other,
            }
        };
        assert_eq!(kf_req, ServerMsg::RequestKeyframe { share_id: 7 });

        // Viewer 2 joins (H.264 only) and does NOT watch yet.
        let (c_v2, mut v2_tx, mut v2_rx, v2_id) = join_client(&server, "Viewer2", h264.clone(), h264).await;
        assert!(matches!(recv_ctrl(&mut host_rx).await, ServerMsg::PeerJoined(_)));

        // 3. Broadcaster sends a v4 video keyframe with m=2 parity, intentionally
        //    dropping source symbol 0 on the uplink -> relay locally repairs it via RS
        //    and delivers the full intact keyframe to Viewer 1!
        let payload: Vec<u8> = (0..6_000usize).map(|i| ((i * 23 + 5) & 0xff) as u8).collect();
        let blocks = packetize_frame(
            FramePacketizeMeta {
                streamer_id: 0,
                share_id: 7,
                gop_id: 1,
                frame_id: 1,
                timestamp_us: 1000,
                codec: VideoCodec::Av1,
                color_flags: loopcast_proto::COLOR_BT709,
                width: 1920,
                height: 1080,
                fps: 60,
                keyframe: true,
            },
            &payload,
            |_, _, _| 2,
        )
        .unwrap();
        let pkts = interleave_frame_packets(&blocks, 0);
        // Drop packet 0 (first source symbol) to prove hop-by-hop relay RS repair!
        for (i, (_, raw)) in pkts.into_iter().enumerate().skip(1) {
            c_host
                .send_datagram(VideoSymbolDatagram::stamp_tx_seq(raw, (i + 1) as u32))
                .unwrap();
        }

        let mut reassembler = VideoReassembler::new(host_id, 7, Instant::now());
        let mut assembled = None;
        for _ in 0..32 {
            let raw = tokio::time::timeout(Duration::from_secs(2), c_v1.read_datagram())
                .await
                .unwrap()
                .unwrap();
            let pkt = VideoSymbolDatagram::decode(raw).unwrap();
            assert_eq!(pkt.header.streamer_id, host_id);
            let ready = reassembler.on_datagram(pkt, Instant::now());
            if let Some(frame) = ready.into_iter().next() {
                assembled = Some(frame);
                break;
            }
        }
        let frame = assembled.expect("viewer 1 must receive full relay-repaired keyframe");
        assert_eq!(frame.data, payload);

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
        assert_eq!(decoded_v2.header.kind, AudioKind::Voice);
        assert_eq!(decoded_v2.header.sender_id, host_id);

        // 4. Viewer 2 subscribes -> negotiated codec drops to H.264.
        send_ctrl(&mut v2_tx, &watch(7)).await;
        let watchers_msg = loop {
            match recv_ctrl(&mut host_rx).await {
                ServerMsg::BitrateFeedback { .. } | ServerMsg::PeerUpdated(_) => continue,
                other => break other,
            }
        };
        assert_eq!(
            watchers_msg,
            ServerMsg::WatchersChanged {
                share_id: 7,
                count: 2,
                viewer_ids: vec![v1_id.min(v2_id), v1_id.max(v2_id)],
                negotiated_codec: Some(VideoCodec::H264),
            }
        );

        // 5. Switch share_id 7 -> 8; delayed share 7 datagrams must never reach viewer 2.
        send_ctrl(&mut host_tx, &presence(8)).await;
        loop {
            match recv_ctrl(&mut v2_rx).await {
                ServerMsg::PeerUpdated(p) if p.share_id == 8 => break,
                ServerMsg::PeerUpdated(_) => continue,
                other => panic!("unexpected message waiting for share 8: {other:?}"),
            }
        }
        send_ctrl(&mut v2_tx, &watch(7)).await;
        let rejected = loop {
            match recv_ctrl(&mut v2_rx).await {
                ServerMsg::PeerUpdated(_) => continue,
                other => break other,
            }
        };
        assert!(matches!(
            rejected,
            ServerMsg::WatchRejected {
                streamer_id,
                share_id: 7,
                ..
            } if streamer_id == host_id
        ));
        send_ctrl(&mut v2_tx, &watch(8)).await;
        c_host.send_datagram(screen_audio.encode().unwrap()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), c_v2.read_datagram())
                .await
                .is_err()
        );
        server.close();
    }

    #[test]
    fn password_must_match_even_for_open_rooms() {
        assert!(check_password("", "").is_ok());
        assert!(check_password("p", "p").is_ok());
        assert_eq!(check_password("", "p"), Err("房间未设置密码"));
        assert_eq!(check_password("p", ""), Err("房间密钥不匹配"));
    }

    #[test]
    fn stop_clears_only_that_streamers_feedback_pli_and_queue_state() {
        let mut room = Room::default();
        room.watchers.insert(1, HashSet::from([2]));
        room.feedback.insert((1, 2), (500_000, 0, 1));
        room.feedback.insert((2, 1), (800_000, 0, 1));
        room.slow_ticks.insert((1, 2), 4);
        room.last_overflow_pli.insert(1, Instant::now());
        room.clear_share(1);
        assert!(room.watchers.is_empty());
        assert_eq!(room.feedback, HashMap::from([((2, 1), (800_000, 0, 1))]));
        assert!(room.last_overflow_pli.is_empty() && room.slow_ticks.is_empty());
    }

    #[test]
    fn isolated_slow_viewer_policy_requires_two_other_healthy_viewers() {
        let mut room = Room::default();
        room.watchers.insert(1, HashSet::from([10, 11, 12]));
        room.slow_ticks.insert((1, 12), 3);
        assert!(!room.is_isolated_slow_viewer(1, 12));
        room.slow_ticks.insert((1, 12), 4);
        assert!(room.is_isolated_slow_viewer(1, 12));
        room.watchers.get_mut(&1).unwrap().remove(&11);
        assert!(!room.is_isolated_slow_viewer(1, 12));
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
