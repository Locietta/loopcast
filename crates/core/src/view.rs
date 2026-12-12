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
use livekit::webrtc::native::yuv_helper;
use livekit::webrtc::prelude::{BoxVideoFrame, RtcTrackState, VideoFormatType};
use livekit::webrtc::video_stream::native::NativeVideoStream;
use std::sync::OnceLock;
use std::task::{Context, Poll, Wake, Waker as TaskWaker};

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
    /// The decode thread, unparked to stop it.
    thread: OnceLock<std::thread::Thread>,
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
        if let Some(t) = self.thread.get() {
            t.unpark();
        }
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
/// drives the [`NativeVideoStream`] and converts only the newest decoded frame
/// from I420 to BGRA, so a slow consumer never builds a backlog and nothing runs
/// on the tokio workers.
#[derive(Clone)]
pub struct RemoteVideo {
    pub mailbox: FrameMailbox,
    shared: Arc<Shared>,
    _stop: Arc<StopOnDrop>,
}

impl RemoteVideo {
    /// Spawns the decode/convert work (YUV->BGRA conversion must run off
    /// the async workers, e.g. via `spawn_blocking` or a dedicated thread).
    ///
    /// The work runs on a dedicated OS thread and needs no runtime: the stream is
    /// waker-driven, and avoiding tokio timers means a runtime shutting down
    /// before the last `RemoteVideo` is dropped cannot panic the thread. `_rt`
    /// is kept for the contract.
    pub fn start(track: RemoteVideoTrack, _rt: &tokio::runtime::Handle) -> Self {
        Self::start_rtc(track.rtc_track())
    }

    pub(crate) fn start_rtc(track: livekit::webrtc::prelude::RtcVideoTrack) -> Self {
        let mailbox = FrameMailbox::new();
        let shared = Arc::new(Shared {
            thread: OnceLock::new(),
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
        let (mb, sh) = (mailbox.clone(), shared.clone());
        let spawned = std::thread::Builder::new()
            .name(format!("loopcast-video-{}", track.id()))
            .spawn(move || {
                decode_loop(track, mb, &sh);
                sh.ended.store(true, Ordering::Release);
            });
        match spawned {
            Ok(handle) => {
                let _ = shared.thread.set(handle.thread().clone());
                // A stop requested before `thread` was set must not be lost.
                if shared.stopping.load(Ordering::Acquire) {
                    handle.thread().unpark();
                }
            }
            Err(e) => {
                log::error!("cannot start video decode thread: {e}");
                shared.ended.store(true, Ordering::Release);
            }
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

/// Wakes the decode thread when the stream has a frame.
struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn decode_loop(rtc: livekit::webrtc::prelude::RtcVideoTrack, mailbox: FrameMailbox, shared: &Shared) {
    // The default queue keeps only the newest decoded frame, so frames that
    // arrive while we convert replace each other instead of piling up.
    let mut stream = NativeVideoStream::new(rtc.clone());
    let waker = TaskWaker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut checked = Instant::now();
    let mut converter = Converter::default();
    while !shared.stopping.load(Ordering::Acquire) {
        if checked.elapsed() >= END_POLL {
            checked = Instant::now();
            if rtc.state() == RtcTrackState::Ended {
                break;
            }
        }
        match stream.poll_next_unpin(&mut cx) {
            Poll::Ready(Some(frame)) => {
                shared.decoded.fetch_add(1, Ordering::Relaxed);
                let (w, h) = (frame.buffer.width(), frame.buffer.height());
                shared.size.store(pack(w, h), Ordering::Relaxed);
                let max = unpack(shared.max_size.load(Ordering::Relaxed));
                let max = (max.0 > 0).then_some(max);
                converter.convert_and_push(&frame, max, &mailbox);
                shared.shown.fetch_add(1, Ordering::Relaxed);
            }
            Poll::Ready(None) => break,
            // Woken by a new frame or by `request_stop`; the timeout drives the
            // end-of-track check.
            Poll::Pending => std::thread::park_timeout(END_POLL),
        }
    }
    log::debug!("video decode for track {} stopped", rtc.id());
}

/// Converts decoded frames to BGRA, recycling pixel buffers of earlier frames
/// once no consumer holds them any more.
#[derive(Default)]
struct Converter {
    pool: VecDeque<Arc<VideoFrame>>,
    /// Downscaled I420 planes.
    small: [Vec<u8>; 3],
}

impl Converter {
    fn convert_and_push(&mut self, frame: &BoxVideoFrame, max: Option<(u32, u32)>, mailbox: &FrameMailbox) {
        let buffer = &frame.buffer;
        let (sw, sh) = (buffer.width(), buffer.height());
        if sw == 0 || sh == 0 {
            return;
        }
        let k = downscale_factor(sw, sh, max);
        let (dw, dh) = if k == 1 {
            (sw, sh)
        } else {
            ((sw / k) & !1, (sh / k) & !1)
        };
        let mut bgra = self.take_buffer(dw as usize * dh as usize * 4);
        // libyuv "ARGB" is little-endian 0xAARRGGBB, i.e. bytes [B, G, R, A].
        if k == 1 {
            buffer.to_argb(VideoFormatType::ARGB, &mut bgra, dw * 4, dw as i32, dh as i32);
        } else {
            // libwebrtc's `scale` copies the frame and runs libyuv's box filter,
            // which costs more than converting at full size; decimating straight
            // from the decoder's planes is much cheaper.
            let copied;
            let i420 = match buffer.as_i420() {
                Some(b) => b,
                None => {
                    copied = buffer.to_i420();
                    &copied
                }
            };
            let (y, u, v) = i420.data();
            let (sy, su, sv) = i420.strides();
            let (k, dw, dh) = (k as usize, dw as usize, dh as usize);
            let [py, pu, pv] = &mut self.small;
            decimate(y, sy as usize, k, dw, dh, py);
            decimate(u, su as usize, k, dw / 2, dh / 2, pu);
            decimate(v, sv as usize, k, dw / 2, dh / 2, pv);
            yuv_helper::i420_to_argb(
                py,
                dw as u32,
                pu,
                (dw / 2) as u32,
                pv,
                (dw / 2) as u32,
                &mut bgra,
                dw as u32 * 4,
                dw as i32,
                dh as i32,
            );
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

/// Largest integer factor that keeps `w`x`h` at least as large as the hint in
/// both dimensions (the GPU does the remaining, fractional scaling).
fn downscale_factor(w: u32, h: u32, max: Option<(u32, u32)>) -> u32 {
    let Some((mw, mh)) = max else { return 1 };
    (w / mw.max(1)).min(h / mh.max(1)).clamp(1, (w / 2).min(h / 2).max(1))
}

/// Downscales an 8-bit plane by the integer factor `k` into a tightly packed
/// `dw`×`dh` plane. Each output pixel is the average of the 2×2 block at the
/// centre of its `k`×`k` cell: an exact box filter for `k == 2` (the common
/// grid case) and a cheap, slightly aliased one beyond, which is fine for tiles.
fn decimate(src: &[u8], stride: usize, k: usize, dw: usize, dh: usize, dst: &mut Vec<u8>) {
    dst.resize(dw * dh, 0);
    let off = (k - 2) / 2;
    for (dy, out) in dst.chunks_exact_mut(dw).enumerate() {
        let y0 = dy * k + off;
        let r0 = &src[y0 * stride..][..dw * k];
        let r1 = &src[(y0 + 1) * stride..][..dw * k];
        if k == 2 {
            for ((o, a), b) in out.iter_mut().zip(r0.as_chunks::<2>().0).zip(r1.as_chunks::<2>().0) {
                *o = ((a[0] as u16 + a[1] as u16 + b[0] as u16 + b[1] as u16 + 2) >> 2) as u8;
            }
        } else {
            for (dx, o) in out.iter_mut().enumerate() {
                let x = dx * k + off;
                *o = ((r0[x] as u16 + r0[x + 1] as u16 + r1[x] as u16 + r1[x + 1] as u16 + 2) >> 2) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use livekit::webrtc::prelude::I420Buffer;
    use livekit::webrtc::video_frame::native::VideoFrameBufferExt;

    #[test]
    fn downscale_factor_never_goes_below_the_hint() {
        assert_eq!(downscale_factor(1920, 1080, None), 1);
        assert_eq!(downscale_factor(1280, 720, Some((1920, 1080))), 1);
        assert_eq!(downscale_factor(1920, 1080, Some((950, 530))), 2);
        assert_eq!(downscale_factor(1920, 1080, Some((640, 360))), 3);
        assert_eq!(downscale_factor(1920, 1080, Some((640, 1080))), 1);
        assert_eq!(downscale_factor(4, 4, Some((1, 1))), 2);
    }

    #[test]
    fn decimate_averages_blocks() {
        // 4x2 plane with stride 5 -> 2x1.
        let src = [10, 20, 30, 40, 0, 30, 40, 50, 60, 0];
        let mut dst = Vec::new();
        decimate(&src, 5, 2, 2, 1, &mut dst);
        assert_eq!(dst, [25, 45]);
        // 6x3 -> 2x1 with k = 3 samples the 2x2 block at the cell origin.
        let src = [1, 3, 0, 5, 7, 0, 5, 7, 0, 9, 11, 0, 0, 0, 0, 0, 0, 0];
        decimate(&src, 6, 3, 2, 1, &mut dst);
        assert_eq!(dst, [4, 8]);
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

    /// `cargo test -p loopcast-core --release -- --ignored --nocapture convert_cost`
    #[test]
    #[ignore = "benchmark"]
    fn convert_cost() {
        use livekit::webrtc::prelude::{VideoFrame as RtcFrame, VideoRotation};
        for (w, h, max) in [
            (1920, 1080, None),
            (1280, 720, None),
            (1920, 1080, Some((950, 530))),
            (1920, 1080, Some((640, 360))),
            (1920, 1080, Some((400, 225))),
        ] {
            let mut buf = I420Buffer::new(w, h);
            let (y, u, v) = buf.data_mut();
            y.iter_mut().enumerate().for_each(|(i, p)| *p = (i % 251) as u8);
            u.fill(100);
            v.fill(150);
            let frame: BoxVideoFrame = RtcFrame {
                rotation: VideoRotation::VideoRotation0,
                timestamp_us: 0,
                frame_metadata: None,
                buffer: Box::new(buf),
            };
            let mailbox = FrameMailbox::new();
            let mut conv = Converter::default();
            let n = 200;
            let t = Instant::now();
            for _ in 0..n {
                conv.convert_and_push(&frame, max, &mailbox);
            }
            let per = t.elapsed().as_secs_f64() * 1000.0 / n as f64;
            let out = mailbox.latest().unwrap().1;
            println!("{w}x{h} -> {}x{}: {per:.2} ms/frame", out.width, out.height);
        }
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
