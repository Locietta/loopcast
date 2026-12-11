mod voice_test;

use std::fs::File;
use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use loopcast_core::Profile;
use loopcast_core::audio::AudioTarget;
use loopcast_core::encoder::{EncodedFrame, hardware_h264_encoders};
use loopcast_core::session::{SessionConfig, SessionStatus};
use loopcast_core::sources::{self, CaptureTarget};
use loopcast_core::video::{VideoOptions, VideoPipeline, VideoSink};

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
    /// 1080p30, 720p60 or 1080p60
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
    use loopcast_core::livekit::webrtc::video_stream::native::NativeVideoStream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    let d = loopcast_core::token::fetch(&meet, &room, "loopcast-watch").await?;
    let (_room, mut events) = Room::connect(&d.server_url, &d.participant_token, RoomOptions::default()).await?;
    eprintln!("watching {room} for {seconds}s");
    let video_frames = Arc::new(AtomicU64::new(0));
    let video_size = Arc::new(AtomicU64::new(0));
    let audio_samples = Arc::new(AtomicU64::new(0));
    let audio_peak = Arc::new(AtomicU64::new(0));
    let deadline = tokio::time::sleep(Duration::from_secs(seconds));
    tokio::pin!(deadline);
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let (mut lf, mut la) = (0u64, 0u64);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            _ = tick.tick() => {
                let f = video_frames.load(Relaxed);
                let a = audio_samples.load(Relaxed);
                let s = video_size.load(Relaxed);
                eprintln!(
                    "video {:5.1} fps {}x{} | audio {:6.0} samples/s peak {:.3}",
                    (f - lf) as f64 / 2.0, s >> 32, s & 0xffff_ffff,
                    (a - la) as f64 / 2.0, audio_peak.swap(0, Relaxed) as f64 / i16::MAX as f64,
                );
                (lf, la) = (f, a);
            }
            ev = events.recv() => match ev {
                Some(RoomEvent::TrackSubscribed { track, publication, participant }) => {
                    eprintln!("subscribed {:?} {} from {} ({})", publication.source(), publication.mime_type(), participant.identity(), publication.sid());
                    match track {
                        RemoteTrack::Video(v) => {
                            let (frames, size) = (video_frames.clone(), video_size.clone());
                            tokio::spawn(async move {
                                let mut s = NativeVideoStream::new(v.rtc_track());
                                while let Some(f) = s.next().await {
                                    frames.fetch_add(1, Relaxed);
                                    size.store(((f.buffer.width() as u64) << 32) | f.buffer.height() as u64, Relaxed);
                                }
                            });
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
    let own = std::process::id();
    Ok(match spec {
        "none" => None,
        "system" => Some(AudioTarget::ExcludeTree(own)),
        "app" | "auto" => match target {
            CaptureTarget::Window(h) => Some(AudioTarget::IncludeTree(sources::window_pid(h))),
            CaptureTarget::Monitor(_) if spec == "auto" => Some(AudioTarget::ExcludeTree(own)),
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
    p.stop()?;
    let frames = stats.frames.load(std::sync::atomic::Ordering::Relaxed);
    let bytes = stats.bytes.load(std::sync::atomic::Ordering::Relaxed);
    let secs = t0.elapsed().as_secs_f64();
    eprintln!(
        "{frames} frames ({:.1} fps), {:.0} kbit/s, {} keyframes",
        frames as f64 / secs,
        bytes as f64 * 8.0 / 1000.0 / secs,
        stats.keyframes.load(std::sync::atomic::Ordering::Relaxed)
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
    let profile = Profile::parse(&src.profile).unwrap();
    let config = SessionConfig {
        meet_url: meet,
        room,
        name,
        video,
        audio,
        audio_bitrate_bps: 128_000,
    };
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        match seconds {
            Some(s) => tokio::time::sleep(Duration::from_secs(s)).await,
            None => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
        let _ = stop_tx.send(true);
    });
    eprintln!("profile {}; audio {:?}; Ctrl+C to stop", profile.label(), config.audio);
    loopcast_core::session::run(config, stop_rx, |s| match s {
        SessionStatus::Connecting => eprintln!("connecting..."),
        SessionStatus::Live { video, audio } => eprintln!(
            "live: {}x{} via {} on {}; audio {}",
            video.width,
            video.height,
            video.encoder,
            video.gpu,
            if audio { "on" } else { "off" }
        ),
        SessionStatus::Stats(st) => eprintln!(
            "{:5.1} fps {:6.0} kbit/s (target {} kbit/s) keyframes {} audio chunks {}",
            st.fps, st.video_kbps, st.target_kbps, st.keyframes, st.audio_chunks
        ),
        SessionStatus::Ended(e) => eprintln!("ended{}", e.map(|e| format!(": {e}")).unwrap_or_default()),
    })
    .await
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
