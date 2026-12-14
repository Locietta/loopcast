//! Voice chat: microphone capture with WebRTC audio processing (AEC/NS/AGC),
//! voice activity gating, and playback of remote audio tracks
//! through a per-participant mixer.
//!
mod capture;
mod devices;
mod dsp;
mod render;

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::thread::{self, JoinHandle};

use anyhow::{Result, ensure};
use livekit::webrtc::audio_source::AudioSourceOptions;
use parking_lot::{Mutex, RwLock};
use tokio::runtime::Handle;
use wasapi::Direction;

use livekit::track::RemoteAudioTrack;
use livekit::webrtc::audio_source::native::NativeAudioSource;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputMode {
    /// Transmit while the processed level is above `threshold_db` (dBFS, e.g. -50.0),
    /// with a short hangover.
    VoiceActivity {
        threshold_db: f32,
    },
    AlwaysOn,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VoiceConfig {
    /// WASAPI endpoint id from [`input_devices`]; `None` = system default device.
    pub input_device: Option<String>,
    /// WASAPI endpoint id from [`output_devices`]; `None` = system default device.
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
    devices::enumerate(Direction::Capture)
}

pub fn output_devices() -> Result<Vec<AudioDevice>> {
    devices::enumerate(Direction::Render)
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

struct Shared {
    config: RwLock<Arc<VoiceConfig>>,
    mixer: Mutex<render::Mixer>,
    errors: Mutex<VecDeque<String>>,
    stop: AtomicBool,
    muted: AtomicBool,
    deafened: AtomicBool,
    monitor: AtomicBool,
    high_pass: AtomicBool,
    transmitting: AtomicBool,
    gain: AtomicU32,
    input_level: AtomicU32,
    rendered: AtomicU64,
    captured: AtomicU64,
    /// Device failure markers: `progress + 1` when the device was declared
    /// failed (see `devices::supervise`), 0 when healthy. Progress past the
    /// marker means it recovered.
    capture_failed: AtomicU64,
    render_failed: AtomicU64,
}

impl Shared {
    fn device_ok(failed: &AtomicU64, progress: &AtomicU64) -> bool {
        let marker = failed.load(Relaxed);
        marker == 0 || progress.load(Relaxed).wrapping_add(1) != marker
    }
}

struct Engine {
    state: Arc<Shared>,
    source: NativeAudioSource,
    rt: Handle,
    threads: Vec<JoinHandle<()>>,
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.state.stop.store(true, Relaxed);
        self.state.mixer.lock().clear();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Owns the capture and render threads. Dropping the last clone stops audio.
#[derive(Clone)]
pub struct VoiceEngine(Arc<Engine>);

fn validate(config: &VoiceConfig) -> Result<()> {
    if let InputMode::VoiceActivity { threshold_db } = config.mode {
        ensure!(threshold_db.is_finite(), "语音激活阈值必须是有限值");
    }
    Ok(())
}

fn gain(value: f32) -> f32 {
    if value.is_nan() { 1. } else { value.clamp(0., 2.) }
}

impl VoiceEngine {
    /// Starts both device workers. Device errors and recovery proceed independently;
    /// call `take_error` for persistent failures, including devices absent at startup.
    pub fn start(config: VoiceConfig, rt: Handle) -> Result<Self> {
        validate(&config)?;
        let state = Arc::new(Shared {
            config: RwLock::new(Arc::new(config)),
            mixer: Mutex::default(),
            errors: Mutex::default(),
            stop: false.into(),
            muted: false.into(),
            deafened: false.into(),
            monitor: false.into(),
            high_pass: true.into(),
            transmitting: false.into(),
            gain: 1f32.to_bits().into(),
            input_level: 0.into(),
            rendered: 0.into(),
            captured: 0.into(),
            capture_failed: 0.into(),
            render_failed: 0.into(),
        });
        let source = NativeAudioSource::new(
            AudioSourceOptions {
                echo_cancellation: false,
                noise_suppression: false,
                auto_gain_control: false,
            },
            dsp::RATE,
            1,
            0,
        );
        let mut engine = Engine {
            state: state.clone(),
            source: source.clone(),
            rt,
            threads: Vec::new(),
        };
        let (mut tx, mut rx) = rtrb::RingBuffer::new(12);
        let output = state.clone();
        engine.threads.push(
            thread::Builder::new().name("loopcast-render".into()).spawn(move || {
                devices::supervise(&output, Direction::Render, |d| render::render(&output, d, &mut tx))
            })?,
        );
        engine
            .threads
            .push(thread::Builder::new().name("loopcast-mic".into()).spawn(move || {
                devices::supervise(&state, Direction::Capture, |d| {
                    capture::capture(&state, d, &source, &mut rx)
                })
            })?);
        Ok(Self(Arc::new(engine)))
    }

    /// 48 kHz mono source for TrackSource::Microphone; silence is fed while gated.
    pub fn mic_source(&self) -> NativeAudioSource {
        self.0.source.clone()
    }

    /// Switch devices or filters without losing stream subscriptions and gains.
    pub fn set_config(&self, config: VoiceConfig) -> Result<()> {
        validate(&config)?;
        *self.0.state.config.write() = Arc::new(config);
        Ok(())
    }
    /// RoomClient additionally mutes the LiveKit publication to update peers' UI.
    pub fn set_muted(&self, muted: bool) {
        self.0.state.muted.store(muted, Relaxed);
    }
    /// Silence playback and outgoing voice, preserving UI cues and the explicit mute state.
    pub fn set_deafened(&self, deafened: bool) {
        self.0.state.deafened.store(deafened, Relaxed);
    }
    /// Post-gain, processed RMS before the mute and transmission gate.
    pub fn input_level(&self) -> f32 {
        f32::from_bits(self.0.state.input_level.load(Relaxed))
    }
    pub fn is_transmitting(&self) -> bool {
        self.0.state.transmitting.load(Relaxed)
    }
    /// Total 10 ms microphone blocks successfully fed to the source, including silence.
    pub fn captured_blocks(&self) -> u64 {
        self.0.state.captured.load(Relaxed)
    }
    /// Total 10 ms blocks written to the selected output, including silence.
    pub fn rendered_blocks(&self) -> u64 {
        self.0.state.rendered.load(Relaxed)
    }
    /// False while the microphone keeps failing (missing, unplugged or
    /// unusable) and has not delivered audio since.
    pub fn input_ok(&self) -> bool {
        let s = &self.0.state;
        Shared::device_ok(&s.capture_failed, &s.captured)
    }
    /// False while the playback device keeps failing.
    pub fn output_ok(&self) -> bool {
        let s = &self.0.state;
        Shared::device_ok(&s.render_failed, &s.rendered)
    }
    pub fn add_remote(&self, key: PlaybackKey, track: RemoteAudioTrack) {
        self.add_rtc(key, track.rtc_track());
    }
    pub(crate) fn add_rtc(&self, key: PlaybackKey, track: livekit::webrtc::prelude::RtcAudioTrack) {
        self.0.state.mixer.lock().add(key, track, &self.0.rt);
    }
    pub fn remove_remote(&self, key: &PlaybackKey) {
        self.0.state.mixer.lock().remove(key);
    }
    /// Linear gain 0..=2, remembered across stream replacement and removal.
    pub fn set_volume(&self, key: &PlaybackKey, value: f32) {
        self.0.state.mixer.lock().gains.insert(key.clone(), gain(value));
    }
    pub fn remote_level(&self, key: &PlaybackKey) -> f32 {
        self.0.state.mixer.lock().level(key)
    }
    pub fn clear_remotes(&self) {
        self.0.state.mixer.lock().clear();
    }
    pub fn set_input_gain(&self, value: f32) {
        self.0.state.gain.store(gain(value).to_bits(), Relaxed);
    }
    /// Enable the microphone high-pass filter (enabled initially).
    pub fn set_high_pass_filter(&self, enabled: bool) {
        self.0.state.high_pass.store(enabled, Relaxed);
    }
    /// Monitor the processed mic locally and feed silence to the published source.
    pub fn set_loopback_test(&self, enabled: bool) {
        let mut mixer = self.0.state.mixer.lock();
        self.0.state.monitor.store(enabled, Relaxed);
        mixer.monitor.clear();
    }
    pub fn take_error(&self) -> Option<String> {
        self.0.state.errors.lock().pop_front()
    }
    #[cfg(test)]
    pub(crate) fn mixer_peak(&self) -> u16 {
        self.0.state.mixer.lock().peak
    }
    pub fn play_cue(&self, cue: Cue) {
        let samples = dsp::cue(cue);
        let mut mixer = self.0.state.mixer.lock();
        if mixer.cues.len() >= samples.len() * 4 {
            mixer.cues.clear();
        }
        mixer.cues.extend(samples);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "audio worker timed out");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn device_health_follows_progress() {
        let (failed, progress) = (AtomicU64::new(0), AtomicU64::new(0));
        assert!(Shared::device_ok(&failed, &progress));
        // Failed before delivering anything.
        failed.store(1, Relaxed);
        assert!(!Shared::device_ok(&failed, &progress));
        // Recovered: audio flows again.
        progress.store(3, Relaxed);
        assert!(Shared::device_ok(&failed, &progress));
        // Failed again later.
        failed.store(4, Relaxed);
        assert!(!Shared::device_ok(&failed, &progress));
    }

    #[test]
    #[ignore = "requires active Windows microphone and speaker endpoints"]
    fn switch_devices_and_recover_capture_while_render_keeps_running() {
        let default_input = input_devices().unwrap().into_iter().find(|d| d.is_default).unwrap();
        let default_output = output_devices().unwrap().into_iter().find(|d| d.is_default).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut config = VoiceConfig {
            mode: InputMode::AlwaysOn,
            ..VoiceConfig::default()
        };
        let engine = VoiceEngine::start(config.clone(), rt.handle().clone()).unwrap();
        wait_until(|| engine.captured_blocks() > 5 && engine.rendered_blocks() > 5 && engine.is_transmitting());
        config.input_device = Some("missing-loopcast-test-endpoint".into());
        config.output_device = Some(default_output.id);
        let rendered = engine.rendered_blocks();
        engine.set_config(config.clone()).unwrap();
        wait_until(|| engine.take_error().is_some());
        assert!(!engine.is_transmitting());
        assert!(engine.rendered_blocks() > rendered);
        config.input_device = Some(default_input.id);
        config.noise_suppression = false;
        engine.set_config(config).unwrap();
        wait_until(|| engine.is_transmitting());
        engine.set_loopback_test(true);
        wait_until(|| !engine.is_transmitting());
        engine.set_muted(true);
        engine.set_loopback_test(false);
        engine.set_deafened(true);
        engine.set_muted(false);
        engine.play_cue(Cue::Deafen);
        let captured = engine.captured_blocks();
        wait_until(|| engine.captured_blocks() > captured + 5);
        assert!(!engine.is_transmitting());
        engine.set_deafened(false);
        wait_until(|| engine.is_transmitting());
    }
}
