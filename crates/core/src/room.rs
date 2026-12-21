//! Single-owner room actor for QUIC transport, media and UI snapshots.

use std::collections::{BTreeMap, HashMap};
use std::future::pending;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use log::{info, warn};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use zeroize::Zeroizing;

pub use loopcast_proto::{NetworkStats, SignalLevel};

use crate::quic::{QuicEvent, QuicSession, QuicShare};
use crate::settings::VolumeSettings;
use crate::share::{ShareEnd, ShareOptions, ShareStats};
use crate::video::{PreviewControl, VideoInfo};
use crate::view::{FrameMailbox, RemoteVideo};
use crate::voice::{Cue, PlaybackKey, StreamKind, VoiceConfig, VoiceEngine};

mod quic;

/// Level (0..=1) above which a stream counts as speaking.
const SPEAKING_LEVEL: f32 = 0.04;
const TICK: Duration = Duration::from_millis(100);
const SLOW_TICKS: u32 = 10;

/// Initial client preferences (can be changed later with commands).
#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub photo: Arc<str>,
    pub voice: VoiceConfig,
    pub input_gain: f32,
    /// Per-person volumes keyed by display name.
    pub volumes: BTreeMap<String, VolumeSettings>,
    pub cues: bool,
    /// Preferred DXGI hardware adapter key (`None` = automatic).
    pub video_gpu: Option<String>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            photo: Arc::default(),
            voice: VoiceConfig::default(),
            input_gain: 1.0,
            volumes: BTreeMap::new(),
            cues: true,
            video_gpu: None,
        }
    }
}

// No Debug or Clone: Join carries a room secret.
pub enum Command {
    Join {
        server: String,
        cert_sha256: Option<String>,
        room: String,
        secret: String,
        name: String,
    },
    Leave,
    SetProfile {
        photo: Arc<str>,
        name: String,
    },
    SetMuted(bool),
    ToggleMute,
    SetDeafened(bool),
    ToggleDeafen,
    StartShare(ShareOptions),
    SwitchShare {
        share_id: u64,
        options: ShareOptions,
    },
    SetShareQuality {
        share_id: u64,
        profile: crate::video::Profile,
        max_bitrate_bps: u32,
    },
    StopShare,
    /// Subscribe to a participant's screen share (video + its audio).
    Watch(String),
    Unwatch(String),
    FocusAudio(Option<String>),
    SetVolume {
        identity: String,
        volume: VolumeSettings,
    },
    /// A chat message; `id` is the caller's handle for the matching
    /// [`Event::ChatSent`] / [`Event::ChatFailed`].
    SendChat {
        id: u64,
        text: String,
    },
    ApplyAudio(VoiceConfig),
    ApplyVideoGpu(Option<String>),
    SetInputGain(f32),
    /// Microphone self-test; starts the audio engine outside a room if needed.
    SetMicTest(bool),
    SetCues(bool),
    /// Leave, release the audio engine and stop the client; prefer
    /// [`RoomClient::shutdown`], which also waits for it.
    Shutdown,
}

#[derive(Clone)]
pub enum Event {
    /// The snapshot returned by [`RoomClient::state`] changed.
    StateChanged,
    Joined {
        room: String,
    },
    /// The session ended for good. `error` is `None` when the user left.
    Left {
        error: Option<String>,
    },
    /// A message from someone else.
    Chat(ChatMessage),
    /// [`Command::SendChat`] `id` was delivered. Never sent for a send that
    /// started in an earlier room session.
    ChatSent {
        id: u64,
        message: ChatMessage,
    },
    /// [`Command::SendChat`] `id` was not sent (offline, reconnecting, a
    /// network error or the 10 s timeout); `text` is the message. Never sent
    /// for a send that started in an earlier room session.
    ChatFailed {
        id: u64,
        text: String,
        error: String,
    },
    WatchStarted {
        identity: String,
        video: RemoteVideo,
    },
    WatchEnded {
        identity: String,
        /// Display name of the streamer (also after they left).
        name: String,
        reason: WatchEnd,
    },
    ShareStarted {
        info: VideoInfo,
        preview: FrameMailbox,
    },
    ShareStopped {
        /// `None` when stopped by the user.
        reason: Option<ShareEnd>,
    },
    ShareStats(ShareStats),
    /// A user-facing error that does not end the session.
    Error(String),
    /// A user-facing hint (e.g. a feature degraded).
    Notice(String),
}

impl std::fmt::Debug for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Event::StateChanged => write!(f, "StateChanged"),
            Event::Joined { room } => write!(f, "Joined({room})"),
            Event::Left { error } => write!(f, "Left({error:?})"),
            Event::Chat(m) => write!(f, "Chat({})", m.id),
            Event::ChatSent { id, .. } => write!(f, "ChatSent({id})"),
            Event::ChatFailed { id, error, .. } => write!(f, "ChatFailed({id}: {error})"),
            Event::WatchStarted { identity, .. } => write!(f, "WatchStarted({identity})"),
            Event::WatchEnded { identity, reason, .. } => write!(f, "WatchEnded({identity}, {reason:?})"),
            Event::ShareStarted { info, .. } => write!(f, "ShareStarted({}x{})", info.width, info.height),
            Event::ShareStopped { reason } => write!(f, "ShareStopped({reason:?})"),
            Event::ShareStats(_) => write!(f, "ShareStats"),
            Event::Error(e) => write!(f, "Error({e})"),
            Event::Notice(e) => write!(f, "Notice({e})"),
        }
    }
}

/// Why a watched stream stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchEnd {
    /// [`Command::Unwatch`].
    Unwatched,
    /// The streamer stopped sharing.
    StreamEnded,
    /// The streamer left the room (while sharing).
    ParticipantLeft,
    /// The subscription or decoder ended while the stream is still published.
    Lost,
    /// Our own session ended (leave, disconnect or a fresh re-join).
    Disconnected,
}

impl WatchEnd {
    /// The streamer's side ended it (worth telling the user about).
    pub fn is_remote(self) -> bool {
        matches!(self, WatchEnd::StreamEnded | WatchEnd::ParticipantLeft | WatchEnd::Lost)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatMessage {
    /// Message identifier within this room session.
    pub id: String,
    pub identity: String,
    pub name: String,
    pub text: String,
    /// Unix time in milliseconds.
    pub timestamp_ms: i64,
    pub is_local: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Connection {
    #[default]
    Idle,
    Connecting,
    Connected,
    Reconnecting {
        attempt: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParticipantInfo {
    pub photo: Arc<str>,
    pub volume: VolumeSettings,
    pub duplicate_name: bool,
    pub identity: String,
    pub name: String,
    pub is_local: bool,
    pub speaking: bool,
    pub has_mic: bool,
    /// No microphone published, or the publication is muted.
    pub mic_muted: bool,
    pub deafened: bool,
    pub streaming: bool,
    pub stream_audio: bool,
    pub watched: bool,
    /// Latest measured RTT and packet loss for this member's relay link.
    pub network: Option<NetworkStats>,
}

#[derive(Debug, Clone, Default)]
pub enum ShareState {
    #[default]
    Off,
    Starting,
    Live {
        info: VideoInfo,
        stats: ShareStats,
    },
}

impl ParticipantInfo {
    pub fn stream_gain(&self, focus: Option<&str>) -> f32 {
        if focus.is_some_and(|id| id != self.identity) {
            0.
        } else {
            self.volume.stream
        }
    }

    fn label(&self) -> String {
        if self.duplicate_name {
            format!("{} · #{}", self.name, self.identity)
        } else {
            self.name.clone()
        }
    }
}

impl ShareState {
    pub fn is_off(&self) -> bool {
        matches!(self, ShareState::Off)
    }
}

/// Immutable snapshot of the client; replaced (never mutated) on change.
#[derive(Debug, Clone, Default)]
pub struct RoomState {
    pub relay_server: Option<String>,
    pub relay_cert_sha256: Option<String>,
    /// Active viewer count reported by `loopcast-relay` while sharing.
    pub watchers: u32,
    pub viewer_names: Vec<String>,
    pub live_share_id: Option<u64>,
    pub share_pause: Option<Arc<std::sync::atomic::AtomicU32>>,
    pub profiles: bool,
    pub protected: Option<bool>,
    pub connection: Connection,
    pub room: String,
    pub local_identity: String,
    /// Local participant first, then by display name.
    pub participants: Vec<ParticipantInfo>,
    pub mic_muted: bool,
    /// Adaptive video quality has stepped below the starting tier.
    pub degraded: bool,
    pub deafened: bool,
    pub share: ShareState,
    /// False when the audio engine failed to start (no mic / playback).
    pub voice_ok: bool,
    /// The microphone device works (false while it keeps failing to open
    /// or stopped delivering audio).
    pub input_ok: bool,
    /// The playback device works.
    pub output_ok: bool,
    /// The connected session has a microphone sink, even while muted.
    pub mic_publishing: bool,
    pub mic_test: bool,
    /// Local client's latest QUIC RTT and packet loss to the relay.
    pub network: Option<NetworkStats>,
}

impl RoomState {
    pub fn in_room(&self) -> bool {
        self.connection != Connection::Idle
    }

    pub fn participant(&self, identity: &str) -> Option<&ParticipantInfo> {
        self.participants.iter().find(|p| p.identity == identity)
    }
}

/// Cheap, cloneable handle to the room actor.
#[derive(Clone)]
pub struct RoomClient {
    cmd: mpsc::UnboundedSender<Command>,
    state: Arc<Mutex<Arc<RoomState>>>,
    /// Read-only access for the UI. Never hand out clones: the last clone's
    /// drop joins the WASAPI threads and must stay off the UI thread.
    voice: Arc<Mutex<Option<VoiceEngine>>>,
    preview_control: PreviewControl,
    closed: watch::Receiver<bool>,
}

impl RoomClient {
    /// Spawns the actor on `rt`. Events arrive on the returned receiver (it can
    /// be drained from any executor).
    pub fn spawn(rt: &Handle, config: ClientConfig) -> (Self, mpsc::UnboundedReceiver<Event>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let state: Arc<Mutex<Arc<RoomState>>> = Arc::default();
        let voice: Arc<Mutex<Option<VoiceEngine>>> = Arc::default();
        let preview_control = PreviewControl::new();
        let (closed_tx, closed) = watch::channel(false);
        let actor = Actor::new(
            rt.clone(),
            config,
            ev_tx,
            state.clone(),
            voice.clone(),
            preview_control.clone(),
            closed_tx,
        );
        rt.spawn(actor.run(cmd_rx));
        (
            Self {
                cmd: cmd_tx,
                state,
                voice,
                preview_control,
                closed,
            },
            ev_rx,
        )
    }

    /// Downscale hint for the local share preview (physical pixels); `None`
    /// renders at the full encoded resolution. Effective before or after
    /// [`Event::ShareStarted`].
    pub fn set_preview_max_size(&self, max: Option<(u32, u32)>) {
        self.preview_control.set_max_size(max);
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.cmd.send(cmd);
    }

    pub fn state(&self) -> Arc<RoomState> {
        self.state.lock().unwrap().clone()
    }

    /// Microphone level (0..=1) for a meter; 0 while the audio engine is not
    /// running (outside a room and the mic test). This is measured before the
    /// mute / voice-activity gate: see [`Self::is_transmitting`].
    pub fn input_level(&self) -> f32 {
        self.voice
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0.0, VoiceEngine::input_level)
    }

    /// Whether the microphone gate is open right now, i.e. other people hear
    /// us (not muted or deafened, and the input gate is open). False while the audio engine is off.
    pub fn is_transmitting(&self) -> bool {
        self.voice
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(VoiceEngine::is_transmitting)
    }

    /// Leaves the room and waits for capture, playback and cleanup tasks to stop.
    pub fn shutdown(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let _ = self.cmd.send(Command::Shutdown);
        let mut closed = self.closed.clone();
        async move {
            // Errors mean the actor is already gone.
            let _ = closed.wait_for(|c| *c).await;
        }
    }
}

/// The user's explicit mute/deafen state (Discord semantics: deafen implies
/// mute; un-muting while deafened also un-deafens).
/// State transition invariants are formally proved in `proofs/LoopcastProofs/RoomState.lean`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LocalVoice {
    pub muted: bool,
    pub deafened: bool,
}

impl LocalVoice {
    /// Whether the microphone publication should be muted.
    pub fn mic_muted(self) -> bool {
        self.muted || self.deafened
    }

    pub fn set_muted(self, muted: bool) -> (Self, Option<Cue>) {
        if muted == self.mic_muted() {
            return (self, None);
        }
        if muted {
            (Self { muted: true, ..self }, Some(Cue::Mute))
        } else {
            (
                Self {
                    muted: false,
                    deafened: false,
                },
                Some(if self.deafened { Cue::Undeafen } else { Cue::Unmute }),
            )
        }
    }

    pub fn set_deafened(self, deafened: bool) -> (Self, Option<Cue>) {
        if deafened == self.deafened {
            return (self, None);
        }
        let cue = if deafened { Cue::Deafen } else { Cue::Undeafen };
        (Self { deafened, ..self }, Some(cue))
    }
}

/// Local first, then by display name (case-insensitive), then identity.
pub fn sort_participants(list: &mut [ParticipantInfo]) {
    list.sort_by(|a, b| {
        b.is_local
            .cmp(&a.is_local)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.identity.cmp(&b.identity))
    });
}

/// Exponential rejoin backoff capped at 30 s (`proofs/LoopcastProofs/RoomState.lean`).
fn rejoin_delay(attempt: u32) -> Duration {
    Duration::from_secs((1u64 << attempt.saturating_sub(1).min(5)).min(30))
}

#[derive(Clone)]
struct JoinRequest {
    server: String,
    cert_sha256: Option<String>,
    room: String,
    secret: Zeroizing<String>,
    name: String,
}

enum Share {
    Off,
    Starting(JoinHandle<Result<QuicShare>>),
    Live(Box<QuicShare>),
}

enum ShareUpdate {
    Started(Result<Box<QuicShare>>),
    Ended(ShareEnd),
}

impl Share {
    async fn update(&mut self) -> ShareUpdate {
        match self {
            Self::Off => pending().await,
            Self::Starting(task) => ShareUpdate::Started(task.await.unwrap_or_else(|e| Err(e.into())).map(Box::new)),
            Self::Live(share) => ShareUpdate::Ended(share.wait_ended().await),
        }
    }
}

type Connecting = Pin<Box<dyn Future<Output = Result<QuicSession>> + Send>>;

struct Actor {
    rt: Handle,
    config: ClientConfig,
    events: mpsc::UnboundedSender<Event>,
    state_slot: Arc<Mutex<Arc<RoomState>>>,
    voice_slot: Arc<Mutex<Option<VoiceEngine>>>,
    preview_control: PreviewControl,
    closed: watch::Sender<bool>,
    /// Share stops, room closes and engine drops still running.
    cleanup: Vec<JoinHandle<()>>,

    voice: Option<VoiceEngine>,
    voice_failed: bool,
    mic_test: bool,
    local: LocalVoice,

    /// The room we want to be in (kept across re-joins).
    target: Option<Arc<JoinRequest>>,
    connecting: Option<Connecting>,
    welcome_deadline: Option<Instant>,
    quic: Option<QuicSession>,
    profiles: bool,
    protected: Option<bool>,
    quic_cert_sha256: Option<String>,
    quic_pending_chats: HashMap<u64, (String, Instant)>,
    connection: Connection,
    room_name: String,
    local_identity: String,
    rejoin_at: Option<Instant>,
    /// Last seen device health of the audio engine.
    input_ok: bool,
    output_ok: bool,

    participants: BTreeMap<String, ParticipantInfo>,

    focused_audio: Option<String>,
    watching: HashMap<String, RemoteVideo>,

    share: Share,
    share_stats: ShareStats,
    local_network: Option<NetworkStats>,
    slow_tick: u32,
    dirty: bool,
}

impl Actor {
    fn new(
        rt: Handle,
        config: ClientConfig,
        events: mpsc::UnboundedSender<Event>,
        state_slot: Arc<Mutex<Arc<RoomState>>>,
        voice_slot: Arc<Mutex<Option<VoiceEngine>>>,
        preview_control: PreviewControl,
        closed: watch::Sender<bool>,
    ) -> Self {
        Self {
            rt,
            config,
            events,
            state_slot,
            voice_slot,
            preview_control,
            closed,
            cleanup: Vec::new(),
            voice: None,
            voice_failed: false,
            mic_test: false,
            local: LocalVoice::default(),
            target: None,

            connecting: None,
            welcome_deadline: None,
            quic: None,
            profiles: false,
            protected: None,
            quic_cert_sha256: None,
            quic_pending_chats: HashMap::new(),
            connection: Connection::Idle,
            room_name: String::new(),
            local_identity: String::new(),
            rejoin_at: None,
            input_ok: true,
            output_ok: true,
            participants: BTreeMap::new(),

            focused_audio: None,
            watching: HashMap::new(),
            share: Share::Off,
            share_stats: ShareStats::default(),
            local_network: None,
            slow_tick: 0,
            dirty: true,
        }
    }

    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        self.publish_state();
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    None | Some(Command::Shutdown) => break,
                    Some(command) => self.on_command(command),
                },
                result = async { self.connecting.as_mut().unwrap().await }, if self.connecting.is_some() => {
                    self.connecting = None;
                    self.on_quic_connected(result);
                }
                event = async { self.quic.as_mut().unwrap().events.recv().await }, if self.quic.is_some() => {
                    match event {
                        Some(event) => self.on_quic(event),
                        None => self.disconnected("中继连接已关闭".into()),
                    }
                }
                update = self.share.update() => match update {
                    ShareUpdate::Started(result) => self.on_quic_share_started(result),
                    ShareUpdate::Ended(end) => self.stop_share(Some(end)),
                },
                _ = tick.tick() => self.on_tick(),
            }
            if self.dirty {
                self.publish_state();
            }
        }
        self.shutdown().await;
        let _ = self.closed.send(true);
    }

    /// Leaves, releases the audio engine and waits for all cleanup tasks.
    async fn shutdown(&mut self) {
        self.mic_test = false;
        if self.target.is_some() {
            self.leave(None);
        }
        self.release_voice_if_idle();
        self.publish_state();
        for task in std::mem::take(&mut self.cleanup) {
            let _ = task.await;
        }
    }

    /// Keeps `task` so shutdown can wait for it.
    fn track_cleanup(&mut self, task: JoinHandle<()>) {
        self.cleanup.retain(|t| !t.is_finished());
        self.cleanup.push(task);
    }

    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    fn cue(&self, cue: Cue) {
        if self.config.cues
            && let Some(v) = &self.voice
        {
            v.play_cue(cue);
        }
    }

    fn publish_state(&mut self) {
        self.dirty = false;
        let mut participants: Vec<ParticipantInfo> = self.participants.values().cloned().collect();
        for p in &mut participants {
            p.name = p.label();
        }
        sort_participants(&mut participants);
        let share = match &self.share {
            Share::Off => ShareState::Off,
            Share::Starting(_) => ShareState::Starting,
            Share::Live(s) => ShareState::Live {
                info: s.info().clone(),
                stats: self.share_stats.clone(),
            },
        };
        let live_share_id = match &self.share {
            Share::Live(s) => Some(s.share_id()),
            _ => None,
        };
        let (watchers, ids) = self.quic.as_ref().and_then(QuicSession::viewers).unwrap_or_default();
        let viewer_names = ids
            .iter()
            .filter_map(|id| self.participants.get(&id.to_string()))
            .map(ParticipantInfo::label)
            .collect();
        let state = RoomState {
            relay_server: self.target.as_ref().map(|t| t.server.clone()),
            live_share_id,
            profiles: self.profiles,
            protected: self.protected,
            share_pause: match &self.share {
                Share::Live(s) => Some(s.paused.clone()),
                _ => None,
            },
            watchers,
            viewer_names,
            degraded: matches!(&share, ShareState::Live {stats, ..} if stats.degraded),
            relay_cert_sha256: self.quic_cert_sha256.clone(),
            connection: self.connection,
            room: self.room_name.clone(),
            local_identity: self.local_identity.clone(),
            participants,
            mic_muted: self.local.mic_muted(),
            deafened: self.local.deafened,
            share,
            voice_ok: self.voice.is_some() || !self.voice_failed,
            input_ok: self.input_ok,
            output_ok: self.output_ok,
            mic_publishing: self.connection == Connection::Connected && self.voice.is_some(),
            mic_test: self.mic_test,
            network: self.local_network,
        };
        *self.state_slot.lock().unwrap() = Arc::new(state);
        self.emit(Event::StateChanged);
    }

    // -- audio engine ------------------------------------------------------

    fn ensure_voice(&mut self) -> Option<VoiceEngine> {
        if self.voice.is_none() {
            let config = self.config.voice.clone();

            match VoiceEngine::start(config) {
                Ok(v) => {
                    v.set_input_gain(self.config.input_gain);
                    v.set_muted(self.local.muted);
                    v.set_deafened(self.local.deafened);
                    v.set_loopback_test(self.mic_test);
                    for p in self.participants.values() {
                        self.apply_volumes_to(&v, p);
                    }
                    *self.voice_slot.lock().unwrap() = Some(v.clone());
                    self.voice = Some(v);
                    self.voice_failed = false;
                    self.input_ok = true;
                    self.output_ok = true;
                }
                Err(e) => {
                    warn!("audio engine failed to start: {e:#}");
                    self.voice_failed = true;
                    self.emit(Event::Error(format!("音频设备启动失败：{e:#}")));
                }
            }
            self.dirty = true;
        }
        self.voice.clone()
    }

    fn release_voice_if_idle(&mut self) {
        if self.target.is_none() && !self.mic_test && self.voice.is_some() {
            let slot = self.voice_slot.lock().unwrap().take();
            let voice = self.voice.take();
            // The last drop joins the WASAPI threads (up to a few hundred ms).
            let task = self.rt.spawn_blocking(move || drop((slot, voice)));
            self.track_cleanup(task);
            self.dirty = true;
        }
    }

    fn add_member(&mut self, mut p: ParticipantInfo) {
        for other in self.participants.values_mut().filter(|other| other.name == p.name) {
            other.duplicate_name = true;
            p.duplicate_name = true;
        }
        if !p.duplicate_name {
            p.volume = self.config.volumes.get(&p.name).copied().unwrap_or_default();
        }
        if let Some(v) = &self.voice {
            self.apply_volumes_to(v, &p);
        }
        self.participants.insert(p.identity.clone(), p);
    }

    fn focus_audio(&mut self, id: Option<String>) {
        let id = id.filter(|id| self.watching.contains_key(id));
        if self.focused_audio == id {
            return;
        }
        self.focused_audio = id;
        if let Some(v) = &self.voice {
            for p in self.participants.values() {
                self.apply_volumes_to(v, p);
            }
        }
    }

    fn apply_volumes_to(&self, v: &VoiceEngine, p: &ParticipantInfo) {
        if p.is_local {
            return;
        }
        let vol = p.volume;
        v.set_volume(&key(&p.identity, StreamKind::Voice), vol.voice);
        v.set_volume(
            &key(&p.identity, StreamKind::ScreenAudio),
            p.stream_gain(self.focused_audio.as_deref()),
        );
    }

    fn apply_local_voice(&mut self) {
        if let Some(v) = &self.voice {
            v.set_muted(self.local.muted);
            v.set_deafened(self.local.deafened);
        }
        self.refresh_quic();
        self.dirty = true;
    }

    fn on_command(&mut self, cmd: Command) {
        match cmd {
            Command::Join {
                server,
                cert_sha256,
                room,
                secret,
                name,
            } => self.start_quic(server, cert_sha256, room, secret, name),
            Command::Leave => {
                if self.target.is_some() {
                    self.leave(None);
                }
            }
            Command::SetProfile { name, photo } => {
                self.config.photo = photo;
                if let Some(target) = &mut self.target {
                    Arc::make_mut(target).name = name;
                    self.sync_profile();
                }
            }
            Command::SetMuted(m) => self.set_local(self.local.set_muted(m)),
            Command::ToggleMute => self.set_local(self.local.set_muted(!self.local.mic_muted())),
            Command::SetDeafened(d) => self.set_local(self.local.set_deafened(d)),
            Command::ToggleDeafen => self.set_local(self.local.set_deafened(!self.local.deafened)),
            Command::StartShare(opts) => self.start_share(opts, None),
            Command::SwitchShare { share_id, options } => self.start_share(options, Some(share_id)),
            Command::SetShareQuality {
                share_id,
                profile,
                max_bitrate_bps,
            } => {
                if let Share::Live(share) = &self.share
                    && share.share_id() == share_id
                {
                    share.set_quality(profile, max_bitrate_bps);
                }
            }
            Command::StopShare => self.stop_share(None),
            Command::FocusAudio(id) => self.focus_audio(id),
            Command::Watch(identity) => self.watch(&identity),
            Command::Unwatch(identity) => self.unwatch(&identity, true, WatchEnd::Unwatched),
            Command::SetVolume { identity, volume } => {
                if let Some(p) = self.participants.get_mut(&identity).filter(|p| !p.is_local) {
                    p.volume = volume;
                    if !p.duplicate_name {
                        self.config.volumes.insert(p.name.clone(), volume);
                    }
                    if let Some(v) = &self.voice {
                        self.apply_volumes_to(v, &self.participants[&identity]);
                    }
                    self.dirty = true;
                }
            }
            Command::SendChat { id, text } => self.send_chat(id, text),
            Command::ApplyAudio(cfg) => {
                self.config.voice = cfg.clone();
                if let Some(v) = &self.voice
                    && let Err(e) = v.set_config(cfg)
                {
                    self.emit(Event::Error(format!("音频设置未能生效：{e:#}")));
                }
            }
            Command::ApplyVideoGpu(gpu) => {
                self.config.video_gpu = gpu.clone();
                if let Some(quic) = &self.quic {
                    quic.set_preferred_gpu(gpu);
                }
            }
            Command::SetInputGain(g) => {
                self.config.input_gain = g;
                if let Some(v) = &self.voice {
                    v.set_input_gain(g);
                }
            }
            Command::SetMicTest(on) => {
                let on = on && !self.local.deafened;
                self.mic_test = on;
                if on {
                    if let Some(v) = self.ensure_voice() {
                        v.set_loopback_test(true);
                    }
                } else {
                    if let Some(v) = &self.voice {
                        v.set_loopback_test(false);
                    }
                    self.release_voice_if_idle();
                }
                self.dirty = true;
            }
            Command::SetCues(on) => self.config.cues = on,
            // Handled by the run loop.
            Command::Shutdown => {}
        }
    }

    fn set_local(&mut self, (next, cue): (LocalVoice, Option<Cue>)) {
        if next == self.local {
            return;
        }
        self.local = next;
        if next.deafened && self.mic_test {
            self.on_command(Command::SetMicTest(false));
        }
        self.apply_local_voice();
        if let Some(c) = cue {
            self.cue(c);
        }
    }

    fn reset_transport(&mut self) {
        self.profiles = false;
        self.focused_audio = None;
        self.connecting = None;
        self.welcome_deadline = None;
        self.rejoin_at = None;
        self.stop_share(None);
        let watching = std::mem::take(&mut self.watching);
        for id in watching.keys() {
            self.emit_watch_end(id.clone(), WatchEnd::Disconnected);
        }
        self.quic = None;
        if !watching.is_empty() {
            self.track_cleanup(self.rt.spawn_blocking(move || drop(watching)));
        }
        self.participants.clear();
        self.local_identity.clear();
        self.local_network = None;
        self.dirty = true;
    }

    fn leave(&mut self, error: Option<String>) {
        self.reset_transport();
        self.quic_pending_chats.clear();
        self.target = None;
        self.protected = None;
        self.quic_cert_sha256 = None;
        self.connection = Connection::Idle;
        self.room_name.clear();
        self.release_voice_if_idle();
        self.emit(Event::Left { error });
    }

    fn disconnected(&mut self, reason: String) {
        let attempt = match self.connection {
            Connection::Idle => return,
            Connection::Connecting => return self.leave(Some(reason)),
            Connection::Connected => 1,
            Connection::Reconnecting { attempt } => attempt.saturating_add(1),
        };
        self.reset_transport();
        for (id, (text, _)) in std::mem::take(&mut self.quic_pending_chats) {
            self.emit(Event::ChatFailed {
                id,
                text,
                error: "连接已中断".into(),
            });
        }
        self.connection = Connection::Reconnecting { attempt };
        self.rejoin_at = Some(Instant::now() + rejoin_delay(attempt));
    }

    fn on_tick(&mut self) {
        let now = Instant::now();
        if self.welcome_deadline.is_some_and(|t| now >= t) {
            self.disconnected("等待中继响应超时".into());
        }
        if self.rejoin_at.is_some_and(|t| now >= t) {
            self.rejoin_at = None;
            self.start_join();
        }
        let ended: Vec<_> = self
            .watching
            .iter()
            .filter(|(_, video)| video.is_ended())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ended {
            self.unwatch(&id, true, WatchEnd::Lost);
        }
        if let Some(v) = &self.voice {
            for p in self.participants.values_mut() {
                let speaking = !p.mic_muted
                    && if p.is_local {
                        v.is_transmitting() && v.input_level() > SPEAKING_LEVEL
                    } else {
                        v.remote_level(&key(&p.identity, StreamKind::Voice)) > SPEAKING_LEVEL
                    };
                if speaking != p.speaking {
                    p.speaking = speaking;
                    self.dirty = true;
                }
            }
        }
        self.expire_quic_chats();
        self.slow_tick += 1;
        if self.slow_tick < SLOW_TICKS {
            return;
        }
        self.slow_tick = 0;
        if let Some(quic) = &self.quic
            && self.connection == Connection::Connected
        {
            let net = quic.sample_network_stats();
            if NetworkStats::changed_significantly(self.local_network, net) {
                self.local_network = Some(net);
                if let Some(me) = self.participants.get_mut(&self.local_identity) {
                    me.network = Some(net);
                }
                self.dirty = true;
            }
        }
        if let Share::Live(s) = &self.share {
            self.share_stats = s.stats();
            self.emit(Event::ShareStats(self.share_stats.clone()));
            self.dirty = true;
        }
        if let Some(v) = &self.voice
            && let Some(e) = v.take_error()
        {
            self.emit(Event::Error(format!("音频设备出错：{e}")));
        }
        self.check_audio_health();
    }

    /// Device health of the audio engine (the banner follows it).
    fn check_audio_health(&mut self) {
        let (input_ok, output_ok) = match &self.voice {
            Some(v) => (v.input_ok(), v.output_ok()),
            None => (true, true),
        };
        if (input_ok, output_ok) != (self.input_ok, self.output_ok) {
            info!("audio devices: input ok {input_ok}, output ok {output_ok}");
            self.input_ok = input_ok;
            self.output_ok = output_ok;
            self.dirty = true;
        }
    }

    fn emit_watch_end(&self, identity: String, reason: WatchEnd) {
        let name = self
            .participants
            .get(&identity)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| identity.clone());
        self.emit(Event::WatchEnded { identity, name, reason });
    }

    fn unwatch(&mut self, identity: &str, notify_server: bool, reason: WatchEnd) {
        let Some(video) = self.watching.remove(identity) else {
            return;
        };
        if self.focused_audio.as_deref() == Some(identity) {
            self.focus_audio(None);
        }
        self.unwatch_quic(identity, notify_server);
        self.emit_watch_end(identity.to_owned(), reason);
        self.track_cleanup(self.rt.spawn_blocking(move || drop(video)));
        self.dirty = true;
    }

    fn stop_share(&mut self, reason: Option<ShareEnd>) {
        let task = match std::mem::replace(&mut self.share, Share::Off) {
            Share::Off => return,
            Share::Starting(task) => self.rt.spawn(async move {
                if let Ok(Ok(share)) = task.await {
                    let _ = share.stop().await;
                }
            }),
            Share::Live(share) => {
                self.cue(Cue::StreamStop);
                self.rt.spawn(async move {
                    let _ = share.stop().await;
                })
            }
        };
        self.track_cleanup(task);
        self.emit(Event::ShareStopped { reason });
        self.refresh_quic();
        self.dirty = true;
    }
}

fn key(identity: &str, kind: StreamKind) -> PlaybackKey {
    PlaybackKey {
        identity: identity.to_string(),
        kind,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disconnect_clears_media_and_leave_cancels_retries() {
        let (tx, mut events) = mpsc::unbounded_channel();
        let mut actor = Actor::new(
            Handle::current(),
            ClientConfig::default(),
            tx,
            Arc::default(),
            Arc::default(),
            PreviewControl::new(),
            watch::channel(false).0,
        );
        actor.target = Some(Arc::new(JoinRequest {
            server: "localhost".into(),
            cert_sha256: None,
            room: "test".into(),
            secret: Zeroizing::new("temporary".into()),
            name: "user".into(),
        }));
        let target = Arc::downgrade(actor.target.as_ref().unwrap());
        actor.connection = Connection::Connected;
        actor.local_identity = "9".into();
        actor.participants.insert("9".into(), ParticipantInfo::default());
        actor.local.muted = true;
        actor.quic_pending_chats.insert(42, ("text".into(), Instant::now()));
        actor.on_quic(QuicEvent::Disconnected("lost".into()));
        assert!(matches!(events.try_recv(), Ok(Event::ChatFailed { id: 42, .. })));
        assert_eq!(actor.connection, Connection::Reconnecting { attempt: 1 });
        assert!(actor.participants.is_empty() && actor.local_identity.is_empty());
        actor.on_quic_connected(Err(anyhow::anyhow!("unavailable")));
        assert_eq!(actor.connection, Connection::Reconnecting { attempt: 2 });
        actor.publish_state();
        let state = actor.state_slot.lock().unwrap().clone();
        assert!(state.mic_muted && state.share.is_off() && state.watchers == 0);
        assert_eq!(state.relay_server.as_deref(), Some("localhost"));
        assert!(!format!("{state:?}").contains("temporary"));
        actor.on_command(Command::Leave);
        actor.on_tick();
        assert!(target.upgrade().is_none());
        assert_eq!(actor.connection, Connection::Idle);
        assert!(actor.rejoin_at.is_none() && actor.connecting.is_none());
    }

    #[tokio::test]
    async fn deafen_ends_and_blocks_loopback() {
        let mut a = Actor::new(
            Handle::current(),
            ClientConfig::default(),
            mpsc::unbounded_channel().0,
            Arc::default(),
            Arc::default(),
            PreviewControl::new(),
            watch::channel(false).0,
        );
        a.mic_test = true;
        a.on_command(Command::SetDeafened(true));
        assert!(!a.mic_test);
        a.on_command(Command::SetMicTest(true));
        assert!(!a.mic_test);
    }

    #[tokio::test]
    async fn same_name_volume_is_private_to_the_peer() {
        let mut a = Actor::new(
            Handle::current(),
            ClientConfig::default(),
            mpsc::unbounded_channel().0,
            Arc::default(),
            Arc::default(),
            PreviewControl::new(),
            watch::channel(false).0,
        );
        for id in ["1", "2"] {
            a.add_member(ParticipantInfo {
                identity: id.into(),
                name: "小明".into(),
                ..Default::default()
            });
        }
        a.on_command(Command::SetVolume {
            identity: "2".into(),
            volume: VolumeSettings { voice: 0., stream: 0.5 },
        });
        assert_eq!(a.participants["1"].volume, VolumeSettings::default());
        assert_eq!(a.participants["2"].volume.voice, 0.);
        assert_ne!(a.participants["1"].label(), a.participants["2"].label());
        let second = &a.participants["2"];
        assert_eq!(second.stream_gain(Some("1")), 0.);
        assert_eq!(second.stream_gain(Some("2")), 0.5);
        assert_eq!(second.stream_gain(None), 0.5);
        assert!(a.config.volumes.is_empty());
    }

    #[test]
    fn participant_order() {
        let mk = |id: &str, name: &str, local: bool| ParticipantInfo {
            identity: id.into(),
            name: name.into(),
            is_local: local,
            ..Default::default()
        };
        let mut list = vec![mk("3", "carol", false), mk("1", "Alice", false), mk("2", "zed", true)];
        sort_participants(&mut list);
        let ids: Vec<&str> = list.iter().map(|p| p.identity.as_str()).collect();
        assert_eq!(ids, ["2", "1", "3"]);
    }
}
