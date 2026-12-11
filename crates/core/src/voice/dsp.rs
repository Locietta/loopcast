use std::collections::VecDeque;
use std::f32::consts::TAU;

use livekit::webrtc::native::audio_resampler::AudioResampler;

use super::{Cue, InputMode};

pub(super) const RATE: u32 = 48_000;
pub(super) const FRAMES: usize = 480;
pub(super) type Mono = [i16; FRAMES];
pub(super) type Stereo = [i16; FRAMES * 2];

pub(super) fn pcm(value: f32) -> i16 {
    (value * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

pub(super) fn rms(samples: &[i16]) -> f32 {
    let power = samples.iter().map(|&s| (s as f32 / 32768.0).powi(2)).sum::<f32>();
    (power / samples.len() as f32).sqrt()
}

#[derive(Default)]
pub(super) struct Gate {
    remaining: u8,
}

impl Gate {
    pub(super) fn open(&mut self, mode: InputMode, level: f32, ptt: bool, inhibited: bool) -> bool {
        if inhibited {
            self.remaining = 0;
            return false;
        }
        if let InputMode::VoiceActivity { threshold_db } = mode {
            if level > 0.0 && 20.0 * level.log10() >= threshold_db {
                self.remaining = 30;
                return true;
            }
            let open = self.remaining > 0;
            self.remaining = self.remaining.saturating_sub(1);
            open
        } else {
            self.remaining = 0;
            mode == InputMode::AlwaysOn || ptt
        }
    }
}

// Preserve speech dynamics below the knee. Above it, approach full scale smoothly.
pub(super) fn limit(x: f32) -> f32 {
    let excess = x.abs() - 0.8;
    if excess <= 0.0 {
        x
    } else {
        x.signum() * (1.0 - 0.2 / (1.0 + 5.0 * excess))
    }
}

// Keep the newest 100 ms, and accumulate 20 ms after an underrun before restarting.
#[derive(Default)]
pub(super) struct JitterBuffer {
    samples: VecDeque<i16>,
    playing: bool,
}

impl JitterBuffer {
    pub(super) fn push(&mut self, samples: &[i16]) {
        const LIMIT: usize = FRAMES * 2 * 10;
        let samples = &samples[samples.len().saturating_sub(LIMIT)..];
        let discard = (self.samples.len() + samples.len()).saturating_sub(LIMIT);
        self.samples.drain(..discard);
        self.samples.extend(samples);
    }

    pub(super) fn mix(&mut self, sum: &mut [f32; FRAMES * 2], gain: f32) -> f32 {
        if self.samples.len() < if self.playing { sum.len() } else { sum.len() * 2 } {
            self.playing = false;
            return 0.0;
        }
        self.playing = true;
        let mut power = 0.0;
        for (dst, src) in sum.iter_mut().zip(self.samples.drain(..FRAMES * 2)) {
            let sample = src as f32 * gain / 32768.0;
            *dst += sample;
            power += sample * sample;
        }
        (power / sum.len() as f32).sqrt().min(1.0)
    }
}

pub(super) fn cue(cue: Cue) -> Vec<f32> {
    let (first, second) = match cue {
        Cue::SelfJoin => (440., 660.),
        Cue::PeerJoin => (550., 660.),
        Cue::PeerLeave => (660., 550.),
        Cue::Mute => (440., 330.),
        Cue::Unmute => (330., 440.),
        Cue::Deafen => (330., 220.),
        Cue::Undeafen => (220., 330.),
        Cue::StreamStart => (660., 880.),
        Cue::StreamStop => (880., 660.),
    };
    let length = FRAMES * 6;
    [first, second]
        .into_iter()
        .flat_map(|hz| {
            (0..length).map(move |i| {
                let envelope = (i.min(length - 1 - i) as f32 / 240.0).min(1.0);
                0.12 * envelope * (TAU * hz * i as f32 / RATE as f32).sin()
            })
        })
        .collect()
}

// Only feed WebRTC 10 ms blocks at rates with an integral number of frames.
// WASAPI shared-mode conversion handles other endpoint rates and speaker layouts.
pub(super) fn output_pcm<'a>(
    resampler: &'a mut AudioResampler,
    block: &'a Stereo,
    channels: u32,
    rate: u32,
) -> &'a [i16] {
    if channels == 2 && rate == RATE {
        block
    } else {
        resampler.remix_and_resample(block, FRAMES as u32, 2, RATE, channels, rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_holds_for_thirty_quiet_frames_and_mute_resets_it() {
        let mut gate = Gate::default();
        let vad = InputMode::VoiceActivity { threshold_db: -40.0 };
        assert!(!gate.open(vad, 0.001, false, false));
        assert!(gate.open(vad, 0.1, false, false));
        for _ in 0..30 {
            assert!(gate.open(vad, 0.0, false, false));
        }
        assert!(!gate.open(vad, 0.0, false, false));
        assert!(gate.open(vad, 0.1, false, false));
        assert!(!gate.open(vad, 0.1, false, true));
        assert!(!gate.open(vad, 0.0, false, false));
        assert!(!gate.open(InputMode::PushToTalk, 1.0, false, false));
        assert!(gate.open(InputMode::PushToTalk, 0.0, true, false));
        assert!(gate.open(InputMode::AlwaysOn, 0.0, false, false));
    }

    #[test]
    fn jitter_and_limiter_preserve_quiet_audio_and_bound_a_loud_sum() {
        let mut queue = JitterBuffer::default();
        let mut sum = [0.0; FRAMES * 2];
        queue.push(&[16384; FRAMES * 2]);
        assert_eq!(queue.mix(&mut sum, 1.0), 0.0);
        queue.push(&[16384; FRAMES * 2]);
        assert_eq!(queue.mix(&mut sum, 1.0), 0.5);
        assert_eq!(limit(sum[0]), 0.5);
        assert_eq!(queue.mix(&mut sum, 2.0), 1.0);
        assert_eq!(sum[0], 1.5);
        assert!((0.8..1.0).contains(&limit(sum[0])));
        assert_eq!(limit(-sum[0]), -limit(sum[0]));
        queue.push(&[100; FRAMES * 24]);
        assert_eq!(queue.samples.len(), FRAMES * 20);
    }

    #[test]
    fn resamples_ten_ms_stereo_to_441_mono_frames() {
        let mut resampler = AudioResampler::default();
        let mut block = [0; FRAMES * 2];
        for frame in block.as_chunks_mut::<2>().0 {
            frame.copy_from_slice(&[8000, 4000]);
        }
        for _ in 0..3 {
            let result = output_pcm(&mut resampler, &block, 1, 44100);
            assert_eq!(result.len(), 441);
            assert!((result[400] as i32 - 6000).abs() < 80);
        }
    }

    #[test]
    fn all_cues_have_faded_edges_and_finite_duration() {
        for kind in [
            Cue::SelfJoin,
            Cue::PeerJoin,
            Cue::PeerLeave,
            Cue::Mute,
            Cue::Unmute,
            Cue::Deafen,
            Cue::Undeafen,
            Cue::StreamStart,
            Cue::StreamStop,
        ] {
            let sound = cue(kind);
            assert_eq!(sound.len(), FRAMES * 12);
            assert_eq!(sound[0], 0.);
            assert_eq!(sound[sound.len() - 1], 0.);
            assert!(sound.iter().any(|x| x.abs() > 0.1));
            assert!(sound.iter().all(|x| x.abs() <= 0.12));
        }
    }
}
