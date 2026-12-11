use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use loopcast_core::livekit::options::TrackPublishOptions;
use loopcast_core::livekit::prelude::*;
use loopcast_core::voice::{InputMode, PlaybackKey, StreamKind, VoiceConfig, VoiceEngine};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

#[derive(Args)]
#[command(group(clap::ArgGroup::new("mode").required(true).args(["local", "room"])))]
pub(super) struct VoiceTest {
    /// 本机回听处理后的麦克风
    #[arg(long)]
    local: bool,
    /// 加入 loopcast-dev-voice-* 测试房间
    #[arg(long)]
    room: Option<String>,
    /// 运行秒数
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=86400))]
    seconds: u64,
}

impl VoiceTest {
    pub async fn run(self) -> Result<()> {
        let rt = tokio::runtime::Handle::current();
        if let Some(name) = &self.room {
            ensure!(
                name.strip_prefix("loopcast-dev-voice-").is_some_and(|s| !s.is_empty()),
                "房间名必须以 loopcast-dev-voice- 开头并包含后缀"
            );
        }
        let config = VoiceConfig {
            mode: InputMode::AlwaysOn,
            ..VoiceConfig::default()
        };
        let engine = tokio::task::spawn_blocking(move || VoiceEngine::start(config, rt)).await??;
        if let Some(name) = self.room {
            return room_test(&engine, &name, self.seconds).await;
        }
        engine.set_loopback_test(true);
        eprintln!("本机回听已开启");
        let mut last = (engine.captured_blocks(), engine.rendered_blocks());
        let empty = HashMap::new();
        for _ in 0..self.seconds {
            tokio::time::sleep(Duration::from_secs(1)).await;
            levels(&engine, &mut last, &empty)?;
        }
        ensure!(engine.captured_blocks() > 0, "未收到麦克风音频帧");
        ensure!(engine.rendered_blocks() > 0, "扬声器未播放音频帧");
        Ok(())
    }
}

fn levels(engine: &VoiceEngine, last: &mut (u64, u64), playing: &HashMap<PlaybackKey, TrackSid>) -> Result<()> {
    if let Some(err) = engine.take_error() {
        bail!(err);
    }
    let total = (engine.captured_blocks(), engine.rendered_blocks());
    eprintln!(
        "输入 {:.5}  发送 {}  10 ms 帧 采集 {} / 播放 {}  远端麦克风 {}",
        engine.input_level(),
        engine.is_transmitting(),
        total.0 - last.0,
        total.1 - last.1,
        playing.len()
    );
    for key in playing.keys() {
        eprintln!("  {} {:.5}", key.identity, engine.remote_level(key));
    }
    *last = total;
    Ok(())
}

fn subscribe(publication: &RemoteTrackPublication) {
    if publication.source() == TrackSource::Microphone {
        publication.set_subscribed(true);
    }
}

async fn room_test(engine: &VoiceEngine, name: &str, seconds: u64) -> Result<()> {
    let meet = std::env::var("LOOPCAST_MEET_URL").context("缺少 LOOPCAST_MEET_URL")?;
    let nickname = format!("loopcast-voice-{}", std::process::id());
    let details = loopcast_core::token::fetch(&meet, name, &nickname).await?;
    ensure!(details.room_name == name, "Meet 返回了不同的房间名");
    let mut options = RoomOptions::default();
    options.auto_subscribe = false;
    let (room, mut events) = Room::connect(&details.server_url, &details.participant_token, options).await?;
    let track = LocalAudioTrack::create_audio_track("microphone", RtcAudioSource::Native(engine.mic_source()));
    room.local_participant()
        .publish_track(
            LocalTrack::Audio(track),
            TrackPublishOptions {
                source: TrackSource::Microphone,
                ..Default::default()
            },
        )
        .await
        .context("发布麦克风")?;
    eprintln!("已在 {name} 发布麦克风");
    let mut playing = HashMap::new();
    let second = Duration::from_secs(1);
    let mut tick = interval_at(Instant::now() + second, second);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut last = (engine.captured_blocks(), engine.rendered_blocks());
    let mut ticks = 0;
    let result = loop {
        tokio::select! {
            _ = tick.tick() => {
                if let Err(e) = levels(engine, &mut last, &playing) { break Err(e); }
                ticks += 1;
                if ticks >= seconds { break Ok(()); }
            }
            event = events.recv() => match event {
                Some(RoomEvent::Connected { participants_with_tracks }) => {
                    for (_, tracks) in participants_with_tracks { for publication in tracks { subscribe(&publication); } }
                }
                Some(RoomEvent::TrackPublished { publication, .. }) => subscribe(&publication),
                Some(RoomEvent::TrackSubscribed { track: RemoteTrack::Audio(track), publication, participant })
                    if publication.source() == TrackSource::Microphone => {
                    let key = PlaybackKey { identity: participant.identity().to_string(), kind: StreamKind::Voice };
                    playing.insert(key.clone(), publication.sid());
                    engine.add_remote(key, track);
                }
                Some(RoomEvent::TrackUnsubscribed { publication, participant, .. }) => {
                    let key = PlaybackKey { identity: participant.identity().to_string(), kind: StreamKind::Voice };
                    if playing.get(&key) == Some(&publication.sid()) {
                        playing.remove(&key);
                        engine.remove_remote(&key);
                    }
                }
                Some(RoomEvent::TrackSubscriptionFailed { error, .. }) => break Err(anyhow::anyhow!("订阅失败：{error}")),
                Some(RoomEvent::Disconnected { reason }) => break Err(anyhow::anyhow!("连接已断开：{reason:?}")),
                None => break Err(anyhow::anyhow!("房间事件流已关闭")),
                _ => {}
            }
        }
    };
    engine.clear_remotes();
    room.close().await?;
    result?;
    ensure!(engine.captured_blocks() > 0, "未收到麦克风音频帧");
    ensure!(engine.rendered_blocks() > 0, "扬声器未播放音频帧");
    Ok(())
}
