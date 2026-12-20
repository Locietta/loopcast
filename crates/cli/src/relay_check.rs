//! Exercise the v4 wire protocol independently of hardware availability.
//! A normal QuicSession consumes incoming datagrams in its hardware player.

use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use loopcast_core::quic::opus::{FRAME_SAMPLES, OpusAudioDecoder, OpusAudioEncoder, SAMPLE_RATE};
use loopcast_core::quic::{RelayEndpoint, tls};
use loopcast_proto::reassembly::VideoReassembler;
use loopcast_proto::video_dgram::{FramePacketizeMeta, VideoSymbolDatagram, interleave_frame_packets, packetize_frame};
use loopcast_proto::{
    AudioCodec, AudioDatagram, AudioDatagramHeader, AudioKind, COLOR_BT709, ClientMsg, MAX_CONTROL_FRAME,
    PROTOCOL_VERSION, ServerMsg, VideoCodec, decode_control, encode_control,
};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use tokio::time::timeout;

struct Probe {
    conn: Connection,
    tx: SendStream,
    rx: RecvStream,
}

impl Probe {
    async fn join(endpoint: &Endpoint, addr: SocketAddr, sni: &str, room: &str, name: &str) -> Result<Self> {
        let conn = endpoint.connect(addr, sni)?.await.context("QUIC/TLS 握手失败")?;
        let (tx, rx) = conn.open_bi().await?;
        let mut probe = Self { conn, tx, rx };
        probe
            .send(ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
                room: room.into(),
                room_secret: String::new(),
                display_name: name.into(),
                encode_codecs: VideoCodec::PREFERRED_ORDER.to_vec(),
                decode_codecs: VideoCodec::PREFERRED_ORDER.to_vec(),
            })
            .await?;
        Ok(probe)
    }

    async fn send(&mut self, msg: ClientMsg) -> Result<()> {
        self.tx.write_all(&encode_control(&msg)?).await?;
        Ok(())
    }

    async fn next(&mut self) -> Result<ServerMsg> {
        loop {
            let mut size = [0; 4];
            self.rx.read_exact(&mut size).await?;
            let size = u32::from_be_bytes(size) as usize;
            ensure!(size <= MAX_CONTROL_FRAME, "控制消息过长");
            let mut buf = vec![0; size];
            self.rx.read_exact(&mut buf).await?;
            match decode_control(&buf)? {
                ServerMsg::RequestKeyframe { .. } | ServerMsg::BitrateFeedback { .. } => continue,
                ServerMsg::WatchRejected { message, .. } => bail!("中继拒绝观看：{message}"),
                ServerMsg::Error { message } => bail!("中继拒绝请求：{message}"),
                msg => return Ok(msg),
            }
        }
    }

    /// Reads control messages until `pred` matches, tolerating asynchronous
    /// relay signal-bar `PeerUpdated` broadcasts that may arrive mid-probe.
    async fn next_matching(&mut self, mut pred: impl FnMut(&ServerMsg) -> bool, context: &str) -> Result<ServerMsg> {
        loop {
            let msg = self.next().await?;
            if pred(&msg) {
                return Ok(msg);
            }
            if matches!(msg, ServerMsg::PeerUpdated(_)) {
                continue;
            }
            bail!("{context}");
        }
    }
}

pub(super) async fn run(server: &str, room: Option<String>, pin: Option<&str>) -> Result<()> {
    if let Some(pin) = pin {
        ensure!(
            tls::normalize_sha256(pin).len() == 64,
            "证书 SHA-256 必须为 64 位十六进制数"
        );
    }
    let started = Instant::now();
    let room = room.unwrap_or_else(|| {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!("loopcast-dev-probe-{}-{stamp}", std::process::id())
    });
    timeout(Duration::from_secs(30), check(server, &room, pin))
        .await
        .context("中继检查超时")??;
    println!("relay-check PASSED (v{PROTOCOL_VERSION}, {:.2?})", started.elapsed());
    Ok(())
}

async fn check(server: &str, room: &str, pin: Option<&str>) -> Result<()> {
    let server = RelayEndpoint::parse(server)?;
    let addr = tokio::net::lookup_host((server.host.as_str(), server.port))
        .await
        .context("无法解析中继地址")?
        .min_by_key(SocketAddr::is_ipv6)
        .context("中继地址为空")?;
    let bind = if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let mut endpoint = Endpoint::client(bind.parse()?)?;
    endpoint.set_default_client_config(tls::build_client_config(pin)?.0);
    let mut host = Probe::join(&endpoint, addr, server.sni(), room, "probe-host").await?;
    let ServerMsg::Welcome {
        peer_id: host_id,
        peers,
        relay_mode: true,
        ..
    } = host
        .next()
        .await
        .context("等待共享端 Welcome 失败，请检查中继是否支持协议 v4")?
    else {
        bail!("共享端未收到中继 Welcome");
    };
    ensure!(peers.is_empty(), "请使用独立的空测试房间");
    let mut viewer = Probe::join(&endpoint, addr, server.sni(), room, "probe-viewer").await?;
    let ServerMsg::Welcome {
        peer_id: viewer_id,
        peers,
        relay_mode: true,
        ..
    } = viewer.next().await.context("等待观看端 Welcome 失败")?
    else {
        bail!("观看端未收到中继 Welcome");
    };
    ensure!(peers.len() == 1 && peers[0].peer_id == host_id, "观看端成员列表异常");
    host.next_matching(
        |m| matches!(m, ServerMsg::PeerJoined(p) if p.peer_id == viewer_id),
        "未收到观看端入房通知",
    )
    .await?;
    println!("QUIC/TLS 握手及成员同步通过");

    const TEXT: &str = "loopcast-relay-check";
    host.send(ClientMsg::Chat {
        id: 42,
        text: TEXT.into(),
    })
    .await?;
    host.next_matching(|m| matches!(m, ServerMsg::ChatAck { id: 42 }), "未收到 ChatAck")
        .await?;
    viewer
        .next_matching(
            |m| matches!(m, ServerMsg::Chat { from_peer_id, id: 42, text } if *from_peer_id == host_id && text == TEXT),
            "聊天内容或来源不符",
        )
        .await?;
    println!("聊天与 ChatAck 通过");

    host.send(ClientMsg::Presence {
        mic: true,
        muted: false,
        deafened: false,
        sharing: true,
        share_id: 1,
        stream_audio: false,
        active_codec: None,
        encode_codecs: None,
    })
    .await?;
    // Wait for the broadcast before subscribing on a different connection.
    viewer
        .next_matching(
            |m| matches!(m, ServerMsg::PeerUpdated(p) if p.peer_id == host_id && p.sharing && p.share_id == 1),
            "未收到共享通知",
        )
        .await?;
    let watch = |subscribe| ClientMsg::Watch {
        streamer_id: host_id,
        share_id: 1,
        subscribe,
    };
    viewer.send(watch(true)).await?;
    let ServerMsg::WatchersChanged {
        share_id: 1,
        count: 1,
        negotiated_codec: Some(codec),
        ..
    } = host
        .next_matching(
            |m| {
                matches!(
                    m,
                    ServerMsg::WatchersChanged {
                        share_id: 1,
                        count: 1,
                        negotiated_codec: Some(_),
                        ..
                    }
                )
            },
            "订阅或编码协商失败",
        )
        .await?
    else {
        bail!("订阅或编码协商失败");
    };
    ensure!(codec == VideoCodec::PREFERRED_ORDER[0], "编码协商顺序异常");
    println!("订阅与 {} 协商通过", codec.name());

    audio(&host.conn, &viewer.conn, host_id)
        .await
        .context("Opus 数据报检查失败")?;
    println!("10 ms Opus 语音收发与解码通过");
    timeout(Duration::from_secs(5), video(&host.conn, &viewer.conn, host_id, codec))
        .await
        .context("等待视频帧超时")??;
    println!("合成视频数据报 + 逐跳 RS 恢复转发通过");

    viewer.send(watch(false)).await?;
    host.next_matching(
        |m| {
            matches!(
                m,
                ServerMsg::WatchersChanged {
                    share_id: 1,
                    count: 0,
                    ..
                }
            )
        },
        "取消订阅失败",
    )
    .await?;
    endpoint.close(0u32.into(), b"done");
    endpoint.wait_idle().await;
    Ok(())
}

async fn audio(host: &Connection, viewer: &Connection, host_id: u32) -> Result<()> {
    let tone: [i16; FRAME_SAMPLES] = std::array::from_fn(|i| {
        let phase = std::f32::consts::TAU * 440.0 * i as f32 / SAMPLE_RATE as f32;
        (phase.sin() * 16_000.0) as i16
    });
    let mut packet = AudioDatagram {
        header: AudioDatagramHeader {
            kind: AudioKind::Voice,
            codec: AudioCodec::Opus,
            channels: 1,
            sender_id: 0,
            share_id: 0,
            seq: 1,
            timestamp_ms: 10,
        },
        payload: OpusAudioEncoder::voice()?
            .encode_frame(&tone)?
            .context("测试音未编码")?
            .into(),
    };
    let wire = packet.encode()?;
    packet.header.sender_id = host_id;
    // A single lost datagram should not fail a healthy relay.
    for _ in 0..3 {
        host.send_datagram(wire.clone())?;
        if let Ok(raw) = timeout(Duration::from_secs(1), viewer.read_datagram()).await {
            let received = AudioDatagram::decode(raw?)?;
            ensure!(received == packet, "语音包头或内容不符");
            let pcm = OpusAudioDecoder::new(1)?.decode_to_stereo(received.header.seq, &received.payload)?;
            ensure!(
                pcm.len() == FRAME_SAMPLES * 2 && pcm.iter().any(|&v| v != 0),
                "测试音解码异常"
            );
            return Ok(());
        }
    }
    bail!("未收到语音数据报")
}

async fn video(host: &Connection, viewer: &Connection, host_id: u32, codec: VideoCodec) -> Result<()> {
    let payload: Vec<u8> = (0..4096usize).map(|i| ((i * 19 + 7) & 0xff) as u8).collect();
    let blocks = packetize_frame(
        FramePacketizeMeta {
            streamer_id: 0,
            share_id: 1,
            gop_id: 1,
            frame_id: 1,
            timestamp_us: 10_000,
            codec,
            color_flags: COLOR_BT709,
            width: 1280,
            height: 720,
            fps: 30,
            keyframe: true,
        },
        &payload,
        |_, _, _| 2,
    )?;
    let pkts = interleave_frame_packets(&blocks, 0);
    // Drop the first source symbol to verify hop-by-hop RS recovery across the relay.
    for (i, (_, raw)) in pkts.into_iter().enumerate().skip(1) {
        host.send_datagram(VideoSymbolDatagram::stamp_tx_seq(raw, (i + 1) as u32))?;
    }

    let mut reassembler = VideoReassembler::new(host_id, 1, Instant::now());
    loop {
        let raw = viewer.read_datagram().await?;
        let Ok(pkt) = VideoSymbolDatagram::decode(raw) else {
            continue;
        };
        let ready = reassembler.on_datagram(pkt, Instant::now());
        if let Some(frame) = ready.into_iter().next() {
            ensure!(frame.data == payload, "视频帧内容不符");
            ensure!(frame.codec == codec && frame.keyframe, "视频帧元数据不符");
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loopcast_relay::server::{RelayConfig, RelayServer};

    #[tokio::test]
    async fn v4_relay_roundtrip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let relay = RelayServer::start(RelayConfig {
            listen: "127.0.0.1:0".parse()?,
            health_listen: None,
            state_dir: dir.path().to_owned(),
            cert: None,
            key: None,
        })
        .await?;
        let result = run(&relay.local_addr().to_string(), None, Some(relay.cert_sha256())).await;
        relay.close();
        result
    }
}
