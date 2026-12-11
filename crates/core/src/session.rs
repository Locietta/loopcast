//! A publishing session: join a LiveKit room as a separate "screen" participant
//! and publish hardware-encoded video plus loopback audio.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use livekit::options::{AudioEncoding, TrackPublishOptions, VideoCodec, VideoEncoderBackend, VideoEncoding};
use livekit::prelude::*;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::AudioSourceOptions;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::video_frame::{EncodedFrameType, EncodedVideoCodec, EncodedVideoFrame};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
use log::{info, warn};
use tokio::sync::{mpsc, watch};

use crate::audio::{AudioCapture, AudioTarget, CHANNELS, CHUNK_SAMPLES, SAMPLE_RATE};
use crate::encoder::EncodedFrame;
use crate::token;
use crate::video::{VideoInfo, VideoOptions, VideoPipeline, VideoSink};

#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// LiveKit Meet site used to obtain a token, e.g. `https://meet.example.com`.
    pub meet_url: String,
    pub room: String,
    /// Display name in the room, e.g. "loia (screen)".
    pub name: String,
    pub video: VideoOptions,
    pub audio: Option<AudioTarget>,
    pub audio_bitrate_bps: u32,
}

#[derive(Debug, Clone)]
pub enum SessionStatus {
    Connecting,
    Live { video: VideoInfo, audio: bool },
    Stats(SessionStats),
    Ended(Option<String>),
}

#[derive(Debug, Clone, Default)]
pub struct SessionStats {
    pub fps: f64,
    pub video_kbps: f64,
    pub target_kbps: u32,
    pub keyframes: u64,
    pub audio_chunks: u64,
}

struct LiveKitSink {
    source: NativeVideoSource,
}

impl VideoSink for LiveKitSink {
    fn frame(&mut self, f: &EncodedFrame, timestamp_us: i64, width: u32, height: u32) {
        let frame = EncodedVideoFrame {
            codec: EncodedVideoCodec::H264,
            payload: &f.data,
            timestamp_us,
            frame_type: if f.keyframe {
                EncodedFrameType::Key
            } else {
                EncodedFrameType::Delta
            },
            resolution: VideoResolution { width, height },
            frame_metadata: None,
        };
        self.source.capture_encoded_frame(&frame);
    }

    fn keyframe_requested(&mut self) -> bool {
        self.source.take_keyframe_request()
    }

    fn target_bitrate(&mut self) -> Option<u32> {
        self.source
            .take_rate_control_request()
            .filter(|r| r.target_bitrate_bps > 0)
            .map(|r| r.target_bitrate_bps.min(u32::MAX as u64) as u32)
    }
}

/// Runs until `stop` becomes true, the room disconnects, or capture ends.
pub async fn run(
    config: SessionConfig,
    mut stop: watch::Receiver<bool>,
    status: impl Fn(SessionStatus) + Send + Sync + 'static,
) -> Result<()> {
    status(SessionStatus::Connecting);
    let details = token::fetch(&config.meet_url, &config.room, &config.name).await?;

    let mut options = RoomOptions::default();
    options.auto_subscribe = false;
    let (room, mut events) = Room::connect(&details.server_url, &details.participant_token, options)
        .await
        .with_context(|| format!("connecting to {}", details.server_url))?;
    info!("joined room {} as {}", details.room_name, details.participant_name);

    // The pass-through sender only learns the real size from the frames, but the
    // published track advertises it, so start the pipeline first.
    let source_slot: Arc<Mutex<Option<NativeVideoSource>>> = Arc::default();
    let pipeline = {
        let slot = source_slot.clone();
        struct Deferred(Arc<Mutex<Option<NativeVideoSource>>>, Option<LiveKitSink>);
        impl VideoSink for Deferred {
            fn frame(&mut self, f: &EncodedFrame, ts: i64, w: u32, h: u32) {
                if self.1.is_none() {
                    self.1 = self.0.lock().unwrap().clone().map(|source| LiveKitSink { source });
                }
                if let Some(s) = &mut self.1 {
                    s.frame(f, ts, w, h);
                }
            }
            fn keyframe_requested(&mut self) -> bool {
                self.1.as_mut().is_some_and(|s| s.keyframe_requested())
            }
            fn target_bitrate(&mut self) -> Option<u32> {
                self.1.as_mut().and_then(|s| s.target_bitrate())
            }
        }
        let opts = config.video.clone();
        tokio::task::spawn_blocking(move || VideoPipeline::start(opts, Deferred(slot, None))).await??
    };
    let info = pipeline.info.clone();

    let source = NativeVideoSource::new_encoded(VideoResolution {
        width: info.width,
        height: info.height,
    });
    let track = LocalVideoTrack::create_video_track("screen", RtcVideoSource::Native(source.clone()));
    room.local_participant()
        .publish_track(
            LocalTrack::Video(track),
            TrackPublishOptions {
                source: TrackSource::Screenshare,
                video_codec: VideoCodec::H264,
                video_encoder: VideoEncoderBackend::PreEncoded,
                simulcast: false,
                video_encoding: Some(VideoEncoding {
                    max_bitrate: config.video.max_bitrate_bps as u64,
                    max_framerate: config.video.fps as f64,
                }),
                ..Default::default()
            },
        )
        .await
        .context("publishing video")?;
    *source_slot.lock().unwrap() = Some(source);

    let audio_chunks = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (_audio_capture, audio_task) = match config.audio {
        None => (None, None),
        Some(target) => {
            let source = NativeAudioSource::new(
                AudioSourceOptions {
                    echo_cancellation: false,
                    noise_suppression: false,
                    auto_gain_control: false,
                },
                SAMPLE_RATE,
                CHANNELS,
                0,
            );
            let track = LocalAudioTrack::create_audio_track("screen-audio", RtcAudioSource::Native(source.clone()));
            room.local_participant()
                .publish_track(
                    LocalTrack::Audio(track),
                    TrackPublishOptions {
                        source: TrackSource::ScreenshareAudio,
                        audio_encoding: Some(AudioEncoding {
                            max_bitrate: config.audio_bitrate_bps as u64,
                        }),
                        dtx: false,
                        red: false,
                        ..Default::default()
                    },
                )
                .await
                .context("publishing audio")?;
            let (tx, mut rx) = mpsc::channel::<Vec<i16>>(100);
            let capture = AudioCapture::start(target, move |chunk| {
                let _ = tx.try_send(chunk);
            })?;
            let chunks = audio_chunks.clone();
            let task = tokio::spawn(async move {
                while let Some(chunk) = rx.recv().await {
                    let frame = AudioFrame {
                        data: chunk.into(),
                        sample_rate: SAMPLE_RATE,
                        num_channels: CHANNELS,
                        samples_per_channel: (CHUNK_SAMPLES / CHANNELS as usize) as u32,
                    };
                    if let Err(e) = source.capture_frame(&frame).await {
                        warn!("audio frame rejected: {e}");
                    }
                    chunks.fetch_add(1, Ordering::Relaxed);
                }
            });
            (Some(capture), Some(task))
        }
    };
    status(SessionStatus::Live {
        video: info,
        audio: audio_task.is_some(),
    });

    let stats = pipeline.stats.clone();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let (mut last_frames, mut last_bytes, mut last_at) = (0u64, 0u64, Instant::now());
    let result: Result<()> = loop {
        tokio::select! {
            _ = stop.changed() => if *stop.borrow() { break Ok(()) },
            ev = events.recv() => match ev {
                Some(RoomEvent::Disconnected { reason }) => break Err(anyhow::anyhow!("disconnected: {reason:?}")),
                Some(_) => {}
                None => break Err(anyhow::anyhow!("room event stream ended")),
            },
            _ = tick.tick() => {
                if !pipeline.is_running() {
                    break Err(anyhow::anyhow!("video capture ended"));
                }
                let frames = stats.frames.load(Ordering::Relaxed);
                let bytes = stats.bytes.load(Ordering::Relaxed);
                let dt = last_at.elapsed().as_secs_f64().max(0.001);
                status(SessionStatus::Stats(SessionStats {
                    fps: (frames - last_frames) as f64 / dt,
                    video_kbps: (bytes - last_bytes) as f64 * 8.0 / 1000.0 / dt,
                    target_kbps: (stats.bitrate_bps.load(Ordering::Relaxed) / 1000) as u32,
                    keyframes: stats.keyframes.load(Ordering::Relaxed),
                    audio_chunks: audio_chunks.load(Ordering::Relaxed),
                }));
                (last_frames, last_bytes, last_at) = (frames, bytes, Instant::now());
            }
        }
    };

    let video_result = tokio::task::spawn_blocking(move || pipeline.stop()).await?;
    drop(_audio_capture);
    if let Some(t) = audio_task {
        t.abort();
    }
    let _ = room.close().await;
    let err = result
        .as_ref()
        .err()
        .map(|e| format!("{e:#}"))
        .or_else(|| video_result.as_ref().err().map(|e| format!("{e:#}")));
    status(SessionStatus::Ended(err));
    result.and(video_result)
}
