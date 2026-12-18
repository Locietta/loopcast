use std::collections::VecDeque;
use std::f32::consts::TAU;
use std::time::{Duration, Instant};

use sonora_common_audio::push_resampler::PushResampler;
use sonora_common_audio::push_sinc_resampler::PushSincResampler;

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
    pub(super) fn open(&mut self, mode: InputMode, level: f32, inhibited: bool) -> bool {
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
            true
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
    playout_until: Option<Instant>,
}

impl JitterBuffer {
    pub(super) fn push(&mut self, samples: &[i16]) {
        const LIMIT: usize = FRAMES * 2 * 10;
        let samples = &samples[samples.len().saturating_sub(LIMIT)..];
        let discard = (self.samples.len() + samples.len()).saturating_sub(LIMIT);
        self.samples.drain(..discard);
        self.samples.extend(samples);
    }

    pub(super) fn buffered_us(&self, now: Instant) -> i64 {
        let device = self
            .playout_until
            .map_or(0, |end| end.saturating_duration_since(now).as_micros() as i64);
        device + (self.samples.len() / 2) as i64 * 1_000_000 / i64::from(RATE)
    }

    pub(super) fn mix(&mut self, sum: &mut [f32; FRAMES * 2], gain: f32, playout_at: Instant) -> f32 {
        if self.samples.len() < if self.playing { sum.len() } else { sum.len() * 2 } {
            self.playing = false;
            return 0.0;
        }
        self.playing = true;
        self.playout_until = Some(playout_at + Duration::from_millis(10));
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

// WASAPI uses 48 or 44.1 kHz, mono or stereo. Keep the sinc history across blocks.
pub(super) struct OutputPcm {
    mono: Option<Mono>,
    resampler: Option<PushResampler<i16>>,
    output: Vec<i16>,
}

impl OutputPcm {
    pub(super) fn new(channels: u32, rate: u32) -> Self {
        let frames = (rate / 100) as usize;
        let mut output = Vec::new();
        let resampler = (rate != RATE).then(|| {
            let mut resampler = PushResampler::new(FRAMES, frames, channels as usize);
            output.resize(frames * channels as usize, 0);
            // Prime the per-channel conversion buffers before starting WASAPI.
            resampler.resample(&[0; FRAMES * 2][..FRAMES * channels as usize], &mut output);
            resampler
        });
        Self {
            mono: (channels == 1).then_some([0; FRAMES]),
            resampler,
            output,
        }
    }

    pub(super) fn delay(&self) -> Duration {
        if self.resampler.is_some() {
            Duration::from_secs_f32(PushSincResampler::algorithmic_delay_seconds(RATE))
        } else {
            Duration::ZERO
        }
    }

    pub(super) fn convert<'a>(&'a mut self, reference: &'a mut Stereo) -> &'a [i16] {
        let input: &[i16] = if let Some(mono) = &mut self.mono {
            for (dst, frame) in mono.iter_mut().zip(reference.as_chunks_mut::<2>().0) {
                *dst = ((i32::from(frame[0]) + i32::from(frame[1])) / 2) as i16;
                // AEC must see the same downmix as the mono speaker.
                *frame = [*dst; 2];
            }
            mono
        } else {
            reference
        };
        if let Some(resampler) = &mut self.resampler {
            resampler.resample(input, &mut self.output);
            &self.output
        } else {
            input
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_holds_for_thirty_quiet_frames_and_mute_resets_it() {
        let mut gate = Gate::default();
        let vad = InputMode::VoiceActivity { threshold_db: -40.0 };
        assert!(!gate.open(vad, 0.001, false));
        assert!(gate.open(vad, 0.1, false));
        for _ in 0..30 {
            assert!(gate.open(vad, 0.0, false));
        }
        assert!(!gate.open(vad, 0.0, false));
        assert!(gate.open(vad, 0.1, false));
        assert!(!gate.open(vad, 0.1, true));
        assert!(!gate.open(vad, 0.0, false));
        assert!(gate.open(InputMode::AlwaysOn, 0.0, false));
        assert!(!gate.open(InputMode::AlwaysOn, 1.0, true));
    }

    #[test]
    fn jitter_and_limiter_preserve_quiet_audio_and_bound_a_loud_sum() {
        let mut queue = JitterBuffer::default();
        let mut sum = [0.0; FRAMES * 2];
        queue.push(&[16384; FRAMES * 2]);
        let now = Instant::now();
        assert_eq!(queue.mix(&mut sum, 1.0, now), 0.0);
        queue.push(&[16384; FRAMES * 2]);
        assert_eq!(queue.mix(&mut sum, 1.0, now), 0.5);
        assert_eq!(limit(sum[0]), 0.5);
        assert_eq!(queue.mix(&mut sum, 2.0, now), 1.0);
        assert_eq!(sum[0], 1.5);
        assert!((0.8..1.0).contains(&limit(sum[0])));
        assert_eq!(limit(-sum[0]), -limit(sum[0]));
        queue.push(&[100; FRAMES * 24]);
        assert_eq!(queue.samples.len(), FRAMES * 20);
    }

    #[test]
    fn resamples_ten_ms_stereo_to_441_mono_frames() {
        let mut resampler = OutputPcm::new(1, 44100);
        let mut block = [0; FRAMES * 2];
        for frame in block.as_chunks_mut::<2>().0 {
            frame.copy_from_slice(&[8000, 4000]);
        }
        for _ in 0..3 {
            let result = resampler.convert(&mut block);
            assert_eq!(result.len(), 441);
            assert!((result[400] as i32 - 6000).abs() < 80);
            assert_eq!(block, [6000; FRAMES * 2]);
        }
    }

    #[test]
    fn stereo_output_preserves_channels_and_reference() {
        let mut block: Stereo = std::array::from_fn(|i| if i % 2 == 0 { 8000 } else { -4000 });
        let original = block;
        let mut native = OutputPcm::new(2, RATE);
        assert_eq!(native.delay(), Duration::ZERO);
        assert_eq!(native.convert(&mut block), original);
        let mut resampler = OutputPcm::new(2, 44100);
        assert!(resampler.delay() > Duration::ZERO);
        let output = resampler.convert(&mut block);
        assert_eq!(output.len(), 882);
        assert!((i32::from(output[800]) - 8000).abs() < 80);
        assert!((i32::from(output[801]) + 4000).abs() < 80);
        assert_eq!(block, original);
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
