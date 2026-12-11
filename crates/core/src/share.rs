//! Screen sharing inside an already-joined room: publish a hardware-encoded
//! screen/window track (+ optional loopback audio) as the local participant,
//! with a local preview and live stats.
//!
//! CONTRACT (see docs/DESIGN.md). Bodies are owned by the "share" work package.

use anyhow::Result;
use livekit::prelude::LocalParticipant;

use crate::audio::AudioTarget;
use crate::sources::CaptureTarget;
use crate::video::{VideoInfo, VideoOptions};
use crate::view::{FrameMailbox, VideoFrame};

#[derive(Debug, Clone)]
pub struct ShareOptions {
    pub video: VideoOptions,
    pub audio: Option<AudioTarget>,
    pub audio_bitrate_bps: u32,
    /// Also send a low layer (e.g. 360p) so weak viewers can fall back.
    pub simulcast: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ShareStats {
    pub fps: f64,
    pub video_kbps: f64,
    pub target_kbps: u32,
    pub keyframes: u64,
    pub audio: bool,
}

/// Why a running share stopped by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareEnd {
    /// The shared window was closed or the monitor removed.
    SourceClosed,
    Error(String),
}

pub struct ScreenShare {
    // Implementation-defined fields.
}

impl ScreenShare {
    /// Starts capture + encode and publishes `TrackSource::Screenshare`
    /// (and `ScreenshareAudio` when `opts.audio` is set).
    pub async fn start(_participant: &LocalParticipant, _opts: ShareOptions) -> Result<Self> {
        todo!("work package: share")
    }

    pub fn info(&self) -> &VideoInfo {
        todo!("work package: share")
    }

    /// Stats since the previous call (call about once per second).
    pub fn stats(&mut self) -> ShareStats {
        todo!("work package: share")
    }

    /// Low-rate (about 5 fps, at most 640 px wide) BGRA preview of what is being sent.
    pub fn preview(&self) -> FrameMailbox {
        todo!("work package: share")
    }

    /// `Some` once the share ended on its own; the caller should then `stop` it.
    pub fn ended(&self) -> Option<ShareEnd> {
        todo!("work package: share")
    }

    /// Unpublishes the tracks and stops capture.
    pub async fn stop(self, _participant: &LocalParticipant) -> Result<()> {
        todo!("work package: share")
    }
}

/// One-shot capture of a source scaled to fit `max_width` x `max_height`,
/// for the source picker. Blocking; call from a worker thread.
pub fn thumbnail(_target: CaptureTarget, _max_width: u32, _max_height: u32) -> Result<VideoFrame> {
    todo!("work package: share")
}
