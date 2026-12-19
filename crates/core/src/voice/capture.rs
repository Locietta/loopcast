use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use rtrb::Consumer;
use sonora::config::{EchoCanceller, GainController2, MaxProcessingRate, Pipeline};
use sonora::{AudioProcessing, Config, StreamConfig};

use super::Shared;
use super::devices::Endpoint;
use super::dsp::{self, FRAMES, Gate, Mono, RATE};
use super::render::Reference;

#[derive(Clone, Copy, PartialEq)]
struct Filters {
    echo: bool,
    gain: bool,
    high_pass: bool,
    noise: bool,
}

impl Filters {
    fn read(state: &Shared) -> Self {
        let config = state.config.read();
        Self {
            echo: config.echo_cancellation,
            gain: config.auto_gain_control,
            high_pass: state.high_pass.load(Relaxed),
            noise: config.noise_suppression,
        }
    }
    fn config(self) -> Config {
        Config {
            pipeline: Pipeline {
                maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz,
                // Keep AEC3 on a fixed downmix. Stereo detection can otherwise
                // rebuild the filter on the capture thread as content changes.
                multi_channel_render: false,
                ..Default::default()
            },
            echo_canceller: self.echo.then(|| EchoCanceller {
                enforce_high_pass_filtering: self.high_pass,
                ..Default::default()
            }),
            high_pass_filter: self.high_pass.then(Default::default),
            noise_suppression: self.noise.then(Default::default),
            gain_controller2: self.gain.then(|| GainController2 {
                adaptive_digital: Some(Default::default()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn create(self) -> AudioProcessing {
        AudioProcessing::builder()
            .config(self.config())
            .capture_config(StreamConfig::new(RATE, 1))
            .render_config(StreamConfig::new(RATE, 2))
            .build()
    }
}

struct Processor<'a> {
    state: &'a Shared,
    reverse: &'a mut Consumer<Reference>,
    filters: Filters,
    apm: AudioProcessing,
    gate: Gate,
    render_delay: i64,
}

impl Processor<'_> {
    fn process(&mut self, input: &Mono, capture_delay: u32) -> Result<()> {
        let state = self.state;
        let monitoring = state.monitor.load(Relaxed);
        let silenced = state.muted.load(Relaxed) || state.deafened.load(Relaxed);
        if !monitoring && silenced {
            // Skip 48 kHz AEC3/NS/AGC2 DSP completely while muted or deafened;
            // drain reverse references so the ring buffer never backs up.
            while self.reverse.pop().is_ok() {}
            state.input_level.store(0.0f32.to_bits(), Relaxed);
            let _ = self.gate.open(state.config.read().mode, 0.0, true);
            state.transmitting.store(false, Relaxed);
            state.submit_mic(&[0; FRAMES]);
            state.captured.fetch_add(1, Relaxed);
            return Ok(());
        }
        let filters = Filters::read(state);
        if self.filters != filters {
            self.apm.apply_config(filters.config());
            self.filters = filters;
        }
        while let Ok(reference) = self.reverse.pop() {
            self.render_delay = reference.delay_at(Instant::now());
            self.apm.process_render_i16(&reference.samples, &mut [0; FRAMES * 2])?;
        }
        self.apm
            .set_stream_delay_ms((self.render_delay + i64::from(capture_delay)).clamp(0, 500) as i32)?;
        let mut block = [0; FRAMES];
        self.apm.process_capture_i16(input, &mut block)?;
        let gain = f32::from_bits(state.gain.load(Relaxed));
        for sample in block.iter_mut() {
            *sample = dsp::pcm(dsp::limit(f32::from(*sample) * gain / 32768.0));
        }
        let level = dsp::rms(&block);
        state.input_level.store(level.to_bits(), Relaxed);
        if monitoring {
            let mut mixer = state.mixer.lock();
            if state.monitor.load(Relaxed) {
                if mixer.monitor.len() >= 3 {
                    mixer.monitor.pop_front();
                }
                mixer.monitor.push_back(block);
            }
        }
        let open = self.gate.open(state.config.read().mode, level, monitoring || silenced);
        state.transmitting.store(open, Relaxed);
        if !open {
            block.fill(0);
        }
        state.submit_mic(&block);
        state.captured.fetch_add(1, Relaxed);
        Ok(())
    }
}

pub(super) fn capture(state: &Shared, device: &mut Endpoint, reverse: &mut Consumer<Reference>) -> Result<()> {
    let capture = device.client.get_audiocaptureclient()?;
    let stride = device.channels as usize * 2;
    let mut bytes = vec![0; device.client.get_buffer_size()? as usize * stride];
    let filters = Filters::read(state);
    while reverse.pop().is_ok() {}
    let mut processor = Processor {
        state,
        reverse,
        filters,
        apm: filters.create(),
        gate: Gate::default(),
        render_delay: 0,
    };
    let mut block = [0; FRAMES];
    let mut used = 0;
    device.client.start_stream()?;
    let mut last_packet = Instant::now();
    'stream: loop {
        // Query the client even on timeout so invalidation is observed if events stop.
        let _ = device.event.wait_for_event(80);
        // Recheck control state between packets even if a busy endpoint never empties.
        loop {
            if !device.active(state)? {
                break 'stream;
            }
            let Some(frames) = capture.get_next_packet_size()?.filter(|&n| n > 0) else {
                break;
            };
            bytes.resize(frames as usize * stride, 0);
            let (frames, info) = capture.read_from_device(&mut bytes)?;
            if info.flags.data_discontinuity {
                used = 0;
            }
            for (i, frame) in bytes[..frames as usize * stride].chunks_exact(stride).enumerate() {
                let (samples, _) = frame.as_chunks::<2>();
                let sum: i32 = samples.iter().map(|&s| i32::from(i16::from_le_bytes(s))).sum();
                block[used] = dsp::pcm(sum as f32 / (32768.0 * device.channels as f32));
                used += 1;
                if used == FRAMES {
                    let delay = device.latency_ms + (frames - i as u32 - 1) * 1000 / RATE;
                    processor.process(&block, delay)?;
                    used = 0;
                }
            }
            last_packet = Instant::now();
        }
        ensure!(last_packet.elapsed() < Duration::from_secs(1), "麦克风未响应");
    }
    device.client.stop_stream()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn adaptive_gain_and_high_pass_follow_filter_changes() -> Result<()> {
        let mut filters = Filters {
            echo: true,
            gain: true,
            high_pass: true,
            noise: true,
        };
        let mut apm = filters.create();
        assert!(
            apm.config()
                .gain_controller2
                .as_ref()
                .unwrap()
                .adaptive_digital
                .is_some()
        );
        assert!(apm.config().high_pass_filter.is_some());
        assert!(apm.config().noise_suppression.is_some());
        apm.process_render_i16(&[10; FRAMES * 2], &mut [0; FRAMES * 2])?;
        apm.set_stream_delay_ms(30)?;
        apm.process_capture_i16(&[20; FRAMES], &mut [0; FRAMES])?;

        filters.high_pass = false;
        filters.gain = false;
        filters.noise = false;
        apm.apply_config(filters.config());
        assert!(
            !apm.config()
                .echo_canceller
                .as_ref()
                .unwrap()
                .enforce_high_pass_filtering
        );
        assert!(apm.config().high_pass_filter.is_none());
        assert!(apm.config().gain_controller2.is_none());
        assert!(apm.config().noise_suppression.is_none());
        filters.echo = false;
        apm.apply_config(filters.config());
        let mut output = [0; FRAMES];
        apm.process_capture_i16(&[1234; FRAMES], &mut output)?;
        assert_eq!(output, [1234; FRAMES]);
        Ok(())
    }

    // Inject a delayed, attenuated copy of the reference, then mix in an
    // independent near-end voice. Measure before the gate so mute cannot pass.
    #[test]
    fn echo_suppression_preserves_double_talk() -> Result<()> {
        for delay in [4, 11] {
            let mut apm = Filters {
                echo: true,
                gain: false,
                high_pass: false,
                noise: false,
            }
            .create();
            let mut history = VecDeque::from(vec![[0i16; FRAMES]; delay]);
            let mut seed = 17u32;
            let mut smooth = 0.;
            let (mut echo, mut residual, mut near, mut output) = (0., 0., 0., 0.);
            for n in 0..900 {
                let far: Mono = std::array::from_fn(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    smooth = 0.85 * smooth + 0.15 * (seed as i32 as f32 / 2147483648.);
                    dsp::pcm(smooth * 0.55)
                });
                let reference: dsp::Stereo = std::array::from_fn(|i| far[i / 2]);
                history.push_back(far);
                let delayed = history.pop_front().unwrap();
                let local: Mono = std::array::from_fn(|i| {
                    if n < 600 {
                        return 0;
                    }
                    let t = (n * FRAMES + i) as f32 / RATE as f32;
                    dsp::pcm(0.13 * (std::f32::consts::TAU * 217. * t + 5. * (t * 29.).sin()).sin())
                });
                let mic: Mono = std::array::from_fn(|i| delayed[i] / 3 + local[i]);
                apm.process_render_i16(&reference, &mut [0; FRAMES * 2])?;
                apm.set_stream_delay_ms((delay * 10) as i32)?;
                if (350..600).contains(&n) {
                    echo += dsp::rms(&mic).powi(2);
                }
                let mut processed = [0; FRAMES];
                apm.process_capture_i16(&mic, &mut processed)?;
                if (350..600).contains(&n) {
                    residual += dsp::rms(&processed).powi(2);
                }
                if n >= 700 {
                    near += dsp::rms(&local).powi(2);
                    output += dsp::rms(&processed).powi(2);
                }
            }
            let reduction = 10. * (echo / residual.max(1e-12)).log10();
            let gain = 10. * (output / near).log10();
            eprintln!(
                "{} ms: echo reduction {reduction:.1} dB, double-talk output vs near end {gain:.1} dB",
                delay * 10
            );
            assert!(reduction > 15. && (-6.0..3.0).contains(&gain));
        }
        Ok(())
    }
}
