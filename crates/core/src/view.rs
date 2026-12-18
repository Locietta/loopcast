//! Latest-frame mailbox for hardware video, local preview and source thumbnails.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::DirectComposition::IDCompositionVisual;
use windows::Win32::Graphics::Dxgi::IDXGISwapChain1;

use crate::decoder::HardwareVideoPlayer;

/// One decoded frame, tightly packed BGRA8 (stride = width * 4).
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub timestamp_us: i64,
}

type Waker = Arc<dyn Fn() + Send + Sync>;

/// Handle returned by [`FrameMailbox::add_waker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WakerId(u64);

/// Thread-safe wrapper around a Windows DirectComposition visual.
///
/// SAFETY: `IDCompositionVisual` is a free-threaded COM interface whose
/// `SetContent` method is safe to call from the hardware decode thread.
#[derive(Clone)]
struct SendVisual {
    visual: IDCompositionVisual,
    source: (u32, u32),
    applied: Option<(u32, u32, u32, u32)>,
}

fn packed_size(w: u32, h: u32) -> u64 {
    (u64::from(w) << 32) | u64::from(h)
}
unsafe impl Send for SendVisual {}
unsafe impl Sync for SendVisual {}

/// Metadata for a frame presented directly to a GPU DirectComposition swap chain
/// without CPU readback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuFrameMeta {
    pub width: u32,
    pub height: u32,
    pub timestamp_us: i64,
}

/// Active DirectComposition surface attached to a [`FrameMailbox`] for zero-copy
/// GPU presentation from the hardware video decoder.
#[derive(Clone)]
pub struct DirectSurface {
    id: u64,
    visual: Arc<Mutex<SendVisual>>,
    visual_epoch: Arc<AtomicU64>,
    display_size: Arc<AtomicU64>,
    on_bind: Arc<dyn Fn() + Send + Sync>,
}

impl DirectSurface {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn visual_epoch(&self) -> u64 {
        self.visual_epoch.load(Ordering::Acquire)
    }

    pub fn set_display_size(&self, w: u32, h: u32) {
        self.display_size.store(packed_size(w, h), Ordering::Release);
        // Reapply immediately during a resize, even if the stream is static.
        if let Err(e) = self.update_transform(None) {
            log::warn!("DirectComposition scale: {e:#}");
        }
    }

    pub(crate) fn set_source_size(&self, size: (u32, u32)) -> anyhow::Result<()> {
        self.update_transform(Some(size))
    }

    fn update_transform(&self, source: Option<(u32, u32)>) -> anyhow::Result<()> {
        let mut visual = self.visual.lock().unwrap();
        if let Some(size) = source {
            visual.source = size;
        }
        let (sw, sh) = visual.source;
        if sw == 0 || sh == 0 {
            return Ok(());
        }
        let display = self.display_size.load(Ordering::Acquire);
        let (dw, dh) = ((display >> 32) as u32, display as u32);
        let (dw, dh) = if dw == 0 || dh == 0 { (sw, sh) } else { (dw, dh) };
        let key = (sw, sh, dw, dh);
        if visual.applied != Some(key) {
            Self::apply_scale_transform(&visual.visual, sw, sh, dw, dh)?;
            visual.applied = Some(key);
            drop(visual);
            (self.on_bind)();
        }
        Ok(())
    }

    fn apply_scale_transform(
        visual: &IDCompositionVisual,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> windows::core::Result<()> {
        // windows-rs projects D2D_MATRIX_3X2_F as windows_numerics::Matrix3x2.
        // Both have the C layout [M11, M12, M21, M22, M31, M32].
        let matrix = [dst_w as f32 / src_w as f32, 0., 0., dst_h as f32 / src_h as f32, 0., 0.];
        unsafe { visual.SetTransform2(matrix.as_ptr().cast()) }
    }

    /// Binds a composition swap chain to GPUI's DirectComposition visual and
    /// notifies the UI window to commit the visual tree.
    pub fn bind_swap_chain(&self, swap_chain: &IDXGISwapChain1) -> anyhow::Result<()> {
        let visual = self.visual.lock().unwrap();
        unsafe { visual.visual.SetContent(swap_chain) }.map_err(anyhow::Error::from)?;
        drop(visual);
        (self.on_bind)();
        Ok(())
    }
}

#[derive(Default)]
struct MailboxInner {
    /// Generation and CPU BGRA frame live under one lock so readers never see a
    /// generation that is newer than the frame returned with it.
    latest: Mutex<(u64, Option<Arc<VideoFrame>>)>,
    /// Generation and metadata for zero-copy GPU-presented frames.
    gpu_latest: Mutex<(u64, Option<GpuFrameMeta>)>,
    /// True for decoders and local previews with DirectComposition support.
    gpu_capable: AtomicBool,
    /// Currently attached DirectComposition surface (if any).
    direct_surface: Mutex<Option<DirectSurface>>,
    next_surface_id: AtomicU64,
    display_size: Arc<AtomicU64>,
    direct_hidden: AtomicBool,
    wakers: Mutex<Vec<(WakerId, Waker)>>,
    next_waker: AtomicU64,
}

/// Single-slot, overwrite-on-push frame handoff with any number of consumers
/// (e.g. a grid tile and a pop-out window). Cheap to clone; never blocks the
/// producer for longer than a pointer swap.
#[derive(Clone, Default)]
pub struct FrameMailbox {
    inner: Arc<MailboxInner>,
}

impl FrameMailbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a mailbox whose producer can present directly to an attached
    /// DirectComposition visual without CPU readback.
    pub fn new_gpu_capable() -> Self {
        let mb = Self::default();
        mb.inner.gpu_capable.store(true, Ordering::Relaxed);
        mb
    }

    pub fn enable_gpu_capable(&self) {
        self.inner.gpu_capable.store(true, Ordering::Release);
    }

    pub fn set_display_size(&self, w: u32, h: u32) {
        self.inner.display_size.store(packed_size(w, h), Ordering::Release);
        if let Some(surface) = self.active_direct_surface() {
            surface.set_display_size(w, h);
        }
    }

    pub fn set_direct_hidden(&self, hidden: bool) {
        self.inner.direct_hidden.store(hidden, Ordering::Release);
    }

    pub fn is_direct_hidden(&self) -> bool {
        self.inner.direct_hidden.load(Ordering::Acquire)
    }

    pub fn supports_direct_surface(&self) -> bool {
        self.inner.gpu_capable.load(Ordering::Relaxed)
    }

    /// Attaches a DirectComposition visual as the active zero-copy presentation
    /// target for this mailbox. Returns a stable surface ID for rebinding/detaching.
    pub fn attach_direct_surface(
        &self,
        visual: IDCompositionVisual,
        on_bind: impl Fn() + Send + Sync + 'static,
    ) -> u64 {
        let id = self.inner.next_surface_id.fetch_add(1, Ordering::Relaxed) + 1;
        let handle = DirectSurface {
            id,
            visual: Arc::new(Mutex::new(SendVisual {
                visual,
                source: (0, 0),
                applied: None,
            })),
            display_size: self.inner.display_size.clone(),
            visual_epoch: Arc::new(AtomicU64::new(1)),
            on_bind: Arc::new(on_bind),
        };
        *self.inner.direct_surface.lock().unwrap() = Some(handle);
        id
    }

    /// Replaces the underlying `IDCompositionVisual` after a GPU device/compositor
    /// reset while keeping the same logical surface attachment.
    pub fn rebind_direct_surface(&self, id: u64, visual: IDCompositionVisual) {
        let guard = self.inner.direct_surface.lock().unwrap();
        if let Some(surface) = guard.as_ref()
            && surface.id == id
        {
            *surface.visual.lock().unwrap() = SendVisual {
                visual,
                source: (0, 0),
                applied: None,
            };
            surface.visual_epoch.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Detaches the direct surface if `id` is still the active owner.
    pub fn detach_direct_surface(&self, id: u64) {
        let mut guard = self.inner.direct_surface.lock().unwrap();
        if guard.as_ref().is_some_and(|s| s.id == id) {
            *guard = None;
        }
    }

    /// Returns the currently attached zero-copy presentation surface, if any.
    pub fn active_direct_surface(&self) -> Option<DirectSurface> {
        self.inner.direct_surface.lock().unwrap().clone()
    }

    /// Replaces the current CPU frame and wakes all consumers.
    pub fn push(&self, frame: VideoFrame) {
        {
            let mut latest = self.inner.latest.lock().unwrap();
            latest.0 += 1;
            latest.1 = Some(Arc::new(frame));
        }
        {
            let mut gpu = self.inner.gpu_latest.lock().unwrap();
            gpu.1 = None;
        }
        self.wake();
    }

    /// Records a frame that was presented directly to the GPU DirectComposition
    /// swap chain (zero CPU pixel copy) and wakes consumers for stats/size updates.
    pub fn push_gpu_frame(&self, width: u32, height: u32, timestamp_us: i64) {
        let generation = {
            let mut latest = self.inner.latest.lock().unwrap();
            latest.0 += 1;
            latest.1 = None;
            latest.0
        };
        {
            let mut gpu = self.inner.gpu_latest.lock().unwrap();
            gpu.0 = generation;
            gpu.1 = Some(GpuFrameMeta {
                width,
                height,
                timestamp_us,
            });
        }
        self.wake();
    }

    /// The newest CPU frame and its generation (increments on every push/clear).
    pub fn latest(&self) -> Option<(u64, Arc<VideoFrame>)> {
        let latest = self.inner.latest.lock().unwrap();
        latest.1.clone().map(|f| (latest.0, f))
    }

    /// The newest zero-copy GPU frame metadata and its generation, if the latest
    /// frame was presented directly to the DirectComposition swap chain.
    pub fn latest_gpu(&self) -> Option<(u64, GpuFrameMeta)> {
        let gpu = self.inner.gpu_latest.lock().unwrap();
        gpu.1.map(|m| (gpu.0, m))
    }

    /// Dimensions of the newest frame (whether CPU-copied or GPU-presented).
    pub fn frame_size(&self) -> Option<(u32, u32)> {
        if let Some((_, meta)) = self.latest_gpu() {
            return Some((meta.width, meta.height));
        }
        self.latest().map(|(_, f)| (f.width, f.height))
    }

    pub fn generation(&self) -> u64 {
        self.inner.latest.lock().unwrap().0
    }

    /// `waker` runs on the producer's thread after every push/clear; keep it cheap
    /// (e.g. schedule a repaint).
    pub fn add_waker(&self, waker: impl Fn() + Send + Sync + 'static) -> WakerId {
        let id = WakerId(self.inner.next_waker.fetch_add(1, Ordering::Relaxed));
        self.inner.wakers.lock().unwrap().push((id, Arc::new(waker)));
        id
    }

    pub fn remove_waker(&self, id: WakerId) {
        self.inner.wakers.lock().unwrap().retain(|(w, _)| *w != id);
    }

    pub fn clear(&self) {
        {
            let mut latest = self.inner.latest.lock().unwrap();
            latest.0 += 1;
            latest.1 = None;
        }
        {
            let mut gpu = self.inner.gpu_latest.lock().unwrap();
            gpu.0 += 1;
            gpu.1 = None;
        }
        self.wake();
    }

    fn wake(&self) {
        let wakers: Vec<Waker> = self
            .inner
            .wakers
            .lock()
            .unwrap()
            .iter()
            .map(|(_, w)| w.clone())
            .collect();
        for w in wakers {
            w();
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RemoteVideoStats {
    /// Size of the decoded stream (before any [`RemoteVideo::set_max_size`] downscale).
    pub width: u32,
    pub height: u32,
    /// Frames per second delivered to the mailbox (stale frames are skipped).
    pub fps: f64,
    /// Frames per second received from the hardware decoder.
    pub decoded_fps: f64,
}

#[derive(Clone)]
pub struct RemoteVideo(Arc<HardwareVideoPlayer>);

impl RemoteVideo {
    pub fn from_hardware(player: Arc<HardwareVideoPlayer>) -> Self {
        Self(player)
    }
    pub fn mailbox(&self) -> FrameMailbox {
        self.0.mailbox.clone()
    }
    pub fn is_ended(&self) -> bool {
        self.0.is_ended()
    }
    pub fn end(&self) {
        self.0.end();
    }
    pub fn set_max_size(&self, max: Option<(u32, u32)>) {
        self.0.set_max_size(max);
    }
    pub fn stats(&self) -> RemoteVideoStats {
        self.0.stats()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_capability_and_visibility_are_shared() {
        let mb = FrameMailbox::new();
        let other = mb.clone();
        mb.enable_gpu_capable();
        mb.set_display_size(832, 468);
        mb.set_direct_hidden(true);
        assert!(other.supports_direct_surface() && other.is_direct_hidden());
        assert_eq!(other.inner.display_size.load(Ordering::Acquire), packed_size(832, 468));
        other.set_direct_hidden(false);
        assert!(!mb.is_direct_hidden());
    }

    #[test]
    fn mailbox_wakes_every_consumer_and_tracks_generation() {
        let mb = FrameMailbox::new();
        let hits = Arc::new(AtomicU64::new(0));
        let ids: Vec<_> = (0..2)
            .map(|_| {
                let hits = hits.clone();
                mb.add_waker(move || {
                    hits.fetch_add(1, Ordering::Relaxed);
                })
            })
            .collect();
        mb.push(VideoFrame {
            width: 1,
            height: 1,
            bgra: vec![0; 4],
            timestamp_us: 0,
        });
        assert_eq!(hits.load(Ordering::Relaxed), 2);
        mb.remove_waker(ids[0]);
        mb.clear();
        assert_eq!(hits.load(Ordering::Relaxed), 3);
        assert_eq!(mb.generation(), 2);
        assert!(mb.latest().is_none());
    }
}
