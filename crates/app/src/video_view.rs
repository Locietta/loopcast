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
//!     v.set_show_stats(true, cx);                   // bottom-right "1920×1080 · 60 帧/秒"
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
//! number of pushes coalesce into one update. That task copies the newest BGRA
//! frame into a `RenderImage` on the background executor, then stores it and
//! notifies. As in Zed's `RemoteVideoTrackView`, every frame is a separate
//! `Arc<RenderImage>`; the view keeps the one being painted and the previous one
//! (the previous frame may still be in flight on the GPU) and calls
//! `Window::drop_image` on anything older, plus both on release, so the sprite
//! atlas does not grow.

#![allow(dead_code)] // Part of the API is only used by the viewer example until integration.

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
use loopcast_core::view::{FrameMailbox, VideoFrame, WakerId};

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

/// Bounds of the view and the window's scale factor.
type LayoutSample = (Bounds<Pixels>, f32);

/// Draws on top of the video; called on every render.
pub type OverlayFn = Box<dyn Fn(&VideoInfo, &mut Window, &mut App) -> AnyElement + 'static>;

pub struct VideoView {
    mailbox: FrameMailbox,
    focus: FocusHandle,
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
    /// Bounds and scale factor of the last layout, for [`Self::display_size`].
    layout: Rc<Cell<Option<LayoutSample>>>,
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

        let mb = mailbox.clone();
        cx.on_release(move |_, _| mb.remove_waker(waker)).detach();
        cx.on_release_in(window, |this: &mut Self, window, _| {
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

    /// Physical pixel size the video occupies after letterboxing (or the whole
    /// view before the first frame); `None` before the first layout. Feed it to
    /// `RemoteVideo::set_max_size` for small tiles.
    pub fn display_size(&self) -> Option<(u32, u32)> {
        let (bounds, scale) = self.layout.get()?;
        let (bw, bh) = (
            f32::from(bounds.size.width) * scale,
            f32::from(bounds.size.height) * scale,
        );
        if !self.info.has_frame || self.info.width == 0 || self.info.height == 0 {
            return Some((bw.round() as u32, bh.round() as u32));
        }
        let s = f32::min(bw / self.info.width as f32, bh / self.info.height as f32);
        Some((
            (self.info.width as f32 * s).round() as u32,
            (self.info.height as f32 * s).round() as u32,
        ))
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

    pub fn stream_ended(&mut self, cx: &mut Context<Self>) {
        self.frames.take();
        self.clear_frames();
        cx.notify();
    }

    fn clear_frames(&mut self) {
        self.ended = true;
        self.pending = None;
        self.cleared = true;
        self.last_frame = None;
    }

    fn check_stalled(&mut self, cx: &mut Context<Self>) {
        if !self.stalled && self.last_frame.is_some_and(|at| at.elapsed() >= STALL_AFTER) {
            self.stalled = true;
            self.info.fps = 0.0;
            self.fps_window = (Instant::now(), 0);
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
            self.info = VideoInfo::default();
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
                // Copy off the UI thread; `frame` is released right after, so the
                // producer can recycle its buffer.
                cx.background_executor()
                    .spawn(async move { render_image(&frame) })
                    .await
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
fn render_image(frame: &VideoFrame) -> Option<Arc<RenderImage>> {
    let image = RgbaImage::from_raw(frame.width, frame.height, frame.bgra.clone())?;
    Some(Arc::new(RenderImage::new([Frame::new(image)])))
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
                    move |bounds, window, _| layout.set(Some((bounds, window.scale_factor()))),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(match self.current.as_ref().filter(|_| !self.stalled) {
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
            })
            .when_some(overlay, |d, o| d.child(div().absolute().size_full().child(o)))
            .when(self.overlay.is_none(), |d| {
                d.when_some(self.label.clone(), |d, l| d.child(tag(l).left_2().bottom_2()))
                    .when(self.show_stats && info.has_frame && !self.stalled, |d| {
                        d.child(
                            tag(format!("{}×{} · {:.0} 帧/秒", info.width, info.height, info.fps))
                                .right_2()
                                .bottom_2(),
                        )
                    })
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
        .latest()
        .map(|(_, f)| (f.width.max(1) as f32, f.height.max(1) as f32))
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
