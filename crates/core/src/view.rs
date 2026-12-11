//! Decoded video for display: a latest-frame mailbox shared between producers
//! (remote LiveKit tracks, local share preview, source thumbnails) and the UI.
//!
//! CONTRACT (see docs/DESIGN.md): `VideoFrame` and `FrameMailbox` are fixed;
//! `RemoteVideo` signatures are owned by the "view" work package.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// One decoded frame, tightly packed BGRA8 (stride = width * 4).
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub timestamp_us: i64,
}

type Waker = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct MailboxInner {
    latest: Mutex<Option<Arc<VideoFrame>>>,
    generation: AtomicU64,
    waker: Mutex<Option<Waker>>,
}

/// Single-slot, overwrite-on-push frame handoff. Cheap to clone; never blocks
/// the producer for longer than a pointer swap.
#[derive(Clone, Default)]
pub struct FrameMailbox {
    inner: Arc<MailboxInner>,
}

impl FrameMailbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the current frame and wakes the consumer.
    pub fn push(&self, frame: VideoFrame) {
        *self.inner.latest.lock().unwrap() = Some(Arc::new(frame));
        self.inner.generation.fetch_add(1, Ordering::Release);
        let waker = self.inner.waker.lock().unwrap().clone();
        if let Some(w) = waker {
            w();
        }
    }

    /// The newest frame and its generation (increments on every push).
    pub fn latest(&self) -> Option<(u64, Arc<VideoFrame>)> {
        let frame = self.inner.latest.lock().unwrap().clone()?;
        Some((self.inner.generation.load(Ordering::Acquire), frame))
    }

    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    /// Called (on the producer's thread) after every push. Replaces any previous waker.
    pub fn set_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        *self.inner.waker.lock().unwrap() = Some(Arc::new(waker));
    }

    pub fn clear(&self) {
        *self.inner.latest.lock().unwrap() = None;
        self.inner.generation.fetch_add(1, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RemoteVideoStats {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

/// A subscribed remote video track being decoded into a [`FrameMailbox`].
/// Dropping the last clone stops decoding.
#[derive(Clone)]
pub struct RemoteVideo {
    pub mailbox: FrameMailbox,
    // Implementation-defined fields (work package "view").
}

impl RemoteVideo {
    /// Must be called inside a tokio runtime.
    pub fn start(_track: livekit::track::RemoteVideoTrack) -> Self {
        todo!("work package: view")
    }

    pub fn stats(&self) -> RemoteVideoStats {
        todo!("work package: view")
    }
}
