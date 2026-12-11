//! Minimal stand-in for WP-view's `VideoView` (crates/app/src/video_view.rs).
//!
//! Everything else in the app goes through [`video_view`] and [`open_popout`]
//! only, so swapping in the real component is a change to those two
//! functions. This version uploads one `RenderImage` per new frame and keeps
//! the previous one alive until the next swap, as DESIGN.md §5 describes.

use std::sync::Arc;

use futures::StreamExt;
use gpui_kit::component::{ActiveTheme, v_flex};
use gpui_kit::*;
use loopcast_core::view::{FrameMailbox, VideoFrame, WakerId};

/// A view rendering the newest frame of `mailbox` (letterboxed).
pub fn video_view(mailbox: FrameMailbox, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| VideoPlaceholder::new(mailbox, window, cx)).into()
}

/// Opens `mailbox` in its own resizable window.
pub fn open_popout(title: String, mailbox: FrameMailbox, cx: &mut App) {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(960.), px(570.)),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| VideoPlaceholder::new(mailbox, window, cx))
    })
    .detach();
}

pub fn frame_to_image(frame: &VideoFrame) -> Option<Arc<RenderImage>> {
    // gpui wants BGRA bytes in an RGBA-typed buffer (see DESIGN.md §5).
    let buf = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra.clone())?;
    Some(Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(buf)])))
}

pub struct VideoPlaceholder {
    mailbox: FrameMailbox,
    waker: WakerId,
    generation: u64,
    current: Option<Arc<RenderImage>>,
    previous: Option<Arc<RenderImage>>,
    _task: Task<()>,
}

impl VideoPlaceholder {
    fn new(mailbox: FrameMailbox, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<()>();
        let waker = mailbox.add_waker(move || {
            let _ = tx.unbounded_send(());
        });
        let task = cx.spawn(async move |this, cx| {
            while rx.next().await.is_some() {
                // Coalesce bursts into one repaint.
                while rx.try_recv().is_ok() {}
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Self {
            mailbox,
            waker,
            generation: u64::MAX,
            current: None,
            previous: None,
            _task: task,
        }
    }
}

impl Drop for VideoPlaceholder {
    fn drop(&mut self) {
        self.mailbox.remove_waker(self.waker);
    }
}

impl Render for VideoPlaceholder {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match self.mailbox.latest() {
            Some((generation, frame)) if generation != self.generation => {
                self.generation = generation;
                if let Some(image) = frame_to_image(&frame) {
                    if let Some(old) = self.previous.take() {
                        let _ = window.drop_image(old);
                    }
                    self.previous = self.current.replace(image);
                }
            }
            None => {
                self.current = None;
            }
            _ => {}
        }
        let content = match &self.current {
            Some(image) => img(ImageSource::Render(image.clone()))
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            None => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("等待画面…")
                .into_any_element(),
        };
        div().size_full().bg(black()).child(content)
    }
}
