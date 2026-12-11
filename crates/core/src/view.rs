//! Decoded video for display: a latest-frame mailbox shared between producers
//! (remote LiveKit tracks, local share preview, source thumbnails) and the UI.
//!
//! CONTRACT (see docs/DESIGN.md): `VideoFrame` and `FrameMailbox` are fixed;
//! `RemoteVideo` signatures are owned by the "view" work package.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use livekit::track::RemoteVideoTrack;
use livekit::webrtc::prelude::{BoxVideoFrame, RtcTrackState, VideoFormatType};
use livekit::webrtc::video_frame::native::VideoFrameBufferExt;
use livekit::webrtc::video_stream::native::NativeVideoStream;
use tokio::sync::Notify;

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
    /// Size of the decoded stream (before any [`RemoteVideo::set_max_size`] downscale).
    pub width: u32,
    pub height: u32,
    /// Frames per second delivered to the mailbox (stale frames are skipped).
    pub fps: f64,
    /// Frames per second received from the WebRTC decoder.
    pub decoded_fps: f64,
}

/// How often the decode thread checks whether the WebRTC track has ended.
const END_POLL: Duration = Duration::from_millis(500);
/// Minimum interval over which [`RemoteVideo::stats`] measures rates.
const RATE_WINDOW: Duration = Duration::from_millis(500);
/// Recently pushed frames kept around so their pixel buffers can be reused.
const BUFFER_POOL: usize = 3;

struct RateSample {
    at: Instant,
    decoded: u64,
    shown: u64,
    fps: f64,
    decoded_fps: f64,
}

struct Shared {
    stop: Notify,
    stopping: AtomicBool,
    ended: AtomicBool,
    decoded: AtomicU64,
    shown: AtomicU64,
    /// Decoded size, `width << 32 | height`.
    size: AtomicU64,
    /// Downscale limit, `width << 32 | height`; 0 = none.
    max_size: AtomicU64,
    rate: Mutex<RateSample>,
}

impl Shared {
    fn request_stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.stop.notify_one();
    }
}

/// Stops the decode thread when the last [`RemoteVideo`] clone goes away.
struct StopOnDrop(Arc<Shared>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.request_stop();
    }
}

/// A subscribed remote video track being decoded into a [`FrameMailbox`].
/// Dropping the last clone stops decoding.
///
/// WebRTC decodes on its own thread; one dedicated OS thread per `RemoteVideo`
/// drives the [`NativeVideoStream`] (in the context of the given runtime) and
/// converts only the newest decoded frame from I420 to BGRA, so a slow consumer
/// never builds a backlog and never blocks the tokio workers.
#[derive(Clone)]
pub struct RemoteVideo {
    pub mailbox: FrameMailbox,
    shared: Arc<Shared>,
    _stop: Arc<StopOnDrop>,
}

impl RemoteVideo {
    /// Spawns the decode/convert work on `rt` (YUV->BGRA conversion must run off
    /// the async workers, e.g. via `spawn_blocking` or a dedicated thread).
    pub fn start(track: RemoteVideoTrack, rt: &tokio::runtime::Handle) -> Self {
        let mailbox = FrameMailbox::new();
        let shared = Arc::new(Shared {
            stop: Notify::new(),
            stopping: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            decoded: AtomicU64::new(0),
            shown: AtomicU64::new(0),
            size: AtomicU64::new(0),
            max_size: AtomicU64::new(0),
            rate: Mutex::new(RateSample {
                at: Instant::now(),
                decoded: 0,
                shown: 0,
                fps: 0.0,
                decoded_fps: 0.0,
            }),
        });
        let (rt, mb, sh) = (rt.clone(), mailbox.clone(), shared.clone());
        let spawned = std::thread::Builder::new()
            .name(format!("loopcast-video-{}", track.sid()))
            .spawn(move || {
                rt.block_on(decode_loop(track, mb, sh.clone()));
                sh.ended.store(true, Ordering::Release);
            });
        if let Err(e) = spawned {
            log::error!("cannot start video decode thread: {e}");
            shared.ended.store(true, Ordering::Release);
        }
        Self {
            mailbox,
            _stop: Arc::new(StopOnDrop(shared.clone())),
            shared,
        }
    }

    /// True once the track ended (unpublished/unsubscribed) and no more frames will come.
    ///
    /// The WebRTC track itself rarely reports the end of a LiveKit subscription,
    /// so the room layer should call [`RemoteVideo::end`] on `TrackUnsubscribed` /
    /// `TrackUnpublished`.
    pub fn is_ended(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }

    /// Stops decoding now (e.g. on `TrackUnsubscribed`); [`Self::is_ended`] turns
    /// true shortly after. The last frame stays in the mailbox.
    pub fn end(&self) {
        self.shared.request_stop();
    }

    /// Downscale hint: frames larger than `max` (physical pixels) are scaled down,
    /// keeping the aspect ratio, before BGRA conversion. Use it for small grid
    /// tiles; `None` restores full size.
    ///
    /// Screen shares are published without simulcast (see docs/DESIGN.md), so the
    /// SFU cannot send a smaller layer (`set_video_quality` is ignored for
    /// non-simulcast tracks); WebRTC still decodes the full stream and only
    /// conversion, copies and GPU upload get cheaper.
    pub fn set_max_size(&self, max: Option<(u32, u32)>) {
        let v = max.map_or(0, |(w, h)| pack(w.max(2), h.max(2)));
        self.shared.max_size.store(v, Ordering::Relaxed);
    }

    pub fn stats(&self) -> RemoteVideoStats {
        let s = &self.shared;
        let mut r = s.rate.lock().unwrap();
        let now = Instant::now();
        let dt = now.duration_since(r.at);
        if dt >= RATE_WINDOW {
            let (decoded, shown) = (s.decoded.load(Ordering::Relaxed), s.shown.load(Ordering::Relaxed));
            let secs = dt.as_secs_f64();
            r.fps = (shown - r.shown) as f64 / secs;
            r.decoded_fps = (decoded - r.decoded) as f64 / secs;
            (r.at, r.decoded, r.shown) = (now, decoded, shown);
        }
        let (width, height) = unpack(s.size.load(Ordering::Relaxed));
        RemoteVideoStats {
            width,
            height,
            fps: r.fps,
            decoded_fps: r.decoded_fps,
        }
    }
}

fn pack(w: u32, h: u32) -> u64 {
    (w as u64) << 32 | h as u64
}

fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

async fn decode_loop(track: RemoteVideoTrack, mailbox: FrameMailbox, shared: Arc<Shared>) {
    let rtc = track.rtc_track();
    // The default queue keeps only the newest decoded frame, so frames that
    // arrive while we convert replace each other instead of piling up.
    let mut stream = NativeVideoStream::new(rtc.clone());
    let mut converter = Converter::default();
    let mut poll = tokio::time::interval(END_POLL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while !shared.stopping.load(Ordering::Acquire) {
        tokio::select! {
            biased;
            _ = shared.stop.notified() => break,
            frame = stream.next() => {
                let Some(frame) = frame else { break };
                shared.decoded.fetch_add(1, Ordering::Relaxed);
                let (w, h) = (frame.buffer.width(), frame.buffer.height());
                shared.size.store(pack(w, h), Ordering::Relaxed);
                let max = unpack(shared.max_size.load(Ordering::Relaxed));
                let max = (max.0 > 0).then_some(max);
                // Blocking here is fine: this is our own thread, not a tokio worker.
                converter.convert_and_push(&frame, max, &mailbox);
                shared.shown.fetch_add(1, Ordering::Relaxed);
            }
            _ = poll.tick() => {
                if rtc.state() == RtcTrackState::Ended {
                    break;
                }
            }
        }
    }
    log::debug!("video decode for track {} stopped", track.sid());
}

/// Converts decoded frames to BGRA, recycling pixel buffers of earlier frames
/// once no consumer holds them any more.
#[derive(Default)]
struct Converter {
    pool: VecDeque<Arc<VideoFrame>>,
}

impl Converter {
    fn convert_and_push(&mut self, frame: &BoxVideoFrame, max: Option<(u32, u32)>, mailbox: &FrameMailbox) {
        let buffer = &frame.buffer;
        let (sw, sh) = (buffer.width(), buffer.height());
        if sw == 0 || sh == 0 {
            return;
        }
        let (dw, dh) = fit_within(sw, sh, max);
        let mut bgra = self.take_buffer(dw as usize * dh as usize * 4);
        // libyuv "ARGB" is little-endian 0xAARRGGBB, i.e. bytes [B, G, R, A].
        if (dw, dh) == (sw, sh) {
            buffer.to_argb(VideoFormatType::ARGB, &mut bgra, dw * 4, dw as i32, dh as i32);
        } else {
            let scaled = buffer.to_i420().scale(dw as i32, dh as i32);
            scaled.to_argb(VideoFormatType::ARGB, &mut bgra, dw * 4, dw as i32, dh as i32);
        }
        mailbox.push(VideoFrame {
            width: dw,
            height: dh,
            bgra,
            timestamp_us: frame.timestamp_us,
        });
        if let Some((_, pushed)) = mailbox.latest() {
            self.pool.push_back(pushed);
            if self.pool.len() > BUFFER_POOL {
                self.pool.pop_front();
            }
        }
    }

    fn take_buffer(&mut self, len: usize) -> Vec<u8> {
        while let Some(i) = self.pool.iter().position(|f| Arc::strong_count(f) == 1) {
            let Some(frame) = self.pool.remove(i) else { break };
            if let Ok(frame) = Arc::try_unwrap(frame) {
                let mut v = frame.bgra;
                if v.len() != len {
                    v.clear();
                    v.resize(len, 0);
                }
                return v;
            }
        }
        vec![0; len]
    }
}

/// Largest even size <= `max` with the aspect ratio of `w`x`h`; never upscales.
fn fit_within(w: u32, h: u32, max: Option<(u32, u32)>) -> (u32, u32) {
    let Some((mw, mh)) = max else { return (w, h) };
    if w <= mw && h <= mh {
        return (w, h);
    }
    let scale = f64::min(mw as f64 / w as f64, mh as f64 / h as f64);
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (even(w as f64 * scale), even(h as f64 * scale))
}

#[cfg(test)]
mod tests {
    use super::*;
    use livekit::webrtc::prelude::I420Buffer;

    #[test]
    fn fit_within_keeps_aspect_and_never_upscales() {
        assert_eq!(fit_within(1920, 1080, None), (1920, 1080));
        assert_eq!(fit_within(1280, 720, Some((1920, 1080))), (1280, 720));
        assert_eq!(fit_within(1920, 1080, Some((640, 640))), (640, 360));
        assert_eq!(fit_within(1920, 1080, Some((960, 200))), (354, 200));
        assert_eq!(fit_within(3, 3, Some((1, 1))), (2, 2));
    }

    /// Verifies that libwebrtc's `VideoFormatType::ARGB` yields `[B, G, R, A]` bytes,
    /// which is what gpui's BGRA textures expect.
    #[test]
    fn argb_format_is_bgra_bytes() {
        let (w, h) = (16u32, 16u32);
        let mut buf = I420Buffer::new(w, h);
        // BT.601 limited-range pure red.
        let (y, u, v) = buf.data_mut();
        y.fill(81);
        u.fill(90);
        v.fill(240);
        let mut out = vec![0u8; (w * h * 4) as usize];
        buf.to_argb(VideoFormatType::ARGB, &mut out, w * 4, w as i32, h as i32);
        let px = &out[..4];
        assert!(px[2] > 230 && px[1] < 30 && px[0] < 30 && px[3] == 255, "{px:?}");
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
