//! Voice chat: microphone capture with WebRTC audio processing (AEC/NS/AGC),
//! voice activity / push-to-talk gating, and playback of remote audio tracks
//! through a per-participant mixer.
//!
//! CONTRACT (see docs/DESIGN.md). Bodies are owned by the "voice" work package;
//! signatures may only change with orchestrator approval.

use anyhow::Result;
use livekit::track::RemoteAudioTrack;
use livekit::webrtc::audio_source::native::NativeAudioSource;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputMode {
    /// Transmit while the processed level is above `threshold_db` (dBFS, e.g. -50.0),
    /// with a short hangover.
    VoiceActivity {
        threshold_db: f32,
    },
    PushToTalk,
    AlwaysOn,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VoiceConfig {
    /// WASAPI endpoint id from [`input_devices`]; `None` = default communications device.
    pub input_device: Option<String>,
    /// WASAPI endpoint id from [`output_devices`]; `None` = default communications device.
    pub output_device: Option<String>,
    pub echo_cancellation: bool,
    pub noise_suppression: bool,
    pub auto_gain_control: bool,
    pub mode: InputMode,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            input_device: None,
            output_device: None,
            echo_cancellation: true,
            noise_suppression: true,
            auto_gain_control: true,
            mode: InputMode::VoiceActivity { threshold_db: -50.0 },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

pub fn input_devices() -> Result<Vec<AudioDevice>> {
    todo!("work package: voice")
}

pub fn output_devices() -> Result<Vec<AudioDevice>> {
    todo!("work package: voice")
}

/// Identifies one playback stream: a participant's mic or their screen-share audio.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PlaybackKey {
    pub identity: String,
    pub kind: StreamKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamKind {
    /// `TrackSource::Microphone` (or an unknown audio source).
    Voice,
    /// `TrackSource::ScreenshareAudio`.
    ScreenAudio,
}

/// Short UI sounds mixed into the output (synthesised or embedded, no external files).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cue {
    SelfJoin,
    PeerJoin,
    PeerLeave,
    Mute,
    Unmute,
    Deafen,
    Undeafen,
    StreamStart,
    StreamStop,
}

/// Owns the capture and render threads. Cheap to clone (shared handle);
/// all methods are callable from any thread. Dropping the last clone stops audio.
#[derive(Clone)]
pub struct VoiceEngine {
    // Implementation-defined fields.
}

impl VoiceEngine {
    /// `rt` is used to drive remote `NativeAudioStream`s.
    pub fn start(_config: VoiceConfig, _rt: tokio::runtime::Handle) -> Result<Self> {
        todo!("work package: voice")
    }

    /// The processed microphone as a 48 kHz mono source, to be published as
    /// `TrackSource::Microphone`. Silence (not absence) is fed while gated/muted.
    pub fn mic_source(&self) -> NativeAudioSource {
        todo!("work package: voice")
    }

    /// Switch devices / processing / mode without tearing down playback state.
    pub fn set_config(&self, _config: VoiceConfig) -> Result<()> {
        todo!("work package: voice")
    }

    /// Explicit user mute. The engine only stops transmitting; `RoomClient` must
    /// also call `LocalTrackPublication::mute()` so other clients show the icon.
    pub fn set_muted(&self, _muted: bool) {
        todo!("work package: voice")
    }

    /// Deafen silences all playback (cues still play) and implies mute.
    pub fn set_deafened(&self, _deafened: bool) {
        todo!("work package: voice")
    }

    /// Push-to-talk key state; ignored unless mode is `PushToTalk`.
    pub fn set_ptt(&self, _pressed: bool) {
        todo!("work package: voice")
    }

    /// Post-processing input level 0.0..=1.0 for a meter (works while muted).
    pub fn input_level(&self) -> f32 {
        todo!("work package: voice")
    }

    /// Whether local voice is currently being transmitted (after mute/gate/PTT).
    pub fn is_transmitting(&self) -> bool {
        todo!("work package: voice")
    }

    /// Start playing a subscribed remote audio track (callable from any thread).
    /// Replaces any existing stream with the same key.
    pub fn add_remote(&self, _key: PlaybackKey, _track: RemoteAudioTrack) {
        todo!("work package: voice")
    }

    pub fn remove_remote(&self, _key: &PlaybackKey) {
        todo!("work package: voice")
    }

    /// Linear gain 0.0..=2.0, remembered for the key even before it is added.
    pub fn set_volume(&self, _key: &PlaybackKey, _gain: f32) {
        todo!("work package: voice")
    }

    /// Current output level 0.0..=1.0 of one remote stream (speaking indicator fallback).
    pub fn remote_level(&self, _key: &PlaybackKey) -> f32 {
        todo!("work package: voice")
    }

    pub fn clear_remotes(&self) {
        todo!("work package: voice")
    }

    /// Linear microphone gain applied before processing, 0.0..=2.0.
    pub fn set_input_gain(&self, _gain: f32) {
        todo!("work package: voice")
    }

    /// Mic self-test: route the processed microphone to the local output
    /// (not transmitted) so the user can tune gain and threshold.
    pub fn set_loopback_test(&self, _enabled: bool) {
        todo!("work package: voice")
    }

    /// Asynchronous device failure not recovered automatically (taken once).
    pub fn take_error(&self) -> Option<String> {
        todo!("work package: voice")
    }

    pub fn play_cue(&self, _cue: Cue) {
        todo!("work package: voice")
    }
}
