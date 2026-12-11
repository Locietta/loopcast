//! `RoomClient`: one LiveKit room session (voice + screen share + chat) driven
//! by an actor task on the app's tokio runtime.
//!
//! The UI holds a cheap [`RoomClient`] handle: it sends [`Command`]s, drains
//! [`Event`]s and reads an immutable [`RoomState`] snapshot whenever it is
//! told the state changed. Nothing here blocks the caller.
//!
//! Identity model (docs/DESIGN.md §2): one user = one LiveKit participant with
//! `Microphone`, `Screenshare` and `ScreenshareAudio` tracks. Microphones are
//! subscribed automatically; screen shares only while the user watches them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use livekit::DisconnectReason;
use livekit::data_stream::api::{SendTextOptions, StreamReader as _};
use livekit::options::{AudioEncoding, TrackPublishOptions};
use livekit::prelude::*;
use log::{info, warn};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::settings::VolumeSettings;
use crate::share::{ScreenShare, ShareEnd, ShareOptions, ShareStats};
use crate::token;
use crate::video::VideoInfo;
use crate::view::{FrameMailbox, RemoteVideo};
use crate::voice::{Cue, PlaybackKey, StreamKind, VoiceConfig, VoiceEngine};

/// Meet's chat topic (`@livekit/components` >= 2.9, text streams).
pub const CHAT_TOPIC: &str = "lk.chat";
/// Participant attribute carrying the deafened flag (`"1"` / `"0"`).
pub const ATTR_DEAFENED: &str = "loopcast.deafened";

/// Level (0..=1) above which a stream counts as speaking.
const SPEAKING_LEVEL: f32 = 0.04;
const TICK: Duration = Duration::from_millis(100);
const SLOW_TICKS: u32 = 10;

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct JoinRequest {
    /// LiveKit Meet site, e.g. `https://meet.example.com`.
    pub meet_url: String,
    pub room: String,
    pub name: String,
}

/// Initial client preferences (can be changed later with commands).
#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub voice: VoiceConfig,
    pub input_gain: f32,
    /// Per-person volumes keyed by display name.
    pub volumes: BTreeMap<String, VolumeSettings>,
    pub cues: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            voice: VoiceConfig::default(),
            input_gain: 1.0,
            volumes: BTreeMap::new(),
            cues: true,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Command {
    Join(JoinRequest),
    Leave,
    SetMuted(bool),
    ToggleMute,
    SetDeafened(bool),
    ToggleDeafen,
    /// Push-to-talk key state (only effective in push-to-talk mode).
    PushToTalk(bool),
    StartShare(ShareOptions),
    StopShare,
    /// Subscribe to a participant's screen share (video + its audio).
    Watch(String),
    Unwatch(String),
    /// Volumes for everyone with this display name (identities change per join).
    SetVolume {
        name: String,
        volume: VolumeSettings,
    },
    SendChat(String),
    SetVoiceConfig(VoiceConfig),
    SetInputGain(f32),
    /// Microphone self-test; starts the audio engine outside a room if needed.
    SetMicTest(bool),
    SetCues(bool),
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
    Chat(ChatMessage),
    WatchStarted {
        identity: String,
        video: RemoteVideo,
    },
    WatchEnded {
        identity: String,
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
            Event::WatchStarted { identity, .. } => write!(f, "WatchStarted({identity})"),
            Event::WatchEnded { identity } => write!(f, "WatchEnded({identity})"),
            Event::ShareStarted { info, .. } => write!(f, "ShareStarted({}x{})", info.width, info.height),
            Event::ShareStopped { reason } => write!(f, "ShareStopped({reason:?})"),
            Event::ShareStats(_) => write!(f, "ShareStats"),
            Event::Error(e) => write!(f, "Error({e})"),
            Event::Notice(e) => write!(f, "Notice({e})"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatMessage {
    /// Text stream id; an edit reuses the id of the message it replaces.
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
    /// SDK-level resume/reconnect (`attempt == 0`) or our own re-join with a
    /// fresh token (`attempt >= 1`).
    Reconnecting {
        attempt: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quality {
    Excellent,
    Good,
    Poor,
    Lost,
    #[default]
    Unknown,
}

impl From<ConnectionQuality> for Quality {
    fn from(q: ConnectionQuality) -> Self {
        match q {
            ConnectionQuality::Excellent => Quality::Excellent,
            ConnectionQuality::Good => Quality::Good,
            ConnectionQuality::Poor => Quality::Poor,
            ConnectionQuality::Lost => Quality::Lost,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParticipantInfo {
    pub identity: String,
    pub name: String,
    pub is_local: bool,
    pub speaking: bool,
    pub has_mic: bool,
    /// No microphone published, or the publication is muted.
    pub mic_muted: bool,
    pub deafened: bool,
    /// Has a `Screenshare` publication.
    pub streaming: bool,
    /// Has a `ScreenshareAudio` publication.
    pub stream_audio: bool,
    pub watched: bool,
    pub quality: Quality,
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

impl ShareState {
    pub fn is_off(&self) -> bool {
        matches!(self, ShareState::Off)
    }
}

/// Immutable snapshot of the client; replaced (never mutated) on change.
#[derive(Debug, Clone, Default)]
pub struct RoomState {
    pub connection: Connection,
    pub room: String,
    pub local_identity: String,
    /// Local participant first, then by display name.
    pub participants: Vec<ParticipantInfo>,
    pub muted: bool,
    pub deafened: bool,
    pub share: ShareState,
    /// False when the audio engine failed to start (no mic / playback).
    pub voice_ok: bool,
    pub mic_test: bool,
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
    voice: Arc<Mutex<Option<VoiceEngine>>>,
}

impl RoomClient {
    /// Spawns the actor on `rt`. Events arrive on the returned receiver (it can
    /// be drained from any executor).
    pub fn spawn(rt: &Handle, config: ClientConfig) -> (Self, mpsc::UnboundedReceiver<Event>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let state: Arc<Mutex<Arc<RoomState>>> = Arc::default();
        let voice: Arc<Mutex<Option<VoiceEngine>>> = Arc::default();
        let actor = Actor::new(rt.clone(), config, ev_tx, state.clone(), voice.clone());
        rt.spawn(actor.run(cmd_rx));
        (
            Self {
                cmd: cmd_tx,
                state,
                voice,
            },
            ev_rx,
        )
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.cmd.send(cmd);
    }

    pub fn state(&self) -> Arc<RoomState> {
        self.state.lock().unwrap().clone()
    }

    /// The running audio engine (in a room or during the mic test), e.g. to
    /// read the input level for a meter.
    pub fn voice(&self) -> Option<VoiceEngine> {
        self.voice.lock().unwrap().clone()
    }
}

/// Meet room link: `<meet_url>/rooms/<room>`.
pub fn invite_url(meet_url: &str, room: &str) -> String {
    let mut out = format!("{}/rooms/", meet_url.trim().trim_end_matches('/'));
    for b in room.trim().bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Display name for a participant: Meet identities are `<name>__<random>`.
pub fn display_name(name: &str, identity: &str) -> String {
    let name = name.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    match identity.rsplit_once("__") {
        Some((base, _)) if !base.is_empty() => base.to_string(),
        _ => identity.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Pure state model (unit tested)
// ---------------------------------------------------------------------------

/// The user's explicit mute/deafen state (Discord semantics: deafen implies
/// mute; un-muting while deafened also un-deafens).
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

/// Whether to fetch a fresh token and join again after the SDK gave up.
pub fn should_rejoin(reason: DisconnectReason) -> bool {
    !matches!(
        reason,
        DisconnectReason::ClientInitiated
            | DisconnectReason::DuplicateIdentity
            | DisconnectReason::ParticipantRemoved
            | DisconnectReason::RoomDeleted
    )
}

/// Delay before re-join attempt `attempt` (1-based).
pub fn rejoin_delay(attempt: u32) -> Duration {
    let secs = match attempt {
        0 | 1 => 1,
        2 => 2,
        3 => 5,
        4 => 10,
        _ => 20,
    };
    Duration::from_secs(secs)
}

pub fn disconnect_message(reason: DisconnectReason) -> &'static str {
    match reason {
        DisconnectReason::DuplicateIdentity => "同名身份在别处加入，已断开",
        DisconnectReason::ParticipantRemoved => "你已被移出房间",
        DisconnectReason::RoomDeleted => "房间已被删除",
        DisconnectReason::ServerShutdown => "服务器正在关闭",
        _ => "连接已断开",
    }
}

/// Plain-data view of one track publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PubSummary {
    pub source: TrackSource,
    pub audio: bool,
    pub muted: bool,
}

/// Builds the participant model from plain data.
pub fn summarize(
    identity: &str,
    name: &str,
    attributes: &HashMap<String, String>,
    pubs: &[PubSummary],
    quality: Quality,
) -> ParticipantInfo {
    let mic = pubs
        .iter()
        .find(|p| p.audio && matches!(p.source, TrackSource::Microphone | TrackSource::Unknown));
    ParticipantInfo {
        identity: identity.to_string(),
        name: display_name(name, identity),
        is_local: false,
        speaking: false,
        has_mic: mic.is_some(),
        mic_muted: mic.is_none_or(|p| p.muted),
        deafened: attributes.get(ATTR_DEAFENED).is_some_and(|v| v == "1" || v == "true"),
        streaming: pubs.iter().any(|p| p.source == TrackSource::Screenshare),
        stream_audio: pubs.iter().any(|p| p.source == TrackSource::ScreenshareAudio),
        watched: false,
        quality,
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

fn pub_summaries<'a>(pubs: impl Iterator<Item = (TrackSource, TrackKind, bool)> + 'a) -> Vec<PubSummary> {
    pubs.map(|(source, kind, muted)| PubSummary {
        source,
        audio: kind == TrackKind::Audio,
        muted,
    })
    .collect()
}

// ---------------------------------------------------------------------------
// Actor
// ---------------------------------------------------------------------------

enum Internal {
    Joined {
        generation: u64,
        result: Result<Joined>,
    },
    ChatReceived {
        id: String,
        identity: String,
        text: String,
        timestamp_ms: i64,
    },
    ChatSent(ChatMessage),
    ShareStarted {
        generation: u64,
        result: Result<ScreenShare>,
    },
    AttributesDenied(String),
}

struct Joined {
    room: Room,
    events: mpsc::UnboundedReceiver<RoomEvent>,
    mic: Option<LocalTrackPublication>,
    room_name: String,
}

struct Session {
    room: Room,
    events: mpsc::UnboundedReceiver<RoomEvent>,
    mic: Option<LocalTrackPublication>,
}

enum Share {
    Off,
    Starting,
    Live(Box<ScreenShare>),
}

enum Input {
    Cmd(Option<Command>),
    Room(Option<RoomEvent>),
    Internal(Internal),
    ShareEnded(ShareEnd),
    Tick,
    Rejoin,
}

struct Actor {
    rt: Handle,
    config: ClientConfig,
    events: mpsc::UnboundedSender<Event>,
    state_slot: Arc<Mutex<Arc<RoomState>>>,
    voice_slot: Arc<Mutex<Option<VoiceEngine>>>,
    internal_tx: mpsc::UnboundedSender<Internal>,
    internal_rx: mpsc::UnboundedReceiver<Internal>,

    voice: Option<VoiceEngine>,
    voice_failed: bool,
    mic_test: bool,
    local: LocalVoice,

    /// The room we want to be in (kept across re-joins).
    target: Option<JoinRequest>,
    /// Bumped on every join/leave so stale async results are discarded.
    generation: u64,
    session: Option<Session>,
    connection: Connection,
    room_name: String,
    local_identity: String,
    rejoin_at: Option<Instant>,
    rejoin_attempt: u32,
    attributes_denied: bool,

    participants: BTreeMap<String, ParticipantInfo>,
    active_speakers: HashSet<String>,
    /// Watched identities; the decoder once its video track is subscribed.
    watching: HashMap<String, Option<RemoteVideo>>,

    share: Share,
    share_stats: ShareStats,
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
    ) -> Self {
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        Self {
            rt,
            config,
            events,
            state_slot,
            voice_slot,
            internal_tx,
            internal_rx,
            voice: None,
            voice_failed: false,
            mic_test: false,
            local: LocalVoice::default(),
            target: None,
            generation: 0,
            session: None,
            connection: Connection::Idle,
            room_name: String::new(),
            local_identity: String::new(),
            rejoin_at: None,
            rejoin_attempt: 0,
            attributes_denied: false,
            participants: BTreeMap::new(),
            active_speakers: HashSet::new(),
            watching: HashMap::new(),
            share: Share::Off,
            share_stats: ShareStats::default(),
            slow_tick: 0,
            dirty: true,
        }
    }

    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        self.publish_state();
        loop {
            let input = {
                let room_events = self.session.as_mut().map(|s| &mut s.events);
                let share = match &self.share {
                    Share::Live(s) => Some(s),
                    _ => None,
                };
                let rejoin_at = self.rejoin_at;
                tokio::select! {
                    c = commands.recv() => Input::Cmd(c),
                    e = async { match room_events { Some(rx) => rx.recv().await, None => std::future::pending().await } } => Input::Room(e),
                    Some(m) = self.internal_rx.recv() => Input::Internal(m),
                    end = async { match share { Some(s) => s.wait_ended().await, None => std::future::pending().await } } => Input::ShareEnded(end),
                    _ = async { match rejoin_at { Some(t) => tokio::time::sleep_until(t).await, None => std::future::pending().await } } => Input::Rejoin,
                    _ = tick.tick() => Input::Tick,
                }
            };
            match input {
                Input::Cmd(None) => break,
                Input::Cmd(Some(c)) => self.on_command(c),
                Input::Room(Some(e)) => self.on_room_event(e),
                Input::Room(None) => self.on_disconnected(DisconnectReason::UnknownReason),
                Input::Internal(m) => self.on_internal(m),
                Input::ShareEnded(end) => self.on_share_ended(end),
                Input::Rejoin => {
                    self.rejoin_at = None;
                    self.start_join();
                }
                Input::Tick => self.on_tick(),
            }
            if self.dirty {
                self.publish_state();
            }
        }
        if self.target.is_some() {
            self.leave(None);
        }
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
        sort_participants(&mut participants);
        let share = match &self.share {
            Share::Off => ShareState::Off,
            Share::Starting => ShareState::Starting,
            Share::Live(s) => ShareState::Live {
                info: s.info().clone(),
                stats: self.share_stats.clone(),
            },
        };
        let state = RoomState {
            connection: self.connection,
            room: self.room_name.clone(),
            local_identity: self.local_identity.clone(),
            participants,
            muted: self.local.mic_muted(),
            deafened: self.local.deafened,
            share,
            voice_ok: self.voice.is_some() || !self.voice_failed,
            mic_test: self.mic_test,
        };
        *self.state_slot.lock().unwrap() = Arc::new(state);
        self.emit(Event::StateChanged);
    }

    // -- audio engine ------------------------------------------------------

    fn ensure_voice(&mut self) -> Option<VoiceEngine> {
        if self.voice.is_none() {
            let config = self.config.voice.clone();
            let rt = self.rt.clone();
            match tokio::task::block_in_place(|| VoiceEngine::start(config, rt)) {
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
            *self.voice_slot.lock().unwrap() = None;
            self.voice = None;
            self.dirty = true;
        }
    }

    fn apply_volumes_to(&self, v: &VoiceEngine, p: &ParticipantInfo) {
        if p.is_local {
            return;
        }
        let vol = self.config.volumes.get(&p.name).copied().unwrap_or_default();
        v.set_volume(&key(&p.identity, StreamKind::Voice), vol.voice);
        v.set_volume(&key(&p.identity, StreamKind::ScreenAudio), vol.stream);
    }

    fn apply_local_voice(&mut self) {
        if let Some(v) = &self.voice {
            v.set_muted(self.local.muted);
            v.set_deafened(self.local.deafened);
        }
        if let Some(mic) = self.session.as_ref().and_then(|s| s.mic.as_ref()) {
            if self.local.mic_muted() {
                mic.mute();
            } else {
                mic.unmute();
            }
        }
        self.refresh_local();
        self.dirty = true;
    }

    fn sync_deafened_attribute(&self) {
        if self.attributes_denied {
            return;
        }
        let Some(s) = &self.session else { return };
        let lp = s.room.local_participant();
        let value = if self.local.deafened { "1" } else { "0" };
        let current = lp.attributes().get(ATTR_DEAFENED).cloned();
        if current.as_deref() == Some(value) || (current.is_none() && !self.local.deafened) {
            return;
        }
        let tx = self.internal_tx.clone();
        self.rt.spawn(async move {
            let attrs = HashMap::from([(ATTR_DEAFENED.to_string(), value.to_string())]);
            match tokio::time::timeout(Duration::from_secs(5), lp.set_attributes(attrs)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    let _ = tx.send(Internal::AttributesDenied(e.to_string()));
                }
                Err(_) => {
                    let _ = tx.send(Internal::AttributesDenied("timed out".into()));
                }
            }
        });
    }

    // -- commands ----------------------------------------------------------

    fn on_command(&mut self, cmd: Command) {
        match cmd {
            Command::Join(req) => {
                if self.target.is_some() {
                    self.leave(None);
                }
                self.target = Some(req);
                self.rejoin_attempt = 0;
                self.connection = Connection::Connecting;
                self.dirty = true;
                self.start_join();
            }
            Command::Leave => {
                if self.target.is_some() {
                    self.leave(None);
                }
            }
            Command::SetMuted(m) => self.set_local(self.local.set_muted(m)),
            Command::ToggleMute => self.set_local(self.local.set_muted(!self.local.mic_muted())),
            Command::SetDeafened(d) => self.set_local(self.local.set_deafened(d)),
            Command::ToggleDeafen => self.set_local(self.local.set_deafened(!self.local.deafened)),
            Command::PushToTalk(down) => {
                if let Some(v) = &self.voice {
                    v.set_ptt(down);
                }
            }
            Command::StartShare(opts) => self.start_share(opts),
            Command::StopShare => self.stop_share(None),
            Command::Watch(identity) => self.watch(identity),
            Command::Unwatch(identity) => self.unwatch(&identity, true),
            Command::SetVolume { name, volume } => {
                self.config.volumes.insert(name.clone(), volume);
                if let Some(v) = &self.voice {
                    for p in self.participants.values().filter(|p| p.name == name) {
                        self.apply_volumes_to(v, p);
                    }
                }
            }
            Command::SendChat(text) => self.send_chat(text),
            Command::SetVoiceConfig(cfg) => {
                self.config.voice = cfg.clone();
                if let Some(v) = &self.voice
                    && let Err(e) = v.set_config(cfg)
                {
                    self.emit(Event::Error(format!("音频设置未能生效：{e:#}")));
                }
            }
            Command::SetInputGain(g) => {
                self.config.input_gain = g;
                if let Some(v) = &self.voice {
                    v.set_input_gain(g);
                }
            }
            Command::SetMicTest(on) => {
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
        }
    }

    fn set_local(&mut self, (next, cue): (LocalVoice, Option<Cue>)) {
        if next == self.local {
            return;
        }
        let deafened_changed = next.deafened != self.local.deafened;
        self.local = next;
        self.apply_local_voice();
        if let Some(c) = cue {
            self.cue(c);
        }
        if deafened_changed {
            self.sync_deafened_attribute();
        }
    }

    fn start_join(&mut self) {
        let Some(req) = self.target.clone() else { return };
        self.generation += 1;
        let generation = self.generation;
        let mic_source = self.ensure_voice().map(|v| v.mic_source());
        let mic_muted = self.local.mic_muted();
        let tx = self.internal_tx.clone();
        self.rt.spawn(async move {
            let result = connect(req, mic_source, mic_muted).await;
            let _ = tx.send(Internal::Joined { generation, result });
        });
    }

    /// Tears the session down. With `error == None` this was the user leaving.
    fn leave(&mut self, error: Option<String>) {
        self.target = None;
        self.generation += 1;
        self.rejoin_at = None;
        self.rejoin_attempt = 0;
        self.stop_share(None);
        self.teardown_session();
        self.connection = Connection::Idle;
        self.room_name.clear();
        self.local_identity.clear();
        self.attributes_denied = false;
        self.release_voice_if_idle();
        self.dirty = true;
        self.emit(Event::Left { error });
    }

    /// Drops the current LiveKit connection and everything bound to it.
    fn teardown_session(&mut self) {
        for (identity, _) in std::mem::take(&mut self.watching) {
            self.emit(Event::WatchEnded { identity });
        }
        if let Some(v) = &self.voice {
            v.clear_remotes();
        }
        self.participants.clear();
        self.active_speakers.clear();
        if let Some(s) = self.session.take() {
            let room = s.room;
            // Closing waits for the server; do not hold up the actor.
            self.rt.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(3), room.close()).await;
            });
        }
        self.dirty = true;
    }

    // -- internal results ----------------------------------------------------

    fn on_internal(&mut self, m: Internal) {
        match m {
            Internal::Joined { generation, result } => {
                if generation != self.generation || self.target.is_none() {
                    if let Ok(j) = result {
                        self.rt.spawn(async move {
                            let _ = j.room.close().await;
                        });
                    }
                    return;
                }
                match result {
                    Ok(j) => self.on_joined(j),
                    Err(e) => {
                        let msg = describe_error(&e);
                        warn!("join failed: {msg}");
                        if self.rejoin_attempt > 0 {
                            // Keep trying while the user stays in the room.
                            self.schedule_rejoin();
                        } else {
                            self.leave(Some(join_error_message(&msg)));
                        }
                    }
                }
            }
            Internal::ChatReceived {
                id,
                identity,
                text,
                timestamp_ms,
            } => {
                let name = self
                    .participants
                    .get(&identity)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| display_name("", &identity));
                self.emit(Event::Chat(ChatMessage {
                    id,
                    is_local: identity == self.local_identity,
                    identity,
                    name,
                    text,
                    timestamp_ms,
                }));
            }
            Internal::ChatSent(m) => self.emit(Event::Chat(m)),
            Internal::ShareStarted { generation, result } => self.on_share_started(generation, result),
            Internal::AttributesDenied(e) => {
                if !self.attributes_denied {
                    self.attributes_denied = true;
                    warn!("set_attributes rejected ({e}); deafened state is not broadcast");
                    self.emit(Event::Notice(
                        "服务器不允许更新参与者属性，其他人看不到你的闭麦状态".into(),
                    ));
                }
            }
        }
    }

    fn on_joined(&mut self, j: Joined) {
        let lp = j.room.local_participant();
        info!("joined room {} as {}", j.room_name, lp.identity());
        let rejoined = self.rejoin_attempt > 0;
        self.rejoin_attempt = 0;
        self.room_name = j.room_name;
        self.local_identity = lp.identity().to_string();
        self.connection = Connection::Connected;
        let remotes = j.room.remote_participants();
        self.session = Some(Session {
            room: j.room,
            events: j.events,
            mic: j.mic,
        });
        self.participants.clear();
        self.refresh_local();
        for p in remotes.values() {
            for publication in p.track_publications().values() {
                if is_mic(publication.source(), publication.kind()) {
                    publication.set_subscribed(true);
                }
            }
            self.refresh_remote(p);
        }
        self.apply_local_voice();
        self.sync_deafened_attribute();
        self.dirty = true;
        if !rejoined {
            self.cue(Cue::SelfJoin);
        }
        self.emit(Event::Joined {
            room: self.room_name.clone(),
        });
    }

    /// Re-reads the room after an SDK reconnect: participants that left while we
    /// were away, and microphones published meanwhile.
    fn resync(&mut self) {
        let Some(s) = &self.session else { return };
        let remotes = s.room.remote_participants();
        let present: HashSet<String> = remotes.keys().map(|k| k.to_string()).collect();
        let gone: Vec<String> = self
            .participants
            .keys()
            .filter(|id| **id != self.local_identity && !present.contains(*id))
            .cloned()
            .collect();
        for identity in gone {
            self.participants.remove(&identity);
            if self.watching.contains_key(&identity) {
                self.unwatch(&identity, false);
            }
        }
        for p in remotes.values() {
            for publication in p.track_publications().values() {
                if is_mic(publication.source(), publication.kind()) && !publication.is_subscribed() {
                    publication.set_subscribed(true);
                }
            }
            self.refresh_remote(p);
        }
        self.refresh_local();
    }

    fn schedule_rejoin(&mut self) {
        self.rejoin_attempt += 1;
        self.connection = Connection::Reconnecting {
            attempt: self.rejoin_attempt,
        };
        self.rejoin_at = Some(Instant::now() + rejoin_delay(self.rejoin_attempt));
        self.dirty = true;
    }

    // -- room events ---------------------------------------------------------

    fn on_room_event(&mut self, e: RoomEvent) {
        match e {
            RoomEvent::ParticipantConnected(p) => {
                let known = self.participants.contains_key(p.identity().as_str());
                self.refresh_remote(&p);
                // The SDK replays participants after a full reconnect: no cue.
                if !known && self.connection == Connection::Connected {
                    self.cue(Cue::PeerJoin);
                }
            }
            RoomEvent::ParticipantDisconnected(p) => {
                let identity = p.identity().to_string();
                self.participants.remove(&identity);
                self.active_speakers.remove(&identity);
                if let Some(v) = &self.voice {
                    v.remove_remote(&key(&identity, StreamKind::Voice));
                    v.remove_remote(&key(&identity, StreamKind::ScreenAudio));
                }
                if self.watching.remove(&identity).is_some() {
                    self.emit(Event::WatchEnded { identity });
                }
                if self.connection == Connection::Connected {
                    self.cue(Cue::PeerLeave);
                }
                self.dirty = true;
            }
            RoomEvent::TrackPublished {
                publication,
                participant,
            } => {
                let identity = participant.identity().to_string();
                match publication.source() {
                    TrackSource::Screenshare => {
                        self.cue(Cue::StreamStart);
                        if self.watching.contains_key(&identity) {
                            publication.set_subscribed(true);
                        }
                    }
                    TrackSource::ScreenshareAudio => {
                        if self.watching.contains_key(&identity) {
                            publication.set_subscribed(true);
                        }
                    }
                    s if is_mic(s, publication.kind()) => publication.set_subscribed(true),
                    _ => {}
                }
                self.refresh_remote(&participant);
            }
            RoomEvent::TrackUnpublished {
                publication,
                participant,
            } => {
                let identity = participant.identity().to_string();
                if publication.source() == TrackSource::Screenshare {
                    self.cue(Cue::StreamStop);
                    self.unwatch(&identity, false);
                }
                self.refresh_remote(&participant);
            }
            RoomEvent::TrackSubscribed {
                track,
                publication,
                participant,
            } => self.on_track_subscribed(track, publication, participant),
            RoomEvent::TrackUnsubscribed {
                publication,
                participant,
                ..
            } => {
                let identity = participant.identity().to_string();
                if let Some(v) = &self.voice {
                    match publication.source() {
                        TrackSource::ScreenshareAudio => v.remove_remote(&key(&identity, StreamKind::ScreenAudio)),
                        s if is_mic(s, publication.kind()) => v.remove_remote(&key(&identity, StreamKind::Voice)),
                        _ => {}
                    }
                }
            }
            RoomEvent::TrackSubscriptionFailed {
                participant,
                error,
                track_sid,
            } => warn!("subscribing {track_sid} of {} failed: {error}", participant.identity()),
            RoomEvent::TrackMuted { participant, .. }
            | RoomEvent::TrackUnmuted { participant, .. }
            | RoomEvent::ParticipantNameChanged { participant, .. }
            | RoomEvent::ParticipantAttributesChanged { participant, .. }
            | RoomEvent::ConnectionQualityChanged { participant, .. } => self.refresh_participant(&participant),
            RoomEvent::ActiveSpeakersChanged { speakers } => {
                self.active_speakers = speakers.iter().map(|p| p.identity().to_string()).collect();
            }
            RoomEvent::TextStreamOpened {
                reader,
                topic,
                participant_identity,
            } => {
                if topic != CHAT_TOPIC {
                    return;
                }
                let Some(reader) = reader.take() else { return };
                let tx = self.internal_tx.clone();
                let identity = participant_identity.to_string();
                self.rt.spawn(async move {
                    let info = reader.info().clone();
                    match reader.read_all().await {
                        Ok(text) => {
                            let _ = tx.send(Internal::ChatReceived {
                                id: info.id,
                                identity,
                                text,
                                timestamp_ms: info.timestamp.timestamp_millis(),
                            });
                        }
                        Err(e) => warn!("chat stream from {identity} failed: {e}"),
                    }
                });
            }
            RoomEvent::LocalTrackRepublished { publication, .. } => {
                if publication.source() == TrackSource::Microphone {
                    if let Some(s) = &mut self.session {
                        s.mic = Some(publication);
                    }
                    self.apply_local_voice();
                }
            }
            RoomEvent::Reconnecting => {
                info!("connection lost, SDK reconnecting");
                self.connection = Connection::Reconnecting { attempt: 0 };
                self.dirty = true;
            }
            RoomEvent::Reconnected => {
                info!("reconnected");
                self.connection = Connection::Connected;
                self.resync();
                self.dirty = true;
            }
            RoomEvent::Disconnected { reason } => self.on_disconnected(reason),
            _ => {}
        }
    }

    fn on_track_subscribed(
        &mut self,
        track: RemoteTrack,
        publication: RemoteTrackPublication,
        participant: RemoteParticipant,
    ) {
        let identity = participant.identity().to_string();
        let watched = self.watching.contains_key(&identity);
        match (track, publication.source()) {
            (RemoteTrack::Audio(a), TrackSource::ScreenshareAudio) => {
                if !watched {
                    publication.set_subscribed(false);
                } else if let Some(v) = &self.voice {
                    v.add_remote(key(&identity, StreamKind::ScreenAudio), a);
                }
            }
            (RemoteTrack::Audio(a), _) => {
                if let Some(v) = &self.voice {
                    v.add_remote(key(&identity, StreamKind::Voice), a);
                }
            }
            (RemoteTrack::Video(v), TrackSource::Screenshare) => {
                if !watched {
                    publication.set_subscribed(false);
                    return;
                }
                let video = RemoteVideo::start(v, &self.rt);
                self.watching.insert(identity.clone(), Some(video.clone()));
                self.emit(Event::WatchStarted { identity, video });
            }
            (RemoteTrack::Video(_), _) => publication.set_subscribed(false),
        }
        self.refresh_remote(&participant);
    }

    fn on_disconnected(&mut self, reason: DisconnectReason) {
        if self.session.is_none() {
            return;
        }
        warn!("disconnected: {reason:?}");
        // The connection is gone; a running share is lost with it.
        if let Share::Live(_) | Share::Starting = self.share {
            self.stop_share(Some(ShareEnd::Error("连接中断".into())));
        }
        self.teardown_session();
        if self.target.is_some() && should_rejoin(reason) {
            self.schedule_rejoin();
        } else {
            self.leave(Some(disconnect_message(reason).to_string()));
        }
    }

    // -- participants model --------------------------------------------------

    fn refresh_participant(&mut self, p: &Participant) {
        match p {
            Participant::Local(_) => self.refresh_local(),
            Participant::Remote(r) => self.refresh_remote(r),
        }
    }

    fn refresh_remote(&mut self, p: &RemoteParticipant) {
        let pubs = pub_summaries(
            p.track_publications()
                .values()
                .map(|t| (t.source(), t.kind(), t.is_muted())),
        );
        let identity = p.identity().to_string();
        let mut info = summarize(
            &identity,
            &p.name(),
            &p.attributes(),
            &pubs,
            p.connection_quality().into(),
        );
        let old = self.participants.get(&identity);
        info.speaking = old.is_some_and(|o| o.speaking) && !info.mic_muted;
        info.watched = self.watching.contains_key(&identity);
        let name_changed = old.is_none_or(|o| o.name != info.name);
        if name_changed && let Some(v) = &self.voice {
            self.apply_volumes_to(v, &info);
        }
        if old != Some(&info) {
            self.participants.insert(identity, info);
            self.dirty = true;
        }
    }

    fn refresh_local(&mut self) {
        let Some(s) = &self.session else { return };
        let lp = s.room.local_participant();
        let identity = lp.identity().to_string();
        let old_speaking = self.participants.get(&identity).is_some_and(|o| o.speaking);
        let has_mic = s.mic.is_some();
        let info = ParticipantInfo {
            name: display_name(&lp.name(), &identity),
            identity: identity.clone(),
            is_local: true,
            speaking: old_speaking && !self.local.mic_muted(),
            has_mic,
            mic_muted: !has_mic || self.local.mic_muted(),
            deafened: self.local.deafened,
            streaming: matches!(self.share, Share::Live(_)),
            stream_audio: false,
            watched: false,
            quality: lp.connection_quality().into(),
        };
        if self.participants.get(&identity) != Some(&info) {
            self.participants.insert(identity, info);
            self.dirty = true;
        }
    }

    fn on_tick(&mut self) {
        // Speaking indicators: our own engine levels react faster than the
        // server's active-speaker updates; use either.
        if let (Some(v), Some(_)) = (&self.voice, &self.session) {
            for p in self.participants.values_mut() {
                let speaking = if p.is_local {
                    !p.mic_muted
                        && ((v.is_transmitting() && v.input_level() > SPEAKING_LEVEL)
                            || self.active_speakers.contains(&p.identity))
                } else {
                    !p.mic_muted
                        && (v.remote_level(&key(&p.identity, StreamKind::Voice)) > SPEAKING_LEVEL
                            || self.active_speakers.contains(&p.identity))
                };
                if speaking != p.speaking {
                    p.speaking = speaking;
                    self.dirty = true;
                }
            }
        } else if self.session.is_some() {
            for p in self.participants.values_mut() {
                let speaking = !p.mic_muted && self.active_speakers.contains(&p.identity);
                if speaking != p.speaking {
                    p.speaking = speaking;
                    self.dirty = true;
                }
            }
        }

        self.slow_tick += 1;
        if self.slow_tick < SLOW_TICKS {
            return;
        }
        self.slow_tick = 0;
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
        // Drop decoders whose track ended without an unpublish event.
        let ended: Vec<String> = self
            .watching
            .iter()
            .filter(|(_, v)| v.as_ref().is_some_and(|v| v.is_ended()))
            .map(|(k, _)| k.clone())
            .collect();
        for identity in ended {
            self.unwatch(&identity, false);
        }
    }

    // -- watching --------------------------------------------------------------

    fn find_remote(&self, identity: &str) -> Option<RemoteParticipant> {
        let s = self.session.as_ref()?;
        s.room
            .remote_participants()
            .into_iter()
            .find(|(id, _)| id.as_str() == identity)
            .map(|(_, p)| p)
    }

    fn watch(&mut self, identity: String) {
        if self.watching.contains_key(&identity) {
            return;
        }
        let Some(p) = self.find_remote(&identity) else { return };
        let pubs: Vec<RemoteTrackPublication> = p.track_publications().into_values().collect();
        if !pubs.iter().any(|t| t.source() == TrackSource::Screenshare) {
            return;
        }
        self.watching.insert(identity.clone(), None);
        for t in &pubs {
            if matches!(t.source(), TrackSource::Screenshare | TrackSource::ScreenshareAudio) {
                t.set_subscribed(true);
            }
        }
        // Already subscribed (e.g. a quick unwatch/watch): handle right away.
        for t in pubs {
            if matches!(t.source(), TrackSource::Screenshare | TrackSource::ScreenshareAudio)
                && let Some(track) = t.track()
            {
                self.on_track_subscribed(track, t, p.clone());
            }
        }
        self.refresh_remote(&p);
    }

    fn unwatch(&mut self, identity: &str, unsubscribe: bool) {
        if self.watching.remove(identity).is_none() {
            return;
        }
        if let Some(v) = &self.voice {
            v.remove_remote(&key(identity, StreamKind::ScreenAudio));
        }
        if let Some(p) = self.find_remote(identity) {
            if unsubscribe {
                for t in p.track_publications().values() {
                    if matches!(t.source(), TrackSource::Screenshare | TrackSource::ScreenshareAudio) {
                        t.set_subscribed(false);
                    }
                }
            }
            self.refresh_remote(&p);
        }
        self.emit(Event::WatchEnded {
            identity: identity.to_string(),
        });
        self.dirty = true;
    }

    // -- sharing -----------------------------------------------------------------

    fn start_share(&mut self, opts: ShareOptions) {
        if !matches!(self.share, Share::Off) {
            return;
        }
        let Some(s) = &self.session else {
            self.emit(Event::Error("尚未连接到房间".into()));
            return;
        };
        let lp = s.room.local_participant();
        let generation = self.generation;
        let tx = self.internal_tx.clone();
        self.rt.spawn(async move {
            let result = ScreenShare::start(&lp, opts).await;
            let _ = tx.send(Internal::ShareStarted { generation, result });
        });
        self.share = Share::Starting;
        self.dirty = true;
    }

    fn on_share_started(&mut self, generation: u64, result: Result<ScreenShare>) {
        let wanted = generation == self.generation && matches!(self.share, Share::Starting);
        match result {
            Ok(share) if wanted => {
                self.share_stats = ShareStats::default();
                self.emit(Event::ShareStarted {
                    info: share.info().clone(),
                    preview: share.preview(),
                });
                self.share = Share::Live(Box::new(share));
                self.cue(Cue::StreamStart);
                self.refresh_local();
            }
            Ok(share) => {
                // Cancelled (stop or leave) while starting.
                self.stop_screen_share(share);
            }
            Err(e) => {
                if wanted {
                    self.share = Share::Off;
                    self.emit(Event::Error(format!("无法开始直播：{e:#}")));
                    self.emit(Event::ShareStopped {
                        reason: Some(ShareEnd::Error(format!("{e:#}"))),
                    });
                }
            }
        }
        self.dirty = true;
    }

    fn stop_share(&mut self, reason: Option<ShareEnd>) {
        match std::mem::replace(&mut self.share, Share::Off) {
            Share::Off => return,
            Share::Starting => {}
            Share::Live(share) => {
                self.stop_screen_share(*share);
                self.cue(Cue::StreamStop);
            }
        }
        self.emit(Event::ShareStopped { reason });
        self.refresh_local();
        self.dirty = true;
    }

    fn stop_screen_share(&self, share: ScreenShare) {
        match &self.session {
            Some(s) => {
                let lp = s.room.local_participant();
                self.rt.spawn(async move {
                    if let Err(e) = share.stop(&lp).await {
                        warn!("stopping share: {e:#}");
                    }
                });
            }
            // No room left to unpublish from; dropping stops capture.
            None => drop(share),
        }
    }

    fn on_share_ended(&mut self, end: ShareEnd) {
        info!("share ended: {end:?}");
        self.stop_share(Some(end));
    }

    // -- chat --------------------------------------------------------------------

    fn send_chat(&mut self, text: String) {
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(s) = &self.session else {
            self.emit(Event::Error("尚未连接到房间，消息未发送".into()));
            return;
        };
        let lp = s.room.local_participant();
        let tx = self.internal_tx.clone();
        let events = self.events.clone();
        let identity = self.local_identity.clone();
        let name = display_name(&lp.name(), &identity);
        self.rt.spawn(async move {
            match lp.send_text(&text, SendTextOptions::new_with_topic(CHAT_TOPIC)).await {
                Ok(info) => {
                    let _ = tx.send(Internal::ChatSent(ChatMessage {
                        id: info.id,
                        identity,
                        name,
                        text,
                        timestamp_ms: info.timestamp.timestamp_millis(),
                        is_local: true,
                    }));
                }
                Err(e) => {
                    warn!("sending chat failed: {e}");
                    let _ = events.send(Event::Error(format!("消息发送失败：{e}")));
                }
            }
        });
    }
}

fn key(identity: &str, kind: StreamKind) -> PlaybackKey {
    PlaybackKey {
        identity: identity.to_string(),
        kind,
    }
}

fn is_mic(source: TrackSource, kind: TrackKind) -> bool {
    kind == TrackKind::Audio && matches!(source, TrackSource::Microphone | TrackSource::Unknown)
}

fn join_error_message(detail: &str) -> String {
    format!("加入房间失败：{detail}")
}

/// Top-level context plus the root cause, without the long middle of the chain
/// (reqwest errors repeat the whole URL).
fn describe_error(e: &anyhow::Error) -> String {
    let root = e.root_cause().to_string();
    let top = e.to_string();
    if top == root {
        top
    } else if root.contains("timed out") {
        format!("{top}（连接超时）")
    } else {
        format!("{top}（{root}）")
    }
}

/// Fetches a token, connects and publishes the microphone.
async fn connect(
    req: JoinRequest,
    mic_source: Option<livekit::webrtc::audio_source::native::NativeAudioSource>,
    mic_muted: bool,
) -> Result<Joined> {
    let details = token::fetch(&req.meet_url, &req.room, &req.name)
        .await
        .context("获取令牌失败")?;
    let mut options = RoomOptions::default();
    options.auto_subscribe = false;
    let (room, events) = tokio::time::timeout(
        Duration::from_secs(20),
        Room::connect(&details.server_url, &details.participant_token, options),
    )
    .await
    .map_err(|_| anyhow::anyhow!("连接 {} 超时", details.server_url))?
    .with_context(|| format!("连接 {} 失败", details.server_url))?;

    let mut mic = None;
    if let Some(source) = mic_source {
        let track = LocalAudioTrack::create_audio_track("microphone", RtcAudioSource::Native(source));
        match room
            .local_participant()
            .publish_track(
                LocalTrack::Audio(track),
                TrackPublishOptions {
                    source: TrackSource::Microphone,
                    audio_encoding: Some(AudioEncoding { max_bitrate: 64_000 }),
                    dtx: true,
                    red: true,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(publication) => {
                if mic_muted {
                    publication.mute();
                }
                mic = Some(publication);
            }
            Err(e) => warn!("publishing microphone failed: {e}"),
        }
    }
    Ok(Joined {
        room_name: if details.room_name.is_empty() {
            req.room
        } else {
            details.room_name
        },
        room,
        events,
        mic,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mute_deafen_transitions() {
        let s = LocalVoice::default();
        let (s, cue) = s.set_muted(true);
        assert_eq!(cue, Some(Cue::Mute));
        assert!(s.mic_muted());

        // Deafen while muted, then undeafen: stays muted.
        let (s, cue) = s.set_deafened(true);
        assert_eq!(cue, Some(Cue::Deafen));
        let (s, cue) = s.set_deafened(false);
        assert_eq!(cue, Some(Cue::Undeafen));
        assert!(s.mic_muted());

        // Deafen while unmuted implies mute; unmute un-deafens.
        let (s, _) = s.set_muted(false);
        assert!(!s.mic_muted());
        let (s, _) = s.set_deafened(true);
        assert!(s.mic_muted());
        let (s, cue) = s.set_muted(false);
        assert_eq!(cue, Some(Cue::Undeafen));
        assert_eq!(s, LocalVoice::default());

        // No-ops produce no cue.
        assert_eq!(s.set_muted(false).1, None);
        assert_eq!(s.set_deafened(false).1, None);
    }

    #[test]
    fn mute_while_deafened_is_noop() {
        let (s, _) = LocalVoice::default().set_deafened(true);
        let (s2, cue) = s.set_muted(true);
        assert_eq!(cue, None);
        assert_eq!(s, s2);
    }

    #[test]
    fn rejoin_policy() {
        assert!(should_rejoin(DisconnectReason::SignalClose));
        assert!(should_rejoin(DisconnectReason::UnknownReason));
        assert!(should_rejoin(DisconnectReason::ConnectionTimeout));
        assert!(!should_rejoin(DisconnectReason::ClientInitiated));
        assert!(!should_rejoin(DisconnectReason::DuplicateIdentity));
        assert!(!should_rejoin(DisconnectReason::ParticipantRemoved));
        assert!(!should_rejoin(DisconnectReason::RoomDeleted));
        let delays: Vec<u64> = (1..=7).map(|a| rejoin_delay(a).as_secs()).collect();
        assert!(delays.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(*delays.last().unwrap(), 20);
    }

    #[test]
    fn display_names() {
        assert_eq!(display_name("loia", "loia__ab12"), "loia");
        assert_eq!(display_name("  ", "小明__x9z"), "小明");
        assert_eq!(display_name("", "plain"), "plain");
        assert_eq!(display_name("", "__x"), "__x");
    }

    #[test]
    fn invite_links() {
        assert_eq!(
            invite_url("https://meet.example.com/", "dev-room"),
            "https://meet.example.com/rooms/dev-room"
        );
        assert_eq!(invite_url("https://m.x", "a b"), "https://m.x/rooms/a%20b");
        assert_eq!(invite_url("https://m.x", "房"), "https://m.x/rooms/%E6%88%BF");
    }

    fn pubs(list: &[(TrackSource, bool, bool)]) -> Vec<PubSummary> {
        list.iter()
            .map(|&(source, audio, muted)| PubSummary { source, audio, muted })
            .collect()
    }

    #[test]
    fn summarize_participant() {
        let attrs = HashMap::from([(ATTR_DEAFENED.to_string(), "1".to_string())]);
        let p = summarize(
            "bob__1",
            "Bob",
            &attrs,
            &pubs(&[
                (TrackSource::Microphone, true, false),
                (TrackSource::Screenshare, false, false),
                (TrackSource::ScreenshareAudio, true, false),
            ]),
            Quality::Good,
        );
        assert_eq!(p.name, "Bob");
        assert!(p.has_mic && !p.mic_muted && p.deafened && p.streaming && p.stream_audio);
        assert_eq!(p.quality, Quality::Good);

        // Browser user without a microphone shows as muted, not deafened.
        let p = summarize("web__2", "", &HashMap::new(), &[], Quality::Unknown);
        assert_eq!(p.name, "web");
        assert!(!p.has_mic && p.mic_muted && !p.deafened && !p.streaming);

        let p = summarize(
            "c",
            "C",
            &HashMap::new(),
            &pubs(&[(TrackSource::Microphone, true, true)]),
            Quality::Poor,
        );
        assert!(p.has_mic && p.mic_muted);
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
