//! Screen sharing options, telemetry and source thumbnails.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::IsIconic;

use crate::audio::AudioTarget;
use crate::capture::Capture;
use crate::com::MtaUsage;
use crate::convert::{BgraReadback, fit_bgra};
use crate::gpu::Gpu;
use crate::sources::CaptureTarget;
use crate::video::VideoOptions;
use crate::view::VideoFrame;

#[derive(Debug, Clone)]
pub struct ShareOptions {
    pub video: VideoOptions,
    pub audio: Option<AudioTarget>,
}

#[derive(Debug, Clone, Default)]
pub struct ShareStats {
    pub fps: f64,
    pub video_kbps: f64,
    /// Latest feedback target, including zero when the sender is paused.
    pub target_kbps: u32,
    pub encoder_kbps: u32,
    pub keyframes: u64,
    pub last_keyframe_bytes: u64,
    pub audio: bool,
    pub width: u32,
    pub height: u32,
    pub target_fps: u32,
    /// Active hardware video codec (`AV1` / `HEVC` / `H.264`).
    pub codec: Option<crate::encoder::VideoCodec>,
    /// True while adaptive quality control has stepped down below the starting tier.
    pub degraded: bool,
}

/// Why a running share stopped by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareEnd {
    /// The shared window was closed or the monitor removed.
    SourceClosed,
    Error(String),
}

/// Owns a reusable D3D11 device. Run captures on a blocking worker.
pub struct Thumbnailer {
    gpu: Gpu,
    _mta: MtaUsage,
}

impl Thumbnailer {
    pub fn new() -> Result<Self> {
        Self::with_gpu(None)
    }

    pub fn with_gpu(preferred_gpu: Option<&str>) -> Result<Self> {
        // Keep WinRT and its compositor connection warm between targets.
        let mta = MtaUsage::acquire()?;
        let gpu = match crate::gpu::resolve_preferred_luid(preferred_gpu) {
            Some(luid) => Gpu::new(Some(luid)).or_else(|e| {
                log::warn!("thumbnailer: preferred GPU failed ({e:#}); falling back to default");
                Gpu::new(None)
            })?,
            None => Gpu::new(None)?,
        };
        Ok(Self { gpu, _mta: mta })
    }

    pub fn capture(&mut self, target: CaptureTarget, max_width: u32, max_height: u32) -> Result<VideoFrame> {
        ensure!(max_width > 0 && max_height > 0, "empty thumbnail bounds");
        if let CaptureTarget::Window(h) = target
            && unsafe { IsIconic(HWND(h as *mut _)) }.as_bool()
        {
            bail!("window is minimized");
        }

        let capture = Capture::start(&self.gpu, target, false, 0)?;
        let frame = capture.slot.take(Duration::from_millis(180));
        capture.slot.check_error()?;
        let frame = frame.ok_or_else(|| anyhow!("no thumbnail frame within 180 ms"))?;
        let size = (frame.content_width, frame.content_height);
        let mut reader = BgraReadback::new(&self.gpu, size, fit_bgra(size, (max_width, max_height)))?;
        reader.submit(&frame, SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as i64)?;
        reader.finish(true)?.context("missing thumbnail readback")
    }
}
