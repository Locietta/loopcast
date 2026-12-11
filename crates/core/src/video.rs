//! Capture -> NV12 -> hardware H.264 on a dedicated thread.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use log::{info, warn};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

use crate::capture::{self, Capture};
use crate::convert::{Converter, fit_size};
use crate::encoder::{EncodedFrame, EncoderConfig, H264Encoder, hardware_h264_encoders};
use crate::gpu::Gpu;
use crate::sources::CaptureTarget;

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
                    let r = run(opts, sink, stop, stats, ready_tx);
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

fn run(
    opts: VideoOptions,
    mut sink: impl VideoSink,
    stop: Arc<AtomicBool>,
    stats: Arc<VideoStats>,
    ready: mpsc::Sender<Result<VideoInfo>>,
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
        let capture = Capture::start(&gpu, opts.target, opts.cursor, opts.fps)?;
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
    let _ = ready.send(Ok(VideoInfo {
        width,
        height,
        encoder: encoder.name.clone(),
        gpu: gpu.name.clone(),
    }));
    stats.bitrate_bps.store(encoder.bitrate() as u64, Ordering::Relaxed);

    let interval = Duration::from_secs_f64(1.0 / opts.fps as f64);
    let started = Instant::now();
    let unix_start_us = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as i64;
    let mut converter: Option<Converter> = None;
    let mut last: Option<ID3D11Texture2D> = None;
    let mut last_encode = Instant::now();
    let mut next_due = Instant::now();
    let mut want_key = true;
    let mut out: Vec<EncodedFrame> = Vec::new();

    while !stop.load(Ordering::Relaxed) {
        if capture.slot.is_closed() {
            bail!("capture target was closed");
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
        let now = Instant::now();
        if !ready_for_input || now < next_due {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }

        let texture = match capture.slot.take(Duration::from_millis(4)) {
            Some(frame) => {
                let tex_desc = {
                    let mut d = Default::default();
                    unsafe { frame.texture.GetDesc(&mut d) };
                    d
                };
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
            // Nothing changed on screen: repeat the last frame only when a
            // keyframe is wanted or to keep the stream alive once a second.
            None if want_key || last_encode.elapsed() > Duration::from_secs(1) => last.clone(),
            None => None,
        };
        let Some(texture) = texture else { continue };

        let t = (Instant::now() - started).as_nanos() as i64 / 100;
        encoder.encode(&texture, t, want_key, &mut out)?;
        want_key = false;
        last_encode = Instant::now();
        next_due += interval;
        if next_due < last_encode {
            next_due = last_encode;
        }
    }
    Ok(())
}
