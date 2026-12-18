use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use rtrb::Producer;

use super::devices::Endpoint;
use super::dsp::{self, FRAMES, JitterBuffer, Mono, OutputPcm, Stereo};
use super::{PlaybackKey, Shared, StreamKind};

struct Remote {
    buffer: JitterBuffer,
    level: f32,
}

#[derive(Default)]
pub(super) struct Mixer {
    remotes: HashMap<PlaybackKey, Remote>,
    pub gains: HashMap<PlaybackKey, f32>,
    pub monitor: VecDeque<Mono>,
    pub cues: VecDeque<f32>,
}

impl Mixer {
    pub fn new() -> Self {
        Self {
            monitor: VecDeque::with_capacity(3),
            ..Self::default()
        }
    }

    pub fn add_pcm(&mut self, key: PlaybackKey) {
        self.remotes.entry(key).or_insert_with(|| Remote {
            buffer: JitterBuffer::default(),
            level: 0.,
        });
    }

    pub fn push_pcm(&mut self, key: &PlaybackKey, interleaved_stereo: &[i16]) {
        if let Some(remote) = self.remotes.get_mut(key) {
            remote.buffer.push(interleaved_stereo);
        }
    }

    pub fn remove(&mut self, key: &PlaybackKey) {
        self.remotes.remove(key);
    }
    pub fn remove_peer(&mut self, identity: &str) {
        self.remotes.retain(|key, _| key.identity != identity);
    }
    pub fn screen_audio_buffered_us(&self, identity: &str, now: Instant) -> Option<i64> {
        self.remotes
            .iter()
            .find(|(key, _)| key.kind == StreamKind::ScreenAudio && key.identity == identity)
            .map(|(_, remote)| remote.buffer.buffered_us(now))
    }
    pub fn clear(&mut self) {
        self.remotes.clear();
    }
    pub fn level(&self, key: &PlaybackKey) -> f32 {
        self.remotes.get(key).map_or(0., |r| r.level)
    }
    pub fn reset_playout(&mut self) {
        self.monitor.clear();
        for stream in self.remotes.values_mut() {
            stream.level = 0.;
            stream.buffer = JitterBuffer::default();
        }
    }

    fn block(&mut self, deafened: bool, monitor: bool, playout_at: Instant) -> Stereo {
        let mut sum = [0.; FRAMES * 2];
        for (key, remote) in &mut self.remotes {
            let gain = if deafened {
                0.
            } else {
                self.gains.get(key).copied().unwrap_or(1.)
            };
            remote.level = remote.buffer.mix(&mut sum, gain, playout_at);
        }
        let mic = self.monitor.pop_front().filter(|_| monitor && !deafened);
        let mut block = [0; FRAMES * 2];
        let (output, _) = block.as_chunks_mut::<2>();
        let (mixed, _) = sum.as_chunks::<2>();
        for (i, (dst, src)) in output.iter_mut().zip(mixed).enumerate() {
            let local = self.cues.pop_front().unwrap_or_default() + mic.as_ref().map_or(0., |m| m[i] as f32 / 32768.);
            for (out, remote) in dst.iter_mut().zip(src) {
                *out = dsp::pcm(dsp::limit(remote + local));
            }
        }
        block
    }
}

pub(super) struct Reference {
    pub samples: Stereo,
    padding_at: Instant,
    delay_ms: u32,
}

impl Reference {
    pub(super) fn delay_at(&self, analysis: Instant) -> i64 {
        // Reverse analysis happens on the mic thread, after the padding query.
        i64::from(self.delay_ms) - analysis.duration_since(self.padding_at).as_millis() as i64
    }
}

pub(super) fn render(state: &Shared, device: &mut Endpoint, reverse: &mut Producer<Reference>) -> Result<()> {
    let client = device.client.get_audiorenderclient()?;
    let capacity = device.client.get_buffer_size()?;
    let stride = device.channels as usize * 2;
    let mut bytes = Vec::with_capacity(FRAMES * stride);
    let mut offset = 0;
    let mut output = OutputPcm::new(device.channels, device.rate);
    let output_delay = Duration::from_millis(u64::from(device.latency_ms)) + output.delay();
    client.write_to_device(&vec![0; capacity as usize * stride], None)?;
    device.client.start_stream()?;
    let mut last_event = Instant::now();
    while device.active(state)? {
        if device.event.wait_for_event(80).is_err() {
            // Some disconnected devices stop signaling without returning an invalidation error.
            device.client.get_current_padding()?;
            ensure!(last_event.elapsed() < Duration::from_secs(1), "扬声器未响应");
            continue;
        }
        last_event = Instant::now();
        let mut queued = device.client.get_current_padding()?;
        while queued < capacity {
            let reference = if offset == bytes.len() {
                // queued counts device frames ahead of the block's first sample.
                let delay =
                    output_delay + Duration::from_micros(u64::from(queued) * 1_000_000 / u64::from(device.rate));
                let mut samples = state.mixer.lock().block(
                    state.deafened.load(Relaxed),
                    state.monitor.load(Relaxed),
                    last_event + delay,
                );
                bytes.clear();
                for sample in output.convert(&mut samples) {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
                offset = 0;
                Some(Reference {
                    samples,
                    padding_at: last_event,
                    delay_ms: delay.as_millis() as u32,
                })
            } else {
                None
            };
            let frames = (capacity - queued).min(((bytes.len() - offset) / stride) as u32);
            ensure!(frames > 0, "扬声器重采样没有产生数据");
            let end = offset + frames as usize * stride;
            client.write_to_device(&bytes[offset..end], None)?;
            // Publish on the first successful write, even when the tail needs another event.
            if let Some(reference) = reference {
                let _ = reverse.push(reference);
            }
            queued += frames;
            offset = end;
            if offset == bytes.len() {
                state.rendered.fetch_add(1, Relaxed);
            }
        }
    }
    device.client.stop_stream()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_delay_tracks_the_first_sample_even_if_analysis_is_late() {
        let padding_at = Instant::now();
        let reference = Reference {
            samples: [0; FRAMES * 2],
            padding_at,
            delay_ms: 12,
        };
        assert_eq!(reference.delay_at(padding_at + Duration::from_millis(4)), 8);
        assert_eq!(reference.delay_at(padding_at + Duration::from_millis(15)), -3);
    }

    #[test]
    fn screen_clock_tracks_jitter_and_device_until_reset_or_departure() {
        let mut mixer = Mixer::new();
        let now = Instant::now();
        let voice = PlaybackKey {
            identity: "a".into(),
            kind: StreamKind::Voice,
        };
        let screen = PlaybackKey {
            kind: StreamKind::ScreenAudio,
            ..voice.clone()
        };
        let other = PlaybackKey {
            identity: "b".into(),
            ..screen.clone()
        };
        mixer.add_pcm(voice.clone());
        assert_eq!(mixer.screen_audio_buffered_us("a", now), None);
        mixer.add_pcm(screen.clone());
        mixer.add_pcm(other.clone());
        mixer.push_pcm(&screen, &[1; FRAMES * 4]);
        assert_eq!(mixer.screen_audio_buffered_us("a", now), Some(20_000));
        let first = now + Duration::from_micros(12_500);
        mixer.block(false, false, first);
        assert_eq!(mixer.screen_audio_buffered_us("a", now), Some(32_500));
        assert_eq!(mixer.screen_audio_buffered_us("b", now), Some(0));
        mixer.block(false, false, first + Duration::from_millis(10));
        assert_eq!(mixer.screen_audio_buffered_us("a", first), Some(20_000));
        assert_eq!(
            mixer.screen_audio_buffered_us("a", first + Duration::from_millis(21)),
            Some(0)
        );
        mixer.reset_playout();
        assert_eq!(mixer.screen_audio_buffered_us("a", now), Some(0));
        mixer.remove_peer("a");
        assert_eq!(mixer.screen_audio_buffered_us("a", now), None);
        assert!(!mixer.remotes.contains_key(&voice));
        assert!(mixer.remotes.contains_key(&other));
    }

    #[test]
    fn voice_and_stream_gains_are_independent_during_simultaneous_playback() {
        let mut mixer = Mixer::default();
        let voice = PlaybackKey {
            identity: "friend".into(),
            kind: StreamKind::Voice,
        };
        let stream = PlaybackKey {
            kind: StreamKind::ScreenAudio,
            ..voice.clone()
        };
        for (key, value) in [(voice.clone(), 1200), (stream.clone(), 3000)] {
            let mut buffer = JitterBuffer::default();
            for _ in 0..6 {
                buffer.push(&[value; FRAMES * 2]);
            }
            mixer.remotes.insert(key, Remote { buffer, level: 0. });
        }
        assert_eq!(mixer.block(false, false, Instant::now()), [4200; FRAMES * 2]);
        mixer.gains.insert(stream.clone(), 0.);
        assert_eq!(mixer.block(false, false, Instant::now()), [1200; FRAMES * 2]);
        mixer.gains.insert(voice, 0.);
        mixer.gains.insert(stream, 0.5);
        assert_eq!(mixer.block(false, false, Instant::now()), [1500; FRAMES * 2]);
        assert_eq!(mixer.block(true, false, Instant::now()), [0; FRAMES * 2]);
        assert_eq!(mixer.block(false, false, Instant::now()), [1500; FRAMES * 2]);
    }

    #[test]
    fn deafen_drains_the_monitor_and_preserves_cues() {
        let mut mixer = Mixer::default();
        mixer.monitor.push_back([1000; FRAMES]);
        mixer.cues.extend([0.25; FRAMES]);
        assert_eq!(mixer.block(true, true, Instant::now()), [8192; FRAMES * 2]);
        assert_eq!(mixer.block(false, true, Instant::now()), [0; FRAMES * 2]);
        mixer.monitor.push_back([1000; FRAMES]);
        assert_eq!(mixer.block(false, true, Instant::now()), [1000; FRAMES * 2]);
    }
}
