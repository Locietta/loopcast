use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use futures_util::StreamExt;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::native::audio_resampler::AudioResampler;
use livekit::webrtc::prelude::RtcAudioTrack;
use parking_lot::Mutex;
use rtrb::Producer;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use super::devices::Endpoint;
use super::dsp::{self, FRAMES, JitterBuffer, Mono, RATE, Stereo};
use super::{PlaybackKey, Shared};

struct Remote {
    buffer: Arc<Mutex<JitterBuffer>>,
    task: JoinHandle<()>,
    level: f32,
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Default)]
pub(super) struct Mixer {
    remotes: HashMap<PlaybackKey, Remote>,
    pub gains: HashMap<PlaybackKey, f32>,
    #[cfg(test)]
    pub peak: u16,
    pub monitor: VecDeque<Mono>,
    pub cues: VecDeque<f32>,
}

impl Mixer {
    pub fn add(&mut self, key: PlaybackKey, track: RtcAudioTrack, rt: &Handle) {
        let buffer = Arc::new(Mutex::new(JitterBuffer::default()));
        let writer = buffer.clone();
        let task = rt.spawn(async move {
            let mut stream = NativeAudioStream::new(track, RATE as i32, 2);
            while let Some(frame) = stream.next().await {
                writer.lock().push(&frame.data);
            }
        });
        self.remotes.insert(
            key,
            Remote {
                buffer,
                task,
                level: 0.,
            },
        );
    }

    pub fn remove(&mut self, key: &PlaybackKey) {
        self.remotes.remove(key);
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
            *stream.buffer.lock() = JitterBuffer::default();
        }
    }

    fn block(&mut self, deafened: bool, monitor: bool) -> Stereo {
        let mut sum = [0.; FRAMES * 2];
        for (key, remote) in &mut self.remotes {
            let gain = if deafened {
                0.
            } else {
                self.gains.get(key).copied().unwrap_or(1.)
            };
            remote.level = remote.buffer.lock().mix(&mut sum, gain);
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
        #[cfg(test)]
        {
            self.peak = self.peak.max(block.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0));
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
        // WebRTC measures render delay from reverse analysis, which happens on the mic thread.
        i64::from(self.delay_ms) - analysis.duration_since(self.padding_at).as_millis() as i64
    }
}

pub(super) fn render(state: &Shared, device: &mut Endpoint, reverse: &mut Producer<Reference>) -> Result<()> {
    let client = device.client.get_audiorenderclient()?;
    let capacity = device.client.get_buffer_size()?;
    let stride = device.channels as usize * 2;
    let mut bytes = Vec::with_capacity(FRAMES * stride);
    let mut offset = 0;
    let mut resampler = AudioResampler::default();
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
                let mut samples = state
                    .mixer
                    .lock()
                    .block(state.deafened.load(Relaxed), state.monitor.load(Relaxed));
                bytes.clear();
                for sample in dsp::output_pcm(&mut resampler, &samples, device.channels, device.rate) {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
                // On a mono speaker AEC must see the same downmix as the physical output.
                if device.channels == 1 {
                    for frame in samples.as_chunks_mut::<2>().0 {
                        let mono = ((i32::from(frame[0]) + i32::from(frame[1])) / 2) as i16;
                        *frame = [mono; 2];
                    }
                }
                offset = 0;
                // queued counts device frames ahead of the block's first sample.
                Some(Reference {
                    samples,
                    padding_at: last_event,
                    delay_ms: device.latency_ms + queued * 1000 / device.rate,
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
    fn voice_and_stream_gains_are_independent_during_simultaneous_playback() {
        use super::super::StreamKind;
        let rt = tokio::runtime::Runtime::new().unwrap();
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
            mixer.remotes.insert(
                key,
                Remote {
                    buffer: Arc::new(Mutex::new(buffer)),
                    task: rt.spawn(std::future::pending()),
                    level: 0.,
                },
            );
        }
        assert_eq!(mixer.block(false, false), [4200; FRAMES * 2]);
        mixer.gains.insert(stream.clone(), 0.);
        assert_eq!(mixer.block(false, false), [1200; FRAMES * 2]);
        mixer.gains.insert(voice, 0.);
        mixer.gains.insert(stream, 0.5);
        assert_eq!(mixer.block(false, false), [1500; FRAMES * 2]);
        assert_eq!(mixer.block(true, false), [0; FRAMES * 2]);
        assert_eq!(mixer.block(false, false), [1500; FRAMES * 2]);
    }

    #[test]
    fn deafen_drains_the_monitor_and_preserves_cues() {
        let mut mixer = Mixer::default();
        mixer.monitor.push_back([1000; FRAMES]);
        mixer.cues.extend([0.25; FRAMES]);
        assert_eq!(mixer.block(true, true), [8192; FRAMES * 2]);
        assert_eq!(mixer.block(false, true), [0; FRAMES * 2]);
        mixer.monitor.push_back([1000; FRAMES]);
        assert_eq!(mixer.block(false, true), [1000; FRAMES * 2]);
    }
}
