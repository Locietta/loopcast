//! Capture -> NV12 -> hardware H.264 on a dedicated thread.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use log::{info, warn};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW};
use windows::core::w;

use crate::capture::{self, Capture};
use crate::convert::{BgraReadback, Converter, fit_bgra, fit_size};
use crate::encoder::{EncodedFrame, EncoderConfig, H264Encoder, hardware_h264_encoders};
use crate::gpu::Gpu;
use crate::sources::CaptureTarget;
use crate::view::FrameMailbox;

/// Screen-share presets. The legacy standalone publisher still uses its
/// three-variant root Profile until its UI is migrated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    P720_30,
    P720_60,
    P1080_30,
    P1080_60,
    Source,
}

impl Profile {
    pub const ALL: [Self; 5] = [
        Self::P720_30,
        Self::P720_60,
        Self::P1080_30,
        Self::P1080_60,
        Self::Source,
    ];

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.label() == s)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::P720_30 => "720p30",
            Self::P720_60 => "720p60",
            Self::P1080_30 => "1080p30",
            Self::P1080_60 => "1080p60",
            Self::Source => "source",
        }
    }

    /// Maximum width, maximum height, fps and video bitrate in bits per second.
    pub fn params(self) -> (u32, u32, u32, u32) {
        match self {
            Self::P720_30 => (1280, 720, 30, 3_000_000),
            Self::P720_60 => crate::Profile::P720_60.params(),
            Self::P1080_30 => crate::Profile::P1080_30.params(),
            Self::P1080_60 => crate::Profile::P1080_60.params(),
            Self::Source => (2560, 1440, 60, 14_000_000),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoOptions {
    pub target: CaptureTarget,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub max_bitrate_bps: u32,
    pub min_bitrate_bps: u32,
    pub cursor: bool,
    /// Index into [`hardware_h264_encoders`]; `None` picks the best one.
    pub encoder: Option<usize>,
}

/// Receives encoded access units on the encoder thread.
pub trait VideoSink: Send + 'static {
    fn frame(&mut self, frame: &EncodedFrame, timestamp_us: i64, width: u32, height: u32);
    /// Polled every loop iteration; return true to force an IDR.
    fn keyframe_requested(&mut self) -> bool {
        false
    }
    /// Polled every loop iteration; congestion-control target in bit/s.
    fn target_bitrate(&mut self) -> Option<u32> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub encoder: String,
    pub gpu: String,
}

#[derive(Default)]
pub struct VideoStats {
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    /// Encoder inputs reusing the previous texture (jitter or idle keepalive).
    pub repeated: AtomicU64,
    pub keyframes: AtomicU64,
    pub bitrate_bps: AtomicU64,
}

pub struct VideoPipeline {
    pub info: VideoInfo,
    pub stats: Arc<VideoStats>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl VideoPipeline {
    /// Starts capturing and encoding; returns once the encoder is running.
    pub fn start(opts: VideoOptions, sink: impl VideoSink) -> Result<Self> {
        Self::start_observed(opts, None, move |_| sink, |_| {})
    }

    pub(crate) fn start_observed<S: VideoSink>(
        opts: VideoOptions,
        preview: Option<FrameMailbox>,
        make_sink: impl FnOnce(&VideoInfo) -> S + Send + 'static,
        on_exit: impl FnOnce(&Result<()>) + Send + 'static,
    ) -> Result<Self> {
        anyhow::ensure!(opts.fps > 0 && opts.fps <= 240, "fps must be within 1..=240");
        anyhow::ensure!(opts.max_width >= 2 && opts.max_height >= 2, "invalid video dimensions");
        anyhow::ensure!(
            opts.max_bitrate_bps > 0 && opts.min_bitrate_bps <= opts.max_bitrate_bps,
            "invalid bitrate range"
        );
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(VideoStats::default());
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = {
            let stop = stop.clone();
            let stats = stats.clone();
            std::thread::Builder::new()
                .name("loopcast-video".into())
                .spawn(move || {
                    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
                    // Give the capture clock its media scheduling class even when the
                    // UI is in the background. MMCSS can be disabled by local policy.
                    let mmcss = unsafe { AvSetMmThreadCharacteristicsW(w!("Capture"), &mut 0) };
                    let r = run(opts, make_sink, stop, stats, ready_tx, preview);
                    if let Ok(handle) = mmcss {
                        let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
                    }
                    on_exit(&r);
                    unsafe { CoUninitialize() };
                    if let Err(e) = &r {
                        warn!("video pipeline stopped: {e:#}");
                    }
                    r
                })?
        };
        match ready_rx.recv() {
            Ok(Ok(info)) => Ok(Self {
                info,
                stats,
                stop,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(thread
                .join()
                .map_err(|_| anyhow!("video thread panicked"))?
                .err()
                .unwrap_or_else(|| anyhow!("video thread exited"))),
        }
    }

    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Stops the pipeline and returns the thread's result.
    pub fn stop(mut self) -> Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        self.thread
            .take()
            .map_or(Ok(()), |t| t.join().map_err(|_| anyhow!("video thread panicked"))?)
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run<S: VideoSink>(
    opts: VideoOptions,
    make_sink: impl FnOnce(&VideoInfo) -> S,
    stop: Arc<AtomicBool>,
    stats: Arc<VideoStats>,
    ready: mpsc::Sender<Result<VideoInfo>>,
    preview: Option<FrameMailbox>,
) -> Result<()> {
    let setup = || -> Result<(Gpu, Capture, H264Encoder)> {
        let mut encoders = hardware_h264_encoders()?;
        if encoders.is_empty() {
            bail!("no hardware H.264 encoder found (Media Foundation)");
        }
        let idx = opts.encoder.unwrap_or(0).min(encoders.len() - 1);
        let enc_info = encoders.swap_remove(idx);
        let gpu = Gpu::new(enc_info.adapter_luid).context("creating D3D11 device")?;
        let src = capture::target_size(opts.target)?;
        let (w, h) = fit_size(src, (opts.max_width, opts.max_height));
        let encoder = H264Encoder::new(
            &enc_info,
            &gpu,
            EncoderConfig {
                width: w,
                height: h,
                fps: opts.fps,
                bitrate_bps: opts.max_bitrate_bps,
            },
        )?;
        let capture = Capture::start(&gpu, opts.target, opts.cursor, 0)?;
        Ok((gpu, capture, encoder))
    };
    let (gpu, capture, mut encoder) = match setup() {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("{e:#}");
            let _ = ready.send(Err(e));
            bail!(msg);
        }
    };
    let (width, height) = (encoder.config.width, encoder.config.height);
    info!(
        "video: {}x{}@{} on {} via {}",
        width, height, opts.fps, gpu.name, encoder.name
    );
    let info = VideoInfo {
        width,
        height,
        encoder: encoder.name.clone(),
        gpu: gpu.name.clone(),
    };
    let mut sink = make_sink(&info);
    let _ = ready.send(Ok(info));
    stats.bitrate_bps.store(encoder.bitrate() as u64, Ordering::Relaxed);

    let interval = Duration::from_secs_f64(1.0 / opts.fps as f64);
    let started = Instant::now();
    let unix_start_us = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as i64;
    let mut converter: Option<Converter> = None;
    let mut last: Option<ID3D11Texture2D> = None;
    let mut last_encode = Instant::now();
    let mut next_due = started;
    let mut last_change = started;
    let mut check_target = started;
    let mut next_preview = started;
    let mut readback: Option<BgraReadback> = None;
    let mut want_key = true;
    let mut out: Vec<EncodedFrame> = Vec::new();

    while !stop.load(Ordering::Relaxed) {
        // Some WGC targets stop producing frames without raising Closed.
        // A minimized window still has a valid HWND and can resume normally.
        if Instant::now() >= check_target {
            if !opts.target.exists() {
                return Err(capture::SourceClosed.into());
            }
            check_target = Instant::now() + Duration::from_millis(500);
        }
        if capture.slot.is_closed() {
            capture.slot.check_error()?;
            return Err(capture::SourceClosed.into());
        }
        let ready_for_input = encoder.poll(&mut out)?;
        for f in out.drain(..) {
            stats.frames.fetch_add(1, Ordering::Relaxed);
            stats.bytes.fetch_add(f.data.len() as u64, Ordering::Relaxed);
            if f.keyframe {
                stats.keyframes.fetch_add(1, Ordering::Relaxed);
            }
            sink.frame(&f, unix_start_us + f.time_100ns / 10, width, height);
        }
        if sink.keyframe_requested() {
            want_key = true;
        }
        if let Some(target) = sink.target_bitrate() {
            encoder.set_bitrate(target.clamp(opts.min_bitrate_bps, opts.max_bitrate_bps));
            stats.bitrate_bps.store(encoder.bitrate() as u64, Ordering::Relaxed);
        }
        if let (Some(mailbox), Some(reader)) = (&preview, &mut readback)
            && let Some(frame) = reader.finish(false)?
        {
            mailbox.push(frame);
        }
        let now = Instant::now();
        if !ready_for_input || now < next_due {
            let delay = if ready_for_input {
                next_due - now
            } else {
                Duration::from_millis(1)
            };
            std::thread::sleep(delay.min(Duration::from_millis(4)));
            continue;
        }

        // Sample the single latest-frame slot on a fixed clock. A WGC callback
        // arriving just after this tick must not delay subsequent deadlines.
        let missed = now.duration_since(next_due).as_nanos() / interval.as_nanos();
        let frame_time = next_due + interval * missed.min(u32::MAX as u128) as u32;
        next_due = frame_time + interval;
        let texture = match capture.slot.take_latest() {
            Some(frame) => {
                let tex_desc = {
                    let mut d = Default::default();
                    unsafe { frame.texture.GetDesc(&mut d) };
                    d
                };
                last_change = frame.arrived;
                if preview.is_some() && now >= next_preview {
                    let reader = match &mut readback {
                        Some(reader) => reader,
                        None => readback.insert(BgraReadback::new(
                            &gpu,
                            (tex_desc.Width, tex_desc.Height),
                            fit_bgra((width, height), (640, u32::MAX)),
                        )?),
                    };
                    reader.submit(&frame, unix_start_us + (frame_time - started).as_micros() as i64)?;
                    next_preview = now + Duration::from_millis(200);
                }
                let conv = match &mut converter {
                    Some(c) => c,
                    None => converter.insert(Converter::new(
                        &gpu,
                        (tex_desc.Width, tex_desc.Height),
                        (width, height),
                        4,
                    )?),
                };
                let nv12 = conv.convert(&frame.texture, (frame.content_width, frame.content_height))?;
                last = Some(nv12.clone());
                Some(nv12)
            }
            // Cover short compositor jitter during motion. Once the desktop is
            // idle, send only requested IDRs and a one-second keepalive.
            None if want_key
                || now.duration_since(last_change) < interval * 3
                || last_encode.elapsed() >= Duration::from_secs(1) =>
            {
                if last.is_some() {
                    stats.repeated.fetch_add(1, Ordering::Relaxed);
                }
                last.clone()
            }
            None => None,
        };
        let Some(texture) = texture else { continue };

        // Timestamp the scheduled sample, before any variable GPU readback or
        // encode latency. This keeps the advertised RTP cadence stable.
        let t = (frame_time - started).as_nanos() as i64 / 100;
        encoder.encode(&texture, t, want_key, &mut out)?;
        want_key = false;
        last_encode = Instant::now();
    }
    Ok(())
}
