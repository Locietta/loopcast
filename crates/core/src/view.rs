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

/// Handle returned by [`FrameMailbox::add_waker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WakerId(u64);

#[derive(Default)]
struct MailboxInner {
    /// Generation and frame live under one lock so readers never see a
    /// generation that is newer than the frame returned with it.
    latest: Mutex<(u64, Option<Arc<VideoFrame>>)>,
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

    /// Replaces the current frame and wakes all consumers.
    pub fn push(&self, frame: VideoFrame) {
        {
            let mut latest = self.inner.latest.lock().unwrap();
            latest.0 += 1;
            latest.1 = Some(Arc::new(frame));
        }
        self.wake();
    }

    /// The newest frame and its generation (increments on every push/clear).
    pub fn latest(&self) -> Option<(u64, Arc<VideoFrame>)> {
        let latest = self.inner.latest.lock().unwrap();
        latest.1.clone().map(|f| (latest.0, f))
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
    /// Spawns the decode/convert work on `rt` (YUV->BGRA conversion must run off
    /// the async workers, e.g. via `spawn_blocking` or a dedicated thread).
    pub fn start(_track: livekit::track::RemoteVideoTrack, _rt: &tokio::runtime::Handle) -> Self {
        todo!("work package: view")
    }

    /// True once the track ended (unpublished/unsubscribed) and no more frames will come.
    pub fn is_ended(&self) -> bool {
        todo!("work package: view")
    }

    pub fn stats(&self) -> RemoteVideoStats {
        todo!("work package: view")
    }
}
