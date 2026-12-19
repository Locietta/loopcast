//! Adapter between the app and WP-view's [`VideoView`](crate::video_view::VideoView).
//!
//! The rest of the app goes through [`video_view`] and [`open_popout`] only.

use std::sync::Arc;

use gpui_kit::*;
use loopcast_core::view::{FrameMailbox, VideoFrame};

use crate::video_view::VideoView;

/// A view rendering the newest frame of `mailbox` (letterboxed).
pub fn video_view(mailbox: FrameMailbox, window: &mut Window, cx: &mut App) -> Entity<VideoView> {
    cx.new(|cx| {
        let mut view = VideoView::new(mailbox, window, cx);
        view.round_corners();
        view
    })
}

/// Opens `mailbox` in its own resizable window (double-click / F11 = fullscreen).
pub fn open_popout(
    title: String,
    mailbox: FrameMailbox,
    local: bool,
    initial_stats: bool,
    cx: &mut App,
) -> Task<anyhow::Result<crate::popout::PopoutWindow>> {
    crate::popout::open(title, mailbox, local, initial_stats, cx)
}

pub fn frame_to_image(frame: &VideoFrame) -> Option<Arc<RenderImage>> {
    // gpui wants BGRA bytes in an RGBA-typed buffer (see DESIGN.md §5).
    let buf = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra.clone())?;
    Some(Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(buf)])))
}
