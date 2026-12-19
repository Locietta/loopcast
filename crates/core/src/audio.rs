//! Per-process loopback audio capture (WASAPI process loopback, Windows 10 2004+).

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};
use log::{info, warn};
use wasapi::{AudioClient, Direction, SampleType, StreamMode, WaveFormat};

use crate::com::Apartment;
use crate::timer::MmcssGuard;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
/// 10 ms of interleaved stereo samples, one capture block.
pub const CHUNK_SAMPLES: usize = (SAMPLE_RATE / 100 * CHANNELS) as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioTarget {
    /// Only this process and its children (e.g. the shared window's app).
    IncludeTree(u32),
    /// WASAPI excludes one tree. System audio excludes our own PID to avoid
    /// sending remote playback back into the room. Excluding a different
    /// process tree cannot also exclude loopcast.
    ExcludeTree(u32),
}

impl AudioTarget {
    pub fn system() -> Self {
        Self::ExcludeTree(std::process::id())
    }
}

pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioCapture {
    /// Starts capturing; `on_chunk` receives 10 ms blocks of interleaved
    /// 48 kHz stereo i16 on the capture thread.
    pub fn start(target: AudioTarget, mut on_chunk: impl FnMut(Vec<i16>) + Send + 'static) -> Result<Self> {
        Self::start_observed(
            target,
            move |chunk| {
                on_chunk(chunk);
                Ok(())
            },
            |_| {},
        )
    }

    pub(crate) fn start_observed(
        target: AudioTarget,
        on_chunk: impl FnMut(Vec<i16>) -> Result<()> + Send + 'static,
        on_error: impl FnOnce(&anyhow::Error) + Send + 'static,
    ) -> Result<Self> {
        Self::start_gated(target, || true, on_chunk, on_error)
    }

    pub(crate) fn start_gated(
        target: AudioTarget,
        is_active: impl Fn() -> bool + Send + 'static,
        mut on_chunk: impl FnMut(Vec<i16>) -> Result<()> + Send + 'static,
        on_error: impl FnOnce(&anyhow::Error) + Send + 'static,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("loopcast-audio".into())
                .spawn(move || {
                    let r = (|| -> Result<()> {
                        let _com = Apartment::enter().context("CoInitializeEx")?;
                        let _mmcss = MmcssGuard::pro_audio();
                        let (pid, include) = match target {
                            AudioTarget::IncludeTree(p) => (p, true),
                            AudioTarget::ExcludeTree(p) => (p, false),
                        };
                        let mut client = AudioClient::new_application_loopback_client(pid, include)
                            .map_err(|e| anyhow!("process loopback unavailable (needs Windows 10 2004+): {e}"))?;
                        let format =
                            WaveFormat::new(32, 32, SampleType::Float, SAMPLE_RATE as usize, CHANNELS as usize, None);
                        let mode = StreamMode::EventsShared {
                            autoconvert: true,
                            buffer_duration_hns: 0,
                        };
                        client
                            .initialize_client(&format, Direction::Capture, mode, None)
                            .map_err(|e| anyhow!("initialize loopback client: {e}"))?;
                        let event = client.set_get_eventhandle().map_err(|e| anyhow!("{e}"))?;
                        let capture = client.get_audiocaptureclient().map_err(|e| anyhow!("{e}"))?;
                        client.start_stream().map_err(|e| anyhow!("{e}"))?;
                        let _ = ready_tx.send(Ok(()));
                        info!("audio: capturing {target:?}");

                        let mut bytes: VecDeque<u8> = VecDeque::with_capacity(CHUNK_SAMPLES * 8);
                        let mut pending: Vec<i16> = Vec::with_capacity(CHUNK_SAMPLES * 4);
                        while !stop.load(Ordering::Relaxed) {
                            // Times out while the target is silent; just keep waiting.
                            if event.wait_for_event(200).is_err() {
                                continue;
                            }
                            let active = is_active();
                            loop {
                                let frames = capture.get_next_packet_size().map_err(|e| anyhow!("{e}"))?.unwrap_or(0);
                                if frames == 0 {
                                    break;
                                }
                                capture
                                    .read_from_device_to_deque(&mut bytes)
                                    .map_err(|e| anyhow!("{e}"))?;
                                if !active {
                                    bytes.clear();
                                }
                            }
                            if !active {
                                bytes.clear();
                                pending.clear();
                                continue;
                            }
                            let contiguous = bytes.make_contiguous();
                            let (chunks, _) = contiguous.as_chunks::<4>();
                            let sample_bytes = chunks.len() * 4;
                            for &b in chunks {
                                let s = f32::from_le_bytes(b).clamp(-1.0, 1.0);
                                pending.push((s * i16::MAX as f32) as i16);
                            }
                            bytes.drain(..sample_bytes);
                            let mut start = 0;
                            while pending.len() - start >= CHUNK_SAMPLES {
                                on_chunk(pending[start..start + CHUNK_SAMPLES].to_vec())?;
                                start += CHUNK_SAMPLES;
                            }
                            pending.drain(..start);
                        }
                        let _ = client.stop_stream();
                        Ok(())
                    })();
                    if let Err(e) = r {
                        on_error(&e);
                        warn!("audio capture stopped: {e:#}");
                        let _ = ready_tx.send(Err(e));
                    }
                })?
        };
        ready_rx.recv().context("audio thread exited")??;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
