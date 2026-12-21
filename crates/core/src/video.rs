//! Capture -> NV12 -> hardware H.264 on a dedicated thread.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use log::{info, warn};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

mod ladder;

use self::ladder::QualityLadder;
use crate::capture::{self, Capture};
use crate::convert::{BgraReadback, Converter, DirectSwapChain, PresentOptions, device_lost, fit_bgra, fit_size};
use crate::encoder::{
    EncodedFrame, EncoderConfig, EncoderInfo, HardwareEncoder, VideoCodec, cached_hardware_encode_codecs_for_gpu,
    encoder_candidates, encoder_priority_for_adapter, hardware_encoders, scale_bitrate_for_codec,
};
use crate::gpu::Gpu;
use crate::sources::CaptureTarget;
use crate::view::FrameMailbox;

/// Lock-free downscale hint for local share previews (`width << 32 | height`;
/// `0` = full encoded resolution).
#[derive(Clone, Default)]
pub struct PreviewControl(Arc<AtomicU64>);

impl PreviewControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_max_size(&self, max: Option<(u32, u32)>) {
        let packed = max.map_or(0, |(w, h)| (u64::from(w.max(2)) << 32) | u64::from(h.max(2)));
        self.0.store(packed, Ordering::Relaxed);
    }

    pub fn max_size(&self) -> Option<(u32, u32)> {
        let packed = self.0.load(Ordering::Relaxed);
        if packed == 0 {
            None
        } else {
            Some(((packed >> 32) as u32, packed as u32))
        }
    }
}

fn round_up_64(v: u32) -> u32 {
    v.saturating_add(63) & !63
}

fn preview_target_size(encoded: (u32, u32), max_size: Option<(u32, u32)>) -> (u32, u32) {
    match max_size {
        None => encoded,
        Some((mw, mh)) => {
            let bounds = (round_up_64(mw.max(2)), round_up_64(mh.max(2)));
            fit_bgra(encoded, bounds)
        }
    }
}

fn preview_interval(max_size: Option<(u32, u32)>, idle: bool) -> Duration {
    if max_size.is_none() && !idle {
        Duration::from_millis(100)
    } else {
        Duration::from_millis(200)
    }
}

/// Hardware MFTs must be rebuilt when resolution changes or when the target FPS
/// exceeds the configured `MF_MT_FRAME_RATE` (e.g. climbing from 30 back to 60
/// after an earlier resolution downgrade rebuilt the encoder at 30 fps).
fn needs_encoder_rebuild(current: EncoderConfig, next_w: u32, next_h: u32, next_fps: u32) -> bool {
    next_w != current.width || next_h != current.height || next_fps > current.fps
}

/// Screen-share presets (the app's `presets.rs` mirrors these; a test checks it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    P720_30,
    P720_60,
    P1080_30,
    P1080_60,
    P1440_30,
    P1440_60,
    Source30,
    Source60,
}

impl Profile {
    pub const ALL: [Self; 8] = [
        Self::P720_30,
        Self::P720_60,
        Self::P1080_30,
        Self::P1080_60,
        Self::P1440_30,
        Self::P1440_60,
        Self::Source30,
        Self::Source60,
    ];

    pub fn parse(s: &str) -> Option<Self> {
        if s == "source" {
            return Some(Self::Source60);
        }
        Self::ALL.into_iter().find(|p| p.label() == s)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::P720_30 => "720p30",
            Self::P720_60 => "720p60",
            Self::P1080_30 => "1080p30",
            Self::P1080_60 => "1080p60",
            Self::P1440_30 => "1440p30",
            Self::P1440_60 => "1440p60",
            Self::Source30 => "source30",
            Self::Source60 => "source60",
        }
    }

    /// Maximum width, maximum height, fps and video bitrate in bits per second.
    pub fn params(self) -> (u32, u32, u32, u32) {
        match self {
            Self::P720_30 => (1280, 720, 30, 3_000_000),
            Self::P720_60 => (1280, 720, 60, 6_000_000),
            Self::P1080_30 => (1920, 1080, 30, 6_000_000),
            Self::P1080_60 => (1920, 1080, 60, 8_000_000),
            Self::P1440_30 => (2560, 1440, 30, 9_000_000),
            Self::P1440_60 => (2560, 1440, 60, 14_000_000),
            Self::Source30 => (4096, 4096, 30, 14_000_000),
            Self::Source60 => (4096, 4096, 60, 20_000_000),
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
    /// Preferred DXGI hardware adapter key (see [`crate::gpu::adapter_key`]);
    /// `None` selects automatically.
    pub gpu: Option<String>,
}

/// Receives encoded access units on the encoder thread.
pub trait VideoSink: Send + 'static {
    fn frame(&mut self, frame: &EncodedFrame, timestamp_us: i64, width: u32, height: u32);
    /// Optional monotonic epoch shared with the screen-audio sender.
    fn session_epoch(&self) -> Option<Instant> {
        None
    }
    /// Codec-tagged frame delivery (defaults to [`Self::frame`]).
    fn frame_codec(&mut self, frame: &EncodedFrame, timestamp_us: i64, width: u32, height: u32, _codec: VideoCodec) {
        self.frame(frame, timestamp_us, width, height);
    }
    /// Owned codec-tagged frame delivery so zero-copy transports can take ownership
    /// of `frame.data` without cloning. Defaults to [`Self::frame_codec`].
    fn frame_owned(&mut self, frame: EncodedFrame, timestamp_us: i64, width: u32, height: u32, codec: VideoCodec) {
        self.frame_codec(&frame, timestamp_us, width, height, codec);
    }
    /// Polled every loop iteration; return true to force an IDR.
    fn keyframe_requested(&mut self) -> bool {
        false
    }
    /// No subscribers. Keep the preview and last texture, skip encoding.
    fn idle(&self) -> bool {
        false
    }
    /// Polled every loop iteration; congestion-control target in bit/s.
    fn target_bitrate(&mut self) -> Option<u32> {
        None
    }
    /// Polled every loop iteration; return `Some(codec)` to switch hardware
    /// encoder codecs dynamically (e.g. when a viewer joins/leaves).
    fn desired_codec(&mut self) -> Option<VideoCodec> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub encoder: String,
    pub gpu: String,
    /// Video codecs actually supported on the selected capture/encode GPU.
    pub supported_codecs: Vec<VideoCodec>,
}

#[derive(Default)]
pub struct VideoStats {
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    /// Encoder inputs reusing the previous texture (jitter or idle keepalive).
    pub repeated: AtomicU64,
    pub keyframes: AtomicU64,
    pub last_keyframe_bytes: AtomicU64,
    pub bitrate_bps: AtomicU64,
    pub target_bps: AtomicU64,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub target_fps: AtomicU32,
    /// Active [`VideoCodec`] discriminator (`1=H264, 2=Hevc, 3=Av1`).
    pub codec: AtomicU32,
    /// True while [`QualityLadder`] has stepped down below the starting tier.
    pub degraded: AtomicBool,
}

struct QualityChange {
    profile: Profile,
    max_bitrate_bps: u32,
}

impl QualityChange {
    fn ladder(&self, source: (u32, u32), codec: VideoCodec) -> QualityLadder {
        let (w, h, fps, _) = self.profile.params();
        QualityLadder::new_for_codec(
            fit_size(source, (w, h)),
            fps,
            scale_bitrate_for_codec(self.max_bitrate_bps, codec),
            codec,
        )
    }
}

pub struct VideoPipeline {
    quality: mpsc::Sender<QualityChange>,
    pub info: VideoInfo,
    pub stats: Arc<VideoStats>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl VideoPipeline {
    /// Update the active encoder in place, preserving the capture session and sink.
    pub fn set_quality(&self, profile: Profile, max_bitrate_bps: u32) {
        let _ = self.quality.send(QualityChange {
            profile,
            max_bitrate_bps: max_bitrate_bps.clamp(500_000, 50_000_000),
        });
    }

    /// Starts capturing and encoding; returns once the encoder is running.
    pub fn start(opts: VideoOptions, sink: impl VideoSink) -> Result<Self> {
        Self::start_observed(opts, None, PreviewControl::default(), move |_| sink, |_| {})
    }

    pub(crate) fn start_observed<S: VideoSink>(
        opts: VideoOptions,
        preview: Option<FrameMailbox>,
        preview_control: PreviewControl,
        make_sink: impl FnOnce(&VideoInfo) -> S + Send + 'static,
        on_exit: impl FnOnce(&Result<()>) + Send + 'static,
    ) -> Result<Self> {
        Self::start_observed_codec(opts, VideoCodec::H264, preview, preview_control, make_sink, on_exit)
    }

    pub(crate) fn start_observed_codec<S: VideoSink>(
        opts: VideoOptions,
        initial_codec: VideoCodec,
        preview: Option<FrameMailbox>,
        preview_control: PreviewControl,
        make_sink: impl FnOnce(&VideoInfo) -> S + Send + 'static,
        on_exit: impl FnOnce(&Result<()>) + Send + 'static,
    ) -> Result<Self> {
        anyhow::ensure!(opts.fps > 0 && opts.fps <= 240, "fps must be within 1..=240");
        anyhow::ensure!(opts.max_width >= 2 && opts.max_height >= 2, "invalid video dimensions");
        anyhow::ensure!(
            opts.max_bitrate_bps > 0 && opts.min_bitrate_bps <= opts.max_bitrate_bps,
            "invalid bitrate range"
        );
        if let Some(mailbox) = &preview {
            mailbox.enable_gpu_capable();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(VideoStats::default());
        let (quality, changes) = mpsc::channel();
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
                    let _mmcss = crate::timer::MmcssGuard::capture();
                    let r = run(
                        opts,
                        initial_codec,
                        make_sink,
                        stop,
                        stats,
                        changes,
                        ready_tx,
                        preview,
                        preview_control,
                    );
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
                quality,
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

/// Wall-clock ceiling between keyframes even when a static desktop produces
/// only ~1 frame/sec (avoids waiting 240 frames / ~288 s for a frame-count GOP).
const MAX_GOP_INTERVAL: Duration = Duration::from_secs(4);

// The MFT and transport both queue frames. Coalesce requests while a forced
// frame is outstanding, and keep one pending request across the cooldown.
#[derive(Default)]
struct KeyframeGate {
    pending: bool,
    last_forced: Option<Instant>,
    in_flight: Option<i64>,
    misses: u8,
}

impl KeyframeGate {
    fn request(&mut self, _now: Instant) {
        self.pending |= self.in_flight.is_none();
    }

    fn due(&self, now: Instant, cooldown: Duration) -> bool {
        if self.in_flight.is_some() {
            return self
                .last_forced
                .is_some_and(|t| now.duration_since(t) >= Duration::from_millis(1500));
        }
        self.pending && self.last_forced.is_none_or(|t| now.duration_since(t) >= cooldown)
    }

    fn submitted(&mut self, now: Instant, pts: i64) {
        if self.in_flight.is_some() {
            self.misses = self.misses.saturating_add(1);
        }
        self.pending = false;
        self.last_forced = Some(now);
        self.in_flight = Some(pts);
    }

    fn acknowledge(&mut self, pts: i64) {
        if self.in_flight.is_some_and(|forced| pts >= forced) {
            self.in_flight = None;
            self.misses = 0;
        }
    }

    fn needs_encoder_reset(&self) -> bool {
        self.misses >= 2
    }
}

fn advance_frame_deadline(now: Instant, next_due: Instant, interval: Duration) -> Instant {
    // Preserve frame phase during steady active capture (avoiding +1-2 ms drift
    // per frame), while re-anchoring to `now` after idle/static gaps so waking
    // up never triggers a catch-up burst.
    if now >= next_due && now.saturating_duration_since(next_due) < interval {
        next_due + interval
    } else {
        now + interval
    }
}

fn submission_interval(fps: u32, target: u32, minimum: u32) -> Duration {
    // SetRates is forwarded only inside passthrough Encode. A single probe
    // per second lets the encoder discover a new allocation after a pause.
    let fps = if target == 0 {
        1
    } else if target < minimum {
        ((fps as u64 * target as u64) / minimum as u64).max(1) as u32
    } else {
        fps
    };
    Duration::from_secs_f64(1.0 / f64::from(fps))
}

#[derive(Default)]
struct CodecBackoff(std::collections::HashMap<VideoCodec, (Instant, Duration)>);

impl CodecBackoff {
    fn ready(&self, codec: VideoCodec, now: Instant) -> bool {
        self.0.get(&codec).is_none_or(|(until, _)| now >= *until)
    }
    fn failed(&mut self, codec: VideoCodec, now: Instant) {
        let delay = self.0.get(&codec).map_or(Duration::from_secs(5), |(_, prev)| {
            (*prev * 2).min(Duration::from_secs(60))
        });
        self.0.insert(codec, (now + delay, delay));
    }
}

fn codec_probe_order(initial_codec: VideoCodec) -> Vec<VideoCodec> {
    let mut order = Vec::with_capacity(VideoCodec::PREFERRED_ORDER.len());
    order.push(initial_codec);
    for codec in VideoCodec::PREFERRED_ORDER {
        if !order.contains(&codec) {
            order.push(codec);
        }
    }
    order
}

fn candidate_encoders(codec: VideoCodec, preferred_index: Option<usize>) -> Result<Vec<EncoderInfo>> {
    if let Some(idx) = preferred_index
        && codec == VideoCodec::H264
    {
        let mut list = hardware_encoders(codec)?;
        if !list.is_empty() {
            return Ok(vec![list.swap_remove(idx.min(list.len() - 1))]);
        }
    }
    let mut encoders = encoder_candidates(codec)?;
    if codec != VideoCodec::H264 {
        encoders.extend(encoder_candidates(VideoCodec::H264)?);
    }
    if encoders.is_empty() {
        bail!("no hardware {} encoder found", codec.name());
    }
    Ok(encoders)
}

fn encoder_matches_gpu(e: &EncoderInfo, gpu: &Gpu) -> bool {
    e.adapter_luid == Some(gpu.luid)
        || (e.adapter_luid.is_none() && crate::gpu::vendor_id_from_name(&e.name) == Some(gpu.vendor_id))
}

fn supported_codecs_for_gpu(gpu: &Gpu, active_codec: VideoCodec) -> Vec<VideoCodec> {
    if let Some(probed) = cached_hardware_encode_codecs_for_gpu(gpu.luid) {
        return VideoCodec::PREFERRED_ORDER
            .into_iter()
            .filter(|&codec| codec == active_codec || probed.contains(&codec))
            .collect();
    }
    VideoCodec::PREFERRED_ORDER
        .into_iter()
        .filter(|&codec| {
            codec == active_codec
                || encoder_candidates(codec).is_ok_and(|list| list.iter().any(|e| encoder_matches_gpu(e, gpu)))
        })
        .collect()
}

fn pick_encoder_for_gpu(codec: VideoCodec, gpu: &Gpu, preferred_index: Option<usize>) -> Result<EncoderInfo> {
    let mut encoders = encoder_candidates(codec)?;
    if encoders.is_empty() {
        bail!("no hardware {} encoder found", codec.name());
    }
    // Prefer an MFT matching the active D3D11 device's LUID or vendor ID so
    // mid-stream codec switches never cross iGPU/dGPU boundaries.
    if let Some(pos) = encoders.iter().position(|e| e.adapter_luid == Some(gpu.luid)) {
        return Ok(encoders.swap_remove(pos));
    }
    if let Some(pos) = encoders
        .iter()
        .position(|e| e.adapter_luid.is_none() && crate::gpu::vendor_id_from_name(&e.name) == Some(gpu.vendor_id))
    {
        return Ok(encoders.swap_remove(pos));
    }
    if let Some(idx) = preferred_index {
        let idx = idx.min(encoders.len() - 1);
        return Ok(encoders.swap_remove(idx));
    }
    if let Some(pos) = encoders
        .iter()
        .position(|e| encoder_priority_for_adapter(e.adapter_luid, &e.name, gpu.luid, gpu.vendor_id).is_some())
    {
        return Ok(encoders.swap_remove(pos));
    }
    bail!("no compatible {} encoder on GPU '{}'", codec.name(), gpu.name)
}

#[allow(clippy::too_many_arguments)]
fn run<S: VideoSink>(
    opts: VideoOptions,
    initial_codec: VideoCodec,
    make_sink: impl FnOnce(&VideoInfo) -> S,
    stop: Arc<AtomicBool>,
    stats: Arc<VideoStats>,
    changes: mpsc::Receiver<QualityChange>,
    ready: mpsc::Sender<Result<VideoInfo>>,
    preview: Option<FrameMailbox>,
    preview_control: PreviewControl,
) -> Result<()> {
    let setup = || -> Result<(EncoderInfo, Gpu, Capture, HardwareEncoder)> {
        let src = capture::target_size(opts.target)?;
        let (w, h) = fit_size(src, (opts.max_width, opts.max_height));
        let mut last_err = None;

        // Pass 1: if the user explicitly selected a GPU, prioritize it across all
        // codecs it supports before falling back to automatic GPU selection.
        if opts.encoder.is_none()
            && let Some(pref) = crate::gpu::resolve_preferred_adapter(opts.gpu.as_deref())
        {
            match Gpu::new(Some(pref.luid)) {
                Ok(gpu) => {
                    for codec in codec_probe_order(initial_codec) {
                        let Ok(list) = encoder_candidates(codec) else { continue };
                        let mut matching: Vec<_> = list
                            .into_iter()
                            .filter_map(|e| {
                                let prio =
                                    encoder_priority_for_adapter(e.adapter_luid, &e.name, gpu.luid, gpu.vendor_id)?;
                                Some((prio, e))
                            })
                            .collect();
                        matching.sort_by_key(|(prio, _)| *prio);
                        for (_, enc_info) in matching {
                            let enc_cfg = EncoderConfig {
                                width: w,
                                height: h,
                                fps: opts.fps,
                                bitrate_bps: scale_bitrate_for_codec(opts.max_bitrate_bps, enc_info.codec),
                            };
                            match HardwareEncoder::new(&enc_info, &gpu, enc_cfg) {
                                Ok(encoder) => match Capture::start(&gpu, opts.target, opts.cursor, opts.fps) {
                                    Ok(capture) => {
                                        info!(
                                            "video: matched encoder '{}' to selected GPU '{}' (luid={:#x})",
                                            enc_info.name, gpu.name, gpu.luid
                                        );
                                        return Ok((enc_info, gpu, capture, encoder));
                                    }
                                    Err(e) => {
                                        warn!(
                                            "video: capture init failed on selected GPU '{}' for '{}': {e:#}",
                                            gpu.name, enc_info.name
                                        );
                                        drop(encoder);
                                        last_err = Some(e);
                                    }
                                },
                                Err(e) => {
                                    warn!(
                                        "video: encoder '{}' rejected selected GPU '{}' (luid={:#x}): {e:#}",
                                        enc_info.name, gpu.name, gpu.luid
                                    );
                                    last_err = Some(e);
                                }
                            }
                        }
                    }
                    warn!(
                        "video: selected GPU '{}' (luid={:#x}) could not encode or capture; falling back to automatic selection",
                        pref.name, pref.luid
                    );
                }
                Err(e) => {
                    warn!(
                        "video: failed to open selected GPU '{}' (luid={:#x}): {e:#}; falling back to automatic selection",
                        pref.name, pref.luid
                    );
                    last_err = Some(e.context("creating D3D11 device for selected GPU"));
                }
            }
        }

        // Pass 2: automatic encoder/GPU pairing.
        let encoders = candidate_encoders(initial_codec, opts.encoder)?;
        for enc_info in encoders {
            let enc_cfg = EncoderConfig {
                width: w,
                height: h,
                fps: opts.fps,
                bitrate_bps: scale_bitrate_for_codec(opts.max_bitrate_bps, enc_info.codec),
            };
            let candidates = crate::gpu::candidate_adapter_luids(enc_info.adapter_luid, &enc_info.name);
            for luid in candidates {
                let gpu = match Gpu::new(luid) {
                    Ok(g) => g,
                    Err(e) => {
                        warn!("video: D3D11 device init failed for luid={luid:?}: {e:#}");
                        last_err = Some(e.context("creating D3D11 device"));
                        continue;
                    }
                };
                match HardwareEncoder::new(&enc_info, &gpu, enc_cfg) {
                    Ok(encoder) => match Capture::start(&gpu, opts.target, opts.cursor, opts.fps) {
                        Ok(capture) => {
                            info!(
                                "video: matched encoder '{}' to GPU '{}' (luid={:#x})",
                                enc_info.name, gpu.name, gpu.luid
                            );
                            return Ok((enc_info, gpu, capture, encoder));
                        }
                        Err(e) => {
                            warn!(
                                "video: capture init failed on GPU '{}' for '{}': {e:#}",
                                gpu.name, enc_info.name
                            );
                            drop(encoder);
                            last_err = Some(e);
                        }
                    },
                    Err(e) => {
                        warn!(
                            "video: encoder '{}' rejected GPU '{}' (luid={:#x}): {e:#}",
                            enc_info.name, gpu.name, gpu.luid
                        );
                        last_err = Some(e);
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("no compatible hardware encoder/GPU pair found")))
    };
    let (mut enc_info, gpu, capture, encoder) = match setup() {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("{e:#}");
            let _ = ready.send(Err(e));
            bail!(msg);
        }
    };
    let mut active_codec = encoder.codec_kind;
    let base_size = (encoder.config.width, encoder.config.height);
    let (mut width, mut height) = base_size;
    let mut active_fps = opts.fps;
    let mut effective_max_bps = scale_bitrate_for_codec(opts.max_bitrate_bps, active_codec);
    let mut effective_min_bps = scale_bitrate_for_codec(opts.min_bitrate_bps, active_codec);
    info!(
        "video: {}x{}@{} on {} via {} (budget {} kbps)",
        width,
        height,
        active_fps,
        gpu.name,
        encoder.name,
        effective_max_bps / 1000
    );
    let supported_codecs = supported_codecs_for_gpu(&gpu, active_codec);
    let info = VideoInfo {
        width,
        height,
        fps: active_fps,
        encoder: encoder.name.clone(),
        gpu: gpu.name.clone(),
        supported_codecs,
    };
    stats.width.store(width, Ordering::Relaxed);
    stats.height.store(height, Ordering::Relaxed);
    stats.target_fps.store(active_fps, Ordering::Relaxed);
    stats.codec.store(active_codec as u32, Ordering::Relaxed);
    stats.degraded.store(false, Ordering::Relaxed);
    stats.bitrate_bps.store(encoder.bitrate() as u64, Ordering::Relaxed);

    let mut max_bitrate_bps = opts.max_bitrate_bps;
    let mut network_limit = u32::MAX;
    let mut target_bps = effective_max_bps;
    stats.target_bps.store(u64::from(target_bps), Ordering::Relaxed);
    let mut sink = make_sink(&info);
    let _ = ready.send(Ok(info));

    let mut encoder = Some(encoder);
    let mut ladder = QualityLadder::new_for_codec(base_size, opts.fps, effective_max_bps, active_codec);
    let mut interval = submission_interval(active_fps, target_bps, effective_min_bps);
    let started = Instant::now();
    let start_us = match sink.session_epoch() {
        Some(epoch) => started.saturating_duration_since(epoch),
        None => SystemTime::now().duration_since(UNIX_EPOCH)?,
    }
    .as_micros() as i64;
    let mut converter: Option<Converter> = None;
    let mut last: Option<ID3D11Texture2D> = None;
    // Retain the WGC frame lease as well as the texture. This prevents pool
    // reuse while a static window is re-converted after a tier change.
    let mut raw: Option<capture::Frame> = None;
    let mut backoff = CodecBackoff::default();
    let mut presenter: Option<DirectSwapChain> = None;
    let mut preview_binding = None;
    let mut failed_binding = None;
    let mut idle = false;
    let mut last_capture_fps = opts.fps;
    let mut timer_guard: Option<crate::timer::HighResTimerGuard> = None;
    let mut last_encode = started;
    let mut last_keyframe_at = started;
    let mut next_due = started;
    let mut check_target = started;
    let mut next_preview = started;
    let mut preview_dirty = false;
    let mut last_preview_size: Option<(u32, u32)> = None;
    let mut readback: Option<BgraReadback> = None;
    let mut keyframes = KeyframeGate {
        pending: true,
        ..Default::default()
    };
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
        let ready_for_input = encoder.as_mut().unwrap().poll(&mut out)?;
        for f in out.drain(..) {
            stats.frames.fetch_add(1, Ordering::Relaxed);
            stats.bytes.fetch_add(f.data.len() as u64, Ordering::Relaxed);
            let time_100ns = f.time_100ns;
            if f.keyframe {
                stats.last_keyframe_bytes.store(f.data.len() as u64, Ordering::Relaxed);
                keyframes.acknowledge(time_100ns);
                last_keyframe_at = Instant::now();
                stats.keyframes.fetch_add(1, Ordering::Relaxed);
            }
            sink.frame_owned(f, start_us + time_100ns / 10, width, height, active_codec);
        }
        let now = Instant::now();
        if let Some(next_codec) = sink.desired_codec()
            && next_codec != active_codec
            && backoff.ready(next_codec, now)
        {
            let next_max_bps = scale_bitrate_for_codec(max_bitrate_bps, next_codec);
            let next_min_bps = scale_bitrate_for_codec(opts.min_bitrate_bps, next_codec);
            let next_bitrate = network_limit.min(next_max_bps).max(next_min_bps).max(1);
            let new_cfg = EncoderConfig {
                width,
                height,
                fps: active_fps,
                bitrate_bps: next_bitrate,
            };
            // Keep the working encoder alive until the replacement is ready.
            match pick_encoder_for_gpu(next_codec, &gpu, opts.encoder).and_then(|next_info| {
                let next = HardwareEncoder::new(&next_info, &gpu, new_cfg)?;
                Ok((next_info, next))
            }) {
                Ok((next_info, new_enc)) => {
                    backoff.0.remove(&next_codec);
                    next_due = now;
                    info!(
                        "video: switched codec {} -> {} ({}x{}@{}, {} kbps)",
                        active_codec.name(),
                        new_enc.codec_kind.name(),
                        width,
                        height,
                        active_fps,
                        next_bitrate / 1000
                    );
                    active_codec = new_enc.codec_kind;
                    enc_info = next_info;
                    effective_max_bps = next_max_bps;
                    effective_min_bps = next_min_bps;
                    target_bps = network_limit.min(effective_max_bps);
                    ladder.switch_codec(effective_max_bps, active_codec);
                    interval = submission_interval(active_fps, target_bps, effective_min_bps);
                    stats.codec.store(active_codec as u32, Ordering::Relaxed);
                    stats.target_bps.store(u64::from(target_bps), Ordering::Relaxed);
                    stats.bitrate_bps.store(new_enc.bitrate() as u64, Ordering::Relaxed);
                    encoder = Some(new_enc);
                    keyframes = KeyframeGate {
                        pending: true,
                        ..Default::default()
                    };
                    continue;
                }
                Err(e) => {
                    warn!(
                        "video: codec switch to {} failed ({e:#}); keeping {}",
                        next_codec.name(),
                        active_codec.name()
                    );
                    backoff.failed(next_codec, Instant::now());
                }
            }
        }
        if let Some(target) = sink.target_bitrate() {
            network_limit = target;
            let resumed = target_bps == 0 && target > 0;
            target_bps = target.min(effective_max_bps);
            stats.target_bps.store(u64::from(target_bps), Ordering::Relaxed);
            interval = submission_interval(active_fps, target_bps, effective_min_bps);
            next_due = next_due.min(now + interval);
            let enc = encoder.as_mut().unwrap();
            enc.set_bitrate(target_bps.max(effective_min_bps).max(1));
            stats.bitrate_bps.store(enc.bitrate() as u64, Ordering::Relaxed);
            if resumed {
                keyframes.request(now);
                next_due = now;
            }
        }
        if idle != sink.idle() {
            idle = !idle;
            next_due = now;
            if !idle {
                // A paused monitor preview can contain the private source picker.
                // Never reuse its last texture for the first resumed keyframe.
                if matches!(opts.target, crate::sources::CaptureTarget::Monitor(_)) {
                    raw = None;
                    last = None;
                    drop(capture.slot.take_latest());
                }
                keyframes = KeyframeGate {
                    pending: true,
                    ..Default::default()
                };
            }
        }
        let prev_tier = ladder.current_index();
        // Coalesce rapid UI edits. Commit the new ceiling only after the encoder
        // accepts it, keeping the previous ladder available for recovery.
        let change = changes.try_iter().last().map(|change| {
            let size = capture.size();
            let source = if size.0 >= 2 && size.1 >= 2 { size } else { base_size };
            let next = change.ladder(source, active_codec);
            (change, next)
        });
        let transition = match &change {
            Some((_, next)) => Some(next.current()),
            None => ladder.evaluate(now, target_bps, idle),
        };
        if let Some(tier) = transition {
            let next_limit = change.as_ref().map_or(effective_max_bps, |(change, _)| {
                scale_bitrate_for_codec(change.max_bitrate_bps, active_codec)
            });
            let next_target = network_limit.min(next_limit);
            let current_cfg = encoder.as_ref().unwrap().config;
            if needs_encoder_rebuild(current_cfg, tier.width, tier.height, tier.fps) {
                let res_changed = tier.width != width || tier.height != height;
                let old = encoder.take().unwrap();
                let prev_cfg = old.config;
                let prev_bitrate = old.bitrate();
                let next_bitrate = next_target.max(effective_min_bps).max(1);
                // Drop the old encoder first to stay within NVENC concurrent session limits.
                drop(old);
                out.clear();
                if res_changed {
                    converter = None;
                    last = None;
                    readback = None;
                    last_preview_size = None;
                }

                let new_cfg = EncoderConfig {
                    width: tier.width,
                    height: tier.height,
                    fps: tier.fps,
                    bitrate_bps: next_bitrate,
                };
                match HardwareEncoder::new(&enc_info, &gpu, new_cfg) {
                    Ok(new_enc) => {
                        info!(
                            "video: quality tier {}x{}@{} -> {}x{}@{} ({} kbps)",
                            width,
                            height,
                            active_fps,
                            tier.width,
                            tier.height,
                            tier.fps,
                            next_bitrate / 1000
                        );
                        width = tier.width;
                        height = tier.height;
                        stats.width.store(width, Ordering::Relaxed);
                        stats.height.store(height, Ordering::Relaxed);
                        encoder = Some(new_enc);
                        next_due = now;
                        keyframes = KeyframeGate {
                            pending: true,
                            ..Default::default()
                        };
                    }
                    Err(e) => {
                        warn!(
                            "video: recreating encoder at {}x{}@{} failed ({e:#}); restoring {}x{}@{}",
                            tier.width, tier.height, tier.fps, prev_cfg.width, prev_cfg.height, prev_cfg.fps
                        );
                        let restore_cfg = EncoderConfig {
                            bitrate_bps: prev_bitrate,
                            ..prev_cfg
                        };
                        match HardwareEncoder::new(&enc_info, &gpu, restore_cfg) {
                            Ok(restored) => {
                                stats.bitrate_bps.store(restored.bitrate() as u64, Ordering::Relaxed);
                                encoder = Some(restored);
                                if change.is_none() {
                                    ladder.revert(prev_tier);
                                }
                                next_due = now;
                                keyframes = KeyframeGate {
                                    pending: true,
                                    ..Default::default()
                                };
                                continue;
                            }
                            Err(restore_err) => {
                                return Err(e.context(format!(
                                    "recreating encoder at {}x{}@{} (restore {}x{}@{} failed: {restore_err:#})",
                                    tier.width, tier.height, tier.fps, prev_cfg.width, prev_cfg.height, prev_cfg.fps
                                )));
                            }
                        }
                    }
                }
            } else if change.is_some() {
                encoder
                    .as_mut()
                    .unwrap()
                    .set_bitrate(next_target.max(effective_min_bps).max(1));
            }
            if let Some((change, next)) = change {
                ladder = next;
                max_bitrate_bps = change.max_bitrate_bps;
                effective_max_bps = next_limit;
                target_bps = next_target;
                stats.target_bps.store(u64::from(target_bps), Ordering::Relaxed);
            }
            active_fps = tier.fps;
            stats.target_fps.store(active_fps, Ordering::Relaxed);
            stats.degraded.store(ladder.current_index() > 0, Ordering::Relaxed);
            stats
                .bitrate_bps
                .store(encoder.as_ref().unwrap().bitrate() as u64, Ordering::Relaxed);
            interval = submission_interval(active_fps, target_bps, effective_min_bps);
            next_due = next_due.min(now + interval);
        }
        if sink.keyframe_requested() && target_bps > 0 {
            keyframes.request(now);
        }
        // Wall-clock GOP ceiling: even on a static desktop producing ~1 fps,
        // emit a clean IDR at least every 4 seconds.
        if !idle && target_bps > 0 && last_keyframe_at.elapsed() >= MAX_GOP_INTERVAL {
            keyframes.request(now);
        }
        if keyframes.needs_encoder_reset() {
            warn!(
                "video: forced keyframe unacknowledged after {} retries; rebuilding {}",
                keyframes.misses,
                active_codec.name()
            );
            let old = encoder.take().unwrap();
            let rebuild_cfg = EncoderConfig {
                bitrate_bps: old.bitrate(),
                ..old.config
            };
            drop(old);
            out.clear();
            let rebuilt = HardwareEncoder::new(&enc_info, &gpu, rebuild_cfg)?;
            stats.bitrate_bps.store(rebuilt.bitrate() as u64, Ordering::Relaxed);
            encoder = Some(rebuilt);
            keyframes = KeyframeGate {
                pending: true,
                ..Default::default()
            };
            last_keyframe_at = now;
            next_due = now;
            continue;
        }
        let cooldown = if target_bps < effective_min_bps {
            Duration::from_secs(2)
        } else {
            Duration::from_millis(350)
        };
        let want_key = target_bps > 0 && keyframes.due(now, cooldown);
        let visible = preview.as_ref().filter(|m| !m.is_direct_hidden());
        // Dynamically pace WGC capture and 1 ms timer resolution to match actual
        // consumption: 1 fps when idle+hidden, 5 fps when idle with visible
        // preview, and `active_fps` while actively encoding for viewers.
        let desired_capture_fps = if idle {
            if visible.is_some() { 5 } else { 1 }
        } else {
            active_fps
        };
        if desired_capture_fps != last_capture_fps {
            capture.set_min_update_fps(desired_capture_fps);
            last_capture_fps = desired_capture_fps;
        }
        if idle {
            timer_guard = None;
        } else if timer_guard.is_none() {
            timer_guard = Some(crate::timer::HighResTimerGuard::acquire());
        }
        let direct = visible.and_then(|m| m.active_direct_surface());
        let binding = direct.as_ref().map(|s| (s.id(), s.visual_epoch()));
        let preview_changed = preview_binding != binding;
        if preview_changed {
            failed_binding = None;
            preview_binding = binding;
            readback = None;
            last_preview_size = None;
            if binding.is_none() {
                presenter = None
            }
        }
        if let (Some(mailbox), Some(reader)) = (visible, &mut readback)
            && let Some(frame) = reader.finish(false)?
        {
            mailbox.push(frame);
        }
        let now = Instant::now();
        let active_interval = if idle {
            if visible.is_some() {
                Duration::from_millis(200)
            } else {
                Duration::from_millis(500)
            }
        } else {
            interval
        };
        let due_for_keepalive = !idle && (want_key || last_encode.elapsed() >= Duration::from_millis(1200));
        if !ready_for_input
            || converter
                .as_mut()
                .is_some_and(|c| !c.select_free_output(encoder.as_ref().unwrap()))
        {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        if now < next_due {
            let max_sleep = if idle && visible.is_none() {
                Duration::from_millis(100)
            } else {
                Duration::from_millis(16)
            };
            let delay = (next_due - now).min(max_sleep);
            // Wait on the WGC condvar instead of blind sleeping so new frames
            // wake up immediately once the pacing interval elapses.
            if !capture.slot.has_frame() || (idle && visible.is_none()) {
                capture.slot.wait_ready(delay);
            } else {
                std::thread::sleep(delay.min(Duration::from_millis(2)));
            }
            continue;
        }
        let preview_max = preview_control.max_size();
        let preview_size = preview_target_size((width, height), preview_max);
        let refresh_preview = visible.is_some()
            && raw.is_some()
            && (last_preview_size != Some(preview_size) || (preview_dirty && now >= next_preview));
        if !capture.slot.has_frame() && !due_for_keepalive && !refresh_preview {
            // Static desktop / idle window: sleep on the WGC condvar (up to 16 ms
            // while active, 100 ms when idle & hidden) and wake immediately on
            // new frames.
            let wait = if idle && visible.is_none() {
                Duration::from_millis(100)
            } else {
                Duration::from_millis(16)
            };
            capture.slot.wait_ready(wait);
            continue;
        }

        // Phase-preserving pacing while active; re-anchor to `now` after idle
        // gaps so WGC wakeups never emit a catch-up burst or add drift.
        let frame_time = now;
        next_due = advance_frame_deadline(now, next_due, active_interval);
        let mut changed = false;
        if let Some(frame) = capture.slot.take_latest()
            && (raw.is_none() || !frame.dirty_regions_empty || want_key)
        {
            raw = Some(frame);
            preview_dirty = true;
            last = None;
            changed = true;
        }
        let Some(frame) = &raw else { continue };
        let mut desc = Default::default();
        unsafe { frame.texture.GetDesc(&mut desc) };
        let tex_size = (desc.Width, desc.Height);
        let content = (
            frame.content_width.min(desc.Width),
            frame.content_height.min(desc.Height),
        );
        if let Some(mailbox) = visible
            && (refresh_preview || (changed && now >= next_preview))
        {
            let timestamp_us = start_us + (frame_time - started).as_micros() as i64;
            let mut presented = false;
            if let Some(surface) = direct.as_ref()
                && failed_binding != binding
            {
                let direct_size = fit_bgra(content, preview_size);
                let result = (|| -> Result<bool> {
                    let sc = match &mut presenter {
                        Some(sc) => sc,
                        None => presenter.insert(DirectSwapChain::new(&gpu, tex_size, direct_size)?),
                    };
                    sc.present_with_options(
                        &frame.texture,
                        surface,
                        PresentOptions {
                            tex_size,
                            content,
                            target_size: direct_size,
                            slice: 0,
                            non_blocking: true,
                        },
                    )
                })();
                match result {
                    Ok(true) => {
                        mailbox.push_gpu_frame(direct_size.0, direct_size.1, timestamp_us);
                        presented = true;
                    }
                    Ok(false) => {
                        // Swap chain busy with DWM; skip preview frame instead of
                        // blocking encoding or falling back to CPU readback.
                        presented = true;
                    }
                    Err(e) if device_lost(&e) => return Err(e),
                    Err(e) => {
                        warn!("direct preview failed ({e:#}), using BGRA readback");
                        presenter = None;
                        failed_binding = binding;
                    }
                }
            }
            if !presented {
                if readback.as_ref().is_none_or(|r| r.output_size() != preview_size) {
                    readback = Some(BgraReadback::new(&gpu, tex_size, preview_size)?);
                }
                readback.as_mut().unwrap().submit(frame, timestamp_us)?;
            }
            preview_dirty = false;
            last_preview_size = Some(preview_size);
            next_preview = now + preview_interval(preview_max, idle);
        }
        if idle || (!changed && !due_for_keepalive) {
            continue;
        }
        let texture = if let Some(texture) = &last {
            stats.repeated.fetch_add(1, Ordering::Relaxed);
            texture.clone()
        } else {
            let conv = match &mut converter {
                Some(c) => c,
                None => converter.insert(Converter::new(&gpu, tex_size, (width, height), 6)?),
            };
            let texture = conv.convert(&frame.texture, content)?;
            last = Some(texture.clone());
            texture
        };

        // Timestamp the scheduled sample, before any variable GPU readback or
        // encode latency. This keeps the frame cadence stable.
        let t = (frame_time - started).as_nanos() as i64 / 100;
        encoder.as_mut().unwrap().encode(&texture, t, want_key, &mut out)?;
        if want_key {
            keyframes.submitted(now, t);
        }
        last_encode = Instant::now();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asynchronous_idr_requests_are_coalesced() {
        let start = Instant::now();
        let cooldown = Duration::from_millis(750);
        let mut gate = KeyframeGate::default();
        gate.request(start);
        assert!(gate.due(start, cooldown));
        gate.submitted(start, 30);
        gate.acknowledge(20); // Older MFT output is still draining.
        gate.request(start + cooldown);
        assert!(!gate.due(start + cooldown, cooldown));
        gate.acknowledge(30);
        gate.request(start + cooldown);
        assert!(gate.due(start + cooldown, cooldown));
        gate.submitted(start + cooldown, 40);
        gate.acknowledge(40);
        let early = start + cooldown + Duration::from_millis(10);
        gate.request(early);
        assert!(!gate.due(early, cooldown));
        assert!(gate.due(start + cooldown * 2, cooldown));
        gate.submitted(start + cooldown * 2, 50);
        let retry = start + cooldown * 2 + Duration::from_millis(1500);
        assert!(!gate.due(retry - Duration::from_millis(1), cooldown));
        // Retry independently, without another PLI.
        assert!(gate.due(retry, cooldown));
    }

    #[test]
    fn codec_failures_back_off_independently() {
        let mut backoff = CodecBackoff::default();
        let now = Instant::now();
        backoff.failed(VideoCodec::Av1, now);
        assert!(!backoff.ready(VideoCodec::Av1, now));
        assert!(backoff.ready(VideoCodec::Hevc, now));
        let next = now + Duration::from_secs(5);
        assert!(backoff.ready(VideoCodec::Av1, next));
        backoff.failed(VideoCodec::Av1, next);
        assert!(!backoff.ready(VideoCodec::Av1, next + Duration::from_secs(9)));
    }

    #[test]
    fn low_allocations_reduce_cadence_and_zero_leaves_a_resume_probe() {
        assert_eq!(submission_interval(60, 0, 300_000), Duration::from_secs(1));
        assert_eq!(submission_interval(60, 100_000, 300_000), Duration::from_millis(50));
        assert_eq!(
            submission_interval(60, 6_000_000, 300_000),
            Duration::from_secs_f64(1.0 / 60.0)
        );
        assert_eq!(submission_interval(30, 1, 0), Duration::from_secs_f64(1.0 / 30.0));
    }

    #[test]
    fn live_quality_uses_source_dimensions_without_upscaling() {
        let tier = |profile, size| {
            QualityChange {
                profile,
                max_bitrate_bps: 8_000_000,
            }
            .ladder(size, VideoCodec::H264)
            .current()
        };
        let source = (3840, 2160);
        let low = tier(Profile::P720_30, source);
        assert_eq!((low.width, low.height, low.fps), (1280, 720, 30));
        let high = tier(Profile::P1440_60, source);
        assert_eq!((high.width, high.height, high.fps), (2560, 1440, 60));
        let small = tier(Profile::Source60, (960, 540));
        assert_eq!((small.width, small.height, small.fps), (960, 540, 60));
    }

    #[test]
    fn profiles_cover_all_eight_variants_and_legacy_source_alias() {
        assert_eq!(Profile::ALL.len(), 8);
        let mut labels = std::collections::HashSet::new();
        for profile in Profile::ALL {
            assert!(labels.insert(profile.label()));
            assert_eq!(Profile::parse(profile.label()), Some(profile));
        }
        assert_eq!(Profile::parse("source"), Some(Profile::Source60));
        assert_eq!(Profile::parse("unknown"), None);
    }

    #[test]
    fn preview_control_and_target_sizing() {
        assert_eq!(round_up_64(u32::MAX), u32::MAX - 63);
        let a = preview_target_size((2560, 1440), Some((650, 370)));
        let b = preview_target_size((2560, 1440), Some((700, 384)));
        assert_eq!(a, b);
        assert_eq!(a, (683, 384));

        // Clamps to encoded size (never upscales).
        assert_eq!(preview_target_size((1920, 1080), Some((2560, 1440))), (1920, 1080));
        assert_eq!(preview_target_size((1280, 720), Some((1281, 721))), (1280, 720));
    }

    #[test]
    fn codec_probe_order_prioritizes_initial_then_preferred_order() {
        assert_eq!(
            codec_probe_order(VideoCodec::Av1),
            vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
        );
        assert_eq!(
            codec_probe_order(VideoCodec::Hevc),
            vec![VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264]
        );
        assert_eq!(
            codec_probe_order(VideoCodec::H264),
            vec![VideoCodec::H264, VideoCodec::Av1, VideoCodec::Hevc]
        );
    }

    #[test]
    fn encoder_rebuild_policy_covers_fps_recovery_after_res_drop() {
        let config = |width, height, fps| EncoderConfig {
            width,
            height,
            fps,
            bitrate_bps: 8_000_000,
        };
        let full = config(1920, 1080, 60);
        assert!(!needs_encoder_rebuild(full, 1920, 1080, 30));
        assert!(!needs_encoder_rebuild(full, 1920, 1080, 60));
        assert!(needs_encoder_rebuild(full, 1280, 720, 30));
        assert!(needs_encoder_rebuild(config(1280, 720, 30), 1920, 1080, 30));
        // Resolution recovered at 30 fps, so the encoder must rebuild to resume 60 fps.
        assert!(needs_encoder_rebuild(config(1920, 1080, 30), 1920, 1080, 60));
    }

    #[test]
    fn frame_deadline_preserves_phase_without_idle_burst() {
        let interval = Duration::from_micros(16_667);
        let due = Instant::now();
        // Small 2 ms scheduling overshoot preserves exact phase.
        let slightly_late = due + Duration::from_millis(2);
        assert_eq!(advance_frame_deadline(slightly_late, due, interval), due + interval);
        // Long idle gap re-anchors to `now + interval` (no catch-up burst).
        let after_idle = due + Duration::from_millis(250);
        assert_eq!(advance_frame_deadline(after_idle, due, interval), after_idle + interval);
    }
}
