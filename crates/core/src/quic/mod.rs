//! Unified QUIC v4 room client (`quinn` + `loopcast-proto` + Media Foundation HW codecs).
//!
//! Connects to `loopcast-relay` (e.g. `relay.wg.locietta.xyz` on `cachy`) using
//! the Protocol v4 wire layout:
//! - Control stream: reliable bidirectional length-prefixed JSON (`ClientMsg`/`ServerMsg`).
//! - Video: unordered QUIC datagrams carrying fixed-MTU video source & GF(2^8)
//!   Cauchy RS parity symbols, selective deadline-aware NACK, and per-hop loss
//!   telemetry with inline codec negotiation (`AV1 > HEVC > H.264`).
//! - Audio: unordered QUIC datagrams carrying 48 kHz Opus with reserved send-buffer
//!   headroom fed directly to/from [`VoiceEngine`] (preserving Sonora AEC3/NS/AGC).

pub mod opus;
pub mod tls;

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use zeroize::{Zeroize, Zeroizing};

use anyhow::{Context, Result, anyhow, ensure};
use bytes::Bytes;
use log::{debug, info, warn};
use loopcast_proto::link::{Counters, LinkHealthTracker, LinkSample, NetworkStats};
use loopcast_proto::reassembly::{ReassembledFrame, VideoReassembler};
use loopcast_proto::scheduler::{
    HopFecState, QUINN_DATAGRAM_SEND_BUF, ScheduledDatagram, SenderBlockCache, VideoSendScheduler, deduct_fec_budget,
    video_quinn_buffer_cap,
};
use loopcast_proto::video_dgram::{
    FramePacketizeMeta, LINK_FB_DATAGRAM_MAGIC, LinkFeedbackDatagram, MAX_VIDEO_DATAGRAM, NACK_DATAGRAM_MAGIC,
    NackDatagram, VIDEO_DATAGRAM_MAGIC, VideoSymbolDatagram, interleave_frame_packets, packetize_frame_for_burst,
};
use loopcast_proto::{
    AUDIO_DATAGRAM_MAGIC, AudioCodec, AudioDatagram, AudioDatagramHeader, AudioKind, ClientMsg, MAX_CONTROL_FRAME,
    PRIORITY_CONTROL, PROTOCOL_VERSION, PeerSnapshot, ServerMsg, VideoCodec, decode_control, encode_control,
};
pub use loopcast_proto::{AVATAR_SIDE, MAX_DISPLAY_NAME_BYTES, MAX_ROOM_BYTES, valid_photo};
use parking_lot::Mutex;
use quinn::{Connection, Endpoint, RecvStream, VarInt};
use tokio::sync::{Notify, mpsc};

use crate::audio::AudioCapture;
use crate::decoder::{EncodedVideoPacket, HardwareVideoPlayer, detect_hardware_decode_codecs_for_gpu};
use crate::encoder::{EncodedFrame, detect_hardware_encode_codecs_for_gpu};
use crate::share::{ShareEnd, ShareOptions, ShareStats};
use crate::video::{PreviewControl, VideoInfo, VideoPipeline, VideoSink};
use crate::view::{FrameMailbox, RemoteVideo};
use crate::voice::{PlaybackKey, StreamKind, VoiceEngine};

/// Default UDP port for `loopcast-relay`.
pub const DEFAULT_RELAY_PORT: u16 = 7885;

/// Default relay hostname served over EasyTier intranet split-DNS with Let's Encrypt TLS.
pub const DEFAULT_RELAY_SERVER: &str = "relay.wg.locietta.xyz";

/// Parsed relay server endpoint (`host` + UDP `port`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayEndpoint {
    pub host: String,
    pub port: u16,
}

impl RelayEndpoint {
    /// Parses a relay server address such as `relay.wg.locietta.xyz`,
    /// `relay.wg.locietta.xyz:7885`, `https://relay.wg.locietta.xyz`,
    /// `quic://relay.wg.locietta.xyz:7885`, `10.0.0.1:7885`, or `[::1]:7885`.
    pub fn parse(raw: &str) -> Result<Self> {
        // Chinese input methods easily produce full-width separators.
        let normalized: String = raw
            .trim()
            .chars()
            .map(|c| match c {
                '：' => ':',
                '。' | '．' => '.',
                _ => c,
            })
            .collect();
        let mut s = normalized.as_str();
        ensure!(!s.is_empty(), "中继服务器地址不能为空");
        for prefix in ["quic://", "https://", "http://", "loopcast://"] {
            if s.get(..prefix.len()).is_some_and(|s| s.eq_ignore_ascii_case(prefix)) {
                s = &s[prefix.len()..];
                break;
            }
        }
        s = s.trim_end_matches('/');
        ensure!(
            !s.is_empty() && !s.contains(['/', '?', '#', '@']) && !s.chars().any(char::is_whitespace),
            "中继服务器地址格式无效"
        );

        let (host_raw, port) = if let Some(rest) = s.strip_prefix('[') {
            let (ip, after) = rest.split_once(']').ok_or_else(|| anyhow!("IPv6 地址缺少 ]"))?;
            let ip: IpAddr = ip.parse().map_err(|_| anyhow!("IPv6 地址无效"))?;
            let port = if after.is_empty() {
                DEFAULT_RELAY_PORT
            } else if let Some(p) = after.strip_prefix(':') {
                p.parse::<u16>().map_err(|_| anyhow!("端口号无效"))?
            } else {
                anyhow::bail!("中继服务器地址格式无效");
            };
            (ip.to_string(), port)
        } else if let Ok(ip) = s.parse::<IpAddr>() {
            (ip.to_string(), DEFAULT_RELAY_PORT)
        } else if let Some((h, p)) = s.rsplit_once(':') {
            let port = p.parse::<u16>().map_err(|_| anyhow!("端口号无效"))?;
            (h.to_ascii_lowercase(), port)
        } else {
            (s.to_ascii_lowercase(), DEFAULT_RELAY_PORT)
        };

        ensure!(port != 0, "端口号不能为 0");
        // rustls enforces DNS label syntax and length; a fully qualified
        // name's trailing dot is dropped so it stores and displays canonically.
        rustls::pki_types::ServerName::try_from(host_raw.as_str()).map_err(|_| anyhow!("服务器主机名无效"))?;
        let host = match host_raw.strip_suffix('.') {
            Some(host) if host_raw.parse::<IpAddr>().is_err() => host.to_owned(),
            _ => host_raw,
        };

        Ok(Self { host, port })
    }

    /// Canonical display string (`host` when using the default port, `host:port` otherwise).
    pub fn display(&self) -> String {
        let is_v6 = self.host.contains(':');
        if self.port == DEFAULT_RELAY_PORT {
            if is_v6 {
                format!("[{}]", self.host)
            } else {
                self.host.clone()
            }
        } else if is_v6 {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Hostname or IP string passed as TLS SNI to Quinn.
    pub fn sni(&self) -> &str {
        &self.host
    }
}

/// Validates and canonicalizes a relay server address for display and storage.
pub fn normalize_relay_server(raw: &str) -> Option<String> {
    RelayEndpoint::parse(raw).ok().map(|ep| ep.display())
}

/// Formats a shareable room invite link (`loopcast://<server>/<encoded-room>`).
/// Intentionally omits any room password so secrets are never leaked into copied links.
pub fn format_relay_invite(server: &str, room: &str) -> String {
    let display = normalize_relay_server(server).unwrap_or_else(|| server.trim().to_string());
    let mut encoded = String::with_capacity(room.len() * 3);
    for &b in room.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            encoded.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut encoded, "%{b:02X}");
        }
    }
    format!("loopcast://{display}/{encoded}")
}

/// Parses a `loopcast://<server>/<encoded-room>` invite link.
pub fn parse_relay_invite(raw: &str) -> Option<(String, String)> {
    let raw = raw.trim();
    let rest = raw
        .get(.."loopcast://".len())
        .filter(|scheme| scheme.eq_ignore_ascii_case("loopcast://"))
        .map(|_| &raw["loopcast://".len()..])?;
    let (server_raw, room_enc) = rest.split_once('/')?;
    // Chat clients and launchers sometimes append a slash.
    let room_enc = room_enc.strip_suffix('/').unwrap_or(room_enc);
    if room_enc.contains('/') {
        return None;
    }
    let server = RelayEndpoint::parse(server_raw).ok()?.display();
    let room = percent_decode(room_enc)?;
    if room.trim().is_empty() || room.len() > MAX_ROOM_BYTES {
        return None;
    }
    Some((server, room))
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Events emitted from [`QuicSession`] to the room actor.
pub enum QuicEvent {
    Welcome {
        protected: Option<bool>,
        profiles: bool,
        peer_id: u32,
        room: String,
        peers: Vec<PeerSnapshot>,
        relay_mode: bool,
        cert_sha256: Option<String>,
    },
    Photo(u32, String),
    PeerJoined(PeerSnapshot),
    PeerUpdated(PeerSnapshot),
    PeerLeft(u32),
    Chat {
        from_peer_id: u32,
        id: u64,
        text: String,
    },
    ChatAck(u64),
    WatchersChanged {
        count: u32,
        negotiated_codec: Option<VideoCodec>,
    },
    WatchRejected {
        streamer_id: u32,
        share_id: u64,
        message: String,
    },
    Error(String),
    Disconnected(String),
}

/// Maximum frames buffered between the hardware encoder and QUIC upload task
/// (~200 ms at 60 fps). A newer keyframe evicts stale queued frames immediately.
const OUTBOUND_VIDEO_QUEUE_CAP: usize = 12;

/// Minimum interval between viewer-initiated keyframe requests on decoder backlog overflow.
const DECODER_OVERFLOW_PLI_COOLDOWN: Duration = Duration::from_millis(500);

fn fec_enabled_from_env() -> bool {
    std::env::var("LOOPCAST_DISABLE_FEC")
        .map(|v| v != "1" && !v.eq_ignore_ascii_case("true"))
        .unwrap_or(true)
}

struct ShareFeedbackState {
    paused: Arc<AtomicU32>,
    watcher_count: AtomicU32,
    viewer_ids: Mutex<Vec<u32>>,
    /// `0` = none, otherwise `VideoCodec as u8`.
    negotiated_codec: AtomicU32,
    keyframe_requested: AtomicBool,
    /// Latest relay-reported downlink bottleneck target in bit/s (`0` = none yet).
    target_bitrate_bps: AtomicU32,
    /// Latest streamer-measured uplink QUIC target in bit/s (`0` = none yet).
    uplink_target_bps: AtomicU32,
}

impl Default for ShareFeedbackState {
    fn default() -> Self {
        Self {
            paused: Arc::default(),
            watcher_count: AtomicU32::new(0),
            viewer_ids: Mutex::default(),
            negotiated_codec: AtomicU32::new(0),
            keyframe_requested: AtomicBool::new(false),
            target_bitrate_bps: AtomicU32::new(0),
            uplink_target_bps: AtomicU32::new(0),
        }
    }
}

struct OutboundFrame {
    codec: VideoCodec,
    width: u32,
    height: u32,
    enqueued: Instant,
    timestamp_us: i64,
    keyframe: bool,
    gop_epoch: u64,
    data: Bytes,
}

struct QueueState {
    frames: VecDeque<OutboundFrame>,
    waiting_for_keyframe: bool,
}

struct OutboundVideoQueue {
    state: Mutex<QueueState>,
    /// Exact age of oldest queued video datagram in `VideoSendScheduler` (ms).
    sched_age_ms: AtomicU32,
    gop_epoch: AtomicU64,
    closed: AtomicBool,
    notify: Notify,
}

impl OutboundVideoQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(QueueState {
                frames: VecDeque::with_capacity(OUTBOUND_VIDEO_QUEUE_CAP),
                waiting_for_keyframe: true,
            }),
            sched_age_ms: AtomicU32::new(0),
            gop_epoch: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            notify: Notify::new(),
        })
    }

    /// Pushes an encoded frame. Keyframes immediately evict any queued stale GOP
    /// frames; if delta frames fill the bounded queue, clears the stale tail and
    /// returns `true` to signal that a fresh IDR should be requested.
    fn push(&self, mut frame: OutboundFrame) -> bool {
        let mut q = self.state.lock();
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        if frame.keyframe {
            q.frames.clear();
            q.waiting_for_keyframe = false;
            self.gop_epoch.fetch_add(1, Ordering::AcqRel);
        } else if q.waiting_for_keyframe {
            return false;
        } else if q.frames.len() >= OUTBOUND_VIDEO_QUEUE_CAP {
            q.frames.clear();
            q.waiting_for_keyframe = true;
            self.gop_epoch.fetch_add(1, Ordering::AcqRel);
            self.notify.notify_waiters();
            return true;
        }
        frame.gop_epoch = self.gop_epoch.load(Ordering::Acquire);
        q.frames.push_back(frame);
        drop(q);
        self.notify.notify_one();
        false
    }

    fn age(&self) -> Duration {
        let queued = self
            .state
            .lock()
            .frames
            .front()
            .map_or(Duration::ZERO, |f| f.enqueued.elapsed());
        let sched_age = Duration::from_millis(u64::from(self.sched_age_ms.load(Ordering::Relaxed)));
        queued.max(sched_age)
    }

    fn set_sched_age(&self, delay: Duration) {
        self.sched_age_ms
            .store(delay.as_millis().min(u32::MAX as u128) as u32, Ordering::Relaxed);
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    fn try_pop(&self) -> Option<OutboundFrame> {
        self.state.lock().frames.pop_front()
    }
}

// Each start owns distinct feedback and a unique ticket, including rapid
// stop/start and leave/rejoin while initialization is still on the GPU worker.
static NEXT_SHARE_ID: AtomicU64 = AtomicU64::new(1);

struct ActivePublication {
    feedback: Arc<ShareFeedbackState>,
    queue: Arc<OutboundVideoQueue>,
    fec: Arc<Mutex<HopFecState>>,
    nack_tx: mpsc::UnboundedSender<NackDatagram>,
}

#[derive(Default)]
struct Publication {
    share_id: AtomicU64,
    current: Mutex<Option<ActivePublication>>,
}

impl Publication {
    fn begin(
        &self,
        feedback: Arc<ShareFeedbackState>,
        queue: Arc<OutboundVideoQueue>,
        fec: Arc<Mutex<HopFecState>>,
        nack_tx: mpsc::UnboundedSender<NackDatagram>,
    ) -> u64 {
        let mut current = self.current.lock();
        let id = NEXT_SHARE_ID.fetch_add(1, Ordering::Relaxed);
        *current = Some(ActivePublication {
            feedback,
            queue,
            fec,
            nack_tx,
        });
        self.share_id.store(id, Ordering::Release);
        id
    }

    fn end(&self, id: u64) {
        let mut current = self.current.lock();
        if self.share_id.load(Ordering::Acquire) == id {
            self.share_id.store(0, Ordering::Release);
            if let Some(pub_state) = current.take() {
                pub_state.queue.close();
                pub_state.feedback.watcher_count.store(0, Ordering::Release);
                pub_state.feedback.viewer_ids.lock().clear();
                pub_state.feedback.negotiated_codec.store(0, Ordering::Release);
                pub_state.feedback.keyframe_requested.store(false, Ordering::Release);
                pub_state.feedback.target_bitrate_bps.store(0, Ordering::Release);
                pub_state.feedback.uplink_target_bps.store(0, Ordering::Release);
            }
        }
    }

    fn with_feedback<T>(&self, id: u64, apply: impl FnOnce(&ShareFeedbackState) -> T) -> Option<T> {
        let current = self.current.lock();
        if id != self.share_id.load(Ordering::Acquire) {
            return None;
        }
        current.as_ref().map(|p| apply(&p.feedback))
    }

    fn on_uplink_feedback(&self, fb: &LinkFeedbackDatagram, now: Instant) {
        let current = self.current.lock();
        if fb.share_id == self.share_id.load(Ordering::Acquire)
            && let Some(p) = current.as_ref()
        {
            p.fec.lock().on_feedback(fb, now);
        }
    }

    fn on_uplink_nack(&self, nack: NackDatagram) {
        let current = self.current.lock();
        if nack.share_id == self.share_id.load(Ordering::Acquire)
            && let Some(p) = current.as_ref()
        {
            let _ = p.nack_tx.send(nack);
        }
    }
}

/// Active screen share publishing encoded video GOP streams + screen audio datagrams over QUIC.
pub struct QuicShare {
    pub(crate) paused: Arc<AtomicU32>,
    video: Option<VideoPipeline>,
    publication: Arc<Publication>,
    share_id: u64,
    _audio: Option<AudioCapture>,
    preview: FrameMailbox,
    preview_control: PreviewControl,
    outbound: Arc<OutboundVideoQueue>,
    upload_task: tokio::task::JoinHandle<()>,
    ended: tokio::sync::watch::Receiver<Option<ShareEnd>>,
    previous: std::sync::Mutex<(Instant, u64, u64)>,
    has_audio: Arc<AtomicBool>,
}

impl Drop for QuicShare {
    fn drop(&mut self) {
        self.publication.end(self.share_id);
        self.outbound.close();
        self.upload_task.abort();
    }
}

impl QuicShare {
    pub fn share_id(&self) -> u64 {
        self.share_id
    }

    pub(crate) fn set_quality(&self, profile: crate::video::Profile, max_bitrate_bps: u32) {
        self.video.as_ref().unwrap().set_quality(profile, max_bitrate_bps);
    }

    pub fn info(&self) -> &VideoInfo {
        &self.video.as_ref().unwrap().info
    }

    pub fn supported_codecs(&self) -> &[VideoCodec] {
        &self.info().supported_codecs
    }

    pub fn preview(&self) -> FrameMailbox {
        self.preview.clone()
    }

    pub fn set_preview_max_size(&self, max: Option<(u32, u32)>) {
        self.preview_control.set_max_size(max);
    }

    pub fn stats(&self) -> ShareStats {
        let stats = &self.video.as_ref().unwrap().stats;
        let mut previous = self.previous.lock().unwrap();
        let now = Instant::now();
        let frames = stats.frames.load(Ordering::Relaxed);
        let bytes = stats.bytes.load(Ordering::Relaxed);
        let dt = now.duration_since(previous.0).as_secs_f64().max(f64::EPSILON);
        let result = ShareStats {
            fps: (frames - previous.1) as f64 / dt,
            video_kbps: (bytes - previous.2) as f64 * 0.008 / dt,
            target_kbps: (stats.target_bps.load(Ordering::Relaxed) / 1000) as u32,
            encoder_kbps: (stats.bitrate_bps.load(Ordering::Relaxed) / 1000) as u32,
            keyframes: stats.keyframes.load(Ordering::Relaxed),
            last_keyframe_bytes: stats.last_keyframe_bytes.load(Ordering::Relaxed),
            audio: self.has_audio(),
            width: stats.width.load(Ordering::Relaxed),
            height: stats.height.load(Ordering::Relaxed),
            target_fps: stats.target_fps.load(Ordering::Relaxed),
            codec: VideoCodec::from_u8(stats.codec.load(Ordering::Relaxed) as u8),
            degraded: stats.degraded.load(Ordering::Relaxed),
        };
        *previous = (now, frames, bytes);
        result
    }

    pub fn ended(&self) -> Option<ShareEnd> {
        self.ended.borrow().clone()
    }

    pub fn has_audio(&self) -> bool {
        self.has_audio.load(Ordering::Acquire)
    }

    pub fn active_codec(&self) -> Option<VideoCodec> {
        VideoCodec::from_u8(self.video.as_ref().unwrap().stats.codec.load(Ordering::Relaxed) as u8)
    }

    pub async fn wait_ended(&self) -> ShareEnd {
        let mut rx = self.ended.clone();
        match rx.wait_for(Option::is_some).await {
            Ok(reason) => reason.clone().unwrap(),
            Err(_) => ShareEnd::Error("capture worker exited".into()),
        }
    }

    pub async fn stop(mut self) -> Result<()> {
        self.publication.end(self.share_id);
        self.outbound.close();
        self.upload_task.abort();
        let audio = self._audio.take();
        let video = self.video.take().unwrap();
        self.preview.clear();
        tokio::task::spawn_blocking(move || {
            drop(audio);
            video.stop()
        })
        .await?
    }
}

struct QuicVideoSink {
    queue: Arc<OutboundVideoQueue>,
    feedback: Arc<ShareFeedbackState>,
    session_epoch: Instant,
    last_target: Option<u32>,
}

impl VideoSink for QuicVideoSink {
    fn frame(&mut self, frame: &EncodedFrame, timestamp_us: i64, width: u32, height: u32) {
        self.frame_codec(frame, timestamp_us, width, height, VideoCodec::H264);
    }

    fn session_epoch(&self) -> Option<Instant> {
        Some(self.session_epoch)
    }

    fn frame_codec(&mut self, frame: &EncodedFrame, timestamp_us: i64, width: u32, height: u32, codec: VideoCodec) {
        if self.feedback.paused.load(Ordering::Acquire) != 0 {
            self.feedback.keyframe_requested.store(true, Ordering::Release);
            return;
        }
        let need_idr = self.queue.push(OutboundFrame {
            codec,
            width,
            height,
            enqueued: Instant::now(),
            timestamp_us,
            keyframe: frame.keyframe,
            gop_epoch: 0,
            data: Bytes::copy_from_slice(&frame.data),
        });
        if need_idr {
            self.feedback.keyframe_requested.store(true, Ordering::Release);
        }
    }

    fn frame_owned(&mut self, frame: EncodedFrame, timestamp_us: i64, width: u32, height: u32, codec: VideoCodec) {
        if self.feedback.paused.load(Ordering::Acquire) != 0 {
            self.feedback.keyframe_requested.store(true, Ordering::Release);
            return;
        }
        let need_idr = self.queue.push(OutboundFrame {
            codec,
            width,
            height,
            enqueued: Instant::now(),
            timestamp_us,
            keyframe: frame.keyframe,
            gop_epoch: 0,
            data: Bytes::from(frame.data),
        });
        if need_idr {
            self.feedback.keyframe_requested.store(true, Ordering::Release);
        }
    }

    fn keyframe_requested(&mut self) -> bool {
        self.feedback.keyframe_requested.swap(false, Ordering::AcqRel)
    }

    fn idle(&self) -> bool {
        self.feedback.paused.load(Ordering::Acquire) != 0 || self.feedback.watcher_count.load(Ordering::Relaxed) == 0
    }

    fn target_bitrate(&mut self) -> Option<u32> {
        let downlink = self.feedback.target_bitrate_bps.load(Ordering::Relaxed);
        let uplink = self.feedback.uplink_target_bps.load(Ordering::Relaxed);
        let next = match (downlink, uplink) {
            (0, 0) => return None,
            (d, 0) => d,
            (0, u) => u,
            (d, u) => d.min(u),
        };
        if self.last_target == Some(next) {
            return None;
        }
        self.last_target = Some(next);
        Some(next)
    }

    fn desired_codec(&mut self) -> Option<VideoCodec> {
        let raw = self.feedback.negotiated_codec.load(Ordering::Relaxed) as u8;
        VideoCodec::from_u8(raw)
    }
}

fn keyframe_requester(
    ctrl_tx: mpsc::UnboundedSender<ClientMsg>,
    streamer_id: u32,
    share_id: u64,
) -> Arc<dyn Fn() + Send + Sync> {
    let last = Mutex::new(None);
    Arc::new(move || {
        let now = Instant::now();
        let mut last = last.lock();
        if last.is_none_or(|prev| now.saturating_duration_since(prev) >= DECODER_OVERFLOW_PLI_COOLDOWN) {
            *last = Some(now);
            send_reliable(&ctrl_tx, ClientMsg::RequestKeyframe { streamer_id, share_id });
        }
    })
}

struct WatchedStream {
    share_id: u64,
    player: Arc<HardwareVideoPlayer>,
    reassembler: Mutex<VideoReassembler>,
    request_keyframe: Arc<dyn Fn() + Send + Sync>,
    _timer_guard: crate::timer::HighResTimerGuard,
}

struct PeerMediaState {
    share_id: u64,
    encode_codecs: Vec<VideoCodec>,
}

type AudioDecoders = Mutex<HashMap<(u32, AudioKind), opus::OpusAudioDecoder>>;

#[derive(Default)]
struct RemoteMedia {
    peers: HashMap<u32, PeerMediaState>,
    watched: HashMap<u32, Arc<WatchedStream>>,
}

impl RemoteMedia {
    fn audio_allowed(&self, sender_id: u32, kind: AudioKind, share_id: u64) -> bool {
        self.peers.contains_key(&sender_id)
            && (kind != AudioKind::ScreenAudio || self.watched.get(&sender_id).is_some_and(|s| s.share_id == share_id))
    }

    fn remove_watch(
        &mut self,
        decoders: &mut HashMap<(u32, AudioKind), opus::OpusAudioDecoder>,
        id: u32,
        voice: Option<&VoiceEngine>,
    ) -> Option<u64> {
        decoders.remove(&(id, AudioKind::ScreenAudio));
        if let Some(v) = voice {
            v.remove_remote(&playback_key(id, AudioKind::ScreenAudio));
        }
        let stream = self.watched.remove(&id)?;
        stream.player.end();
        Some(stream.share_id)
    }

    fn remove_watch_if_share(
        &mut self,
        decoders: &mut HashMap<(u32, AudioKind), opus::OpusAudioDecoder>,
        id: u32,
        share_id: u64,
        voice: Option<&VoiceEngine>,
    ) -> bool {
        if self
            .watched
            .get(&id)
            .is_some_and(|s| share_id == 0 || s.share_id == share_id)
        {
            self.remove_watch(decoders, id, voice);
            return true;
        }
        false
    }
}

/// Decodes one audio datagram without holding `media` during Opus CPU work,
/// while re-checking membership/share_id under `media` before mixer delivery.
/// Lock ordering: always `audio_decoders` before `media`.
fn receive_audio_datagram(
    audio_decoders: &AudioDecoders,
    media: &Mutex<RemoteMedia>,
    v: &VoiceEngine,
    pkt: AudioDatagram,
) -> Result<()> {
    let h = pkt.header;
    let mut decoders = audio_decoders.lock();
    if !media.lock().audio_allowed(h.sender_id, h.kind, h.share_id) {
        return Ok(());
    }
    let key = (h.sender_id, h.kind);
    if decoders.get(&key).is_none_or(|dec| dec.channels() != h.channels) {
        decoders.insert(key, opus::OpusAudioDecoder::new(h.channels)?);
    }
    let decoder = decoders.get_mut(&key).unwrap();
    let stereo = decoder.decode_timestamped(h.seq, h.timestamp_ms, &pkt.payload)?;
    let last_ts = decoder.last_timestamp_ms;
    if !stereo.is_empty() {
        let media = media.lock();
        if media.audio_allowed(h.sender_id, h.kind, h.share_id) {
            play_pcm(v, &media.watched, key, &stereo, last_ts);
        }
    }
    Ok(())
}

fn playback_key(id: u32, kind: AudioKind) -> PlaybackKey {
    PlaybackKey {
        identity: id.to_string(),
        kind: match kind {
            AudioKind::Voice => StreamKind::Voice,
            AudioKind::ScreenAudio => StreamKind::ScreenAudio,
        },
    }
}

fn play_pcm(
    v: &VoiceEngine,
    watched: &HashMap<u32, Arc<WatchedStream>>,
    (id, kind): (u32, AudioKind),
    stereo: &[i16],
    timestamp_ms: u32,
) {
    if !stereo.is_empty() {
        let key = playback_key(id, kind);
        let buffered_us = v.push_remote_pcm_and_sync(key, stereo);
        if kind == AudioKind::ScreenAudio
            && let Some(stream) = watched.get(&id)
            && let Some(buffered_us) = buffered_us
        {
            stream.player.sync_screen_audio(timestamp_ms, buffered_us);
        }
    }
}

fn send_audio(conn: &Connection, pkt: AudioDatagram, failures: &AtomicU64) {
    let result = pkt.encode().and_then(|raw| {
        ensure!(
            conn.max_datagram_size().is_some_and(|max| raw.len() <= max),
            "audio datagram exceeds path MTU"
        );
        conn.send_datagram(raw)?;
        Ok(())
    });
    if let Err(e) = result {
        let count = failures.fetch_add(1, Ordering::Relaxed) + 1;
        if count.is_power_of_two() {
            warn!("QUIC audio datagram send failures: {count} ({e})");
        }
    }
}

fn send_reliable(tx: &mpsc::UnboundedSender<ClientMsg>, msg: ClientMsg) {
    if tx.send(msg).is_err() {
        warn!("QUIC control writer closed");
    }
}

/// Active QUIC client connection to `loopcast-relay` (or a QUIC peer hub).
pub struct QuicSession {
    pub events: mpsc::Receiver<QuicEvent>,
    endpoint: Endpoint,
    conn: Connection,
    ctrl_tx: mpsc::UnboundedSender<ClientMsg>,
    audio_tx: mpsc::Sender<AudioDatagram>,
    publication: Arc<Publication>,
    session_epoch: Instant,
    mic_attached: bool,
    /// Always locked before `media` when both locks are required.
    audio_decoders: Arc<AudioDecoders>,
    media: Arc<Mutex<RemoteMedia>>,
    voice: Option<VoiceEngine>,
    encode_codecs: Vec<VideoCodec>,
    decode_codecs: Vec<VideoCodec>,
    preferred_gpu: Mutex<Option<String>>,
    health: Mutex<LinkHealthTracker>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for QuicSession {
    fn drop(&mut self) {
        self.clear_share();
        {
            let mut decoders = self.audio_decoders.lock();
            let mut media = self.media.lock();
            for stream in media.watched.values() {
                stream.player.end();
            }
            if let Some(v) = &self.voice {
                for id in media.peers.keys() {
                    v.remove_peer_remotes(&id.to_string());
                }
            }
            decoders.clear();
            *media = RemoteMedia::default();
        }
        if self.mic_attached
            && let Some(v) = &self.voice
        {
            v.set_mic_pcm_sink(None);
        }
        for t in self.tasks.drain(..) {
            t.abort();
        }
        self.conn.close(VarInt::from_u32(0), b"leave");
        self.endpoint.close(VarInt::from_u32(0), b"leave");
    }
}

impl QuicSession {
    pub async fn connect(
        server: &str,
        cert_sha256: Option<&str>,
        room: String,
        room_secret: String,
        display_name: String,
        voice: Option<VoiceEngine>,
    ) -> Result<Self> {
        let secret = Zeroizing::new(room_secret);
        Self::connect_borrowed(server, cert_sha256, room, &secret, display_name, voice, None).await
    }

    pub(crate) async fn connect_borrowed(
        server: &str,
        cert_sha256: Option<&str>,
        room: String,
        room_secret: &str,
        display_name: String,
        voice: Option<VoiceEngine>,
        preferred_gpu: Option<String>,
    ) -> Result<Self> {
        ensure!(
            !room.trim().is_empty()
                && room.len() <= MAX_ROOM_BYTES
                && !display_name.trim().is_empty()
                && display_name.len() <= MAX_DISPLAY_NAME_BYTES,
            "房间名或昵称无效"
        );
        let parsed = RelayEndpoint::parse(server)?;
        let addr = resolve_relay_addr(&parsed).await?;
        let (client_cfg, observed_sha256) = tls::build_client_config(cert_sha256)?;
        let bind_addr: SocketAddr = match addr.ip() {
            IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0),
        };
        let endpoint = tls::bind_client_endpoint(bind_addr, client_cfg).context("bind QUIC client UDP socket")?;

        let conn = tokio::time::timeout(Duration::from_secs(10), endpoint.connect(addr, parsed.sni())?)
            .await
            .context("连接服务器超时")?
            .context("TLS/QUIC 握手失败")?;

        let (mut ctrl_send, mut ctrl_recv) = conn.open_bi().await.context("open control stream")?;
        let _ = ctrl_send.set_priority(PRIORITY_CONTROL);
        let gpu_pref = preferred_gpu.clone();
        let (encode_codecs, decode_codecs) = tokio::task::spawn_blocking(move || {
            let luid = crate::gpu::resolve_preferred_luid(gpu_pref.as_deref());
            (
                detect_hardware_encode_codecs_for_gpu(luid),
                detect_hardware_decode_codecs_for_gpu(luid),
            )
        })
        .await
        .unwrap_or_else(|_| (vec![VideoCodec::H264], vec![VideoCodec::H264]));
        info!(
            "quic: connected to {} ({addr}, encode={encode_codecs:?}, decode={decode_codecs:?})",
            parsed.display()
        );

        let mut hello = ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
            room,
            room_secret: room_secret.to_owned(),
            display_name,
            encode_codecs: encode_codecs.clone(),
            decode_codecs: decode_codecs.clone(),
        };
        {
            let encoded = encode_control(&hello);
            if let ClientMsg::Hello { room_secret, .. } = &mut hello {
                room_secret.zeroize();
            }
            let bytes = Zeroizing::new(encoded?);
            ctrl_send.write_all(&bytes).await?;
        }

        let (event_tx, events) = mpsc::channel::<QuicEvent>(128);
        // One FIFO preserves ordering across presence, subscription and PLI
        // transitions even when the QUIC writer is waiting for stream credit.
        let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<ClientMsg>();
        let publication = Arc::new(Publication::default());
        let audio_decoders: Arc<AudioDecoders> = Arc::new(Mutex::new(HashMap::new()));
        let media = Arc::new(Mutex::new(RemoteMedia::default()));
        let session_epoch = Instant::now();
        let mut tasks = Vec::new();

        // Outbound control writer.
        let writer_conn = conn.clone();
        tasks.push(tokio::spawn(async move {
            while let Some(msg) = ctrl_rx.recv().await {
                let Ok(bytes) = encode_control(&msg) else {
                    continue;
                };
                if !matches!(
                    tokio::time::timeout(Duration::from_secs(10), ctrl_send.write_all(&bytes)).await,
                    Ok(Ok(()))
                ) {
                    writer_conn.close(1u32.into(), b"control write failed");
                    break;
                }
            }
            let _ = ctrl_send.finish();
        }));

        // Inbound control reader.
        {
            let event_tx = event_tx.clone();
            let publication = publication.clone();
            let audio_decoders = audio_decoders.clone();
            let media = media.clone();
            let voice = voice.clone();
            let observed = observed_sha256.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    match read_control_msg::<ServerMsg>(&mut ctrl_recv).await {
                        Ok(Some(msg)) => {
                            let ev = match msg {
                                ServerMsg::Welcome {
                                    protected,
                                    profiles,
                                    peer_id,
                                    room,
                                    peers,
                                    relay_mode,
                                } => QuicEvent::Welcome {
                                    protected,
                                    profiles,
                                    peer_id,
                                    room,
                                    peers,
                                    relay_mode,
                                    cert_sha256: observed.lock().clone(),
                                },
                                ServerMsg::PeerJoined(p) => QuicEvent::PeerJoined(p),
                                ServerMsg::PeerUpdated(p) => QuicEvent::PeerUpdated(p),
                                ServerMsg::Photo { peer_id, photo } => QuicEvent::Photo(peer_id, photo),
                                ServerMsg::PeerLeft { peer_id } => QuicEvent::PeerLeft(peer_id),
                                ServerMsg::Chat { from_peer_id, id, text } => {
                                    QuicEvent::Chat { from_peer_id, id, text }
                                }
                                ServerMsg::ChatAck { id } => QuicEvent::ChatAck(id),
                                ServerMsg::WatchersChanged {
                                    share_id,
                                    count,
                                    viewer_ids,
                                    negotiated_codec,
                                } => {
                                    publication.with_feedback(share_id, |feedback| {
                                        *feedback.viewer_ids.lock() = viewer_ids;
                                        feedback.watcher_count.store(count, Ordering::Relaxed);
                                        feedback
                                            .negotiated_codec
                                            .store(negotiated_codec.map_or(0, |c| c as u32), Ordering::Relaxed);
                                        if count == 0 {
                                            feedback.target_bitrate_bps.store(0, Ordering::Release);
                                            feedback.uplink_target_bps.store(0, Ordering::Release);
                                        }
                                    });
                                    QuicEvent::WatchersChanged {
                                        count,
                                        negotiated_codec,
                                    }
                                }
                                ServerMsg::RequestKeyframe { share_id } => {
                                    publication.with_feedback(share_id, |feedback| {
                                        feedback.keyframe_requested.store(true, Ordering::Release)
                                    });
                                    continue;
                                }
                                ServerMsg::BitrateFeedback {
                                    share_id,
                                    min_target_bps,
                                    ..
                                } => {
                                    publication.with_feedback(share_id, |feedback| {
                                        feedback.target_bitrate_bps.store(min_target_bps, Ordering::Relaxed)
                                    });
                                    continue;
                                }
                                ServerMsg::WatchRejected {
                                    streamer_id,
                                    share_id,
                                    message,
                                } => {
                                    let mut decoders = audio_decoders.lock();
                                    media.lock().remove_watch_if_share(
                                        &mut decoders,
                                        streamer_id,
                                        share_id,
                                        voice.as_ref(),
                                    );
                                    QuicEvent::WatchRejected {
                                        streamer_id,
                                        share_id,
                                        message,
                                    }
                                }
                                ServerMsg::Error { message } => QuicEvent::Error(message),
                            };
                            if event_tx.send(ev).await.is_err() {
                                break;
                            }
                        }
                        Ok(None) => {
                            let _ = event_tx.send(QuicEvent::Disconnected("中继连接已关闭".into())).await;
                            break;
                        }
                        Err(e) => {
                            let _ = event_tx
                                .send(QuicEvent::Disconnected(format!("控制通道中断：{e}")))
                                .await;
                            break;
                        }
                    }
                }
            }));
        }

        // Dedicated audio datagram sender so real-time WASAPI capture threads
        // never block on Quinn's connection mutex during heavy video upload.
        let (audio_tx, mut audio_rx) = mpsc::channel::<AudioDatagram>(64);
        {
            let conn = conn.clone();
            tasks.push(tokio::spawn(async move {
                let failures = AtomicU64::new(0);
                while let Some(pkt) = audio_rx.recv().await {
                    if conn.close_reason().is_some() {
                        break;
                    }
                    send_audio(&conn, pkt, &failures);
                }
            }));
        }

        // Unified QUIC datagram receiver & adaptive maintenance task (handles audio,
        // v4 video symbols, selective NACK, link feedback, and jitter-buffer drain).
        {
            let conn = conn.clone();
            let audio_decoders = audio_decoders.clone();
            let media = media.clone();
            let publication = publication.clone();
            let voice = voice.clone();
            let enable_nack = fec_enabled_from_env();
            tasks.push(tokio::spawn(async move {
                let mut cached_rtt = Duration::from_millis(30);
                let mut drained: Vec<((u32, AudioKind), Vec<i16>, u32)> = Vec::new();
                let mut streams: Vec<Arc<WatchedStream>> = Vec::new();
                let mut next_tick = tokio::time::Instant::now() + Duration::from_millis(100);
                let mut fast_tick = false;
                loop {
                    tokio::select! {
                        raw = conn.read_datagram() => {
                            let Ok(raw) = raw else { break };
                            let Some(&magic) = raw.first() else { continue };
                            let now = Instant::now();
                            match magic {
                                AUDIO_DATAGRAM_MAGIC => {
                                    if let Some(v) = &voice
                                        && let Ok(pkt) = AudioDatagram::decode(raw)
                                    {
                                        let _ = receive_audio_datagram(&audio_decoders, &media, v, pkt);
                                        if !fast_tick && audio_decoders.lock().values().any(|d| d.has_pending()) {
                                            fast_tick = true;
                                            next_tick = tokio::time::Instant::now() + Duration::from_millis(3);
                                        }
                                    }
                                }
                                VIDEO_DATAGRAM_MAGIC => {
                                    if let Ok(pkt) = VideoSymbolDatagram::decode(raw) {
                                        let stream = {
                                            let m = media.lock();
                                            m.watched
                                                .get(&pkt.header.streamer_id)
                                                .filter(|s| s.share_id == pkt.header.share_id)
                                                .cloned()
                                        };
                                        if let Some(stream) = stream {
                                            if !fast_tick {
                                                fast_tick = true;
                                                next_tick = tokio::time::Instant::now() + Duration::from_millis(3);
                                            }
                                            let (ready, nacks) = {
                                                let mut r = stream.reassembler.lock();
                                                let ready = r.on_datagram(pkt, now);
                                                let nacks = r.poll_nacks(now, cached_rtt, enable_nack);
                                                (ready, nacks)
                                            };
                                            for nack in nacks {
                                                let _ = conn.send_datagram(nack.encode());
                                            }
                                            if !ready.is_empty() {
                                                deliver_reassembled_frames(&stream, ready);
                                            }
                                        }
                                    }
                                }
                                NACK_DATAGRAM_MAGIC => {
                                    if let Ok(nack) = NackDatagram::decode(&raw) {
                                        publication.on_uplink_nack(nack);
                                    }
                                }
                                LINK_FB_DATAGRAM_MAGIC => {
                                    if let Ok(fb) = LinkFeedbackDatagram::decode(&raw) {
                                        publication.on_uplink_feedback(&fb, now);
                                    }
                                }
                                _ => {}
                            }
                        }
                        _ = tokio::time::sleep_until(next_tick) => {
                            let now = Instant::now();
                            let mut any_audio_pending = false;
                            if let Some(v) = &voice {
                                drained.clear();
                                let mut decoders = audio_decoders.lock();
                                for (&key, decoder) in decoders.iter_mut() {
                                    if let Ok(stereo) = decoder.drain_ready(now)
                                        && !stereo.is_empty()
                                    {
                                        drained.push((key, stereo, decoder.last_timestamp_ms));
                                    }
                                    if decoder.has_pending() {
                                        any_audio_pending = true;
                                    }
                                }
                                drop(decoders);
                                if !drained.is_empty() {
                                    let media = media.lock();
                                    for (key, stereo, ts) in drained.drain(..) {
                                        let allowed = media.peers.contains_key(&key.0)
                                            && (key.1 != AudioKind::ScreenAudio || media.watched.contains_key(&key.0));
                                        if allowed {
                                            play_pcm(v, &media.watched, key, &stereo, ts);
                                        }
                                    }
                                }
                            }
                            streams.clear();
                            {
                                let m = media.lock();
                                streams.extend(m.watched.values().cloned());
                            }
                            let has_watched = !streams.is_empty();
                            if has_watched {
                                let rtt = conn.stats().path.rtt;
                                cached_rtt = rtt;
                                for stream in streams.drain(..) {
                                    let actions = stream.reassembler.lock().poll_maintenance(now, rtt, enable_nack);
                                    for nack in actions.nacks {
                                        let _ = conn.send_datagram(nack.encode());
                                    }
                                    if let Some(fb) = actions.feedback {
                                        let _ = conn.send_datagram(fb.encode());
                                    }
                                    if actions.request_keyframe {
                                        (stream.request_keyframe)();
                                    }
                                    deliver_reassembled_frames(&stream, actions.ready_frames);
                                }
                            }
                            fast_tick = has_watched || any_audio_pending;
                            let interval = if fast_tick {
                                Duration::from_millis(3)
                            } else {
                                Duration::from_millis(100)
                            };
                            next_tick = tokio::time::Instant::now() + interval;
                        }
                    }
                }
            }));
        }

        // Periodic streamer-side uplink congestion sensing based on the local
        // sending QUIC path (BBR cwnd, RTT, packet loss, and exact scheduler age).
        {
            let conn = conn.clone();
            let publication = publication.clone();
            tasks.push(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_millis(250));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut link = LinkSample::default();
                loop {
                    ticker.tick().await;
                    let now = Instant::now();
                    let st = conn.stats();
                    let metrics = conn.congestion_state().metrics();
                    let current = publication.current.lock();
                    let age = current.as_ref().map_or(Duration::ZERO, |p| p.queue.age());
                    let sample = link.update(
                        Counters {
                            at: now,
                            sent: st.path.sent_packets,
                            lost: st.path.lost_packets,
                            bytes: st.udp_tx.bytes,
                        },
                        metrics.congestion_window,
                        metrics.pacing_rate,
                        st.path.rtt,
                        age,
                    );
                    if let Some(pub_state) = current.as_ref() {
                        if pub_state.feedback.watcher_count.load(Ordering::Relaxed) == 0 {
                            pub_state.feedback.uplink_target_bps.store(0, Ordering::Relaxed);
                        } else if let Some(sample) = sample {
                            let loss_rate = f64::from(sample.loss_ppm) / 1_000_000.0;
                            let congested = link.is_queueing_congested();
                            let fec_overhead = {
                                let mut fec = pub_state.fec.lock();
                                fec.on_local_path_sample(loss_rate, congested, now);
                                fec.overhead_ratio()
                            };
                            let video_bps = deduct_fec_budget(sample.bps, fec_overhead);
                            pub_state.feedback.uplink_target_bps.store(video_bps, Ordering::Relaxed);
                        }
                    }
                }
            }));
        }

        let init_stats = conn.stats();
        let health = Mutex::new(LinkHealthTracker::new(
            init_stats.path.sent_packets,
            init_stats.path.lost_packets,
        ));

        Ok(Self {
            events,
            endpoint,
            conn,
            ctrl_tx,
            audio_tx,
            publication,
            session_epoch,
            mic_attached: false,
            audio_decoders,
            media,
            voice,
            encode_codecs,
            decode_codecs,
            preferred_gpu: Mutex::new(preferred_gpu),
            health,
            tasks,
        })
    }

    /// Samples this client's QUIC connection RTT and smoothed packet loss.
    pub fn sample_network_stats(&self) -> NetworkStats {
        let st = self.conn.stats();
        self.health
            .lock()
            .sample(st.path.sent_packets, st.path.lost_packets, st.path.rtt)
    }

    pub fn set_preferred_gpu(&self, gpu: Option<String>) {
        *self.preferred_gpu.lock() = gpu;
    }

    pub fn send(&self, msg: ClientMsg) {
        send_reliable(&self.ctrl_tx, msg);
    }

    pub fn attach_mic_sink(&mut self) -> Result<()> {
        // Hook microphone PCM into QUIC voice datagrams (Opus 32 kbps VBR + DTX + FEC).
        if let Some(v) = &self.voice {
            let audio_tx = self.audio_tx.clone();
            let seq = Arc::new(AtomicU16::new(0));
            let started = self.session_epoch;
            let opus_enc = Mutex::new(opus::OpusAudioEncoder::voice().context("create Opus voice encoder")?);
            v.set_mic_pcm_sink(Some(Arc::new(move |mono: &[i16]| {
                let Ok(Some(payload)) = opus_enc.lock().encode_frame(mono) else {
                    return;
                };
                let pkt = AudioDatagram {
                    header: AudioDatagramHeader {
                        kind: AudioKind::Voice,
                        codec: AudioCodec::Opus,
                        channels: 1,
                        sender_id: 0,
                        share_id: 0,
                        seq: seq.fetch_add(1, Ordering::Relaxed),
                        timestamp_ms: started.elapsed().as_millis() as u32,
                    },
                    payload: Bytes::from(payload),
                };
                let _ = audio_tx.try_send(pkt);
            })));
            self.mic_attached = true;
        }

        Ok(())
    }

    pub fn update_peer(&self, snap: &PeerSnapshot) -> bool {
        let share_id = if snap.sharing { snap.share_id } else { 0 };
        // Fast path for telemetry-only updates (e.g. periodic signal bars): avoid
        // locking `audio_decoders` or cloning `encode_codecs` when media state is unchanged.
        {
            let media = self.media.lock();
            if media
                .peers
                .get(&snap.peer_id)
                .is_some_and(|old| old.share_id == share_id && old.encode_codecs == snap.encode_codecs)
            {
                return false;
            }
        }
        let mut decoders = self.audio_decoders.lock();
        let mut media = self.media.lock();
        let previous = media.peers.insert(
            snap.peer_id,
            PeerMediaState {
                share_id,
                encode_codecs: snap.encode_codecs.clone(),
            },
        );
        if previous.is_some_and(|old| old.share_id != share_id) {
            media.remove_watch(&mut decoders, snap.peer_id, self.voice.as_ref());
            return true;
        }
        false
    }

    pub fn peer_left(&self, id: u32) {
        let mut decoders = self.audio_decoders.lock();
        let mut media = self.media.lock();
        media.peers.remove(&id);
        media.remove_watch(&mut decoders, id, self.voice.as_ref());
        decoders.remove(&(id, AudioKind::Voice));
        if let Some(v) = &self.voice {
            v.remove_peer_remotes(&id.to_string());
        }
    }

    /// Total QUIC datagrams received on this session connection (voice + screen audio).
    pub fn received_datagrams(&self) -> u64 {
        self.conn.stats().frame_rx.datagram
    }

    pub fn watch(&self, streamer_id: u32) -> Result<RemoteVideo> {
        let share_id = {
            let media = self.media.lock();
            let peer = media
                .peers
                .get(&streamer_id)
                .filter(|p| p.share_id != 0)
                .context("共享已结束")?;
            if !peer.encode_codecs.is_empty() && !self.decode_codecs.is_empty() {
                ensure!(
                    loopcast_proto::negotiate_video_codec(&peer.encode_codecs, &[&self.decode_codecs]).is_some(),
                    "没有共同支持的视频编码格式"
                );
            }
            peer.share_id
        };
        let request_keyframe = keyframe_requester(self.ctrl_tx.clone(), streamer_id, share_id);
        let preferred_gpu = crate::gpu::resolve_preferred_luid(self.preferred_gpu.lock().as_deref());
        let player = Arc::new(HardwareVideoPlayer::start_with_pli_and_gpu(
            format!("peer-{streamer_id}"),
            request_keyframe.clone(),
            preferred_gpu,
        )?);
        let remote = RemoteVideo::from_hardware(player.clone());
        let mut media = self.media.lock();
        ensure!(
            media.peers.get(&streamer_id).is_some_and(|p| p.share_id == share_id),
            "共享已结束或已更换"
        );
        media.watched.insert(
            streamer_id,
            Arc::new(WatchedStream {
                share_id,
                player,
                reassembler: Mutex::new(VideoReassembler::new(streamer_id, share_id, Instant::now())),
                request_keyframe,
                _timer_guard: crate::timer::HighResTimerGuard::acquire(),
            }),
        );
        self.send(ClientMsg::Watch {
            streamer_id,
            share_id,
            subscribe: true,
        });
        Ok(remote)
    }

    pub fn unwatch(&self, streamer_id: u32, notify_server: bool) {
        let mut decoders = self.audio_decoders.lock();
        if let Some(share_id) = self
            .media
            .lock()
            .remove_watch(&mut decoders, streamer_id, self.voice.as_ref())
            && notify_server
        {
            self.send(ClientMsg::Watch {
                streamer_id,
                share_id,
                subscribe: false,
            });
        }
    }

    pub(crate) fn share_id(&self) -> u64 {
        self.publication.share_id.load(Ordering::Acquire)
    }

    pub(crate) fn viewers(&self) -> Option<(u32, Vec<u32>)> {
        self.publication.with_feedback(self.share_id(), |f| {
            (f.watcher_count.load(Ordering::Acquire), f.viewer_ids.lock().clone())
        })
    }

    pub(crate) fn clear_share(&self) {
        self.publication.end(self.share_id());
    }

    /// Starts hardware capture/encoding (AV1/HEVC/H.264) and streams per-GOP over QUIC.
    pub fn start_share(
        &self,
        opts: ShareOptions,
        preview_control: PreviewControl,
    ) -> impl Future<Output = Result<QuicShare>> + Send + 'static + use<> {
        let preview = FrameMailbox::new_gpu_capable();
        let worker_preview = preview.clone();
        let worker_ctrl = preview_control.clone();
        let outbound = OutboundVideoQueue::new();
        let worker_queue = outbound.clone();
        let (end_tx, ended) = tokio::sync::watch::channel(None);

        let initial_codec = self.encode_codecs.first().copied().unwrap_or(VideoCodec::H264);
        let feedback = Arc::new(ShareFeedbackState::default());
        let fec = Arc::new(Mutex::new(HopFecState::new(fec_enabled_from_env())));
        let (nack_tx, nack_rx) = mpsc::unbounded_channel::<NackDatagram>();
        let publication = self.publication.clone();
        self.clear_share();
        let share_id = publication.begin(feedback.clone(), outbound.clone(), fec.clone(), nack_tx);
        let paused = feedback.paused.clone();
        let feedback_audio = feedback.clone();
        let session_epoch = self.session_epoch;
        let audio_tx = self.audio_tx.clone();
        let conn = self.conn.clone();
        let has_audio = Arc::new(AtomicBool::new(opts.audio.is_some()));
        let audio_active = has_audio.clone();
        async move {
            struct ShareStartGuard {
                publication: Arc<Publication>,
                share_id: u64,
                disarmed: bool,
            }
            impl Drop for ShareStartGuard {
                fn drop(&mut self) {
                    if !self.disarmed {
                        self.publication.end(self.share_id);
                    }
                }
            }
            let mut guard = ShareStartGuard {
                publication: publication.clone(),
                share_id,
                disarmed: false,
            };
            // Switching may wait for the old encoder. A stop or disconnect
            // during that wait must not open the new capture devices.
            ensure!(publication.with_feedback(share_id, |_| ()).is_some(), "共享已取消");
            let (video, audio) = tokio::task::spawn_blocking(move || -> Result<_> {
                let sink = QuicVideoSink {
                    queue: worker_queue,
                    feedback,
                    session_epoch,
                    last_target: None,
                };
                let video_end = end_tx.clone();
                let video = VideoPipeline::start_observed_codec(
                    opts.video,
                    initial_codec,
                    Some(worker_preview),
                    worker_ctrl,
                    move |_| sink,
                    move |result| {
                        if let Err(e) = result {
                            let reason = if e.is::<crate::capture::SourceClosed>() {
                                ShareEnd::SourceClosed
                            } else {
                                ShareEnd::Error(format!("{e:#}"))
                            };
                            let _ = video_end.send(Some(reason));
                        }
                    },
                )?;
                let audio = opts.audio.and_then(|target| {
                    let seq = AtomicU16::new(0);
                    let active = audio_active.clone();
                    let active_watchers = feedback_audio.clone();
                    opus::OpusAudioEncoder::screen_audio_with_frame_ms(20)
                        .and_then(|mut opus_enc| {
                            AudioCapture::start_gated(
                                target,
                                move || {
                                    active_watchers.paused.load(Ordering::Acquire) == 0
                                        && active_watchers.watcher_count.load(Ordering::Relaxed) > 0
                                },
                                move |chunk| {
                                    // Don't encode or upload screen audio when nobody is watching.
                                    if feedback_audio.paused.load(Ordering::Acquire) != 0
                                        || feedback_audio.watcher_count.load(Ordering::Relaxed) == 0
                                    {
                                        return Ok(());
                                    }
                                    let timestamp_ms = session_epoch.elapsed().as_millis() as u32;
                                    let Some(payload) = opus_enc.encode_frame(&chunk)? else {
                                        return Ok(());
                                    };
                                    let pkt = AudioDatagram {
                                        header: AudioDatagramHeader {
                                            kind: AudioKind::ScreenAudio,
                                            codec: AudioCodec::Opus,
                                            channels: 2,
                                            sender_id: 0,
                                            share_id,
                                            seq: seq.fetch_add(1, Ordering::Relaxed),
                                            timestamp_ms,
                                        },
                                        payload: Bytes::from(payload),
                                    };
                                    let _ = audio_tx.try_send(pkt);
                                    Ok(())
                                },
                                move |err| {
                                    active.store(false, Ordering::Release);
                                    warn!("screen audio stopped, continuing video: {err:#}");
                                },
                            )
                        })
                        .map_err(|err| {
                            audio_active.store(false, Ordering::Release);
                            warn!("screen audio unavailable, continuing video: {err:#}");
                        })
                        .ok()
                });
                Ok((video, audio))
            })
            .await??;

            let upload_task = tokio::spawn(drive_video_upload(
                conn,
                outbound.clone(),
                share_id,
                fec,
                nack_rx,
                video.stats.clone(),
            ));
            let stats = &video.stats;
            let previous = std::sync::Mutex::new((
                Instant::now(),
                stats.frames.load(Ordering::Relaxed),
                stats.bytes.load(Ordering::Relaxed),
            ));
            guard.disarmed = true;
            Ok(QuicShare {
                paused,
                video: Some(video),
                publication,
                share_id,
                _audio: audio,
                preview,
                preview_control,
                outbound,
                upload_task,
                ended,
                previous,
                has_audio,
            })
        }
    }
}

fn deliver_reassembled_frames(stream: &WatchedStream, frames: Vec<ReassembledFrame>) {
    for frame in frames {
        let ok = stream.player.push(EncodedVideoPacket {
            gop_id: u64::from(frame.gop_id),
            color_flags: frame.color_flags,
            codec: frame.codec,
            width: u32::from(frame.width),
            height: u32::from(frame.height),
            fps: u32::from(frame.fps),
            timestamp_us: frame.timestamp_us,
            keyframe: frame.keyframe,
            data: frame.data,
        });
        if !ok {
            debug!(
                "hardware decoder backlog full for peer {}; invalidating chain and requesting keyframe",
                frame.streamer_id
            );
            stream.reassembler.lock().invalidate_chain();
            (stream.request_keyframe)();
            break;
        }
    }
}

/// Protocol v4 unified deadline-aware video datagram uploader with adaptive
/// GF(2^8) RS parity, 4-block intra-frame interleaving, selective NACK cache,
/// and reserved Quinn datagram buffer headroom for Opus audio.
async fn drive_video_upload(
    conn: Connection,
    queue: Arc<OutboundVideoQueue>,
    share_id: u64,
    fec: Arc<Mutex<HopFecState>>,
    mut nack_rx: mpsc::UnboundedReceiver<NackDatagram>,
    stats: Arc<crate::video::VideoStats>,
) {
    let mut sched = VideoSendScheduler::new(3 * 1024 * 1024);
    let mut cache = SenderBlockCache::new(24);
    let mut gop_id: u32 = 0;
    let mut frame_id: u32 = 0;
    let mut tx_seq: u32 = 0;
    let mut batch: Vec<ScheduledDatagram> = Vec::with_capacity(96);
    let mut parity_samples: Vec<(usize, usize)> = Vec::with_capacity(32);
    let mut timer_guard: Option<crate::timer::HighResTimerGuard> = None;

    loop {
        if conn.close_reason().is_some() || queue.closed.load(Ordering::Acquire) {
            break;
        }

        // 1. Drain any incoming selective NACK requests from the relay first.
        while let Ok(nack) = nack_rx.try_recv() {
            if nack.share_id != share_id || nack.remaining_deadline_ms < 15 {
                continue;
            }
            let now = Instant::now();
            let deadline = now + Duration::from_millis(u64::from(nack.remaining_deadline_ms));
            for pkt in cache.resolve_nack(&nack, 0) {
                sched.push_repair(
                    ScheduledDatagram {
                        frame_id: nack.frame_id,
                        gop_id,
                        keyframe: nack.keyframe,
                        parity: false,
                        enqueued: now,
                        deadline,
                        bytes: pkt,
                    },
                    now,
                );
            }
        }

        // 2. Packetize any newly encoded frames into RS blocks + interleaved datagrams.
        while let Some(frame) = queue.try_pop() {
            let now = Instant::now();
            if frame.keyframe {
                gop_id = gop_id.wrapping_add(1).max(1);
                sched.evict_older_gop(gop_id);
                cache.clear();
            } else if gop_id == 0 {
                continue;
            } else if !sched.can_fit_delta(frame.data.len(), now) {
                // Skip FEC/packetization work completely when the scheduler cannot
                // fit this delta frame instead of truncating it mid-frame.
                sched.dropped_overflow += 1;
                continue;
            }
            frame_id = frame_id.wrapping_add(1).max(1);
            let meta = FramePacketizeMeta {
                streamer_id: 0,
                share_id,
                gop_id,
                frame_id,
                timestamp_us: frame.timestamp_us,
                codec: frame.codec,
                color_flags: loopcast_proto::COLOR_BT709,
                width: frame.width as u16,
                height: frame.height as u16,
                fps: stats.target_fps.load(Ordering::Relaxed).clamp(1, 240) as u8,
                keyframe: frame.keyframe,
            };
            // Snapshot FEC parameters and run RS encoding completely lock-free so
            // uplink feedback / control tasks never stall behind a lock convoy.
            let fec_snap = fec.lock().snapshot();
            parity_samples.clear();
            let blocks =
                packetize_frame_for_burst(meta, &frame.data, fec_snap.avg_burst(), |k, total_blocks, depth| {
                    let m = fec_snap.choose_parity_m(k, total_blocks, depth, frame.keyframe);
                    parity_samples.push((k, m));
                    m
                });
            if !parity_samples.is_empty() {
                let mut fec_guard = fec.lock();
                for &(k, m) in &parity_samples {
                    fec_guard.record_overhead(k, m);
                }
            }
            let Ok(blocks) = blocks else {
                continue;
            };
            let ttl = if frame.keyframe {
                Duration::from_millis(320)
            } else {
                Duration::from_millis(200)
            };
            let deadline = frame.enqueued + ttl;
            let pkts = interleave_frame_packets(&blocks, 0);
            let frame_pkts: Vec<ScheduledDatagram> = pkts
                .into_iter()
                .map(|(is_parity, raw)| ScheduledDatagram {
                    frame_id,
                    gop_id,
                    keyframe: frame.keyframe,
                    parity: is_parity,
                    enqueued: frame.enqueued,
                    deadline,
                    bytes: raw,
                })
                .collect();
            // Atomic frame admission: delta overflow drops the whole frame before
            // anything enters `sched` or `cache`.
            sched.push_video_frame(frame_pkts, frame.keyframe, now);
        }

        // 3. Admit scheduled video datagrams into Quinn strictly under the audio-safe cap.
        let now = Instant::now();
        let metrics = conn.congestion_state().metrics();
        let cap = video_quinn_buffer_cap(metrics.congestion_window, metrics.pacing_rate);
        let queued_in_quinn = QUINN_DATAGRAM_SEND_BUF.saturating_sub(conn.datagram_send_buffer_space());
        let avail_bytes = cap.saturating_sub(queued_in_quinn);
        batch.clear();
        let mut waiting_for_space = false;
        if sched.is_empty() {
            // nothing to send
        } else if avail_bytes < MAX_VIDEO_DATAGRAM {
            waiting_for_space = true;
        } else {
            sched.pop_batch(now, avail_bytes, 96, &mut batch);
            waiting_for_space = !sched.is_empty() && batch.len() < 96;
        }
        let mut sent_any = false;
        let max_dgram = conn.max_datagram_size();
        for pkt in batch.drain(..) {
            if max_dgram.is_some_and(|max| pkt.bytes.len() > max) {
                continue;
            }
            let next_seq = tx_seq.wrapping_add(1);
            // `pkt.bytes` is uniquely owned here because source symbols are cached
            // lazily after stamping, avoiding a 1160 B heap copy per source packet.
            let wire = VideoSymbolDatagram::stamp_tx_seq(pkt.bytes, next_seq);
            let cache_entry = if !pkt.parity && wire.len() >= loopcast_proto::video_dgram::VIDEO_SYMBOL_HEADER_LEN {
                Some((
                    pkt.frame_id,
                    usize::from(wire[34]),
                    usize::from(wire[35]),
                    usize::from(wire[36]),
                    usize::from(wire[37]),
                    wire.clone(),
                ))
            } else {
                None
            };
            if conn.send_datagram(wire).is_err() {
                if conn.close_reason().is_some() {
                    queue.set_sched_age(Duration::ZERO);
                    return;
                }
                continue;
            }
            if let Some((fid, bid, total_blocks, sid, k, raw)) = cache_entry {
                cache.insert_source(fid, bid, total_blocks, sid, k, raw);
            }
            tx_seq = next_seq;
            sent_any = true;
        }
        queue.set_sched_age(sched.queue_age(now));

        if waiting_for_space {
            if timer_guard.is_none() {
                timer_guard = Some(crate::timer::HighResTimerGuard::acquire());
            }
            let remaining_avail = avail_bytes.saturating_sub(
                QUINN_DATAGRAM_SEND_BUF
                    .saturating_sub(conn.datagram_send_buffer_space())
                    .saturating_sub(queued_in_quinn),
            );
            let wait = VideoSendScheduler::estimate_space_wait(
                remaining_avail,
                cap,
                sched.queued_bytes(),
                metrics.pacing_rate,
            );
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                Some(nack) = nack_rx.recv() => {
                    if nack.share_id == share_id && nack.remaining_deadline_ms >= 15 {
                        let now = Instant::now();
                        let deadline = now + Duration::from_millis(u64::from(nack.remaining_deadline_ms));
                        for pkt in cache.resolve_nack(&nack, 0) {
                            sched.push_repair(
                                ScheduledDatagram {
                                    frame_id: nack.frame_id,
                                    gop_id,
                                    keyframe: nack.keyframe,
                                    parity: false,
                                    enqueued: now,
                                    deadline,
                                    bytes: pkt,
                                },
                                now,
                            );
                        }
                    }
                }
            }
        } else if !sched.is_empty() && sent_any {
            if timer_guard.is_none() {
                timer_guard = Some(crate::timer::HighResTimerGuard::acquire());
            }
            tokio::task::yield_now().await;
        } else {
            let notified = queue.notify.notified();
            if !queue.state.lock().frames.is_empty() {
                continue;
            }
            if !sent_any {
                timer_guard = None;
            }
            tokio::select! {
                _ = notified => {}
                Some(nack) = nack_rx.recv() => {
                    if nack.share_id == share_id && nack.remaining_deadline_ms >= 15 {
                        let now = Instant::now();
                        let deadline = now + Duration::from_millis(u64::from(nack.remaining_deadline_ms));
                        for pkt in cache.resolve_nack(&nack, 0) {
                            sched.push_repair(
                                ScheduledDatagram {
                                    frame_id: nack.frame_id,
                                    gop_id,
                                    keyframe: nack.keyframe,
                                    parity: false,
                                    enqueued: now,
                                    deadline,
                                    bytes: pkt,
                                },
                                now,
                            );
                        }
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
    }
    queue.set_sched_age(Duration::ZERO);
}

async fn resolve_relay_addr(ep: &RelayEndpoint) -> Result<SocketAddr> {
    if let Ok(ip) = ep.host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, ep.port));
    }
    let addrs: Vec<SocketAddr> = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((ep.host.as_str(), ep.port)),
    )
    .await
    .with_context(|| format!("解析服务器地址 {} 超时", ep.host))?
    .with_context(|| format!("无法解析服务器地址 {}", ep.host))?
    .collect();
    addrs
        .iter()
        .copied()
        .find(SocketAddr::is_ipv4)
        .or_else(|| addrs.first().copied())
        .ok_or_else(|| anyhow!("服务器 {} 没有可用的 IP 地址", ep.host))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopping_a_share_clears_feedback_without_clobbering_a_restart() {
        let publication = Publication::default();
        let first = Arc::new(ShareFeedbackState::default());
        let queue = OutboundVideoQueue::new();
        let (nack_tx, _nack_rx) = mpsc::unbounded_channel();
        let old = publication.begin(
            first.clone(),
            queue.clone(),
            Arc::new(Mutex::new(HopFecState::new(true))),
            nack_tx,
        );
        first.viewer_ids.lock().extend([2, 3, 4]);
        first.watcher_count.store(3, Ordering::Release);
        first.uplink_target_bps.store(40_000, Ordering::Release);
        first.keyframe_requested.store(true, Ordering::Release);
        publication.end(old);
        assert!(queue.closed.load(Ordering::Acquire));
        assert!(first.viewer_ids.lock().is_empty());
        assert_eq!(first.watcher_count.load(Ordering::Acquire), 0);
        assert_eq!(first.uplink_target_bps.load(Ordering::Acquire), 0);
        assert!(!first.keyframe_requested.load(Ordering::Acquire));
        let (nack_tx2, _nack_rx2) = mpsc::unbounded_channel();
        let new = publication.begin(
            Arc::default(),
            OutboundVideoQueue::new(),
            Arc::new(Mutex::new(HopFecState::new(true))),
            nack_tx2,
        );
        publication.end(old);
        assert!(publication.with_feedback(old, |_| ()).is_none());
        assert!(publication.with_feedback(new, |_| ()).is_some());
        publication.end(new);
        assert!(publication.with_feedback(new, |_| ()).is_none());
    }

    #[test]
    fn decoder_and_transport_share_one_pli_cooldown_per_subscription() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let request = keyframe_requester(tx.clone(), 7, 21);
        let decoder_request = request.clone();
        decoder_request();
        request();
        keyframe_requester(tx, 7, 22)();
        for share_id in [21, 22] {
            assert_eq!(
                rx.try_recv().unwrap(),
                ClientMsg::RequestKeyframe {
                    streamer_id: 7,
                    share_id
                }
            );
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn relay_endpoint_parses_hostnames_urls_and_ips() {
        for (input, expected) in [
            ("relay.wg.locietta.xyz", "relay.wg.locietta.xyz"),
            ("https://Relay.WG.Locietta.xyz:7885/", "relay.wg.locietta.xyz"),
            ("quic://relay.wg.locietta.xyz:8443", "relay.wg.locietta.xyz:8443"),
            ("10.0.0.1:7885", "10.0.0.1"),
            ("[::1]:7885", "[::1]"),
            ("[::1]:9000", "[::1]:9000"),
            ("relay_1.lan", "relay_1.lan"),
            ("Relay.Example.org.:8443", "relay.example.org:8443"),
            ("relay。example．org：8443", "relay.example.org:8443"),
        ] {
            assert_eq!(normalize_relay_server(input).as_deref(), Some(expected), "{input}");
        }
        for bad in [
            "中文中继服务器",
            "",
            "bad host",
            "relay.wg.locietta.xyz:0",
            "relay.wg.locietta.xyz/path",
            "-relay.lan",
            "relay..lan",
            ".",
            "relay.lan..",
            "1.2.3",
            "relay:7885:1",
        ] {
            assert!(RelayEndpoint::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn relay_invite_roundtrips_chinese_and_special_room_names() {
        let room = "周末开黑 / 怪物猎人 4K 房间";
        let link = format_relay_invite("relay.wg.locietta.xyz", room);
        assert!(link.starts_with("loopcast://relay.wg.locietta.xyz/"));
        assert_eq!(
            parse_relay_invite(&link),
            Some(("relay.wg.locietta.xyz".to_string(), room.to_string()))
        );
        // Legacy `loopcast://relay/<server>/<room>` format is rejected.
        assert_eq!(parse_relay_invite("loopcast://relay/10.0.0.1:7885/room1"), None);
        assert_eq!(parse_relay_invite("loopcast://bad host/room"), None);
        let expected = Some(("relay.wg.locietta.xyz".to_string(), room.to_string()));
        assert_eq!(parse_relay_invite(&format!("{link}/")), expected);
        assert_eq!(parse_relay_invite(&link.replacen("loopcast", "LoopCast", 1)), expected);
        assert_eq!(parse_relay_invite(&format!("{link}//")), None);
    }

    #[test]
    fn outbound_video_queue_evicts_stale_frames_on_keyframe_and_requests_idr_on_overflow() {
        let q = OutboundVideoQueue::new();
        let make = |keyframe: bool, tag: u8| OutboundFrame {
            codec: VideoCodec::Av1,
            width: 1920,
            height: 1080,
            enqueued: Instant::now(),
            timestamp_us: 0,
            keyframe,
            gop_epoch: 0,
            data: Bytes::from(vec![tag]),
        };
        assert!(!q.push(make(true, 1)));
        for i in 2..=(OUTBOUND_VIDEO_QUEUE_CAP as u8) {
            assert!(!q.push(make(false, i)));
        }
        // Overflow on delta clears stale tail and requests fresh IDR.
        assert!(q.push(make(false, 99)));
        assert!(q.state.lock().frames.is_empty());

        // Newer keyframe clears any queued frames and bumps gop_epoch.
        assert!(!q.push(make(false, 10)));
        assert!(q.state.lock().frames.is_empty());
        assert!(!q.push(make(true, 20)));
        let state = q.state.lock();
        let frames = &state.frames;
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data.as_ref(), &[20]);
        assert_eq!(frames[0].gop_epoch, 3);
    }

    #[test]
    fn system_ca_client_config_loads_native_roots() {
        let (_cfg, observed) = tls::build_client_config(None).unwrap();
        assert!(observed.lock().is_none());
    }

    #[tokio::test]
    async fn actor_rejoins_after_drop_but_stops_on_rejection() {
        use crate::room::{ClientConfig, Command, Connection as RoomConnection, Event, RoomClient};
        let (cfg, pin) = tls::generate_ephemeral_server_config(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        let endpoint = Endpoint::server(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let server = endpoint.local_addr().unwrap().to_string();
        let relay = tokio::spawn(async move {
            for attempt in 0..2 {
                let conn = endpoint.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let hello: ClientMsg = read_control_msg(&mut recv).await.unwrap().unwrap();
                assert!(matches!(hello, ClientMsg::Hello {room, room_secret, display_name, ..}
                    if room == "test" && room_secret == "ephemeral" && display_name == "test-user"));
                if attempt == 0 {
                    let welcome = ServerMsg::Welcome {
                        protected: None,
                        profiles: false,
                        peer_id: 1,
                        room: "test".into(),
                        peers: vec![],
                        relay_mode: true,
                    };
                    send.write_all(&encode_control(&welcome).unwrap()).await.unwrap();
                    let presence = read_control_msg::<ClientMsg>(&mut recv).await.unwrap();
                    assert!(matches!(presence, Some(ClientMsg::Presence { .. })));
                    conn.close(1u32.into(), b"forced drop");
                } else {
                    let rejection = ServerMsg::Error {
                        message: "房间密钥不匹配".into(),
                    };
                    send.write_all(&encode_control(&rejection).unwrap()).await.unwrap();
                    conn.closed().await;
                }
            }
        });
        // Fail validation before WASAPI opens either physical device.
        let mut config = ClientConfig::default();
        config.voice.mode = crate::voice::InputMode::VoiceActivity { threshold_db: f32::NAN };
        let (client, mut events) = RoomClient::spawn(&tokio::runtime::Handle::current(), config);
        client.send(Command::Join {
            server,
            cert_sha256: Some(pin),
            room: "test".into(),
            secret: "ephemeral".into(),
            name: "test-user".into(),
        });
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut joined = false;
            let mut retry = false;
            loop {
                match events.recv().await.unwrap() {
                    Event::Joined { .. } => joined = true,
                    Event::StateChanged => {
                        retry |= matches!(client.state().connection, RoomConnection::Reconnecting { attempt: 1 });
                    }
                    Event::Left { error } => {
                        assert!(joined && retry);
                        assert_eq!(error.as_deref(), Some("房间密钥不匹配"));
                        break;
                    }
                    _ => {}
                }
            }
            relay.await.unwrap();
            assert_eq!(client.state().connection, RoomConnection::Idle);
            assert!(client.state().relay_server.is_none());
            client.shutdown().await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn quic_client_handshake_with_ephemeral_server() {
        let (server_cfg, sha256) = tls::generate_ephemeral_server_config(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        let server_ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server_ep.local_addr().unwrap();

        let (done, finished) = tokio::sync::oneshot::channel();
        let srv = tokio::spawn(async move {
            let incoming = server_ep.accept().await.unwrap();
            let conn = incoming.await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let hello: ClientMsg = read_control_msg(&mut recv).await.unwrap().unwrap();
            assert!(matches!(hello, ClientMsg::Hello { .. }));
            let welcome = ServerMsg::Welcome {
                protected: None,
                profiles: false,
                peer_id: 7,
                room: "r".into(),
                peers: vec![],
                relay_mode: true,
            };
            send.write_all(&encode_control(&welcome).unwrap()).await.unwrap();
            finished.await.unwrap();
        });

        let server = addr.to_string();
        let pin = (0..sha256.len())
            .step_by(2)
            .map(|i| sha256[i..i + 2].to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join(":");
        let mut session = QuicSession::connect(&server, Some(&pin), "r".into(), String::new(), "Tester".into(), None)
            .await
            .unwrap();

        match tokio::time::timeout(Duration::from_secs(3), session.events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            QuicEvent::Welcome {
                peer_id,
                room,
                relay_mode,
                cert_sha256,
                ..
            } => {
                assert_eq!(peer_id, 7);
                assert_eq!(room, "r");
                assert!(relay_mode);
                assert_eq!(cert_sha256.as_deref(), Some(sha256.as_str()));
            }
            _ => panic!("expected Welcome"),
        }
        done.send(()).unwrap();
        srv.await.unwrap();
    }
}
