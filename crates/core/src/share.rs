//! Publish a screen share and capture source-picker thumbnails on Windows.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use livekit::options::{
    AudioEncoding, DegradationPreference, TrackPublishOptions, VideoCodec, VideoEncoderBackend, VideoEncoding,
};
use livekit::prelude::*;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::{AudioSourceOptions, native::NativeAudioSource};
use livekit::webrtc::stats::{QualityLimitationReason, RtcStats};
use livekit::webrtc::video_frame::{EncodedFrameType, EncodedVideoCodec, EncodedVideoFrame};
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution, native::NativeVideoSource};
use tokio::sync::watch;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::IsIconic;

use crate::audio::{AudioCapture, AudioTarget, CHANNELS, CHUNK_SAMPLES, SAMPLE_RATE};
use crate::capture::{Capture, SourceClosed};
use crate::com::MtaUsage;
use crate::convert::{BgraReadback, fit_bgra};
use crate::encoder::EncodedFrame;
use crate::gpu::Gpu;
use crate::sources::CaptureTarget;
use crate::video::{VideoInfo, VideoOptions, VideoPipeline, VideoSink};
use crate::view::{FrameMailbox, VideoFrame};

#[derive(Debug, Clone)]
pub struct ShareOptions {
    pub video: VideoOptions,
    pub audio: Option<AudioTarget>,
    pub audio_bitrate_bps: u32,
    /// Aggregate upstream budget for P2P only, including audio and transport headroom.
    pub p2p_upload_bps: u32,
    // No simulcast: the PreEncoded passthrough encoder only supports a single
    // L1T1 layer. Congestion control drives the encoder bitrate instead.
}

#[derive(Debug, Clone, Default)]
pub struct ShareStats {
    pub fps: f64,
    pub video_kbps: f64,
    /// Latest feedback target, including zero when the sender is paused.
    pub target_kbps: u32,
    pub encoder_kbps: u32,
    pub keyframes: u64,
    pub last_keyframe_bytes: u64,
    pub audio: bool,
}

/// Cumulative counters for the single outbound screen-video SSRC.
#[derive(Debug, Clone)]
pub struct OutboundVideoStats {
    pub ssrc: u32,
    pub codec: Option<String>,
    pub frames_sent: u32,
    pub keyframes_encoded: u32,
    pub bytes_sent: u64,
    pub target_bps: f64,
    pub quality_limitation: QualityLimitationReason,
}

/// Why a running share stopped by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareEnd {
    /// The shared window was closed or the monitor removed.
    SourceClosed,
    Error(String),
}

/// Each active viewer has a WebRTC sender with independent feedback.
/// Keep one hardware encoder and avoid retaining disconnected senders.
#[derive(Clone)]
pub(crate) struct Feed {
    pub audio: Option<NativeAudioSource>,
    pub bitrate: u32,
    pub fps: u32,
    resolution: VideoResolution,
    outputs: Outputs,
}
struct Output {
    source: Weak<NativeVideoSource>,
    rate: Option<u32>,
}
#[derive(Default)]
struct Audience {
    outputs: Vec<Output>,
    budget: Option<UploadBudget>,
}
type Outputs = Arc<parking_lot::Mutex<Audience>>;

struct UploadBudget {
    total: u32,
    peers: u32,
    device_audio: bool,
}

impl UploadBudget {
    fn per_viewer(&self, viewers: u32) -> u32 {
        // This is an encoder target, not a traffic shaper. Keep room for RTP,
        // EasyTier and retransmits, then reserve voice even for non-viewers.
        let available = (self.total / 10 * 9).saturating_sub(self.peers * 128_000);
        let device = if self.device_audio { 160_000 } else { 0 };
        (available / viewers.max(1)).saturating_sub(device).max(64_000)
    }
}

impl Audience {
    fn target(&self) -> Option<u32> {
        let mut rates = self.outputs.iter().filter_map(|output| output.rate);
        let feedback = rates.clone().filter(|rate| *rate > 0).min().or_else(|| rates.next());
        let Some(budget) = &self.budget else { return feedback };
        if self.outputs.is_empty() {
            return Some(0);
        }
        let cap = budget.per_viewer(self.outputs.len() as u32);
        Some(feedback.unwrap_or(cap).min(cap))
    }
}

impl Feed {
    pub fn set_peer_count(&self, peers: usize) {
        if let Some(budget) = &mut self.outputs.lock().budget {
            budget.peers = peers as u32;
        }
    }

    pub fn start_bitrate(&self) -> u32 {
        let audience = self.outputs.lock();
        audience.budget.as_ref().map_or(self.bitrate, |budget| {
            self.bitrate.min(budget.per_viewer(audience.outputs.len() as u32))
        })
    }

    pub fn subscribe(&self) -> Arc<NativeVideoSource> {
        let source = Arc::new(NativeVideoSource::new_encoded(self.resolution.clone()));
        self.outputs.lock().outputs.push(Output {
            source: Arc::downgrade(&source),
            rate: None,
        });
        source
    }
}

struct VideoOutputs(Outputs, Option<u32>);
impl VideoOutputs {
    fn active(&self) -> Vec<Arc<NativeVideoSource>> {
        let mut audience = self.0.lock();
        let outputs = &mut audience.outputs;
        outputs.retain(|s| s.source.strong_count() > 0);
        outputs.iter().filter_map(|s| s.source.upgrade()).collect()
    }
}

impl VideoSink for VideoOutputs {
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
        for source in self.active() {
            source.capture_encoded_frame(&frame);
        }
    }

    fn keyframe_requested(&mut self) -> bool {
        // Drain all requests even if the first viewer asked for an IDR.
        let mut requested = false;
        for output in self.active() {
            requested |= output.take_keyframe_request();
        }
        requested
    }

    fn idle(&self) -> bool {
        let audience = self.0.lock();
        audience.budget.is_some() && audience.outputs.is_empty()
    }

    fn target_bitrate(&mut self) -> Option<u32> {
        // Feedback arrives at different times per viewer. Preserve each last
        // estimate, but a paused viewer must not stall everyone else's feed.
        let mut audience = self.0.lock();
        audience.outputs.retain_mut(|output| {
            let Some(source) = output.source.upgrade() else {
                return false;
            };
            if let Some(r) = source.take_rate_control_request() {
                output.rate = Some(r.target_bitrate_bps.min(u32::MAX as u64) as u32);
            }
            true
        });
        let next = audience.target();
        if self.1 == next {
            return None;
        }
        self.1 = next;
        next
    }
}

fn report_end(tx: &watch::Sender<Option<ShareEnd>>, reason: ShareEnd) {
    tx.send_if_modified(|value| {
        if value.is_some() {
            return false;
        }
        *value = Some(reason);
        true
    });
}

struct CaptureWorkers {
    video: VideoPipeline,
    audio: Option<AudioCapture>,
}

impl CaptureWorkers {
    async fn stop(self) -> Result<()> {
        tokio::task::spawn_blocking(move || {
            drop(self.audio);
            self.video.stop()
        })
        .await?
    }
}

pub struct ScreenShare {
    workers: CaptureWorkers,
    pub(crate) feed: Feed,
    _published: Option<Arc<NativeVideoSource>>,
    tracks: Vec<LocalTrack>,
    preview: FrameMailbox,
    ended: watch::Receiver<Option<ShareEnd>>,
    previous: Mutex<(Instant, u64, u64)>,
}

impl ScreenShare {
    /// Starts capturing and publishes both tracks as the supplied participant.
    pub async fn start(participant: &LocalParticipant, opts: ShareOptions) -> Result<Self> {
        Self::capture(Some(participant), opts).await
    }

    pub(crate) async fn capture(participant: Option<&LocalParticipant>, opts: ShareOptions) -> Result<Self> {
        let video_publish = TrackPublishOptions {
            source: TrackSource::Screenshare,
            video_codec: VideoCodec::H264,
            video_encoder: VideoEncoderBackend::PreEncoded,
            simulcast: false,
            // Dropping an encoded delta frame breaks the downstream reference
            // chain. Apply congestion feedback at the MFT before encoding.
            degradation_preference: Some(DegradationPreference::MaintainFramerateAndResolution),
            video_encoding: Some(VideoEncoding {
                max_bitrate: opts.video.max_bitrate_bps as u64,
                max_framerate: opts.video.fps as f64,
            }),
            ..Default::default()
        };
        let audio_publish = TrackPublishOptions {
            source: TrackSource::ScreenshareAudio,
            audio_encoding: Some(AudioEncoding {
                max_bitrate: opts.audio_bitrate_bps as u64,
            }),
            dtx: false,
            red: false,
            ..Default::default()
        };
        let preview = FrameMailbox::new();
        let worker_preview = preview.clone();
        let (tx, ended) = watch::channel(None);
        let rt = tokio::runtime::Handle::current();
        let budget = participant.is_none().then_some(UploadBudget {
            total: opts.p2p_upload_bps,
            peers: 0,
            device_audio: opts.audio.is_some(),
        });
        let (workers, feed) = tokio::task::spawn_blocking(move || -> Result<_> {
            let outputs = Outputs::default();
            outputs.lock().budget = budget;
            let sink = VideoOutputs(outputs.clone(), None);
            let bitrate = opts.video.max_bitrate_bps;
            let fps = opts.video.fps;
            let video_end = tx.clone();
            let video = VideoPipeline::start_observed(
                opts.video,
                Some(worker_preview),
                move |_| sink,
                move |result| {
                    if let Err(e) = result {
                        let reason = if e.is::<SourceClosed>() {
                            ShareEnd::SourceClosed
                        } else {
                            ShareEnd::Error(format!("{e:#}"))
                        };
                        report_end(&video_end, reason);
                    }
                },
            )?;
            let mut feed = Feed {
                outputs,
                bitrate,
                fps,
                audio: None,
                resolution: VideoResolution {
                    width: video.info.width,
                    height: video.info.height,
                },
            };
            let audio = if let Some(target) = opts.audio {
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
                feed.audio = Some(source.clone());
                Some(AudioCapture::start_observed(
                    target,
                    move |chunk| {
                        // With queue_size_ms = 0 capture completes synchronously on this WASAPI thread.
                        rt.block_on(source.capture_frame(&AudioFrame {
                            data: chunk.into(),
                            sample_rate: SAMPLE_RATE,
                            num_channels: CHANNELS,
                            samples_per_channel: (CHUNK_SAMPLES / CHANNELS as usize) as u32,
                        }))
                        .context("submitting screen audio")
                    },
                    move |err| report_end(&tx, ShareEnd::Error(format!("{err:#}"))),
                )?)
            } else {
                None
            };
            Ok((CaptureWorkers { video, audio }, feed))
        })
        .await??;

        let mut tracks = Vec::with_capacity(2);
        let mut published = None;
        if let Some(participant) = participant {
            let source = feed.subscribe();
            let video = LocalTrack::Video(LocalVideoTrack::create_video_track(
                "screen",
                RtcVideoSource::Native((*source).clone()),
            ));
            published = Some(source);
            let audio = feed.audio.clone().map(|source| {
                LocalTrack::Audio(LocalAudioTrack::create_audio_track(
                    "screen-audio",
                    RtcAudioSource::Native(source),
                ))
            });
            for (track, options) in [(Some(video), video_publish), (audio, audio_publish)] {
                let Some(track) = track else { continue };
                if let Err(e) = participant.publish_track(track.clone(), options).await {
                    let rollback = unpublish(participant, &tracks).await;
                    let _ = workers.stop().await;
                    rollback.context(format!("rolling back failed publication ({e})"))?;
                    return Err(e).context("publishing screen share");
                }
                tracks.push(track);
            }
        }
        let stats = &workers.video.stats;
        let previous = Mutex::new((Instant::now(), stats.frames.load(Relaxed), stats.bytes.load(Relaxed)));
        Ok(Self {
            workers,
            feed,
            _published: published,
            tracks,
            preview,
            ended,
            previous,
        })
    }

    pub fn info(&self) -> &VideoInfo {
        &self.workers.video.info
    }

    /// Stats since the previous call.
    pub fn stats(&self) -> ShareStats {
        let stats = &self.workers.video.stats;
        let mut previous = self.previous.lock().unwrap();
        let now = Instant::now();
        let frames = stats.frames.load(Relaxed);
        let bytes = stats.bytes.load(Relaxed);
        let dt = now.duration_since(previous.0).as_secs_f64().max(f64::EPSILON);
        let result = ShareStats {
            fps: (frames - previous.1) as f64 / dt,
            video_kbps: (bytes - previous.2) as f64 * 0.008 / dt,
            target_kbps: (stats.target_bps.load(Relaxed) / 1000) as u32,
            encoder_kbps: (stats.bitrate_bps.load(Relaxed) / 1000) as u32,
            keyframes: stats.keyframes.load(Relaxed),
            last_keyframe_bytes: stats.last_keyframe_bytes.load(Relaxed),
            audio: self.workers.audio.is_some(),
        };
        *previous = (now, frames, bytes);
        result
    }

    /// A sender may have no outbound report yet while its publication is negotiating.
    pub async fn outbound_video_stats(&self) -> Result<Option<OutboundVideoStats>> {
        let track = self
            .tracks
            .iter()
            .find(|t| matches!(t, LocalTrack::Video(_)))
            .context("missing screen video track")?;
        let report = track.get_stats().await?;
        for entry in &report {
            let RtcStats::OutboundRtp(rtp) = entry else { continue };
            if rtp.stream.kind != "video" {
                continue;
            }
            let codec = report.iter().find_map(|entry| match entry {
                RtcStats::Codec(c) if c.rtc.id == rtp.stream.codec_id => Some(c.codec.mime_type.clone()),
                _ => None,
            });
            // Retransmission/FEC SSRCs can carry bytes without encoding frames.
            if codec.as_ref().is_some_and(|mime| {
                matches!(
                    mime.to_ascii_lowercase().as_str(),
                    "video/rtx" | "video/red" | "video/ulpfec" | "video/flexfec-03"
                )
            }) {
                continue;
            }
            return Ok(Some(OutboundVideoStats {
                ssrc: rtp.stream.ssrc,
                codec,
                frames_sent: rtp.outbound.frames_sent,
                keyframes_encoded: rtp.outbound.key_frames_encoded,
                bytes_sent: rtp.sent.bytes_sent,
                target_bps: rtp.outbound.target_bitrate,
                quality_limitation: rtp.outbound.quality_limitation_reason,
            }));
        }
        Ok(None)
    }

    pub fn preview(&self) -> FrameMailbox {
        self.preview.clone()
    }

    pub fn ended(&self) -> Option<ShareEnd> {
        self.ended.borrow().clone()
    }

    pub async fn wait_ended(&self) -> ShareEnd {
        let mut rx = self.ended.clone();
        match rx.wait_for(Option::is_some).await {
            Ok(reason) => reason.clone().unwrap(),
            Err(_) => ShareEnd::Error("capture worker exited".into()),
        }
    }

    pub async fn stop(self, participant: &LocalParticipant) -> Result<()> {
        let unpublished = unpublish(participant, &self.tracks).await;
        let stopped = self.workers.stop().await;
        self.preview.clear();
        unpublished?;
        match stopped {
            Err(e) if e.is::<SourceClosed>() => Ok(()),
            result => result,
        }
    }
}

async fn unpublish(participant: &LocalParticipant, tracks: &[LocalTrack]) -> Result<()> {
    let mut first_error = None;
    for track in tracks.iter().rev() {
        // Full reconnect updates the SID on the same track handle.
        if let Err(e) = participant.unpublish_track(&track.sid()).await {
            first_error.get_or_insert(e);
        }
    }
    first_error.map_or(Ok(()), |e| Err(e).context("unpublishing screen share"))
}

/// Owns a reusable D3D11 device. Run captures on a blocking worker.
pub struct Thumbnailer {
    gpu: Gpu,
    _mta: MtaUsage,
}

impl Thumbnailer {
    pub fn new() -> Result<Self> {
        // Keep WinRT and its compositor connection warm between targets.
        let mta = MtaUsage::acquire()?;
        Ok(Self {
            gpu: Gpu::new(None)?,
            _mta: mta,
        })
    }

    pub fn capture(&mut self, target: CaptureTarget, max_width: u32, max_height: u32) -> Result<VideoFrame> {
        ensure!(max_width > 0 && max_height > 0, "empty thumbnail bounds");
        if let CaptureTarget::Window(h) = target
            && unsafe { IsIconic(HWND(h as *mut _)) }.as_bool()
        {
            bail!("window is minimized");
        }

        let capture = Capture::start(&self.gpu, target, false, 0)?;
        let frame = capture.slot.take(Duration::from_millis(180));
        capture.slot.check_error()?;
        let frame = frame.ok_or_else(|| anyhow!("no thumbnail frame within 180 ms"))?;
        let size = (frame.content_width, frame.content_height);
        let mut reader = BgraReadback::new(&self.gpu, size, fit_bgra(size, (max_width, max_height)))?;
        reader.submit(&frame, SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as i64)?;
        reader.finish(true)?.context("missing thumbnail readback")
    }
}

#[cfg(test)]
mod mesh_test;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_bitrate_reserves_audio_and_recovers_when_viewers_leave() {
        let mut audience = Audience {
            budget: Some(UploadBudget {
                total: 12_000_000,
                peers: 3,
                device_audio: true,
            }),
            ..Default::default()
        };
        assert_eq!(audience.target(), Some(0));
        for rate in [Some(8_000_000), None, Some(1_000_000)] {
            audience.outputs.push(Output {
                source: Weak::new(),
                rate,
            });
        }
        assert_eq!(audience.target(), Some(1_000_000));
        audience.outputs[2].rate = Some(0);
        assert_eq!(audience.target(), Some(3_312_000));
        audience.outputs.pop();
        assert_eq!(audience.target(), Some(5_048_000));
        audience.outputs.pop();
        assert_eq!(audience.target(), Some(8_000_000));
        audience.outputs[0].rate = Some(0);
        assert_eq!(audience.target(), Some(0));
        audience.outputs[0].rate = None;
        assert_eq!(audience.target(), Some(10_256_000));
        audience.budget = None;
        assert_eq!(audience.target(), None);
    }

    #[test]
    fn idle_is_distinct_from_a_paused_subscriber() {
        let outputs = Outputs::default();
        let mut sink = VideoOutputs(outputs.clone(), None);
        assert!(!sink.idle());
        outputs.lock().budget = Some(UploadBudget {
            total: 2_000_000,
            peers: 16,
            device_audio: false,
        });
        assert!(sink.idle());
        assert_eq!(sink.target_bitrate(), Some(0));
        let feed = Feed {
            outputs,
            audio: None,
            bitrate: 6_000_000,
            fps: 30,
            resolution: VideoResolution {
                width: 320,
                height: 180,
            },
        };
        let viewer = feed.subscribe();
        assert!(!sink.idle());
        assert_eq!(sink.target_bitrate(), Some(64_000));
        feed.set_peer_count(1);
        assert_eq!(sink.target_bitrate(), Some(1_672_000));
        drop(viewer);
        assert_eq!(sink.target_bitrate(), Some(0));
        assert!(sink.idle());
    }
}
