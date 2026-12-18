use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use clap::Args;
use loopcast_core::quic::{DEFAULT_RELAY_SERVER, QuicEvent, QuicSession};
use loopcast_core::voice::{InputMode, PlaybackKey, StreamKind, VoiceConfig, VoiceEngine};
use loopcast_proto::{ClientMsg, PeerSnapshot};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use super::{RoomArgs, next_event};

#[derive(Args)]
#[command(group(clap::ArgGroup::new("mode").required(true).args(["local", "room"])))]
pub(super) struct VoiceTest {
    /// 本机回听处理后的麦克风
    #[arg(long)]
    local: bool,
    /// 加入 loopcast-dev-voice-* 测试房间
    #[arg(long)]
    room: Option<String>,
    /// 中继服务器地址，可附端口
    #[arg(long, requires = "room", default_value = DEFAULT_RELAY_SERVER)]
    server: String,
    /// 可选房间密钥
    #[arg(long, requires = "room", default_value = "")]
    secret: String,
    /// 运行秒数
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=86400))]
    seconds: u64,
}

impl VoiceTest {
    pub async fn run(self) -> Result<()> {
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
        let engine = tokio::task::spawn_blocking(move || VoiceEngine::start(config)).await??;
        if let Some(room) = self.room {
            let args = RoomArgs {
                server: self.server,
                room,
                secret: self.secret,
            };
            room_test(&engine, args, self.seconds).await?;
        } else {
            engine.set_loopback_test(true);
            eprintln!("本机回听已开启");
            let mut last = (engine.captured_blocks(), engine.rendered_blocks());
            let empty = HashMap::new();
            for _ in 0..self.seconds {
                tokio::time::sleep(Duration::from_secs(1)).await;
                levels(&engine, &mut last, &empty)?;
            }
        }
        ensure!(engine.captured_blocks() > 0, "未收到麦克风音频帧");
        ensure!(engine.rendered_blocks() > 0, "扬声器未播放音频帧");
        Ok(())
    }
}

fn levels(engine: &VoiceEngine, last: &mut (u64, u64), playing: &HashMap<u32, PlaybackKey>) -> Result<()> {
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
    for key in playing.values() {
        eprintln!("  {} {:.5}", key.identity, engine.remote_level(key));
    }
    *last = total;
    Ok(())
}

fn update_peer(session: &QuicSession, playing: &mut HashMap<u32, PlaybackKey>, peer: PeerSnapshot) {
    session.update_peer(&peer);
    if peer.mic {
        playing.insert(
            peer.peer_id,
            PlaybackKey {
                identity: peer.peer_id.to_string(),
                kind: StreamKind::Voice,
            },
        );
    } else {
        playing.remove(&peer.peer_id);
    }
}

async fn room_test(engine: &VoiceEngine, room: RoomArgs, seconds: u64) -> Result<()> {
    let nickname = format!("loopcast-voice-{}", std::process::id());
    let (mut session, peers) = room.connect(nickname, Some(engine.clone())).await?;
    let mut playing = HashMap::new();
    for peer in peers {
        update_peer(&session, &mut playing, peer);
    }
    session.attach_mic_sink()?;
    session.send(ClientMsg::Presence {
        mic: true,
        muted: false,
        deafened: false,
        sharing: false,
        share_id: 0,
        stream_audio: false,
        active_codec: None,
        encode_codecs: None,
    });
    eprintln!("已在 QUIC 测试房间发布麦克风");
    let second = Duration::from_secs(1);
    let mut tick = interval_at(Instant::now() + second, second);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut last = (engine.captured_blocks(), engine.rendered_blocks());
    let mut ticks = 0;
    loop {
        tokio::select! {
            _ = tick.tick() => {
                levels(engine, &mut last, &playing)?;
                ticks += 1;
                if ticks >= seconds { return Ok(()); }
            }
            event = next_event(&mut session) => match event? {
                QuicEvent::PeerJoined(p) | QuicEvent::PeerUpdated(p) => update_peer(&session, &mut playing, p),
                QuicEvent::PeerLeft(id) => {
                    session.peer_left(id);
                    playing.remove(&id);
                }
                _ => {}
            }
        }
    }
}
