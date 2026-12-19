//! Display of a [`FrameMailbox`] (remote stream, local preview, thumbnails) in gpui.
//!
//! # API
//!
//! ```ignore
//! // A view showing a mailbox, letterboxed (object-fit: contain) into whatever
//! // size its parent gives it. Works for `RemoteVideo::mailbox` and for a local
//! // preview mailbox alike.
//! let view: Entity<VideoView> = cx.new(|cx| VideoView::new(mailbox, window, cx));
//!
//! view.update(cx, |v, cx| {
//!     v.set_label(Some("小明的屏幕".into()), cx);   // bottom-left name tag
//!     v.set_show_stats(true, cx);                   // bottom-right "1920×1080 · 60 FPS"
//!     v.set_placeholder("等待画面…".into(), cx);     // shown until the first frame
//!     // Or draw your own overlay on top of the video (replaces label/stats):
//!     v.set_overlay(Some(Box::new(|info: &VideoInfo, _window, _cx| {
//!         div().child(format!("{:.0}", info.fps)).into_any_element()
//!     })), cx);
//! });
//!
//! // Render it like any view; the parent must give it a definite size.
//! div().size_full().child(view.clone())
//!
//! // Pop the stream out into its own resizable window
//! // (double-click or F11 toggles fullscreen, Esc leaves fullscreen).
//! video_view::open_popout(mailbox.clone(), "小明的屏幕".into(), cx).detach();
//! ```
//!
//! Hints for callers:
//! - Windows that show video should use `inactive_frame_interval: None` in their
//!   [`WindowOptions`] (see [`video_window_options`]); gpui otherwise caps
//!   unfocused windows at ~30 fps, which halves a 60 fps stream while the user
//!   works in another app.
//! - Each new frame calls `cx.notify()` on this view only; wrap tiles in a parent
//!   that does not need to re-render per frame, or use `AnyView::cached`.
//! - For small grid tiles call `RemoteVideo::set_max_size` with the tile's
//!   physical size ([`VideoView::display_size`]) so conversion/upload is cheaper.
//!
//! # Frame lifecycle
//!
//! The mailbox waker only flips an atomic flag and, on the first wake since
//! the last frame was taken, sends a unit message to a task on this view, so any
//! number of pushes coalesce into one update. DirectComposition presents GPU
//! frames without an image upload. For CPU fallback the task copies the newest BGRA
//! frame into a `RenderImage` on the background executor, then stores it and
//! notifies. As in Zed's `RemoteVideoTrackView`, every frame is a separate
//! `Arc<RenderImage>`; the view keeps the one being painted and the previous one
//! (the previous frame may still be in flight on the GPU) and calls
//! `Window::drop_image` on anything older, plus both on release, so the sprite
//! atlas does not grow.

#![allow(dead_code)] // The app and standalone examples use different parts of this module.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::StreamExt;
use futures::channel::mpsc;
use futures::future::Either;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use image::{Frame, RgbaImage};
use loopcast_core::view::{FrameMailbox, GpuFrameMeta, VideoFrame, WakerId};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::DirectComposition::IDCompositionVisual;
use windows::core::{IUnknown, Interface};

/// How often an idle view checks whether its stream stalled.
const STALL_TIMEOUT: Duration = Duration::from_secs(1);
/// After this long without a new frame the stream counts as stalled (0 fps).
const STALL_AFTER: Duration = Duration::from_secs(2);

/// What an overlay may want to show about the stream.
#[derive(Debug, Clone, Copy, Default)]
pub struct VideoInfo {
    /// Size of the displayed frame in pixels (0 before the first frame).
    pub width: u32,
    pub height: u32,
    /// Frames per second actually handed to the renderer.
    pub fps: f64,
    pub has_frame: bool,
}

/// Sent only on the first frame and when the decoded dimensions change.
pub struct FrameSize(pub u32, pub u32);
impl EventEmitter<FrameSize> for VideoView {}

/// The physical size of this tile changed, including DPI and aspect changes.
pub struct DisplaySizeChanged;
impl EventEmitter<DisplaySizeChanged> for VideoView {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presentation {
    Visible,
    Hidden,
    PoppedOut,
}

/// Draws on top of the video; called on every render.
pub type OverlayFn = Box<dyn Fn(&VideoInfo, &mut Window, &mut App) -> AnyElement + 'static>;

#[derive(Clone, Copy, Debug, PartialEq)]
struct DirectLayout {
    rect: Bounds<DevicePixels>,
    clip: D2D_RECT_F,
}

impl DirectLayout {
    fn new(rect: Bounds<DevicePixels>, viewport: Bounds<Pixels>, scale: f32, frame: (u32, u32)) -> Option<Self> {
        let (w, h) = (rect.size.width.0, rect.size.height.0);
        if w <= 0 || h <= 0 || frame.0 == 0 || frame.1 == 0 {
            return None;
        }
        // The native visual is outside GPUI's scroll tree. Clip in source
        // coordinates, preserving the origin and scale of the entire image.
        let x = |edge: Pixels| {
            ((f32::from(edge) * scale - rect.origin.x.0 as f32) / w as f32).clamp(0., 1.) * frame.0 as f32
        };
        let y = |edge: Pixels| {
            ((f32::from(edge) * scale - rect.origin.y.0 as f32) / h as f32).clamp(0., 1.) * frame.1 as f32
        };
        let clip = D2D_RECT_F {
            left: x(viewport.left()),
            top: y(viewport.top()),
            right: x(viewport.right()),
            bottom: y(viewport.bottom()),
        };
        (clip.left < clip.right && clip.top < clip.bottom).then_some(Self { rect, clip })
    }
}

struct DirectPresentation {
    surface: WindowCompositionSurface,
    mailbox_id: Cell<Option<u64>>,
    visible: Cell<bool>,
    mode: Cell<Presentation>,
    last_layout: Cell<Option<DirectLayout>>,
    commit_needed: Arc<AtomicBool>,
}

impl DirectPresentation {
    fn attach(&self, mailbox: &FrameMailbox, visual: IDCompositionVisual, kick: &Arc<dyn Fn() + Send + Sync>) {
        let commit_needed = self.commit_needed.clone();
        let kick = kick.clone();
        let id = mailbox.attach_direct_surface(visual, move || {
            commit_needed.store(true, Ordering::Release);
            kick();
        });
        self.mailbox_id.set(Some(id));
        self.last_layout.set(None);
    }

    fn hide(&self) {
        if self.visible.get()
            && let Ok(platform) = self.surface.platform_surface()
            && platform.set_visible(false).is_ok()
        {
            self.visible.set(false);
        }
    }

    fn detach(&self, mailbox: &FrameMailbox) {
        self.hide();
        if let Some(id) = self.mailbox_id.take() {
            mailbox.detach_direct_surface(id);
        }
    }

    fn sync(&self, mailbox: &FrameMailbox, layout: Option<DirectLayout>) -> Result<()> {
        if self.mode.get() != Presentation::Visible || self.mailbox_id.get().is_none() {
            return Ok(());
        }
        let Some(layout) = layout else {
            self.hide();
            return Ok(());
        };
        let platform = self.surface.platform_surface()?;
        let commit = self.commit_needed.swap(false, Ordering::AcqRel);
        if self.last_layout.get() != Some(layout) || commit {
            let rect = layout.rect;
            if self.last_layout.get().is_none_or(|old| old.rect.size != rect.size) {
                mailbox.set_display_size(rect.size.width.0 as u32, rect.size.height.0 as u32);
            }
            let visual = extract_visual(platform.platform_handle()?)?;
            // SAFETY: SetClip copies the rectangle synchronously. set_bounds
            // commits the clip, offset and scaling together on the UI thread.
            unsafe { visual.SetClip2(&layout.clip)? };
            // ManagedPlatformSurface skips an unchanged rectangle. Reapply
            // the root origin to commit clip-only changes and swap-chain binds,
            // otherwise let `set_bounds` perform the single commit.
            if platform.bounds() == rect {
                platform.set_parent_origin(Point::default())?;
            } else {
                platform.set_bounds(rect)?;
            }
            self.last_layout.set(Some(layout));
        } else if platform.bounds() != layout.rect {
            platform.set_bounds(layout.rect)?;
        }
        if !self.visible.get() {
            platform.set_visible(true)?;
            self.visible.set(true);
        }
        Ok(())
    }
}

fn letterboxed_device_bounds(bounds: Bounds<Pixels>, scale: f32, frame_w: u32, frame_h: u32) -> Bounds<DevicePixels> {
    let ox = f32::from(bounds.origin.x) * scale;
    let oy = f32::from(bounds.origin.y) * scale;
    let bw = (f32::from(bounds.size.width) * scale).max(0.0);
    let bh = (f32::from(bounds.size.height) * scale).max(0.0);
    if frame_w == 0 || frame_h == 0 || bw <= 0.0 || bh <= 0.0 {
        return Bounds::new(
            point(DevicePixels(ox.round() as i32), DevicePixels(oy.round() as i32)),
            size(DevicePixels(0), DevicePixels(0)),
        );
    }
    let fw = frame_w as f32;
    let fh = frame_h as f32;
    let s = f32::min(bw / fw, bh / fh);
    let vw = (fw * s).round().max(0.0);
    let vh = (fh * s).round().max(0.0);
    let x = (ox + (bw - vw) * 0.5).round() as i32;
    let y = (oy + (bh - vh) * 0.5).round() as i32;
    Bounds::new(
        point(DevicePixels(x), DevicePixels(y)),
        size(DevicePixels(vw as i32), DevicePixels(vh as i32)),
    )
}

fn extract_visual(handle: Box<dyn std::any::Any>) -> Result<IDCompositionVisual> {
    let unknown = handle
        .downcast::<IUnknown>()
        .map_err(|_| anyhow::anyhow!("composition surface handle is not IUnknown"))?;
    Ok(unknown.cast::<IDCompositionVisual>()?)
}

fn init_direct_presentation(
    mailbox: &FrameMailbox,
    kick: &Arc<dyn Fn() + Send + Sync>,
    window: &mut Window,
) -> Option<Rc<DirectPresentation>> {
    if !mailbox.supports_direct_surface() {
        return None;
    }
    let setup = || -> Result<Rc<DirectPresentation>> {
        let composition = window.enable_window_composition()?;
        let direct = Rc::new(DirectPresentation {
            surface: composition.create_native_surface()?,
            mailbox_id: Cell::new(None),
            visible: Cell::new(false),
            mode: Cell::new(Presentation::Visible),
            last_layout: Cell::new(None),
            commit_needed: Arc::new(AtomicBool::new(true)),
        });
        let configure = || -> Result<()> {
            let platform = direct.surface.platform_surface()?;
            platform.set_visible(false)?;
            let visual = extract_visual(platform.platform_handle()?)?;
            let mb = mailbox.clone();
            let weak = Rc::downgrade(&direct);
            let wake = kick.clone();
            platform.set_compositor_recreated_callback(Rc::new(move |handle| {
                if let Some(direct) = weak.upgrade()
                    && let Some(id) = direct.mailbox_id.get()
                {
                    mb.rebind_direct_surface(id, extract_visual(handle)?);
                    direct.last_layout.set(None);
                    direct.commit_needed.store(true, Ordering::Release);
                    wake();
                }
                Ok(())
            }))?;
            // Publish ownership only once all fallible setup is complete.
            direct.attach(mailbox, visual, kick);
            Ok(())
        };
        if let Err(error) = configure() {
            direct.detach(mailbox);
            let _ = composition.remove_surface(direct.surface.id());
            return Err(error);
        }
        Ok(direct)
    };
    match setup() {
        Ok(direct) => {
            log::debug!("video_view: zero-copy DirectComposition surface enabled");
            Some(direct)
        }
        Err(e) => {
            log::debug!("video_view: DirectComposition unavailable ({e:#}); using CPU frame path");
            None
        }
    }
}

pub struct VideoView {
    mailbox: FrameMailbox,
    focus: FocusHandle,
    /// Optional zero-copy DirectComposition surface for GPU-decoded streams.
    direct: Option<Rc<DirectPresentation>>,
    /// True while frames are being presented directly to the GPU swap chain.
    gpu_active: bool,
    /// Newest converted frame, not painted yet, and its mailbox generation.
    pending: Option<Arc<RenderImage>>,
    pending_generation: u64,
    /// Asks the frame loop to look at the mailbox again.
    kick: Arc<dyn Fn() + Send + Sync>,
    /// The mailbox was cleared; drop the displayed frames on the next render.
    cleared: bool,
    /// Frame handed to the renderer by the last render, and the one before it.
    current: Option<Arc<RenderImage>>,
    previous: Option<Arc<RenderImage>>,
    info: VideoInfo,
    last_frame: Option<Instant>,
    stalled: bool,
    ended: bool,
    rounded: bool,
    fps_window: (Instant, u32),
    label: Option<SharedString>,
    show_stats: bool,
    placeholder: SharedString,
    overlay: Option<OverlayFn>,
    fullscreen_controls: bool,
    /// Letterboxed physical size from the last prepaint.
    layout: Rc<Cell<Option<(u32, u32)>>>,
    frames: Option<Task<()>>,
}

impl VideoView {
    pub fn new(mailbox: FrameMailbox, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (tx, rx) = mpsc::unbounded::<()>();
        // Start "signalled" with one message queued so the loop shows whatever
        // the mailbox already holds (e.g. when a pop-out opens mid-stream).
        let signalled = Arc::new(AtomicBool::new(true));
        let _ = tx.unbounded_send(());
        let kick: Arc<dyn Fn() + Send + Sync> = {
            let signalled = signalled.clone();
            Arc::new(move || {
                // Only one message per update, however many frames are pushed
                // meanwhile.
                if !signalled.swap(true, Ordering::AcqRel) {
                    let _ = tx.unbounded_send(());
                }
            })
        };
        // Runs on the producer thread.
        let waker: WakerId = mailbox.add_waker({
            let kick = kick.clone();
            move || kick()
        });
        let mb = mailbox.clone();
        let frames = cx.spawn(async move |this, cx| frame_loop(this, mb, rx, signalled, cx).await);

        let direct = init_direct_presentation(&mailbox, &kick, window);

        let mb = mailbox.clone();
        cx.on_release(move |this: &mut Self, _| {
            mb.remove_waker(waker);
            // A closed pop-out may no longer have a window to update.
            if let Some(direct) = &this.direct {
                direct.detach(&mb);
            }
        })
        .detach();
        cx.on_release_in(window, |this: &mut Self, window, _| {
            if let Some(direct) = &this.direct
                && let Ok(comp) = window.enable_window_composition()
            {
                let _ = comp.remove_surface(direct.surface.id());
            }
            for image in [this.pending.take(), this.previous.take(), this.current.take()]
                .into_iter()
                .flatten()
            {
                let _ = window.drop_image(image);
            }
        })
        .detach();

        Self {
            mailbox,
            focus: cx.focus_handle(),
            direct,
            gpu_active: false,
            pending: None,
            pending_generation: 0,
            kick,
            cleared: false,
            current: None,
            previous: None,
            info: VideoInfo::default(),
            last_frame: None,
            stalled: false,
            ended: false,
            rounded: false,
            fps_window: (Instant::now(), 0),
            label: None,
            show_stats: false,
            placeholder: "正在等待画面…".into(),
            overlay: None,
            fullscreen_controls: false,
            layout: Rc::default(),
            frames: Some(frames),
        }
    }

    pub fn mailbox(&self) -> &FrameMailbox {
        &self.mailbox
    }

    pub fn info(&self) -> VideoInfo {
        self.info
    }

    #[cfg(test)]
    pub(crate) fn direct_visible(&self) -> bool {
        self.direct.as_ref().is_some_and(|d| d.visible.get())
    }

    /// Physical pixel size the video occupies after letterboxing (or the whole
    /// view before the first frame); `None` before the first layout. Feed it to
    /// `RemoteVideo::set_max_size` for small tiles.
    pub fn display_size(&self) -> Option<(u32, u32)> {
        self.layout.get()
    }

    pub fn set_label(&mut self, label: Option<SharedString>, cx: &mut Context<Self>) {
        self.label = label;
        cx.notify();
    }

    pub fn set_show_stats(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_stats = show;
        cx.notify();
    }

    pub fn set_placeholder(&mut self, text: SharedString, cx: &mut Context<Self>) {
        self.placeholder = text;
        cx.notify();
    }

    /// Custom overlay drawn above the video; replaces the built-in label/stats.
    pub fn set_overlay(&mut self, overlay: Option<OverlayFn>, cx: &mut Context<Self>) {
        self.overlay = overlay;
        cx.notify();
    }

    /// Double-click / F11 toggle fullscreen of the hosting window, Esc leaves it.
    /// On for pop-out windows; off by default for embedded tiles.
    pub fn set_fullscreen_controls(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.fullscreen_controls = enabled;
        cx.notify();
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    pub fn round_corners(&mut self) {
        self.rounded = true;
    }

    pub fn set_presentation(&mut self, mode: Presentation, cx: &mut Context<Self>) {
        let Some(direct) = &self.direct else {
            // A producer using CPU fallback can still skip hidden frames.
            self.mailbox.set_direct_hidden(mode == Presentation::Hidden);
            return;
        };
        if direct.mode.replace(mode) == mode && (mode == Presentation::PoppedOut || direct.mailbox_id.get().is_some()) {
            return;
        }
        if mode == Presentation::PoppedOut {
            direct.detach(&self.mailbox);
            self.mailbox.set_direct_hidden(false);
            return;
        }
        if direct.mailbox_id.get().is_none()
            && let Ok(platform) = direct.surface.platform_surface()
            && let Ok(handle) = platform.platform_handle()
            && let Ok(visual) = extract_visual(handle)
        {
            direct.attach(&self.mailbox, visual, &self.kick);
        }
        self.mailbox.set_direct_hidden(mode == Presentation::Hidden);
        if mode == Presentation::Hidden {
            direct.hide();
        } else {
            cx.notify();
        }
    }

    pub fn stream_ended(&mut self, cx: &mut Context<Self>) {
        self.frames.take();
        if let Some(direct) = &self.direct {
            direct.detach(&self.mailbox);
        }
        self.clear_frames();
        cx.notify();
    }

    fn clear_frames(&mut self) {
        self.ended = true;
        self.gpu_active = false;
        self.pending = None;
        self.cleared = true;
        self.last_frame = None;
        if let Some(direct) = &self.direct {
            direct.hide();
        }
    }

    fn check_stalled(&mut self, cx: &mut Context<Self>) {
        if !self.stalled && self.last_frame.is_some_and(|at| at.elapsed() >= STALL_AFTER) {
            self.stalled = true;
            self.info.fps = 0.0;
            self.fps_window = (Instant::now(), 0);
            cx.notify();
        }
    }

    fn on_gpu_frame(&mut self, meta: GpuFrameMeta, generation: u64, cx: &mut Context<Self>) {
        self.pending_generation = generation;
        let first_frame = !self.info.has_frame || !self.gpu_active;
        let size_changed = (self.info.width, self.info.height) != (meta.width, meta.height);
        let was_stalled = self.stalled;
        if size_changed {
            self.info.width = meta.width;
            self.info.height = meta.height;
            cx.emit(FrameSize(meta.width, meta.height));
        }
        if self.stalled || self.last_frame.is_none() {
            self.fps_window = (Instant::now(), 0);
        }
        self.info.has_frame = true;
        self.gpu_active = true;
        // A queued CPU fallback image must not replace newer GPU dimensions.
        self.pending = None;
        self.last_frame = Some(Instant::now());
        self.stalled = false;
        self.ended = false;
        if self.current.is_some() || self.previous.is_some() {
            self.cleared = true;
        }

        let mut fps_updated = false;
        let (start, n) = &mut self.fps_window;
        *n += 1;
        let dt = start.elapsed();
        if dt >= Duration::from_millis(500) {
            self.info.fps = *n as f64 / dt.as_secs_f64();
            *start = Instant::now();
            *n = 0;
            fps_updated = true;
        }

        let commit_needed = self
            .direct
            .as_ref()
            .is_some_and(|d| d.commit_needed.load(Ordering::Acquire));
        if first_frame
            || size_changed
            || was_stalled
            || commit_needed
            || (fps_updated && (self.show_stats || self.overlay.is_some()))
        {
            cx.notify();
        }
    }

    fn on_frame(&mut self, image: Option<Arc<RenderImage>>, generation: u64, cx: &mut Context<Self>) {
        self.pending_generation = generation;
        match image {
            Some(image) => {
                // A frame that was converted but never painted was never
                // uploaded either, so replacing it just drops its memory.
                let size = image.size(0);
                let (w, h) = (size.width.0 as u32, size.height.0 as u32);
                if (self.info.width, self.info.height) != (w, h) {
                    cx.emit(FrameSize(w, h));
                }
                if self.stalled || self.last_frame.is_none() {
                    self.fps_window = (Instant::now(), 0);
                }
                self.gpu_active = false;
                if let Some(direct) = &self.direct {
                    direct.hide();
                }
                self.last_frame = Some(Instant::now());
                self.stalled = false;
                self.ended = false;
                self.pending = Some(image);
            }
            None => self.clear_frames(),
        }
        cx.notify();
    }

    /// Rotates current/previous frames and frees older atlas entries.
    fn advance(&mut self, window: &mut Window) {
        if std::mem::take(&mut self.cleared) {
            for image in [self.previous.take(), self.current.take()].into_iter().flatten() {
                let _ = window.drop_image(image);
            }
            if !self.gpu_active {
                self.info = VideoInfo::default();
            }
        }
        let Some(next) = self.pending.take() else { return };
        // The frame loop skips conversion while a frame waits to be painted;
        // ask for the newest one now that this one is taken.
        if self.mailbox.generation() != self.pending_generation {
            (self.kick)();
        }
        if let Some(old) = self.previous.take() {
            let _ = window.drop_image(old);
        }
        self.previous = self.current.replace(next);

        let size = self.current.as_ref().map(|i| i.size(0)).unwrap_or_default();
        self.info.width = size.width.0.max(0) as u32;
        self.info.height = size.height.0.max(0) as u32;
        self.info.has_frame = true;
        let (start, n) = &mut self.fps_window;
        *n += 1;
        let dt = start.elapsed();
        if dt >= Duration::from_millis(500) {
            self.info.fps = *n as f64 / dt.as_secs_f64();
            *start = Instant::now();
            *n = 0;
        }
    }
}

async fn frame_loop(
    this: WeakEntity<VideoView>,
    mailbox: FrameMailbox,
    mut wakeups: mpsc::UnboundedReceiver<()>,
    signalled: Arc<AtomicBool>,
    cx: &mut AsyncApp,
) {
    let mut shown: Option<u64> = None;
    loop {
        // Wake at least once a second so the fps shown for a stalled stream
        // drops to zero instead of freezing at the last value.
        let tick = cx.background_executor().timer(STALL_TIMEOUT);
        match futures::future::select(wakeups.next(), tick).await {
            Either::Left((None, _)) => break,
            Either::Left((Some(()), _)) => {}
            Either::Right(_) => {
                if this.update(cx, |view, cx| view.check_stalled(cx)).is_err() {
                    break;
                }
                continue;
            }
        }
        // Re-arm before reading, so a push racing with us sends a new wakeup.
        signalled.store(false, Ordering::Release);
        if let Some((generation, meta)) = mailbox.latest_gpu() {
            if shown == Some(generation) {
                let _ = this.update(cx, |view, cx| {
                    if view
                        .direct
                        .as_ref()
                        .is_some_and(|d| d.commit_needed.load(Ordering::Acquire))
                    {
                        cx.notify();
                    }
                });
            } else {
                shown = Some(generation);
                if this
                    .update(cx, |view, cx| view.on_gpu_frame(meta, generation, cx))
                    .is_err()
                {
                    break;
                }
            }
            continue;
        }
        let update = match mailbox.latest() {
            Some((generation, _)) if shown == Some(generation) => continue,
            Some((generation, frame)) => {
                // Back-pressure: convert at most one frame ahead of painting, so
                // a hidden or minimized window costs nothing. `advance` kicks
                // us again once the pending frame is taken.
                match this.read_with(cx, |view, _| view.pending.is_some()) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(_) => break,
                }
                shown = Some(generation);
                // Copy off the UI thread; `frame` is moved directly without
                // cloning when uniquely owned (e.g. superseded in the mailbox).
                cx.background_executor().spawn(async move { render_image(frame) }).await
            }
            None if shown.is_some() || mailbox.generation() > 0 => {
                shown = None;
                None
            }
            None => continue,
        };
        let generation = shown.unwrap_or_else(|| mailbox.generation());
        if this
            .update(cx, |view, cx| view.on_frame(update, generation, cx))
            .is_err()
        {
            break;
        }
    }
}

/// gpui's `RenderImage` stores BGRA bytes (despite the `RgbaImage` type), which
/// is exactly the mailbox format.
fn render_image(frame: Arc<VideoFrame>) -> Option<Arc<RenderImage>> {
    let (width, height) = (frame.width, frame.height);
    let bgra = match Arc::try_unwrap(frame) {
        Ok(owned) => owned.bgra,
        Err(shared) => shared.bgra.clone(),
    };
    let image = RgbaImage::from_raw(width, height, bgra)?;
    Some(Arc::new(RenderImage::new([Frame::new(image)])))
}

/// Like `gpui::deferred`, but preserves the ancestor `ContentMask` (such as
/// `#grid`'s `overflow_y_scroll` clip) so deferred overlays above native
/// DirectComposition visuals cannot paint or intercept clicks outside their
/// scroll viewport.
pub(crate) fn clipped_deferred(child: impl IntoElement, priority: usize) -> ClippedDeferred {
    ClippedDeferred {
        child: Some(child.into_any_element()),
        priority,
    }
}

pub(crate) struct ClippedDeferred {
    child: Option<AnyElement>,
    priority: usize,
}

impl Element for ClippedDeferred {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let layout_id = self.child.as_mut().unwrap().request_layout(window, cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let child = self.child.take().unwrap();
        let element_offset = window.element_offset();
        let content_mask = window.content_mask();
        window.defer_draw(child, element_offset, self.priority, Some(content_mask));
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }
}

fn tag(text: impl IntoElement) -> Div {
    div()
        .absolute()
        .px_2()
        .py_0p5()
        .rounded_md()
        .bg(rgba(0x000000a0))
        .text_color(white())
        .text_sm()
        .child(text)
}

impl Render for VideoView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.advance(window);
        let info = self.info;
        let layout = self.layout.clone();
        let overlay = self.overlay.as_ref().map(|f| f(&info, window, cx));
        let fullscreen = self.fullscreen_controls;

        let direct_sync = self.direct.clone();
        let mailbox = self.mailbox.clone();
        let weak = cx.weak_entity();
        let show_gpu = self.gpu_active && !self.ended && info.has_frame;
        let has_direct = self.direct.is_some();

        let video_content = if show_gpu {
            // Zero-copy DirectComposition visual renders directly above the
            // black letterbox background; no GPUI image upload needed.
            div().size_full().into_any_element()
        } else {
            match self.current.as_ref() {
                Some(image) => img(ImageSource::Render(image.clone()))
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .when(self.rounded, |i| i.rounded_lg())
                    .object_fit(ObjectFit::Contain)
                    .into_any_element(),
                None => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(rgb(0x9a9a9a))
                    .child(if self.ended {
                        "直播已结束".into()
                    } else {
                        self.placeholder.clone()
                    })
                    .into_any_element(),
            }
        };

        let hud = div()
            .absolute()
            .inset_0()
            .when_some(overlay, |d, o| d.child(div().absolute().size_full().child(o)))
            .when(self.overlay.is_none(), |d| {
                d.when_some(self.label.clone(), |d, l| d.child(tag(l).left_2().bottom_2()))
                    .when(self.show_stats && info.has_frame, |d| {
                        // Place inline stage stats at top-left (clear of the
                        // bottom-left tile caption) and pop-out stats at
                        // bottom-right (clear of the pop-out top header bar).
                        let badge = tag(format!("{}×{} · {:.0} FPS", info.width, info.height, info.fps));
                        d.child(if self.rounded {
                            badge.top_2().left_2()
                        } else {
                            badge.right_2().bottom_2()
                        })
                    })
            });

        div()
            .id("video-view")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .overflow_hidden()
            .when(self.rounded, |d| d.rounded_lg())
            .bg(black())
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let scale = window.scale_factor();
                        let frame = (info.width, info.height);
                        let rect = letterboxed_device_bounds(bounds, scale, frame.0, frame.1);
                        let size = if info.has_frame {
                            rect.size
                        } else {
                            bounds.size.to_device_pixels(scale)
                        };
                        let next = Some((size.width.0.max(0) as u32, size.height.0.max(0) as u32));
                        if layout.replace(next) != next {
                            cx.defer(move |cx| {
                                let _ = weak.update(cx, |_, cx| cx.emit(DisplaySizeChanged));
                            });
                        }
                        if let Some(direct) = &direct_sync {
                            let visible = if show_gpu {
                                DirectLayout::new(rect, window.content_mask().bounds, scale, frame)
                            } else {
                                None
                            };
                            if let Err(error) = direct.sync(&mailbox, visible) {
                                direct.hide();
                                log::warn!("video composition layout: {error:#}");
                            }
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(video_content)
            .child(if has_direct {
                clipped_deferred(hud, 0).into_any_element()
            } else {
                hud.into_any_element()
            })
            .when(fullscreen, |d| {
                d.on_mouse_down(MouseButton::Left, {
                    let focus = self.focus.clone();
                    move |ev: &MouseDownEvent, window, cx| {
                        window.focus(&focus, cx);
                        if ev.click_count == 2 {
                            cx.stop_propagation();
                            window.toggle_fullscreen();
                        }
                    }
                })
                .on_key_down(|ev: &KeyDownEvent, window, cx| match ev.keystroke.key.as_str() {
                    "f11" => {
                        window.toggle_fullscreen();
                        cx.stop_propagation();
                    }
                    "escape" if window.is_fullscreen() => {
                        window.toggle_fullscreen();
                        cx.stop_propagation();
                    }
                    _ => {}
                })
            })
    }
}

/// Window options suited to video: no 30 fps cap while unfocused.
pub fn video_window_options(title: SharedString, content: Size<Pixels>, cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, content, cx))),
        titlebar: Some(TitlebarOptions {
            title: Some(title),
            ..Default::default()
        }),
        inactive_frame_interval: None,
        window_min_size: Some(size(px(320.), px(180.))),
        is_resizable: true,
        ..Default::default()
    }
}

/// Opens `mailbox` in its own resizable window titled `title`. Double-click or
/// F11 toggles fullscreen, Esc leaves fullscreen. Closing the window releases
/// the view (and its GPU images); the mailbox and its producer keep running.
pub fn open_popout(
    mailbox: FrameMailbox,
    title: SharedString,
    cx: &mut App,
) -> Task<Result<(AnyWindowHandle, Entity<VideoView>)>> {
    // Size the window to the stream's aspect ratio, at most 1280×720 logical px.
    let (w, h) = mailbox
        .frame_size()
        .map(|(w, h)| (w.max(1) as f32, h.max(1) as f32))
        .unwrap_or((16.0, 9.0));
    let s = f32::min(1280.0 / w, 720.0 / h);
    let content = size(px((w * s).round()), px((h * s).round()));
    let options = video_window_options(title, content, cx);
    gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| {
            let mut view = VideoView::new(mailbox, window, cx);
            view.fullscreen_controls = true;
            view.show_stats = true;
            window.focus(&view.focus, cx);
            view
        })
    })
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Bounds, point, px, size};

    use super::{DirectLayout, letterboxed_device_bounds};

    #[test]
    fn scroll_clips_source_without_rescaling_at_each_dpi() {
        let frame = (1920, 1080);
        let bounds = Bounds::new(point(px(-80.), px(-90.)), size(px(640.), px(360.)));
        let viewport = Bounds::new(point(px(0.), px(0.)), size(px(480.), px(180.)));
        for scale in [1., 1.25, 1.5, 2.] {
            let rect = letterboxed_device_bounds(bounds, scale, frame.0, frame.1);
            let layout = DirectLayout::new(rect, viewport, scale, frame).unwrap();
            assert_eq!(layout.rect, rect);
            assert_eq!(rect.size.width.0, (640. * scale) as i32);
            assert_eq!(rect.size.height.0, (360. * scale) as i32);
            assert_eq!(layout.clip.left, 240.);
            assert_eq!(layout.clip.right, 1680.);
            // At 125% the physical origin is rounded to a whole pixel.
            assert!((layout.clip.top - 270.).abs() < 1.5);
            assert!((layout.clip.bottom - 810.).abs() < 1.5);
        }
    }

    #[test]
    fn empty_or_scrolled_out_tiles_are_hidden() {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(640.), px(360.)));
        let viewport = Bounds::new(point(px(0.), px(360.)), bounds.size);
        let rect = letterboxed_device_bounds(bounds, 1., 640, 360);
        assert!(DirectLayout::new(rect, viewport, 1., (640, 360)).is_none());
        assert!(DirectLayout::new(rect, bounds, 1., (0, 0)).is_none());
        let full = DirectLayout::new(rect, bounds, 1., (1280, 720)).unwrap();
        assert_eq!((full.clip.right, full.clip.bottom), (1280., 720.));
    }

    #[test]
    #[ignore = "requires a Windows desktop with DirectComposition"]
    fn native_direct_presentation() {
        use super::{Presentation, STALL_AFTER, VideoView};
        use gpui_kit::{AppContext, WindowOptions};
        use loopcast_core::view::{FrameMailbox, GpuFrameMeta};
        use std::time::Instant;

        let (sent, result) = std::sync::mpsc::channel();
        gpui_kit::application()
            .with_assets(gpui_kit::assets::Assets)
            .run(move |cx| {
                gpui_kit::init(cx);
                let mailbox = FrameMailbox::new_gpu_capable();
                let source = mailbox.clone();
                let options = WindowOptions {
                    focus: false,
                    show: false,
                    ..Default::default()
                };
                let opened = gpui_kit::open_window(options, cx, move |window, cx| {
                    cx.new(|cx| VideoView::new(source, window, cx))
                });
                cx.spawn(async move |cx| {
                    let outcome: anyhow::Result<()> = async {
                        let (_window, view) = opened.await?;
                        let owner = || mailbox.active_direct_surface().map(|surface| surface.id());
                        let original = owner();
                        anyhow::ensure!(original.is_some(), "missing native surface");
                        view.update(cx, |view, cx| -> anyhow::Result<()> {
                            let meta = GpuFrameMeta {
                                width: 1280,
                                height: 720,
                                timestamp_us: 0,
                            };
                            view.on_gpu_frame(meta, 1, cx);
                            let bounds = Bounds::new(point(px(0.), px(0.)), size(px(640.), px(360.)));
                            let rect = letterboxed_device_bounds(bounds, 1., 1280, 720);
                            let layout = DirectLayout::new(rect, bounds, 1., (1280, 720));
                            view.direct.as_ref().unwrap().sync(&mailbox, layout)?;
                            view.last_frame = Some(Instant::now() - STALL_AFTER);
                            view.check_stalled(cx);
                            anyhow::ensure!(view.info.has_frame && view.info.fps == 0.);
                            anyhow::ensure!(view.direct.as_ref().unwrap().visible.get());
                            view.set_presentation(Presentation::Hidden, cx);
                            anyhow::ensure!(mailbox.is_direct_hidden() && owner() == original);
                            anyhow::ensure!(!view.direct.as_ref().unwrap().visible.get());
                            view.set_presentation(Presentation::Visible, cx);
                            anyhow::ensure!(!mailbox.is_direct_hidden() && owner() == original);
                            view.set_presentation(Presentation::PoppedOut, cx);
                            anyhow::ensure!(owner().is_none() && !mailbox.is_direct_hidden());
                            view.set_presentation(Presentation::Visible, cx);
                            anyhow::ensure!(owner().is_some() && owner() != original);
                            view.stream_ended(cx);
                            anyhow::ensure!(owner().is_none());
                            Ok(())
                        })
                    }
                    .await;
                    let _ = sent.send(outcome);
                    cx.update(|cx| {
                        for handle in cx.windows() {
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                        }
                        cx.quit();
                    });
                })
                .detach();
            });
        result.recv().unwrap().unwrap();
    }

    #[test]
    fn letterboxed_device_bounds_preserves_aspect_ratio_and_centers() {
        let bounds = Bounds::new(point(px(10.0), px(20.0)), size(px(1000.0), px(1000.0)));
        let rect = letterboxed_device_bounds(bounds, 1.5, 1920, 1080);
        assert_eq!(rect.size.width.0, 1500);
        assert_eq!(rect.size.height.0, 844);
        assert_eq!(rect.origin.x.0, 15);
        assert_eq!(rect.origin.y.0, 358);
    }
}
