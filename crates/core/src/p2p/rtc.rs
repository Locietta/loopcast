//! A permanent bidirectional voice connection, plus a one-way connection
//! for each requested share. Starting/stopping a watch never renegotiates voice.
use crate::share::Feed;
use anyhow::{Result, ensure};
use livekit::webrtc::{
    audio_source::native::NativeAudioSource, peer_connection_factory::native::PeerConnectionFactoryExt, prelude::*,
    video_source::native::NativeVideoSource,
};
use serde::{Deserialize, Serialize};
use std::{net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::sync::mpsc;

#[derive(Serialize, Deserialize)]
pub(super) struct Description {
    sdp: String,
    candidates: Vec<(String, i32, String)>,
}

fn allowed(candidate: &str, ip: Ipv4Addr, tcp: bool) -> bool {
    let fields: Vec<_> = candidate.split_ascii_whitespace().collect();
    fields.len() >= 8
        && fields[4].parse::<Ipv4Addr>() == Ok(ip)
        && fields[5].parse::<u16>().is_ok_and(|port| port >= 1024)
        && fields[6..8] == ["typ", "host"]
        && (fields[2].eq_ignore_ascii_case("udp")
            || (tcp
                && fields[2].eq_ignore_ascii_case("tcp")
                && fields.get(8..10) == Some(["tcptype", "passive"].as_slice())))
}

pub(super) struct Call {
    pc: PeerConnection,
    candidates: Arc<parking_lot::Mutex<Vec<(String, i32, String)>>>,
    local: Ipv4Addr,
    remote: Ipv4Addr,
    tcp: bool,
    video: Option<Arc<NativeVideoSource>>,
}

impl Drop for Call {
    fn drop(&mut self) {
        self.pc.close();
    }
}

impl Call {
    pub fn new(factory: &PeerConnectionFactory, local: Ipv4Addr, remote: Ipv4Addr, tcp: bool) -> Result<Self> {
        let mut config = RtcConfiguration::default();
        config.continual_gathering_policy = ContinualGatheringPolicy::GatherOnce;
        let pc = factory.create_peer_connection(config)?;
        let candidates = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let out = candidates.clone();
        pc.on_ice_candidate(Some(Box::new(move |c| {
            let s = c.candidate();
            if allowed(&s, local, tcp) {
                out.lock().push((c.sdp_mid(), c.sdp_mline_index(), s));
            }
        })));
        Ok(Self {
            pc,
            candidates,
            local,
            remote,
            tcp,
            video: None,
        })
    }
    pub fn voice(&self, factory: &PeerConnectionFactory, mic: NativeAudioSource) -> Result<()> {
        let track = factory.create_audio_track("mic", mic);
        self.pc.add_track(MediaStreamTrack::Audio(track), &["voice"])?;
        Ok(())
    }
    pub fn screen(&mut self, factory: &PeerConnectionFactory, feed: &Feed) -> Result<()> {
        let source = feed.subscribe();
        let track = factory.create_video_track("screen", (*source).clone());
        self.video = Some(source);
        let tx = self.pc.add_transceiver(
            MediaStreamTrack::Video(track),
            RtpTransceiverInit {
                direction: RtpTransceiverDirection::SendOnly,
                stream_ids: vec!["screen".into()],
                send_encodings: vec![RtpEncodingParameters {
                    max_bitrate: Some(feed.bitrate.into()),
                    max_framerate: Some(feed.fps.into()),
                    ..Default::default()
                }],
            },
        )?;
        tx.sender().set_video_encoder_backend(VideoEncoderBackend::PreEncoded);
        let codecs: Vec<_> = factory
            .get_rtp_sender_capabilities(MediaType::Video)
            .codecs
            .into_iter()
            .filter(|c| c.mime_type.eq_ignore_ascii_case("video/H264") || c.mime_type.eq_ignore_ascii_case("video/rtx"))
            .collect();
        ensure!(
            codecs.iter().any(|c| c.mime_type.eq_ignore_ascii_case("video/H264")),
            "缺少 H.264 支持"
        );
        tx.set_codec_preferences(codecs)?;
        self.pc.set_bitrate(BitrateSettings {
            start_bitrate_bps: Some(feed.start_bitrate().into()),
            ..Default::default()
        })?;
        if let Some(audio) = feed.audio.clone() {
            let track = factory.create_audio_track("device", audio);
            self.pc.add_transceiver(
                MediaStreamTrack::Audio(track),
                RtpTransceiverInit {
                    direction: RtpTransceiverDirection::SendOnly,
                    stream_ids: vec!["screen".into()],
                    send_encodings: vec![],
                },
            )?;
        }
        Ok(())
    }
    pub fn tracks(&self) -> mpsc::UnboundedReceiver<MediaStreamTrack> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.pc.on_track(Some(Box::new(move |e| {
            let _ = tx.send(e.track);
        })));
        rx
    }
    pub fn state(&self) -> PeerConnectionState {
        self.pc.connection_state()
    }
    pub async fn offer(&self) -> Result<Description> {
        let options = OfferOptions {
            offer_to_receive_audio: None,
            offer_to_receive_video: None,
            ..Default::default()
        };
        let desc = self.pc.create_offer(options).await?;
        self.gather(desc).await
    }
    pub async fn answer(&self, offer: Description) -> Result<Description> {
        self.apply(offer, SdpType::Offer).await?;
        let desc = self.pc.create_answer(AnswerOptions::default()).await?;
        self.gather(desc).await
    }
    async fn gather(&self, desc: SessionDescription) -> Result<Description> {
        let sdp = desc.to_string();
        self.pc.set_local_description(desc).await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.pc.ice_gathering_state() != IceGatheringState::Complete {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await?;
        let candidates = self.candidates.lock().clone();
        ensure!(!candidates.is_empty(), "WebRTC 找不到 EasyTier 网卡 {}", self.local);
        Ok(Description { sdp, candidates })
    }
    pub async fn apply(&self, desc: Description, kind: SdpType) -> Result<()> {
        ensure!(
            !desc
                .sdp
                .lines()
                .any(|l| l.trim_start().to_ascii_lowercase().starts_with("a=candidate:")),
            "无效的连接描述"
        );
        ensure!(
            !desc.candidates.is_empty() && desc.candidates.len() <= 32,
            "无效的网络地址"
        );
        self.pc
            .set_remote_description(SessionDescription::parse(&desc.sdp, kind)?)
            .await?;
        for (mid, index, candidate) in desc.candidates {
            ensure!(allowed(&candidate, self.remote, self.tcp), "非 EasyTier 路径");
            self.pc
                .add_ice_candidate(IceCandidate::parse(&mid, index, &candidate)?)
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_negotiated_overlay_candidates() {
        let ip = Ipv4Addr::new(192, 0, 2, 5);
        let c = "candidate:1 1 udp 2122194687 192.0.2.5 43214 typ host";
        assert!(allowed(c, ip, false));
        assert!(!allowed(c, Ipv4Addr::LOCALHOST, true));
        let tcp = format!("{} tcptype passive generation 0", c.replace("udp", "tcp"));
        assert!(allowed(&tcp, ip, true));
        assert!(!allowed(&tcp, ip, false));
        assert!(!allowed(&tcp, Ipv4Addr::LOCALHOST, true));
        assert!(!allowed(&tcp.replace("passive", "active"), ip, true));
        assert!(!allowed(&tcp.replace("host", "relay"), ip, true));
        assert!(!allowed(&tcp.replace("43214", "9"), ip, true));
    }
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires a running EasyTier adapter"]
async fn voice_pair() -> Result<()> {
    check_pair(false).await
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires a running EasyTier adapter"]
async fn voice_pair_tcp_only() -> Result<()> {
    check_pair(true).await
}

#[cfg(test)]
async fn check_pair(tcp_only: bool) -> Result<()> {
    let ip = super::network::detect()?.ip;
    let factory = PeerConnectionFactory::default();
    let a = Call::new(&factory, ip, ip, tcp_only)?;
    let b = Call::new(&factory, ip, ip, tcp_only)?;
    let mut ax = a.tracks();
    let mut bx = b.tracks();
    for call in [&a, &b] {
        call.voice(
            &factory,
            NativeAudioSource::new(AudioSourceOptions::default(), 48000, 1, 0),
        )?;
    }
    let restrict = |mut desc: Description| {
        if tcp_only {
            desc.candidates.retain(|(_, _, s)| s.contains(" tcptype passive"));
        }
        assert!(!desc.candidates.is_empty());
        desc
    };
    let offer = restrict(a.offer().await?);
    let answer = restrict(b.answer(offer).await?);
    a.apply(answer, SdpType::Answer).await?;
    tokio::time::timeout(Duration::from_secs(8), async {
        assert!(matches!(ax.recv().await, Some(MediaStreamTrack::Audio(_))));
        assert!(matches!(bx.recv().await, Some(MediaStreamTrack::Audio(_))));
        while a.state() != PeerConnectionState::Connected || b.state() != PeerConnectionState::Connected {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    Ok(())
}
