//! Voice chat: microphone capture with Sonora audio processing (AEC3/NS/AGC2),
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
use parking_lot::{Mutex, RwLock};
use wasapi::Direction;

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
    Voice,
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

pub type MicPcmSink = Arc<dyn Fn(&[i16]) + Send + Sync>;

struct Shared {
    config: RwLock<Arc<VoiceConfig>>,
    mixer: Mutex<render::Mixer>,
    mic_output: RwLock<Option<MicPcmSink>>,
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
    fn submit_mic(&self, block: &dsp::Mono) {
        if let Some(sink) = self.mic_output.read().as_ref() {
            sink(block);
        }
    }

    /// Wrapping-safe device health marker (`proofs/LoopcastProofs/RoomState.lean`).
    fn device_ok(failed: &AtomicU64, progress: &AtomicU64) -> bool {
        let marker = failed.load(Relaxed);
        marker == 0 || progress.load(Relaxed).wrapping_add(1) != marker
    }
}

struct Engine {
    state: Arc<Shared>,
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

/// Blocking local output check. Never opens a microphone or attaches to a room.
pub fn test_speaker(output_device: Option<String>) -> Result<()> {
    use std::time::{Duration, Instant};
    let mut engine = Engine::new(VoiceConfig {
        output_device,
        ..Default::default()
    });
    engine.state.mixer.lock().cues.extend(dsp::cue(Cue::SelfJoin));
    let _reference = engine.start_render()?;
    let start = Instant::now();
    while engine.state.rendered.load(Relaxed) < 30 {
        ensure!(
            start.elapsed() < Duration::from_secs(3) && engine.state.render_failed.load(Relaxed) == 0,
            "无法播放测试音，请检查输出设备"
        );
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

impl Engine {
    fn start_render(&mut self) -> Result<rtrb::Consumer<render::Reference>> {
        let (mut tx, rx) = rtrb::RingBuffer::new(12);
        let output = self.state.clone();
        self.threads.push(
            thread::Builder::new().name("loopcast-render".into()).spawn(move || {
                devices::supervise(&output, Direction::Render, |d| render::render(&output, d, &mut tx))
            })?,
        );
        Ok(rx)
    }

    fn new(config: VoiceConfig) -> Self {
        let state = Arc::new(Shared {
            config: RwLock::new(Arc::new(config)),
            mixer: Mutex::new(render::Mixer::new()),
            mic_output: RwLock::new(None),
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
        Self {
            state,
            threads: Vec::new(),
        }
    }
}

impl VoiceEngine {
    /// Starts both device workers. Device errors and recovery proceed independently;
    /// call `take_error` for persistent failures, including devices absent at startup.
    pub fn start(config: VoiceConfig) -> Result<Self> {
        validate(&config)?;
        let mut engine = Engine::new(config);
        let state = engine.state.clone();
        let mut rx = engine.start_render()?;
        engine.threads.push(
            thread::Builder::new().name("loopcast-mic".into()).spawn(move || {
                devices::supervise(&state, Direction::Capture, |d| capture::capture(&state, d, &mut rx))
            })?,
        );
        Ok(Self(Arc::new(engine)))
    }

    /// Selects PCM output in place of any previous microphone destination.
    /// The callback runs on the capture thread with
    /// each post-APM, post-gate 10 ms 48 kHz mono `i16` block (480 samples).
    pub fn set_mic_pcm_sink(&self, sink: Option<MicPcmSink>) {
        *self.0.state.mic_output.write() = sink;
    }

    /// Adds a direct-PCM remote stream (used by QUIC audio datagrams) backed by
    /// the same jitter buffer, mixer, and per-person volume controls.
    pub fn add_pcm_remote(&self, key: PlaybackKey) {
        self.0.state.mixer.lock().add_pcm(key);
    }

    /// Pushes interleaved 48 kHz stereo `i16` samples into a direct-PCM remote stream.
    pub fn push_remote_pcm(&self, key: &PlaybackKey, interleaved_stereo: &[i16]) {
        self.0.state.mixer.lock().push_pcm(key, interleaved_stereo);
    }

    /// Ensures the remote stream exists, pushes PCM, and (for screen audio)
    /// returns the buffered playout delay under a single mixer lock.
    pub fn push_remote_pcm_and_sync(&self, key: PlaybackKey, interleaved_stereo: &[i16]) -> Option<i64> {
        let mut mixer = self.0.state.mixer.lock();
        let track_sync = key.kind == StreamKind::ScreenAudio;
        let identity = track_sync.then(|| key.identity.clone());
        mixer.add_pcm(key.clone());
        mixer.push_pcm(&key, interleaved_stereo);
        identity.and_then(|id| mixer.screen_audio_buffered_us(&id, std::time::Instant::now()))
    }

    /// Switch devices or filters without losing stream subscriptions and gains.
    pub fn set_config(&self, config: VoiceConfig) -> Result<()> {
        validate(&config)?;
        *self.0.state.config.write() = Arc::new(config);
        Ok(())
    }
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
    /// Total 10 ms microphone blocks processed, including silence.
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
    pub fn remove_remote(&self, key: &PlaybackKey) {
        self.0.state.mixer.lock().remove(key);
    }
    /// Drop both playback streams for a departing peer, preserving saved gains.
    pub fn remove_peer_remotes(&self, identity: &str) {
        self.0.state.mixer.lock().remove_peer(identity);
    }
    /// Time until the last queued screen audio sample reaches the output device.
    pub fn screen_audio_buffered_us(&self, identity: &str) -> Option<i64> {
        self.0
            .state
            .mixer
            .lock()
            .screen_audio_buffered_us(identity, std::time::Instant::now())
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
    fn pcm_output_is_exclusive_and_detaches_without_opening_a_device() {
        let engine = VoiceEngine(Arc::new(Engine::new(VoiceConfig::default())));
        let state = &engine.0.state;
        assert!(state.mic_output.read().is_none());
        let calls = Arc::new(AtomicU32::new(0));
        let count = calls.clone();
        engine.set_mic_pcm_sink(Some(Arc::new(move |block| {
            assert_eq!(block, &[42; dsp::FRAMES]);
            count.fetch_add(1, Relaxed);
        })));
        state.submit_mic(&[42; dsp::FRAMES]);
        engine.set_mic_pcm_sink(None);
        assert!(state.mic_output.read().is_none());
        state.submit_mic(&[0; dsp::FRAMES]);
        assert_eq!(calls.load(Relaxed), 1);
    }

    #[test]
    #[ignore = "requires active Windows microphone and speaker endpoints"]
    fn switch_devices_and_recover_capture_while_render_keeps_running() {
        let default_input = input_devices().unwrap().into_iter().find(|d| d.is_default).unwrap();
        let default_output = output_devices().unwrap().into_iter().find(|d| d.is_default).unwrap();
        let mut config = VoiceConfig {
            mode: InputMode::AlwaysOn,
            ..VoiceConfig::default()
        };
        let engine = VoiceEngine::start(config.clone()).unwrap();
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
