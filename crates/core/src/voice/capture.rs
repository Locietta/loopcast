use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use futures_util::FutureExt;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::native::apm::AudioProcessingModule;
use rtrb::Consumer;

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
    fn create(self) -> AudioProcessingModule {
        AudioProcessingModule::new(self.echo, self.gain, self.high_pass, self.noise)
    }
}

struct Processor<'a> {
    state: &'a Shared,
    source: &'a NativeAudioSource,
    reverse: &'a mut Consumer<Reference>,
    filters: Filters,
    apm: AudioProcessingModule,
    gate: Gate,
    render_delay: i64,
}

impl Processor<'_> {
    fn process(&mut self, block: &mut Mono, capture_delay: u32) -> Result<()> {
        let state = self.state;
        let filters = Filters::read(state);
        if self.filters != filters {
            self.apm = filters.create();
            self.filters = filters;
        }
        while let Ok(mut reference) = self.reverse.pop() {
            self.render_delay = reference.delay_at(Instant::now());
            self.apm
                .process_reverse_stream(&mut reference.samples, RATE as i32, 2)?;
        }
        self.apm
            .set_stream_delay_ms((self.render_delay + i64::from(capture_delay)).clamp(0, 500) as i32)?;
        self.apm.process_stream(block, RATE as i32, 1)?;
        let gain = f32::from_bits(state.gain.load(Relaxed));
        for sample in block.iter_mut() {
            *sample = dsp::pcm(dsp::limit(f32::from(*sample) * gain / 32768.0));
        }
        let level = dsp::rms(block);
        state.input_level.store(level.to_bits(), Relaxed);
        let monitoring = state.monitor.load(Relaxed);
        if monitoring {
            let mut mixer = state.mixer.lock();
            if state.monitor.load(Relaxed) {
                if mixer.monitor.len() >= 3 {
                    mixer.monitor.pop_front();
                }
                mixer.monitor.push_back(*block);
            }
        }
        let open = self.gate.open(
            state.config.read().mode,
            level,
            state.ptt.load(Relaxed),
            monitoring || state.muted.load(Relaxed) || state.deafened.load(Relaxed),
        );
        state.transmitting.store(open, Relaxed);
        if !open {
            block.fill(0);
        }
        let frame = AudioFrame {
            data: block.as_slice().into(),
            sample_rate: RATE,
            num_channels: 1,
            samples_per_channel: FRAMES as u32,
        };
        self.source
            .capture_frame(&frame)
            .now_or_never()
            .context("麦克风源未同步接收音频帧")??;
        state.captured.fetch_add(1, Relaxed);
        Ok(())
    }
}

pub(super) fn capture(
    state: &Shared,
    device: &mut Endpoint,
    source: &NativeAudioSource,
    reverse: &mut Consumer<Reference>,
) -> Result<()> {
    let capture = device.client.get_audiocaptureclient()?;
    let stride = device.channels as usize * 2;
    let mut bytes = vec![0; device.client.get_buffer_size()? as usize * stride];
    let filters = Filters::read(state);
    while reverse.pop().is_ok() {}
    let mut processor = Processor {
        state,
        source,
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
                    processor.process(&mut block, delay)?;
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
