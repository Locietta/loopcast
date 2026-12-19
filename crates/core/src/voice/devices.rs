use std::sync::atomic::Ordering::Relaxed;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use wasapi::{
    AudioClient, AudioClientProperties, DeviceEnumerator, Direction, Handle, SampleType, StreamCategory, StreamMode,
    WaveFormat,
};

use crate::com::Apartment;

use super::{AudioDevice, Shared, VoiceConfig};

pub(super) fn enumerate(direction: Direction) -> Result<Vec<AudioDevice>> {
    // UI callers may already be in an STA.
    thread::Builder::new()
        .name("loopcast-endpoints".into())
        .spawn(move || {
            let _com = Apartment::enter()?;
            let enumerator = DeviceEnumerator::new()?;
            let default = enumerator.get_default_device(direction).and_then(|d| d.get_id()).ok();
            let devices = enumerator.get_device_collection(direction)?;
            (0..devices.get_nbr_devices()?)
                .map(|index| {
                    let device = devices.get_device_at_index(index)?;
                    let id = device.get_id()?;
                    Ok(AudioDevice {
                        is_default: Some(&id) == default.as_ref(),
                        name: device.get_friendlyname()?,
                        id,
                    })
                })
                .collect()
        })?
        .join()
        .map_err(|_| anyhow!("音频设备枚举线程意外退出"))?
}

fn selected(config: &VoiceConfig, direction: Direction) -> &Option<String> {
    match direction {
        Direction::Capture => &config.input_device,
        Direction::Render => &config.output_device,
    }
}

pub(super) struct Endpoint {
    pub client: AudioClient,
    pub event: Handle,
    pub channels: u32,
    pub rate: u32,
    pub latency_ms: u32,
    direction: Direction,
    id: String,
    selection: Option<String>,
    enumerator: DeviceEnumerator,
    checked: Instant,
}

fn stream_format(direction: Direction, mix: &WaveFormat) -> Result<WaveFormat> {
    let channels = match direction {
        Direction::Capture => u32::from(mix.get_nchannels()),
        Direction::Render => u32::from(mix.get_nchannels()).min(2),
    };
    ensure!(channels > 0, "音频设备没有可用声道");
    let rate = if direction == Direction::Render && mix.get_samplespersec() == 44_100 {
        44_100
    } else {
        super::dsp::RATE
    };
    let mask = (direction == Direction::Capture && channels > 2).then(|| mix.get_dwchannelmask());
    Ok(WaveFormat::new(
        16,
        16,
        SampleType::Int,
        rate as usize,
        channels as usize,
        mask,
    ))
}

impl Endpoint {
    fn open(direction: Direction, config: &VoiceConfig) -> Result<Self> {
        let enumerator = DeviceEnumerator::new()?;
        let selection = selected(config, direction).clone();
        let device = match &selection {
            Some(id) => enumerator.get_device(id)?,
            None => enumerator.get_default_device(direction)?,
        };
        ensure!(device.get_direction() == direction, "音频设备方向不匹配");
        let id = device.get_id()?;
        let mut client = device.get_iaudioclient()?;
        // Voice input should not ask Windows to attenuate other apps. The
        // output also carries stereo game audio, so keep normal media routing.
        if direction == Direction::Capture
            && let Err(e) = client.set_properties(AudioClientProperties::new().set_category(StreamCategory::GameChat))
        {
            // Keep the selected mic usable even on drivers without GameChat.
            log::warn!("game-chat capture unavailable, using default audio category: {e}");
        }
        let mix = client.get_mixformat()?;
        let format = stream_format(direction, &mix)?;
        let channels = u32::from(format.get_nchannels());
        let rate = format.get_samplespersec();
        client.initialize_client(
            &format,
            direction,
            StreamMode::EventsShared {
                autoconvert: true,
                buffer_duration_hns: 0,
            },
            None,
        )?;
        let event = client.set_get_eventhandle()?;
        let latency_ms = client.get_stream_latency()?.max(0) as u32 / 10_000;
        Ok(Self {
            client,
            event,
            channels,
            rate,
            latency_ms,
            direction,
            id,
            selection,
            enumerator,
            checked: Instant::now(),
        })
    }

    pub(super) fn active(&mut self, state: &Shared) -> Result<bool> {
        if state.stop.load(Relaxed) || *selected(&state.config.read(), self.direction) != self.selection {
            return Ok(false);
        }
        if self.selection.is_none() && self.checked.elapsed() >= Duration::from_millis(500) {
            self.checked = Instant::now();
            let current = self.enumerator.get_default_device(self.direction)?;
            return Ok(current.get_id()? == self.id);
        }
        Ok(true)
    }
}

// Endpoint invalidation is observable both as an I/O error and as a stopped event clock.
// Recreate only the failed half. Keep retrying so plugging a pinned endpoint back in works.
pub(super) fn supervise(state: &Shared, direction: Direction, mut stream: impl FnMut(&mut Endpoint) -> Result<()>) {
    let label = match direction {
        Direction::Capture => "麦克风",
        Direction::Render => "扬声器",
    };
    let (progress, failed) = match direction {
        Direction::Capture => (&state.captured, &state.capture_failed),
        Direction::Render => (&state.rendered, &state.render_failed),
    };
    // Marks the device unusable until it delivers audio again.
    let mark_failed = || failed.store(progress.load(Relaxed).wrapping_add(1), Relaxed);
    let _com = match Apartment::enter() {
        Ok(com) => com,
        Err(e) => {
            state.errors.lock().push_back(format!("{label}初始化失败：{e:#}"));
            mark_failed();
            return;
        }
    };
    let _mmcss = crate::timer::MmcssGuard::pro_audio();
    let mut attempts = 0u32;
    while !state.stop.load(Relaxed) {
        let config = state.config.read().clone();
        let started_at_block = progress.load(Relaxed);
        let result = Endpoint::open(direction, &config)
            .with_context(|| format!("打开{label}"))
            .and_then(|mut device| stream(&mut device));
        match direction {
            Direction::Capture => {
                state.input_level.store(0, Relaxed);
                state.transmitting.store(false, Relaxed);
            }
            Direction::Render => state.mixer.lock().reset_playout(),
        }
        if let Err(err) = result {
            if progress.load(Relaxed) - started_at_block >= 100 {
                attempts = 0;
            }
            attempts = attempts.saturating_add(1);
            if attempts == 3 {
                mark_failed();
                let message = format!("{label}设备不可用：{err:#}");
                log::warn!("{message}");
                let mut errors = state.errors.lock();
                if errors.len() == 8 {
                    errors.pop_front();
                }
                errors.push_back(message);
            }
            for _ in 0..5 {
                if state.stop.load(Relaxed)
                    || *selected(&state.config.read(), direction) != *selected(&config, direction)
                {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        } else {
            attempts = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires Windows recording and playback devices"]
    fn opens_audio_on_default_and_pinned_devices() -> Result<()> {
        let _com = Apartment::enter()?;
        for direction in [Direction::Capture, Direction::Render] {
            let mut config = VoiceConfig::default();
            let endpoint = Endpoint::open(direction, &config)?;
            let id = endpoint.id.clone();
            assert_eq!(id, DeviceEnumerator::new()?.get_default_device(direction)?.get_id()?);
            drop(endpoint);
            match direction {
                Direction::Capture => config.input_device = Some(id.clone()),
                Direction::Render => config.output_device = Some(id.clone()),
            }
            assert_eq!(Endpoint::open(direction, &config)?.id, id);
        }
        Ok(())
    }

    #[test]
    fn microphone_format_preserves_noncontiguous_and_unspecified_channel_positions() {
        for mask in [0x60f, 0] {
            let mix = WaveFormat::new(32, 32, SampleType::Float, 48_000, 6, Some(mask));
            let capture = stream_format(Direction::Capture, &mix).unwrap();
            assert_eq!(capture.get_nchannels(), 6);
            assert_eq!(capture.get_dwchannelmask(), mask);
            let render = stream_format(Direction::Render, &mix).unwrap();
            assert_eq!(render.get_nchannels(), 2);
            assert_eq!(render.get_dwchannelmask(), 3);
        }
    }
}

#[cfg(test)]
mod isolation;
