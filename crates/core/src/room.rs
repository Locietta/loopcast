//! `RoomClient`: one P2P or LiveKit room session (voice + screen share + chat) driven
//! by an actor task on the app's tokio runtime.
//!
//! The UI holds a cheap [`RoomClient`] handle: it sends [`Command`]s, drains
//! [`Event`]s and reads an immutable [`RoomState`] snapshot whenever it is
//! told the state changed. Nothing here blocks the caller.
//!
//! Each user is one mesh peer or one LiveKit participant with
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
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::p2p;
use crate::settings::VolumeSettings;
mod mesh;
#[cfg(test)]
mod playback_test;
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

/// An invitation is a bearer capability. Never expose it through Debug or settings.
#[derive(Clone)]
pub struct Invitation(pub String);
impl Invitation {
    pub fn parse(value: String) -> Option<Self> {
        p2p::valid_link(&value).then_some(Self(value))
    }
}
impl std::fmt::Debug for Invitation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Invitation([redacted])")
    }
}

#[derive(Debug, Clone)]
pub enum Command {
    P2p {
        name: String,
        room: String,
        invite: Option<Invitation>,
    },
    Join(JoinRequest),
    Leave,
    SetMuted(bool),
    ToggleMute,
    SetDeafened(bool),
    ToggleDeafen,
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
    /// A chat message; `id` is the caller's handle for the matching
    /// [`Event::ChatSent`] / [`Event::ChatFailed`].
    SendChat {
        id: u64,
        text: String,
    },
    SetVoiceConfig(VoiceConfig),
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
    /// A connected P2P viewer of our local screen.
    pub watching_me: bool,
    pub quality: Quality,
    pub route: Option<&'static str>,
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
    pub p2p_invite: Option<Invitation>,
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
    /// The microphone device works (false while it keeps failing to open
    /// or stopped delivering audio).
    pub input_ok: bool,
    /// The playback device works.
    pub output_ok: bool,
    /// Our microphone is being (re)published, e.g. right after a reconnect.
    pub mic_publishing: bool,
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
    /// Read-only access for the UI. Never hand out clones: the last clone's
    /// drop joins the WASAPI threads and must stay off the UI thread.
    voice: Arc<Mutex<Option<VoiceEngine>>>,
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
        let (closed_tx, closed) = watch::channel(false);
        let actor = Actor::new(rt.clone(), config, ev_tx, state.clone(), voice.clone(), closed_tx);
        rt.spawn(actor.run(cmd_rx));
        (
            Self {
                cmd: cmd_tx,
                state,
                voice,
                closed,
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

    /// Leaves the room (stopping a share before closing the connection, so no
    /// ghost participant stays behind), releases the audio engine and stops the
    /// client. Resolves when all of that is done; bound it with a timeout.
    pub fn shutdown(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let _ = self.cmd.send(Command::Shutdown);
        let mut closed = self.closed.clone();
        async move {
            // Errors mean the actor is already gone.
            let _ = closed.wait_for(|c| *c).await;
        }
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
        watching_me: false,
        quality,
        route: None,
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

/// Playback stream a remote audio track feeds. Used for both subscribe and
/// unsubscribe so the two always agree.
fn audio_kind(source: TrackSource) -> StreamKind {
    if source == TrackSource::ScreenshareAudio {
        StreamKind::ScreenAudio
    } else {
        StreamKind::Voice
    }
}

/// Which track SID currently feeds each playback key. A peer that republishes
/// (e.g. a browser switching microphones) gets the new track subscribed before
/// the old one is unsubscribed; only the SID feeding a key may remove it.
#[derive(Debug, Default)]
struct AudioRoutes {
    map: HashMap<PlaybackKey, String>,
}

impl AudioRoutes {
    fn subscribed(&mut self, key: PlaybackKey, sid: &str) {
        self.map.insert(key, sid.to_string());
    }

    /// True when `sid` fed `key`; the caller then removes it from the engine.
    fn unsubscribed(&mut self, key: &PlaybackKey, sid: &str) -> bool {
        if self.map.get(key).is_some_and(|s| s == sid) {
            self.map.remove(key);
            true
        } else {
            false
        }
    }

    fn remove(&mut self, key: &PlaybackKey) {
        self.map.remove(key);
    }

    fn clear(&mut self) {
        self.map.clear();
    }
}

/// A decoder that can be told to stop (abstracted for unit tests).
trait Decoder {
    fn end(&self);
    fn is_ended(&self) -> bool;
}

impl Decoder for RemoteVideo {
    fn end(&self) {
        RemoteVideo::end(self);
    }

    fn is_ended(&self) -> bool {
        RemoteVideo::is_ended(self)
    }
}

/// How long a watch whose video went away waits for the reason (an
/// unpublish, the streamer leaving) before it is reported. livekit sends
/// `TrackUnsubscribed`, then `TrackUnpublished`, then `ParticipantDisconnected`.
const WATCH_END_GRACE: Duration = Duration::from_millis(400);

enum WatchSlot<V> {
    /// Subscribed, waiting for the video track.
    Waiting,
    Attached {
        sid: String,
        video: V,
    },
    /// The video went away (decoder already ended); reported as `reason`
    /// once `since` is [`WATCH_END_GRACE`] old, unless a better reason or a
    /// new track arrives first.
    Ending {
        since: Instant,
        reason: WatchEnd,
    },
}

/// Watched screen shares by identity, with the decoder and the SID of the
/// video track it decodes once subscribed. Removing a watch always ends its
/// decoder: WebRTC rarely reports the end of a subscription by itself.
struct Watches<V: Decoder> {
    map: HashMap<String, WatchSlot<V>>,
}

impl<V: Decoder> Default for Watches<V> {
    fn default() -> Self {
        Self { map: HashMap::new() }
    }
}

impl<V: Decoder> Watches<V> {
    fn contains(&self, identity: &str) -> bool {
        self.map.contains_key(identity)
    }

    /// Starts watching; false if already watched.
    fn begin(&mut self, identity: &str) -> bool {
        if self.contains(identity) {
            return false;
        }
        self.map.insert(identity.to_string(), WatchSlot::Waiting);
        true
    }

    /// Stores the decoder of a watched identity's video track `sid`, ending a
    /// decoder it replaces. False (and `video` is ended) when not watched.
    fn attach(&mut self, identity: &str, sid: &str, video: V) -> bool {
        match self.map.get_mut(identity) {
            Some(slot) => {
                let old = std::mem::replace(
                    slot,
                    WatchSlot::Attached {
                        sid: sid.to_string(),
                        video,
                    },
                );
                if let WatchSlot::Attached { video, .. } = old {
                    video.end();
                }
                true
            }
            None => {
                video.end();
                false
            }
        }
    }

    /// Whether `sid` is the video track currently decoded for `identity`
    /// (a late unsubscribe of an earlier subscription is not).
    fn is_attached(&self, identity: &str, sid: &str) -> bool {
        matches!(self.map.get(identity), Some(WatchSlot::Attached { sid: s, .. }) if s == sid)
    }

    /// The video of a watch went away for `reason`: ends the decoder and
    /// starts the grace period. A stronger reason replaces a weaker one
    /// (`Lost` < `StreamEnded`); false if not watched.
    fn ending(&mut self, identity: &str, reason: WatchEnd, now: Instant) -> bool {
        let Some(slot) = self.map.get_mut(identity) else {
            return false;
        };
        match slot {
            WatchSlot::Ending { reason: r, since } => {
                if *r == WatchEnd::Lost && reason != WatchEnd::Lost {
                    *r = reason;
                    *since = now;
                }
            }
            _ => {
                if let WatchSlot::Attached { video, .. } =
                    std::mem::replace(slot, WatchSlot::Ending { since: now, reason })
                {
                    video.end();
                }
            }
        }
        true
    }

    /// Ending watches whose grace period is over, with their reason.
    fn due(&self, now: Instant) -> Vec<(String, WatchEnd)> {
        self.map
            .iter()
            .filter_map(|(id, slot)| match slot {
                WatchSlot::Ending { since, reason } if now.duration_since(*since) >= WATCH_END_GRACE => {
                    Some((id.clone(), *reason))
                }
                _ => None,
            })
            .collect()
    }

    /// Stops watching, ending the decoder; false if not watched.
    fn end(&mut self, identity: &str) -> bool {
        match self.map.remove(identity) {
            Some(slot) => {
                if let WatchSlot::Attached { video, .. } = slot {
                    video.end();
                }
                true
            }
            None => false,
        }
    }

    /// Ends every watch; returns the identities.
    fn end_all(&mut self) -> Vec<String> {
        let ids: Vec<String> = self.map.keys().cloned().collect();
        for id in &ids {
            self.end(id);
        }
        ids
    }

    /// Watches whose decoder ended on its own.
    fn ended(&self) -> Vec<String> {
        self.map
            .iter()
            .filter(|(_, slot)| matches!(slot, WatchSlot::Attached { video, .. } if video.is_ended()))
            .map(|(id, _)| id.clone())
            .collect()
    }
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
    /// A [`Command::SendChat`] finished; dropped unless `epoch` is current.
    ChatResult {
        epoch: u64,
        id: u64,
        result: std::result::Result<ChatMessage, (String, String)>,
    },
    ShareStarted {
        generation: u64,
        /// The participant it was published as (for cleanup when cancelled).
        participant: Option<LocalParticipant>,
        result: Result<ScreenShare>,
    },
    MicPublished {
        generation: u64,
        result: Result<LocalTrackPublication>,
    },
    AttributesDenied(String),
}

struct Joined {
    room: Room,
    events: mpsc::UnboundedReceiver<RoomEvent>,
    mic: Option<LocalTrackPublication>,
    /// Why the microphone could not be published (the session works without it).
    mic_error: Option<String>,
    room_name: String,
}

struct Session {
    /// Shared with in-flight tasks (e.g. chat sends) so the SDK session they
    /// use outlives a concurrent leave.
    room: Arc<Room>,
    events: mpsc::UnboundedReceiver<RoomEvent>,
    mic: Option<LocalTrackPublication>,
}

enum Share {
    Off,
    Starting,
    Live(Box<ScreenShare>),
}

enum Input {
    Mesh(Option<p2p::Event>),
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
    closed: watch::Sender<bool>,
    internal_tx: mpsc::UnboundedSender<Internal>,
    internal_rx: mpsc::UnboundedReceiver<Internal>,
    /// Share stops, room closes and engine drops still running.
    cleanup: Vec<JoinHandle<()>>,

    voice: Option<VoiceEngine>,
    voice_failed: bool,
    mic_test: bool,
    local: LocalVoice,

    /// The room we want to be in (kept across re-joins).
    target: Option<JoinRequest>,
    /// Bumped on every join/leave so stale async results are discarded.
    generation: u64,
    /// Bumped when a room session ends for good (leave, switching rooms),
    /// not on re-joins: chat sends belong to it.
    session_epoch: u64,
    session: Option<Session>,
    mesh: Option<p2p::Mesh>,
    chat_serial: u64,
    connection: Connection,
    room_name: String,
    local_identity: String,
    rejoin_at: Option<Instant>,
    rejoin_attempt: u32,
    attributes_denied: bool,
    mic_publishing: bool,
    /// Last seen device health of the audio engine.
    input_ok: bool,
    output_ok: bool,

    participants: BTreeMap<String, ParticipantInfo>,
    active_speakers: HashSet<String>,
    watching: Watches<RemoteVideo>,
    audio_routes: AudioRoutes,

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
        closed: watch::Sender<bool>,
    ) -> Self {
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        Self {
            rt,
            config,
            events,
            state_slot,
            voice_slot,
            closed,
            internal_tx,
            internal_rx,
            cleanup: Vec::new(),
            voice: None,
            voice_failed: false,
            mic_test: false,
            local: LocalVoice::default(),
            target: None,
            generation: 0,
            session_epoch: 0,
            session: None,
            mesh: None,
            chat_serial: 0,
            connection: Connection::Idle,
            room_name: String::new(),
            local_identity: String::new(),
            rejoin_at: None,
            rejoin_attempt: 0,
            attributes_denied: false,
            mic_publishing: false,
            input_ok: true,
            output_ok: true,
            participants: BTreeMap::new(),
            active_speakers: HashSet::new(),
            watching: Watches::default(),
            audio_routes: AudioRoutes::default(),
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
                let mesh = self.mesh.as_mut();
                let share = match &self.share {
                    Share::Live(s) => Some(s),
                    _ => None,
                };
                let rejoin_at = self.rejoin_at;
                tokio::select! {
                    event = async {
                        match mesh {
                            Some(m) => m.events.recv().await,
                            None => std::future::pending().await,
                        }
                    } => Input::Mesh(event),
                    c = commands.recv() => Input::Cmd(c),
                    e = async { match room_events { Some(rx) => rx.recv().await, None => std::future::pending().await } } => Input::Room(e),
                    Some(m) = self.internal_rx.recv() => Input::Internal(m),
                    end = async { match share { Some(s) => s.wait_ended().await, None => std::future::pending().await } } => Input::ShareEnded(end),
                    _ = async { match rejoin_at { Some(t) => tokio::time::sleep_until(t).await, None => std::future::pending().await } } => Input::Rejoin,
                    _ = tick.tick() => Input::Tick,
                }
            };
            match input {
                Input::Cmd(None) | Input::Cmd(Some(Command::Shutdown)) => break,
                Input::Mesh(Some(e)) => self.on_mesh(e),
                Input::Mesh(None) => self.leave(Some("P2P 连接已关闭".into())),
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

    /// Stops `share` (unpublishing it as `participant`), then closes `room`,
    /// in that order and off the actor. Anything that joins threads runs on
    /// the blocking pool.
    fn spawn_cleanup(
        &mut self,
        share: Option<ScreenShare>,
        participant: Option<LocalParticipant>,
        room: Option<Arc<Room>>,
    ) {
        if share.is_none() && room.is_none() {
            return;
        }
        let task = self.rt.spawn(async move {
            if let Some(share) = share {
                match participant {
                    Some(lp) => match tokio::time::timeout(Duration::from_secs(3), share.stop(&lp)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => warn!("stopping share: {e:#}"),
                        Err(_) => warn!("stopping share timed out"),
                    },
                    // Nothing to unpublish from; dropping stops capture.
                    None => {
                        let _ = tokio::task::spawn_blocking(move || drop(share)).await;
                    }
                }
            }
            if let Some(room) = room {
                match tokio::time::timeout(Duration::from_secs(3), room.close()).await {
                    Ok(Ok(())) => info!("room closed"),
                    Ok(Err(e)) => warn!("closing room: {e}"),
                    Err(_) => warn!("closing room timed out"),
                }
            }
        });
        self.track_cleanup(task);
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
            p2p_invite: self.mesh.as_ref().map(|m| Invitation(m.invite.clone())),
            connection: self.connection,
            room: self.room_name.clone(),
            local_identity: self.local_identity.clone(),
            participants,
            muted: self.local.mic_muted(),
            deafened: self.local.deafened,
            share,
            voice_ok: self.voice.is_some() || !self.voice_failed,
            input_ok: self.input_ok,
            output_ok: self.output_ok,
            mic_publishing: self.mic_publishing,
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

    /// Broadcasts the deafened flag; `force` sends it even if our local copy
    /// of the attributes already matches (the server forgets them on a full
    /// reconnect).
    fn sync_deafened_attribute(&self, force: bool) {
        if self.attributes_denied {
            return;
        }
        let Some(s) = &self.session else { return };
        let lp = s.room.local_participant();
        let value = if self.local.deafened { "1" } else { "0" };
        let current = lp.attributes().get(ATTR_DEAFENED).cloned();
        if !force && (current.as_deref() == Some(value) || (current.is_none() && !self.local.deafened)) {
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
            Command::P2p { name, room, invite } => self.start_mesh(name, room, invite),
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
            Command::StartShare(opts) => self.start_share(opts),
            Command::StopShare => self.stop_share(None),
            Command::Watch(identity) => self.watch(identity),
            Command::Unwatch(identity) => self.unwatch(&identity, true, WatchEnd::Unwatched),
            Command::SetVolume { name, volume } => {
                self.config.volumes.insert(name.clone(), volume);
                if let Some(v) = &self.voice {
                    for p in self.participants.values().filter(|p| p.name == name) {
                        self.apply_volumes_to(v, p);
                    }
                }
            }
            Command::SendChat { id, text } => self.send_chat(id, text),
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
            // Handled by the run loop.
            Command::Shutdown => {}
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
            self.sync_deafened_attribute(false);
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
        self.mesh = None;
        self.target = None;
        self.generation += 1;
        self.session_epoch += 1;
        self.rejoin_at = None;
        self.rejoin_attempt = 0;
        // Unpublish the share before closing the connection.
        let share = self.end_share(None);
        let room = self.teardown_session();
        let participant = room.as_ref().map(|r| r.local_participant());
        self.spawn_cleanup(share, participant, room);
        self.connection = Connection::Idle;
        self.mic_publishing = false;
        self.room_name.clear();
        self.local_identity.clear();
        self.attributes_denied = false;
        self.release_voice_if_idle();
        self.dirty = true;
        self.emit(Event::Left { error });
    }

    /// Detaches the current LiveKit connection and everything bound to it;
    /// returns the room for the caller to close (see [`Self::spawn_cleanup`]).
    fn teardown_session(&mut self) -> Option<Arc<Room>> {
        for identity in self.watching.end_all() {
            self.emit_watch_end(identity, WatchEnd::Disconnected);
        }
        if let Some(v) = &self.voice {
            v.clear_remotes();
        }
        self.audio_routes.clear();
        self.participants.clear();
        self.active_speakers.clear();
        self.dirty = true;
        self.session.take().map(|s| s.room)
    }

    // -- internal results ----------------------------------------------------

    fn on_internal(&mut self, m: Internal) {
        match m {
            Internal::Joined { generation, result } => {
                if generation != self.generation || self.target.is_none() {
                    if let Ok(j) = result {
                        self.spawn_cleanup(None, None, Some(Arc::new(j.room)));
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
            Internal::ChatResult { epoch, id, result } => {
                if epoch != self.session_epoch {
                    info!("dropping the result of chat send {id} from an earlier session");
                    return;
                }
                match result {
                    Ok(message) => self.emit(Event::ChatSent { id, message }),
                    Err((text, error)) => self.emit(Event::ChatFailed { id, text, error }),
                }
            }
            Internal::ShareStarted {
                generation,
                participant,
                result,
            } => self.on_share_started(generation, participant, result),
            Internal::MicPublished { generation, result } => {
                if generation != self.generation {
                    return;
                }
                self.mic_publishing = false;
                match result {
                    Ok(publication) => {
                        info!("microphone republished");
                        if let Some(s) = &mut self.session {
                            s.mic = Some(publication);
                        }
                        self.apply_local_voice();
                    }
                    Err(e) => {
                        warn!("republishing microphone failed: {e:#}");
                        self.emit(Event::Notice(format!("重连后麦克风未能恢复：{e:#}")));
                    }
                }
            }
            Internal::AttributesDenied(e) => {
                if !self.attributes_denied {
                    self.attributes_denied = true;
                    warn!("set_attributes rejected ({e}); deafened state is not broadcast");
                    self.emit(Event::Notice(
                        "服务器不允许更新参与者属性，其他人看不到你的耳机静音状态".into(),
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
        if let Some(e) = &j.mic_error {
            self.emit(Event::Notice(format!("麦克风发布失败，其他人听不到你：{e}")));
        }
        self.session = Some(Session {
            room: Arc::new(j.room),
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
        self.sync_deafened_attribute(false);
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
            if self.watching.contains(&identity) {
                self.unwatch(&identity, false, WatchEnd::ParticipantLeft);
            }
            self.participants.remove(&identity);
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
        self.verify_local_publications();
        // A full reconnect makes us a new participant without our attributes.
        self.sync_deafened_attribute(self.local.deafened);
    }

    /// After a full reconnect the SDK republishes our tracks but still reports
    /// `Reconnected` when that fails: put the microphone back and stop a share
    /// that is no longer published.
    fn verify_local_publications(&mut self) {
        let Some(s) = &mut self.session else { return };
        let sources: Vec<TrackSource> = s
            .room
            .local_participant()
            .track_publications()
            .values()
            .map(|p| p.source())
            .collect();
        if !sources.contains(&TrackSource::Microphone) {
            if s.mic.take().is_some() {
                warn!("microphone publication missing after reconnect");
                self.refresh_local();
            }
            self.republish_mic();
        }
        if matches!(self.share, Share::Live(_)) && !sources.contains(&TrackSource::Screenshare) {
            warn!("screen share publication missing after reconnect");
            self.emit(Event::Notice("重连后直播未能恢复，已停止直播".into()));
            self.stop_share(Some(ShareEnd::Error("重连后未能重新发布直播".into())));
        }
    }

    fn republish_mic(&mut self) {
        if self.mic_publishing {
            return;
        }
        let (Some(s), Some(v)) = (&self.session, &self.voice) else {
            return;
        };
        let lp = s.room.local_participant();
        let source = v.mic_source();
        let muted = self.local.mic_muted();
        let generation = self.generation;
        let tx = self.internal_tx.clone();
        self.mic_publishing = true;
        self.rt.spawn(async move {
            let result = publish_mic(&lp, source, muted).await;
            let _ = tx.send(Internal::MicPublished { generation, result });
        });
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
                if self.watching.end(&identity) {
                    self.emit_watch_end(identity.clone(), WatchEnd::ParticipantLeft);
                }
                self.participants.remove(&identity);
                self.active_speakers.remove(&identity);
                for kind in [StreamKind::Voice, StreamKind::ScreenAudio] {
                    let k = key(&identity, kind);
                    self.audio_routes.remove(&k);
                    if let Some(v) = &self.voice {
                        v.remove_remote(&k);
                    }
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
                        // The SDK replays publications after a full reconnect: no cue.
                        if self.connection == Connection::Connected {
                            self.cue(Cue::StreamStart);
                        }
                        if self.watching.contains(&identity) {
                            publication.set_subscribed(true);
                        }
                    }
                    TrackSource::ScreenshareAudio => {
                        if self.watching.contains(&identity) {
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
                    if self.connection == Connection::Connected {
                        self.cue(Cue::StreamStop);
                    }
                    // Reported after a short grace: the streamer may be
                    // leaving (`ParticipantDisconnected` follows).
                    self.watch_ending(&identity, WatchEnd::StreamEnded);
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
                let sid = publication.sid().to_string();
                match (publication.kind(), publication.source()) {
                    (TrackKind::Audio, source) => {
                        let k = key(&identity, audio_kind(source));
                        if self.audio_routes.unsubscribed(&k, &sid)
                            && let Some(v) = &self.voice
                        {
                            v.remove_remote(&k);
                        }
                    }
                    // Not by us (`unwatch` forgets the watch first): the stream
                    // ended, the streamer left, or the server dropped it.
                    (TrackKind::Video, TrackSource::Screenshare) if self.watching.is_attached(&identity, &sid) => {
                        self.watch_ending(&identity, WatchEnd::Lost);
                    }
                    _ => {}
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
        let sid = publication.sid().to_string();
        let watched = self.watching.contains(&identity);
        match (track, publication.source()) {
            (RemoteTrack::Audio(a), source) => {
                let kind = audio_kind(source);
                if kind == StreamKind::ScreenAudio && !watched {
                    publication.set_subscribed(false);
                } else {
                    let k = key(&identity, kind);
                    self.audio_routes.subscribed(k.clone(), &sid);
                    if let Some(v) = &self.voice {
                        v.add_remote(k, a);
                    }
                }
            }
            (RemoteTrack::Video(v), TrackSource::Screenshare) => {
                if !watched {
                    publication.set_subscribed(false);
                    return;
                }
                let video = RemoteVideo::start(v, &self.rt);
                self.watching.attach(&identity, &sid, video.clone());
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
        let share = match self.share {
            Share::Live(_) | Share::Starting => self.end_share(Some(ShareEnd::Error("连接中断".into()))),
            Share::Off => None,
        };
        let room = self.teardown_session();
        let participant = room.as_ref().map(|r| r.local_participant());
        self.spawn_cleanup(share, participant, room);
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
        info.watched = self.watching.contains(&identity);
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
        if self.mesh.is_some() {
            self.refresh_mesh();
            return;
        }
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
            stream_audio: matches!(&self.share, Share::Live(s) if s.feed.audio.is_some()),
            watched: false,
            watching_me: false,
            quality: lp.connection_quality().into(),
            route: None,
        };
        if self.participants.get(&identity) != Some(&info) {
            self.participants.insert(identity, info);
            self.dirty = true;
        }
    }

    fn on_tick(&mut self) {
        // Decoders whose track ended without an unsubscribe event.
        for identity in self.watching.ended() {
            self.watch_ending(&identity, WatchEnd::Lost);
        }
        for (identity, reason) in self.watching.due(Instant::now()) {
            self.unwatch(&identity, true, reason);
        }
        // Speaking indicators: our own engine levels react faster than the
        // server's active-speaker updates; use either.
        if let Some(v) = &self.voice
            && (self.session.is_some() || self.mesh.is_some())
        {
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
        if self.watching.contains(&identity) {
            return;
        }
        if let Some(mesh) = &self.mesh {
            if let Some(p) = self.participants.get_mut(&identity)
                && !p.is_local
                && p.streaming
                && mesh.watch(&identity, true)
            {
                self.watching.begin(&identity);
                p.watched = true;
                self.dirty = true;
            }
            return;
        }
        let Some(p) = self.find_remote(&identity) else { return };
        let pubs: Vec<RemoteTrackPublication> = p.track_publications().into_values().collect();
        if !pubs.iter().any(|t| t.source() == TrackSource::Screenshare) {
            return;
        }
        self.watching.begin(&identity);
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

    /// The video of a watched stream went away for `reason`; reported after
    /// [`WATCH_END_GRACE`] unless a better reason arrives (see [`Watches::ending`]).
    fn watch_ending(&mut self, identity: &str, reason: WatchEnd) {
        if self.watching.ending(identity, reason, Instant::now()) {
            self.dirty = true;
        }
    }

    fn emit_watch_end(&self, identity: String, reason: WatchEnd) {
        let name = self
            .participants
            .get(&identity)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| display_name("", &identity));
        self.emit(Event::WatchEnded { identity, name, reason });
    }

    fn unwatch(&mut self, identity: &str, unsubscribe: bool, reason: WatchEnd) {
        if !self.watching.end(identity) {
            return;
        }
        if let Some(mesh) = &self.mesh {
            if unsubscribe {
                mesh.watch(identity, false);
            }
            if let Some(p) = self.participants.get_mut(identity) {
                p.watched = false;
            }
        }
        let k = key(identity, StreamKind::ScreenAudio);
        self.audio_routes.remove(&k);
        if let Some(v) = &self.voice {
            v.remove_remote(&k);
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
        self.emit_watch_end(identity.to_string(), reason);
        self.dirty = true;
    }

    // -- sharing -----------------------------------------------------------------

    fn start_share(&mut self, opts: ShareOptions) {
        if !matches!(self.share, Share::Off) {
            return;
        }
        let lp = self.session.as_ref().map(|s| s.room.local_participant());
        if lp.is_none() && (self.mesh.is_none() || self.connection != Connection::Connected) {
            self.emit(Event::Error("尚未连接到房间".into()));
            return;
        }
        let generation = self.generation;
        let tx = self.internal_tx.clone();
        self.rt.spawn(async move {
            let result = ScreenShare::capture(lp.as_ref(), opts).await;
            let _ = tx.send(Internal::ShareStarted {
                generation,
                participant: lp,
                result,
            });
        });
        self.share = Share::Starting;
        self.dirty = true;
    }

    fn on_share_started(
        &mut self,
        generation: u64,
        participant: Option<LocalParticipant>,
        result: Result<ScreenShare>,
    ) {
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
                self.spawn_cleanup(Some(share), participant, None);
            }
            Err(e) => {
                if wanted {
                    // One event only: the UI words it as a start failure
                    // (it never saw `ShareStarted`).
                    self.share = Share::Off;
                    self.emit(Event::ShareStopped {
                        reason: Some(ShareEnd::Error(format!("{e:#}"))),
                    });
                }
            }
        }
        self.dirty = true;
    }

    /// Marks the share stopped (event, cue) and hands back a live share for
    /// the caller to stop.
    fn end_share(&mut self, reason: Option<ShareEnd>) -> Option<ScreenShare> {
        let share = match std::mem::replace(&mut self.share, Share::Off) {
            Share::Off => return None,
            Share::Starting => None,
            Share::Live(share) => {
                self.cue(Cue::StreamStop);
                Some(*share)
            }
        };
        self.emit(Event::ShareStopped { reason });
        self.refresh_local();
        self.dirty = true;
        share
    }

    fn stop_share(&mut self, reason: Option<ShareEnd>) {
        let share = self.end_share(reason);
        let participant = self.session.as_ref().map(|s| s.room.local_participant());
        self.spawn_cleanup(share, participant, None);
    }

    fn on_share_ended(&mut self, end: ShareEnd) {
        info!("share ended: {end:?}");
        self.stop_share(Some(end));
    }

    // -- chat --------------------------------------------------------------------

    /// Sends a chat message. Exactly one `ChatSent` / `ChatFailed` follows
    /// (within the 10 s timeout) unless the room session ends first.
    fn send_chat(&mut self, id: u64, text: String) {
        let text = text.trim().to_string();
        let error = if text.is_empty() {
            Some("消息为空")
        } else if self.session.is_none() && self.mesh.is_none() {
            Some("尚未连接到房间")
        } else if self.connection != Connection::Connected {
            Some("正在重新连接")
        } else {
            None
        };
        if let Some(error) = error {
            self.emit(Event::ChatFailed {
                id,
                text,
                error: error.into(),
            });
            return;
        }
        if let Some(mesh) = &self.mesh {
            if !mesh.chat(id, text.clone()) {
                self.emit(Event::ChatFailed {
                    id,
                    text,
                    error: "消息过长或连接繁忙".into(),
                });
            }
            return;
        }
        let Some(s) = &self.session else { return };
        // `send_text` unwraps the SDK session, which lives as long as the
        // `Room`: keep the room alive until the send finished.
        let room = s.room.clone();
        let tx = self.internal_tx.clone();
        let epoch = self.session_epoch;
        let identity = self.local_identity.clone();
        let name = display_name(&room.local_participant().name(), &identity);
        self.rt.spawn(async move {
            let lp = room.local_participant();
            let sent = tokio::time::timeout(
                Duration::from_secs(10),
                lp.send_text(&text, SendTextOptions::new_with_topic(CHAT_TOPIC)),
            )
            .await
            .map_err(|_| "发送超时".to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));
            drop(room);
            let result = match sent {
                Ok(info) => Ok(ChatMessage {
                    id: info.id,
                    identity,
                    name,
                    text,
                    timestamp_ms: info.timestamp.timestamp_millis(),
                    is_local: true,
                }),
                Err(error) => {
                    warn!("sending chat failed: {error}");
                    Err((text, error))
                }
            };
            let _ = tx.send(Internal::ChatResult { epoch, id, result });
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

    let (mut mic, mut mic_error) = (None, None);
    if let Some(source) = mic_source {
        match publish_mic(&room.local_participant(), source, mic_muted).await {
            Ok(publication) => mic = Some(publication),
            Err(e) => {
                warn!("publishing microphone failed: {e:#}");
                mic_error = Some(describe_error(&e));
            }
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
        mic_error,
    })
}

async fn publish_mic(
    lp: &LocalParticipant,
    source: livekit::webrtc::audio_source::native::NativeAudioSource,
    muted: bool,
) -> Result<LocalTrackPublication> {
    let track = LocalAudioTrack::create_audio_track("microphone", RtcAudioSource::Native(source));
    let options = TrackPublishOptions {
        source: TrackSource::Microphone,
        audio_encoding: Some(AudioEncoding { max_bitrate: 64_000 }),
        dtx: true,
        red: true,
        ..Default::default()
    };
    let publication = tokio::time::timeout(
        Duration::from_secs(10),
        lp.publish_track(LocalTrack::Audio(track), options),
    )
    .await
    .map_err(|_| anyhow::anyhow!("发布麦克风超时"))??;
    if muted {
        publication.mute();
    }
    Ok(publication)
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

    fn pk(identity: &str, kind: StreamKind) -> PlaybackKey {
        key(identity, kind)
    }

    #[test]
    fn audio_routes_match_sid() {
        let mut r = AudioRoutes::default();
        let mic = pk("bob", StreamKind::Voice);
        r.subscribed(mic.clone(), "TR_old");
        // Republish: the new track is subscribed before the old one goes.
        r.subscribed(mic.clone(), "TR_new");
        assert!(
            !r.unsubscribed(&mic, "TR_old"),
            "stale SID must not remove the new track"
        );
        assert!(r.unsubscribed(&mic, "TR_new"));
        assert!(!r.unsubscribed(&mic, "TR_new"), "already removed");

        // Keys are independent per identity and stream kind.
        let screen = pk("bob", StreamKind::ScreenAudio);
        r.subscribed(mic.clone(), "TR_a");
        r.subscribed(screen.clone(), "TR_b");
        assert!(!r.unsubscribed(&screen, "TR_a"));
        r.remove(&screen);
        assert!(!r.unsubscribed(&screen, "TR_b"));
        r.clear();
        assert!(!r.unsubscribed(&mic, "TR_a"));
    }

    #[test]
    fn audio_kind_is_consistent() {
        assert_eq!(audio_kind(TrackSource::ScreenshareAudio), StreamKind::ScreenAudio);
        assert_eq!(audio_kind(TrackSource::Microphone), StreamKind::Voice);
        assert_eq!(audio_kind(TrackSource::Unknown), StreamKind::Voice);
    }

    #[derive(Default)]
    struct FakeDecoder(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl FakeDecoder {
        fn ended(&self) -> bool {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn handle(&self) -> Self {
            Self(self.0.clone())
        }
    }

    impl Decoder for FakeDecoder {
        fn end(&self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        fn is_ended(&self) -> bool {
            self.ended()
        }
    }

    #[test]
    fn watch_unwatch_ends_decoder() {
        let mut w = Watches::<FakeDecoder>::default();
        assert!(w.begin("bob"));
        assert!(!w.begin("bob"));
        assert!(w.contains("bob"));
        // A late unsubscribe before the video arrived is not ours.
        assert!(!w.is_attached("bob", "TR_v"));

        let d = FakeDecoder::default();
        assert!(w.attach("bob", "TR_v", d.handle()));
        assert!(w.is_attached("bob", "TR_v"));
        assert!(!w.is_attached("bob", "TR_other"));
        assert!(w.ended().is_empty());

        assert!(w.end("bob"));
        assert!(d.ended(), "unwatch must end the decoder");
        assert!(!w.contains("bob"));
        assert!(!w.end("bob"));
    }

    #[test]
    fn watch_replace_and_end_all() {
        let mut w = Watches::<FakeDecoder>::default();
        // Not watched: the decoder is ended right away and not stored.
        let stray = FakeDecoder::default();
        assert!(!w.attach("carol", "TR_x", stray.handle()));
        assert!(stray.ended());
        assert!(!w.contains("carol"));

        w.begin("bob");
        let first = FakeDecoder::default();
        let second = FakeDecoder::default();
        w.attach("bob", "TR_1", first.handle());
        w.attach("bob", "TR_2", second.handle());
        assert!(first.ended(), "replaced decoder must be ended");
        assert!(!second.ended());
        assert!(!w.is_attached("bob", "TR_1"));

        // A decoder that ended on its own is reported once polled.
        w.begin("dave");
        let third = FakeDecoder::default();
        w.attach("dave", "TR_3", third.handle());
        third.end();
        assert_eq!(w.ended(), vec!["dave".to_string()]);

        let mut ids = w.end_all();
        ids.sort();
        assert_eq!(ids, ["bob", "dave"]);
        assert!(second.ended());
        assert!(w.ended().is_empty());
    }

    #[test]
    fn watch_end_waits_for_the_reason() {
        let t0 = Instant::now();
        let later = t0 + WATCH_END_GRACE;
        let mut w = Watches::<FakeDecoder>::default();
        assert!(!w.ending("nobody", WatchEnd::Lost, t0));

        // livekit order for a stopped share: unsubscribe, then unpublish.
        w.begin("bob");
        let d = FakeDecoder::default();
        w.attach("bob", "TR_v", d.handle());
        assert!(w.ending("bob", WatchEnd::Lost, t0));
        assert!(d.ended(), "the decoder stops right away");
        assert!(w.contains("bob"), "still watched during the grace period");
        assert!(!w.is_attached("bob", "TR_v"));
        assert!(w.due(t0).is_empty());
        let t1 = t0 + Duration::from_millis(100);
        assert!(w.ending("bob", WatchEnd::StreamEnded, t1));
        assert!(w.due(later).is_empty(), "the better reason restarts the grace");
        assert_eq!(
            w.due(t1 + WATCH_END_GRACE),
            vec![("bob".to_string(), WatchEnd::StreamEnded)]
        );
        // A later `Lost` (decoder poll) does not downgrade it.
        w.ending("bob", WatchEnd::Lost, later);
        assert_eq!(
            w.due(t1 + WATCH_END_GRACE),
            vec![("bob".to_string(), WatchEnd::StreamEnded)]
        );

        // The stream comes back during the grace period: watching resumes.
        let again = FakeDecoder::default();
        assert!(w.attach("bob", "TR_w", again.handle()));
        assert!(w.due(later + WATCH_END_GRACE).is_empty());
        assert!(w.is_attached("bob", "TR_w"));

        // The streamer leaves: `end` (with the ParticipantLeft reason) wins.
        w.ending("bob", WatchEnd::StreamEnded, later);
        assert!(again.ended());
        assert!(w.end("bob"));
        assert!(w.due(later + WATCH_END_GRACE).is_empty());
    }

    #[test]
    fn watch_end_reasons() {
        assert!(!WatchEnd::Unwatched.is_remote());
        assert!(!WatchEnd::Disconnected.is_remote());
        assert!(WatchEnd::StreamEnded.is_remote());
        assert!(WatchEnd::ParticipantLeft.is_remote());
        assert!(WatchEnd::Lost.is_remote());
    }
}
