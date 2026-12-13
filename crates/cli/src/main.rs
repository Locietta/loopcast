mod voice_test;

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use loopcast_core::audio::AudioTarget;
use loopcast_core::encoder::{EncodedFrame, hardware_h264_encoders};
use loopcast_core::share::{ScreenShare, ShareEnd, ShareOptions, Thumbnailer};
use loopcast_core::sources::{self, CaptureTarget};
use loopcast_core::video::Profile;
use loopcast_core::video::{VideoOptions, VideoPipeline, VideoSink};
use loopcast_core::view::VideoFrame;

#[derive(Parser)]
#[command(version, about = "Share a screen or window with its audio to a LiveKit room")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args, Clone)]
struct SourceArgs {
    /// Monitor index from `list` (default: primary monitor)
    #[arg(long, conflicts_with = "window")]
    monitor: Option<usize>,
    /// Window: handle from `list`, or a case-insensitive title/exe substring
    #[arg(long)]
    window: Option<String>,
    /// 720p30, 720p60, 1080p30, 1080p60 or source (up to 1440p60)
    #[arg(long, default_value = "1080p30")]
    profile: String,
    /// Max video bitrate in Mbit/s (default depends on the profile)
    #[arg(long)]
    bitrate: Option<f64>,
    /// Hardware encoder index from `list`
    #[arg(long)]
    encoder: Option<usize>,
    #[arg(long)]
    no_cursor: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// 麦克风回听或 LiveKit 语音房间测试
    VoiceTest(voice_test::VoiceTest),
    /// List monitors, windows and hardware encoders
    List,
    /// Write picker thumbnails to a directory (all sources unless windows are specified)
    Thumbs {
        directory: PathBuf,
        /// Capture only these window handles (repeat for multiple windows)
        #[arg(long)]
        window: Vec<isize>,
    },
    /// Encode to a raw .h264 file (no network), to check capture and encoder
    Record {
        #[command(flatten)]
        src: SourceArgs,
        #[arg(long, default_value_t = 5)]
        seconds: u64,
        #[arg(long, default_value = "loopcast.h264")]
        out: String,
    },
    /// Publish to a LiveKit room through a LiveKit Meet site
    Publish {
        #[command(flatten)]
        src: SourceArgs,
        #[arg(long)]
        room: String,
        /// Display name in the room
        #[arg(long, default_value = "loopcast")]
        name: String,
        #[arg(long, env = "LOOPCAST_MEET_URL")]
        meet: String,
        /// app (the shared window's process), system, none, or exclude:<exe> (e.g. exclude:msedge.exe)
        #[arg(long, default_value = "auto")]
        audio: String,
        /// Stop after this many seconds
        #[arg(long)]
        seconds: Option<u64>,
    },
    /// Join a room as a viewer and report decoded video/audio (diagnostics)
    Watch {
        #[arg(long)]
        room: String,
        #[arg(long, env = "LOOPCAST_MEET_URL")]
        meet: String,
        #[arg(long, default_value_t = 20)]
        seconds: u64,
    },
}

async fn watch(room: String, meet: String, seconds: u64) -> Result<()> {
    use futures_util::StreamExt;
    use loopcast_core::livekit::prelude::*;
    use loopcast_core::livekit::webrtc::audio_stream::native::NativeAudioStream;
    use loopcast_core::view::RemoteVideo;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    let d = loopcast_core::token::fetch(&meet, &room, "loopcast-watch").await?;
    let (_room, mut events) = Room::connect(&d.server_url, &d.participant_token, RoomOptions::default()).await?;
    eprintln!("watching {room} for {seconds}s");
    let rt = tokio::runtime::Handle::current();
    let mut videos: Vec<(String, RemoteVideo)> = Vec::new();
    let audio_samples = Arc::new(AtomicU64::new(0));
    let audio_peak = Arc::new(AtomicU64::new(0));
    let deadline = tokio::time::sleep(Duration::from_secs(seconds));
    tokio::pin!(deadline);
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let mut la = 0u64;
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            _ = tick.tick() => {
                videos.retain(|(_, v)| !v.is_ended());
                for (who, v) in &videos {
                    let s = v.stats();
                    eprintln!(
                        "video {who}: {:5.1} fps decoded, {:5.1} fps converted, {}x{}",
                        s.decoded_fps, s.fps, s.width, s.height
                    );
                }
                let a = audio_samples.load(Relaxed);
                eprintln!(
                    "audio {:6.0} samples/s peak {:.3}",
                    (a - la) as f64 / 2.0, audio_peak.swap(0, Relaxed) as f64 / i16::MAX as f64,
                );
                la = a;
            }
            ev = events.recv() => match ev {
                Some(RoomEvent::TrackSubscribed { track, publication, participant }) => {
                    eprintln!("subscribed {:?} {} from {} ({})", publication.source(), publication.mime_type(), participant.identity(), publication.sid());
                    match track {
                        RemoteTrack::Video(v) => {
                            videos.push((format!("{} {}", participant.identity(), publication.sid()), RemoteVideo::start(v, &rt)));
                        }
                        RemoteTrack::Audio(a) => {
                            let (samples, peak) = (audio_samples.clone(), audio_peak.clone());
                            tokio::spawn(async move {
                                let mut s = NativeAudioStream::new(a.rtc_track(), 48_000, 2);
                                while let Some(f) = s.next().await {
                                    samples.fetch_add(f.samples_per_channel as u64, Relaxed);
                                    let p = f.data.iter().map(|x| x.unsigned_abs() as u64).max().unwrap_or(0);
                                    peak.fetch_max(p, Relaxed);
                                }
                            });
                        }
                    }
                }
                Some(RoomEvent::TrackUnsubscribed { publication, .. }) => {
                    let sid = publication.sid().to_string();
                    for (_, v) in videos.iter().filter(|(who, _)| who.ends_with(&sid)) {
                        v.end();
                    }
                }
                Some(RoomEvent::Disconnected { reason }) => bail!("disconnected: {reason:?}"),
                Some(_) => {}
                None => break,
            }
        }
    }
    Ok(())
}

fn resolve_target(src: &SourceArgs) -> Result<CaptureTarget> {
    if let Some(w) = &src.window {
        if let Ok(h) = w.parse::<isize>() {
            return Ok(CaptureTarget::Window(h));
        }
        let needle = w.to_lowercase();
        let found = sources::windows()
            .into_iter()
            .find(|x| x.title.to_lowercase().contains(&needle) || x.exe.to_lowercase().contains(&needle))
            .with_context(|| format!("no window matching {w:?}"))?;
        eprintln!("window: {} [{}] pid {}", found.title, found.exe, found.pid);
        return Ok(CaptureTarget::Window(found.handle));
    }
    let monitors = sources::monitors();
    let m = match src.monitor {
        Some(i) => monitors.get(i).with_context(|| format!("no monitor {i}"))?,
        None => monitors
            .iter()
            .find(|m| m.primary)
            .or(monitors.first())
            .context("no monitors")?,
    };
    Ok(CaptureTarget::Monitor(m.handle))
}

fn video_options(src: &SourceArgs) -> Result<VideoOptions> {
    let profile = Profile::parse(&src.profile).with_context(|| format!("unknown profile {}", src.profile))?;
    let (w, h, fps, default_bps) = profile.params();
    let max = src.bitrate.map_or(default_bps, |m| (m * 1_000_000.0) as u32);
    Ok(VideoOptions {
        target: resolve_target(src)?,
        max_width: w,
        max_height: h,
        fps,
        max_bitrate_bps: max,
        min_bitrate_bps: 300_000.min(max),
        cursor: !src.no_cursor,
        encoder: src.encoder,
    })
}

fn audio_target(spec: &str, target: CaptureTarget) -> Result<Option<AudioTarget>> {
    Ok(match spec {
        "none" => None,
        "system" => Some(AudioTarget::system()),
        "app" | "auto" => match target {
            CaptureTarget::Window(h) => Some(AudioTarget::IncludeTree(sources::window_pid(h))),
            CaptureTarget::Monitor(_) if spec == "auto" => Some(AudioTarget::system()),
            CaptureTarget::Monitor(_) => bail!("--audio app needs --window"),
        },
        s if s.starts_with("exclude:") => {
            let exe = &s["exclude:".len()..];
            let roots = sources::process_roots(exe);
            let pid = *roots.first().with_context(|| format!("{exe} is not running"))?;
            if roots.len() > 1 {
                eprintln!("note: {} {exe} process trees; excluding pid {pid} only", roots.len());
            }
            Some(AudioTarget::ExcludeTree(pid))
        }
        s => bail!("unknown --audio {s}"),
    })
}

fn list() -> Result<()> {
    println!("Monitors:");
    for (i, m) in sources::monitors().iter().enumerate() {
        println!(
            "  [{i}] {} {}x{}{}",
            m.name,
            m.width,
            m.height,
            if m.primary { " (primary)" } else { "" }
        );
    }
    println!("Windows:");
    for w in sources::windows() {
        println!("  {:>10}  {} [{}]", w.handle, w.title, w.exe);
    }
    println!("Hardware H.264 encoders:");
    for (i, e) in hardware_h264_encoders()?.iter().enumerate() {
        println!("  [{i}] {}", e.name);
    }
    Ok(())
}

struct FileSink {
    file: File,
    frames: u64,
    keyframes: u64,
}

impl VideoSink for FileSink {
    fn frame(&mut self, f: &EncodedFrame, _ts: i64, _w: u32, _h: u32) {
        let _ = self.file.write_all(&f.data);
        self.frames += 1;
        self.keyframes += f.keyframe as u64;
    }
}

fn record(src: &SourceArgs, seconds: u64, out: &str) -> Result<()> {
    let opts = video_options(src)?;
    let sink = FileSink {
        file: File::create(out)?,
        frames: 0,
        keyframes: 0,
    };
    let p = VideoPipeline::start(opts, sink)?;
    eprintln!(
        "recording {}x{} with {} on {} -> {out}",
        p.info.width, p.info.height, p.info.encoder, p.info.gpu
    );
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(seconds) && p.is_running() {
        std::thread::sleep(Duration::from_millis(100));
    }
    let stats = p.stats.clone();
    let secs = t0.elapsed().as_secs_f64();
    p.stop()?;
    let frames = stats.frames.load(std::sync::atomic::Ordering::Relaxed);
    let bytes = stats.bytes.load(std::sync::atomic::Ordering::Relaxed);
    eprintln!(
        "{frames} frames ({:.1} fps), {:.0} kbit/s, {} keyframes, {} repeated inputs",
        frames as f64 / secs,
        bytes as f64 * 8.0 / 1000.0 / secs,
        stats.keyframes.load(std::sync::atomic::Ordering::Relaxed),
        stats.repeated.load(std::sync::atomic::Ordering::Relaxed),
    );
    Ok(())
}

async fn publish(
    src: SourceArgs,
    room: String,
    name: String,
    meet: String,
    audio: String,
    seconds: Option<u64>,
) -> Result<()> {
    let video = video_options(&src)?;
    let audio = audio_target(&audio, video.target)?;
    use loopcast_core::livekit::prelude::*;
    let details = loopcast_core::token::fetch(&meet, &room, &name).await?;
    let mut options = RoomOptions::default();
    options.auto_subscribe = false;
    let (room, mut events) = Room::connect(&details.server_url, &details.participant_token, options).await?;
    let participant = room.local_participant();
    let share = ScreenShare::start(
        &participant,
        ShareOptions {
            video,
            audio,
            audio_bitrate_bps: 128_000,
            p2p_upload_bps: 0,
        },
    )
    .await?;
    let preview = share.preview();
    let info = share.info();
    eprintln!(
        "live: {}x{} via {} on {}; audio {:?}",
        info.width, info.height, info.encoder, info.gpu, audio
    );
    let deadline = async {
        match seconds {
            Some(seconds) => tokio::time::sleep(Duration::from_secs(seconds)).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(deadline);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.tick().await;
    let status: Result<()> = loop {
        tokio::select! {
            _ = &mut deadline => break Ok(()),
            sig = tokio::signal::ctrl_c() => break sig.map_err(Into::into),
            end = share.wait_ended() => match end {
                ShareEnd::SourceClosed => { eprintln!("共享源已关闭"); break Ok(()); }
                ShareEnd::Error(e) => break Err(anyhow::anyhow!(e)),
            },
            ev = events.recv() => match ev {
                Some(RoomEvent::Disconnected { reason }) => break Err(anyhow::anyhow!("disconnected: {reason:?}")),
                Some(_) => {},
                None => break Err(anyhow::anyhow!("room event stream closed")),
            },
            _ = tick.tick() => {
                let st = share.stats();
                let (generation, width, height) = preview.latest().map_or((0, 0, 0), |(n, f)| (n, f.width, f.height));
                eprintln!("MFT {:5.1} fps {:6.0} kbit/s (encoder {}, target {} kbit/s) keyframes {} lastIDR={} B preview {}x{} #{}",
                    st.fps, st.video_kbps, st.encoder_kbps, st.target_kbps, st.keyframes, st.last_keyframe_bytes, width, height, generation);
                match tokio::time::timeout(Duration::from_millis(500), share.outbound_video_stats()).await {
                    Ok(Ok(Some(rtp))) => eprintln!(
                        "RTP ssrc={} codec={} framesSent={} keyFramesEncoded={} bytesSent={} target={:.0} kbit/s qualityLimitationReason={:?}",
                        rtp.ssrc, rtp.codec.as_deref().unwrap_or("unknown"), rtp.frames_sent,
                        rtp.keyframes_encoded, rtp.bytes_sent, rtp.target_bps / 1000.0, rtp.quality_limitation,
                    ),
                    Ok(Ok(None)) => eprintln!("RTP awaiting outbound video report"),
                    Ok(Err(e)) => eprintln!("RTP stats unavailable: {e}"),
                    Err(_) => eprintln!("RTP stats timed out"),
                }
            }
        }
    };
    let stopped = share.stop(&participant).await;
    let closed = room.close().await;
    status.and(stopped)?;
    closed?;
    Ok(())
}

fn write_png(path: &Path, mut frame: VideoFrame) -> Result<()> {
    for px in frame.bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let mut encoder = png::Encoder::new(BufWriter::new(File::create(path)?), frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&frame.bgra)?;
    writer.finish()?;
    Ok(())
}

fn thumbs(directory: &Path, windows: Vec<isize>) -> Result<()> {
    std::fs::create_dir_all(directory)?;
    let mut targets = Vec::new();
    if windows.is_empty() {
        targets.extend(
            sources::monitors()
                .into_iter()
                .enumerate()
                .map(|(i, m)| (format!("monitor-{i}"), CaptureTarget::Monitor(m.handle))),
        );
        targets.extend(
            sources::windows()
                .into_iter()
                .map(|w| (format!("window-{}", w.handle), CaptureTarget::Window(w.handle))),
        );
    } else {
        targets.extend(
            windows
                .into_iter()
                .map(|h| (format!("window-{h}"), CaptureTarget::Window(h))),
        );
    }
    let mut thumbnailer = Thumbnailer::new()?;
    let started = Instant::now();
    let mut captured = 0;
    let mut capture_time = Duration::ZERO;
    for (label, target) in &targets {
        let at = Instant::now();
        let result = thumbnailer.capture(*target, 320, 180);
        capture_time += at.elapsed();
        match result {
            Ok(frame) => {
                write_png(&directory.join(format!("{label}.png")), frame)?;
                captured += 1;
            }
            Err(e) => eprintln!("{label}: {e:#}"),
        }
    }
    eprintln!(
        "缩略图 {captured}/{}，采集耗时 {:.2?}，含 PNG 写入 {:.2?}",
        targets.len(),
        capture_time,
        started.elapsed()
    );
    anyhow::ensure!(captured > 0, "没有可用的缩略图");
    Ok(())
}

fn main() -> Result<()> {
    // SAFETY: first thing in main, no other threads yet.
    unsafe { loopcast_core::clear_proxy_env() };
    loopcast_core::sources::enable_dpi_awareness();
    // libwebrtc logs every failed STUN probe of unused interfaces at ERROR level.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,libwebrtc=off,livekit=warn"))
        .init();
    let cli = Cli::parse();
    let rt = || tokio::runtime::Builder::new_multi_thread().enable_all().build();
    match cli.cmd {
        Cmd::VoiceTest(args) => rt()?.block_on(args.run()),
        Cmd::Watch { room, meet, seconds } => rt()?.block_on(watch(room, meet, seconds)),
        Cmd::List => list(),
        Cmd::Thumbs { directory, window } => thumbs(&directory, window),
        Cmd::Record { src, seconds, out } => record(&src, seconds, &out),
        Cmd::Publish {
            src,
            room,
            name,
            meet,
            audio,
            seconds,
        } => rt()?.block_on(publish(src, room, name, meet, audio, seconds)),
    }
}
