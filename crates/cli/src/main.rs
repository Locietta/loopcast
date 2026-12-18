mod relay_check;
mod voice_test;

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use loopcast_core::audio::AudioTarget;
use loopcast_core::encoder::{EncodedFrame, hardware_h264_encoders};
use loopcast_core::quic::{DEFAULT_RELAY_SERVER, QuicEvent, QuicSession, QuicShare};
use loopcast_core::share::{ShareEnd, ShareOptions, Thumbnailer};
use loopcast_core::sources::{self, CaptureTarget};
use loopcast_core::video::{Profile, VideoOptions, VideoPipeline, VideoSink};
use loopcast_core::view::{RemoteVideo, VideoFrame};
use loopcast_core::voice::VoiceEngine;
use loopcast_proto::{ClientMsg, PeerSnapshot, VideoCodec};

#[derive(Parser)]
#[command(version, about = "检测硬件、共享画面或诊断 QUIC 房间")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args, Clone)]
struct SourceArgs {
    /// 显示器编号，默认使用主屏幕
    #[arg(long, conflicts_with = "window")]
    monitor: Option<usize>,
    /// 窗口句柄、标题或可执行文件名的一部分
    #[arg(long)]
    window: Option<String>,
    /// 720p30, 720p60, 1080p30, 1080p60, 1440p30, 1440p60, source30 或 source60（别名 source）
    #[arg(long, default_value = "1080p30")]
    profile: String,
    /// 视频码率上限（Mbps），默认值随画质变化
    #[arg(long)]
    bitrate: Option<f64>,
    /// list 列出的硬件编码器编号
    #[arg(long)]
    encoder: Option<usize>,
    #[arg(long)]
    no_cursor: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// 本机麦克风回听或 QUIC 语音房间测试
    VoiceTest(voice_test::VoiceTest),
    /// 列出显示器、窗口和硬件编码器
    List,
    /// 检测原生 NVENC 和 Media Foundation 硬件编解码能力
    Codecs,
    /// 检查中继握手、聊天、订阅协商、Opus 数据报和视频 GOP 转发
    RelayCheck {
        /// 中继服务器地址，可附端口
        #[arg(long, default_value = DEFAULT_RELAY_SERVER)]
        server: String,
        /// 独立测试房间名，默认自动生成
        #[arg(long)]
        room: Option<String>,
        /// 仅用于测试中继，指定已核实的服务器证书 SHA-256
        #[arg(long)]
        cert_sha256: Option<String>,
    },
    /// 将缩略图保存到目录，默认采集所有来源
    Thumbs {
        directory: PathBuf,
        /// 只采集指定的窗口句柄，可多次传入
        #[arg(long)]
        window: Vec<isize>,
    },
    /// 录制本地 H.264 裸码流，不联网
    Record {
        #[command(flatten)]
        src: SourceArgs,
        #[arg(long, default_value_t = 5)]
        seconds: u64,
        #[arg(long, default_value = "loopcast.h264")]
        out: String,
    },
    /// 向 QUIC 房间共享画面及设备声音
    Publish {
        #[command(flatten)]
        src: SourceArgs,
        #[command(flatten)]
        room: RoomArgs,
        /// 房间昵称
        #[arg(long, default_value = "loopcast")]
        name: String,
        /// auto（窗口用应用声音，屏幕用系统声音）、app、system、none 或 exclude:<exe>
        #[arg(long, default_value = "auto")]
        audio: String,
        /// 持续秒数，默认直到按下 Ctrl+C
        #[arg(long)]
        seconds: Option<u64>,
    },
    /// 订阅房间里的共享，报告解码帧率、分辨率、编码和音频包数
    Watch {
        #[command(flatten)]
        room: RoomArgs,
        #[arg(long, default_value_t = 20)]
        seconds: u64,
    },
}

#[derive(clap::Args)]
struct RoomArgs {
    /// 中继服务器地址，可附端口
    #[arg(long, default_value = DEFAULT_RELAY_SERVER)]
    server: String,
    /// 房间名
    #[arg(long)]
    room: String,
    /// 可选房间密钥
    #[arg(long, default_value = "")]
    secret: String,
}

impl RoomArgs {
    async fn connect(self, name: String, voice: Option<VoiceEngine>) -> Result<(QuicSession, Vec<PeerSnapshot>)> {
        let mut session = QuicSession::connect(&self.server, None, self.room, self.secret, name, voice).await?;
        let first = tokio::time::timeout(Duration::from_secs(10), next_event(&mut session))
            .await
            .context("等待入房确认超时")??;
        let QuicEvent::Welcome { peers, .. } = first else {
            bail!("未收到入房确认")
        };
        Ok((session, peers))
    }
}

async fn next_event(session: &mut QuicSession) -> Result<QuicEvent> {
    match session.events.recv().await.context("房间事件流已关闭")? {
        QuicEvent::Error(message) | QuicEvent::Disconnected(message) => bail!("{message}"),
        event => Ok(event),
    }
}

type Videos = HashMap<u32, (RemoteVideo, Option<VideoCodec>)>;

fn update_watch(session: &QuicSession, videos: &mut Videos, peer: PeerSnapshot) -> Result<()> {
    let id = peer.peer_id;
    if session.update_peer(&peer) || !peer.sharing {
        videos.remove(&id);
    }
    if peer.sharing {
        match videos.entry(id) {
            std::collections::hash_map::Entry::Occupied(mut entry) => entry.get_mut().1 = peer.active_codec,
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((session.watch(id)?, peer.active_codec));
                eprintln!("正在观看成员 {id}");
            }
        }
    }
    Ok(())
}

fn report_watch(videos: &Videos, session: &QuicSession, previous: &mut u64) {
    for (id, (video, codec)) in videos {
        let stats = video.stats();
        eprintln!(
            "成员 {id}  {}  {}×{}  解码 {:.1} fps  输出 {:.1} fps",
            codec.map_or("编码待确认", VideoCodec::name),
            stats.width,
            stats.height,
            stats.decoded_fps,
            stats.fps
        );
    }
    let packets = session.received_datagrams();
    eprintln!("Opus 音频包  新增 {}  累计 {packets}", packets - *previous);
    *previous = packets;
}

async fn watch(room: RoomArgs, seconds: u64) -> Result<()> {
    let (mut session, peers) = room.connect("loopcast-watch".into(), None).await?;
    let mut videos = Videos::new();
    for peer in peers {
        update_watch(&session, &mut videos, peer)?;
    }
    let deadline = tokio::time::sleep(Duration::from_secs(seconds));
    tokio::pin!(deadline);
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.tick().await;
    let mut previous = 0;
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            sig = tokio::signal::ctrl_c() => { sig?; break; }
            _ = tick.tick() => report_watch(&videos, &session, &mut previous),
            event = next_event(&mut session) => match event? {
                QuicEvent::PeerJoined(p) | QuicEvent::PeerUpdated(p) => update_watch(&session, &mut videos, p)?,
                QuicEvent::PeerLeft(id) => {
                    session.peer_left(id);
                    videos.remove(&id);
                }
                _ => {}
            }
        }
    }
    report_watch(&videos, &session, &mut previous);
    for id in videos.keys() {
        session.unwatch(*id, true);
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
            .with_context(|| format!("找不到匹配的窗口 {w:?}"))?;
        eprintln!("窗口 {} [{}] PID {}", found.title, found.exe, found.pid);
        return Ok(CaptureTarget::Window(found.handle));
    }
    let monitors = sources::monitors();
    let m = match src.monitor {
        Some(i) => monitors.get(i).with_context(|| format!("找不到显示器 {i}"))?,
        None => monitors
            .iter()
            .find(|m| m.primary)
            .or(monitors.first())
            .context("找不到显示器")?,
    };
    Ok(CaptureTarget::Monitor(m.handle))
}

fn video_options(src: &SourceArgs) -> Result<VideoOptions> {
    let profile = Profile::parse(&src.profile).with_context(|| format!("未知画质 {}", src.profile))?;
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
        gpu: None,
    })
}

fn audio_target(spec: &str, target: CaptureTarget) -> Result<Option<AudioTarget>> {
    Ok(match spec {
        "none" => None,
        "system" => Some(AudioTarget::system()),
        "app" | "auto" => match target {
            CaptureTarget::Window(h) => Some(AudioTarget::IncludeTree(sources::window_pid(h))),
            CaptureTarget::Monitor(_) if spec == "auto" => Some(AudioTarget::system()),
            CaptureTarget::Monitor(_) => bail!("--audio app 需要指定 --window"),
        },
        s if s.starts_with("exclude:") => {
            let exe = &s["exclude:".len()..];
            let roots = sources::process_roots(exe);
            let pid = *roots.first().with_context(|| format!("{exe} 未运行"))?;
            if roots.len() > 1 {
                eprintln!("检测到 {} 个 {exe} 进程树，只排除 PID {pid}", roots.len());
            }
            Some(AudioTarget::ExcludeTree(pid))
        }
        s => bail!("无效的 --audio 参数 {s}"),
    })
}

fn list() -> Result<()> {
    println!("显示器");
    for (i, m) in sources::monitors().iter().enumerate() {
        println!(
            "  [{i}] {} {}x{}{}",
            m.name,
            m.width,
            m.height,
            if m.primary { "（主屏）" } else { "" }
        );
    }
    println!("窗口");
    for w in sources::windows() {
        println!("  {:>10}  {} [{}]", w.handle, w.title, w.exe);
    }
    println!("硬件 H.264 编码器");
    for (i, e) in hardware_h264_encoders()?.iter().enumerate() {
        println!("  [{i}] {}", e.name);
    }
    Ok(())
}

fn native_nvenc(codec: VideoCodec) -> Result<bool> {
    use loopcast_core::encoder::{EncoderConfig, HardwareEncoder, encoder_candidates};
    use loopcast_core::gpu::{Gpu, hardware_adapters};
    let config = EncoderConfig {
        width: 1280,
        height: 720,
        fps: 30,
        bitrate_bps: 3_000_000,
    };
    let candidates = encoder_candidates(codec)?;
    for adapter in hardware_adapters()?.into_iter().filter(|a| a.vendor_id == 0x10de) {
        if let Ok(gpu) = Gpu::new(Some(adapter.luid))
            && let Some(info) = candidates.first()
            && let Ok(encoder) = HardwareEncoder::new(info, &gpu, config)
            && encoder.name.contains("NVENC (native)")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn codecs() -> Result<()> {
    use loopcast_core::decoder::{detect_hardware_decode_codecs, preferred_decoders};
    use loopcast_core::encoder::{detect_hardware_encode_codecs, hardware_encoders};

    println!("硬件视频编码能力（按优先级排列）");
    let enc = detect_hardware_encode_codecs();
    println!("  可协商 {enc:?}");
    for codec in VideoCodec::PREFERRED_ORDER {
        println!(
            "  {} Native NVENC: {}",
            codec.name(),
            if native_nvenc(codec)? { "可用" } else { "不可用" }
        );
        let list = hardware_encoders(codec)?;
        println!("  {}: {} 个 MFT", codec.name(), list.len());
        for m in list {
            println!("    - {}", m.name);
        }
    }

    println!("视频解码能力（按优先级排列）");
    let dec = detect_hardware_decode_codecs();
    println!("  可协商 {dec:?}");
    for codec in VideoCodec::PREFERRED_ORDER {
        let list = preferred_decoders(codec)?;
        println!("  {}: {} 个 MFT", codec.name(), list.len());
        for m in list {
            println!("    - {}", m.name);
        }
    }
    Ok(())
}

// VideoSink has no error return. Keep the first failure until the worker joins.
struct FileSink<W>(Arc<Mutex<std::io::Result<W>>>);

impl<W: Write + Send + 'static> VideoSink for FileSink<W> {
    fn frame(&mut self, f: &EncodedFrame, _ts: i64, _w: u32, _h: u32) {
        let mut output = self.0.lock().unwrap();
        if let Ok(writer) = output.as_mut()
            && let Err(error) = writer.write_all(&f.data)
        {
            *output = Err(error);
        }
    }
}

fn finish_record<W: Write>(output: Arc<Mutex<std::io::Result<W>>>) -> Result<()> {
    let mut writer = Arc::into_inner(output)
        .context("录制线程仍在运行")?
        .into_inner()
        .unwrap()
        .context("写入录像失败")?;
    writer.flush().context("刷新录像文件失败")
}

fn record(src: &SourceArgs, seconds: u64, out: &str) -> Result<()> {
    let opts = video_options(src)?;
    let output = Arc::new(Mutex::new(Ok(BufWriter::new(File::create(out)?))));
    let p = VideoPipeline::start(opts, FileSink(output.clone()))?;
    eprintln!(
        "正在录制 {}×{}，{}，{} → {out}",
        p.info.width, p.info.height, p.info.encoder, p.info.gpu
    );
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(seconds) && p.is_running() && output.lock().unwrap().is_ok() {
        std::thread::sleep(Duration::from_millis(100));
    }
    let stats = p.stats.clone();
    let secs = t0.elapsed().as_secs_f64();
    let stopped = p.stop();
    finish_record(output)?;
    stopped?;
    let frames = stats.frames.load(std::sync::atomic::Ordering::Relaxed);
    let bytes = stats.bytes.load(std::sync::atomic::Ordering::Relaxed);
    eprintln!(
        "{frames} 帧（{:.1} fps），{:.0} kbit/s，{} 个关键帧，{} 次重复输入",
        frames as f64 / secs,
        bytes as f64 * 8.0 / 1000.0 / secs,
        stats.keyframes.load(std::sync::atomic::Ordering::Relaxed),
        stats.repeated.load(std::sync::atomic::Ordering::Relaxed),
    );
    Ok(())
}

fn share_presence(share: &QuicShare) -> ClientMsg {
    ClientMsg::Presence {
        mic: false,
        muted: true,
        deafened: false,
        sharing: true,
        share_id: share.share_id(),
        stream_audio: share.has_audio(),
        active_codec: share.active_codec(),
        encode_codecs: Some(share.supported_codecs().to_vec()),
    }
}

async fn publish(src: SourceArgs, room: RoomArgs, name: String, audio: String, seconds: Option<u64>) -> Result<()> {
    let video = video_options(&src)?;
    let audio = audio_target(&audio, video.target)?;
    let (mut session, _) = room.connect(name, None).await?;
    let share = session
        .start_share(ShareOptions { video, audio }, Default::default())
        .await?;
    let mut presence = share_presence(&share);
    session.send(presence.clone());
    let info = share.info();
    eprintln!(
        "已开始共享 {}×{}，{}，{}，设备声音 {}",
        info.width,
        info.height,
        info.encoder,
        info.gpu,
        share.has_audio()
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
    let status = loop {
        tokio::select! {
            _ = &mut deadline => break Ok(()),
            sig = tokio::signal::ctrl_c() => break sig.map_err(Into::into),
            end = share.wait_ended() => match end {
                ShareEnd::SourceClosed => { eprintln!("共享源已关闭"); break Ok(()); }
                ShareEnd::Error(e) => break Err(anyhow::anyhow!(e)),
            },
            event = next_event(&mut session) => match event {
                Ok(QuicEvent::WatchersChanged { count, negotiated_codec, .. }) =>
                    eprintln!("观众 {count}，协商编码 {}", negotiated_codec.map_or("无", VideoCodec::name)),
                Ok(_) => {}
                Err(e) => break Err(e),
            },
            _ = tick.tick() => {
                let current = share_presence(&share);
                if current != presence {
                    session.send(current.clone());
                    presence = current;
                }
                let st = share.stats();
                eprintln!("{} {}×{}  {:.1} fps  {:.0} kbit/s  目标 {} kbit/s  关键帧 {}  设备声音 {}",
                    st.codec.map_or("未知", VideoCodec::name), st.width, st.height, st.fps, st.video_kbps, st.target_kbps, st.keyframes, st.audio);
            }
        }
    };
    status.and(share.stop().await)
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
    loopcast_core::sources::enable_dpi_awareness();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let cli = Cli::parse();
    let rt = || tokio::runtime::Builder::new_multi_thread().enable_all().build();
    match cli.cmd {
        Cmd::VoiceTest(args) => rt()?.block_on(args.run()),
        Cmd::Watch { room, seconds } => rt()?.block_on(watch(room, seconds)),
        Cmd::List => list(),
        Cmd::Codecs => codecs(),
        Cmd::RelayCheck {
            server,
            room,
            cert_sha256,
        } => rt()?.block_on(relay_check::run(&server, room, cert_sha256.as_deref())),
        Cmd::Thumbs { directory, window } => thumbs(&directory, window),
        Cmd::Record { src, seconds, out } => record(&src, seconds, &out),
        Cmd::Publish {
            src,
            room,
            name,
            audio,
            seconds,
        } => rt()?.block_on(publish(src, room, name, audio, seconds)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quic_commands_and_local_voice_modes_parse() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        let Cmd::Publish { room, .. } = Cli::try_parse_from(["loopcast-cli", "publish", "--room", "test"])
            .unwrap()
            .cmd
        else {
            panic!("expected publish");
        };
        assert_eq!(room.server, DEFAULT_RELAY_SERVER);
        assert!(room.secret.is_empty());
        assert!(Cli::try_parse_from(["loopcast-cli", "watch", "--room", "test", "--secret", "example"]).is_ok());
        assert!(Cli::try_parse_from(["loopcast-cli", "voice-test", "--local"]).is_ok());
        assert!(Cli::try_parse_from(["loopcast-cli", "voice-test", "--room", "loopcast-dev-voice-1"]).is_ok());
        assert!(Cli::try_parse_from(["loopcast-cli", "voice-test", "--local", "--room", "test"]).is_err());
    }

    struct FailingWriter {
        fail_write: bool,
    }

    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.fail_write {
                return Err(std::io::Error::other("write failure"));
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("flush failure"))
        }
    }

    #[test]
    fn record_propagates_write_and_flush_failures() {
        for (fail_write, message) in [(true, "write failure"), (false, "flush failure")] {
            let output = Arc::new(Mutex::new(Ok(FailingWriter { fail_write })));
            let frame = EncodedFrame {
                data: vec![1],
                keyframe: true,
                time_100ns: 0,
            };
            FileSink(output.clone()).frame(&frame, 0, 2, 2);
            let err = finish_record(output).unwrap_err();
            assert_eq!(err.root_cause().to_string(), message);
        }
    }
}
