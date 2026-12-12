//! One authenticated TCP signaling link per participant pair. Media is WebRTC.
use super::{
    Event, Local, Update,
    rtc::Call,
    wire::{Cipher, Message},
};
use anyhow::{Result, bail, ensure};
use livekit::webrtc::{audio_source::native::NativeAudioSource, prelude::*};
use std::{net::SocketAddrV4, time::Duration};
use tokio::{
    net::TcpStream,
    sync::{mpsc, watch},
    time::{Instant, timeout},
};

pub(super) struct Link {
    pub stream: TcpStream,
    pub tx: Cipher,
    pub rx: Cipher,
    pub me: SocketAddrV4,
    pub peer: SocketAddrV4,
    pub factory: PeerConnectionFactory,
    pub mic: NativeAudioSource,
    pub updates: mpsc::Sender<Update>,
    pub local: watch::Receiver<Local>,
}

enum Input {
    Tick,
    Mic(MediaStreamTrack),
    Screen(MediaStreamTrack),
    Local,
    Command(Message),
    Remote(Message),
}

impl Link {
    pub async fn run(mut self, mut commands: mpsc::Receiver<Message>) -> Result<()> {
        let (mut r, mut w) = self.stream.split();
        let (in_tx, mut incoming) = mpsc::channel(32);
        let (out, mut outgoing) = mpsc::channel(32);
        // Keep partial TCP reads alive when UI commands or media callbacks arrive.
        let reader = async {
            loop {
                let msg: Message = timeout(Duration::from_secs(15), self.rx.recv(&mut r)).await??;
                in_tx.send(msg).await.map_err(|_| anyhow::anyhow!("接收已结束"))?;
            }
        };
        let writer = async {
            while let Some(msg) = outgoing.recv().await {
                timeout(Duration::from_secs(8), self.tx.send(&mut w, &msg)).await??;
            }
            Ok(())
        };
        let peer = self.peer;
        let me = self.me;
        let id = peer.to_string();
        let updates = self.updates;
        let emit = |e| {
            updates
                .try_send(Update::Event(peer, e))
                .map_err(|_| anyhow::anyhow!("房间事件队列已满"))
        };
        let send = |m| out.try_send(m).map_err(|_| anyhow::anyhow!("连接拥塞"));
        let factory = self.factory;
        let call = || Call::new(&factory, *me.ip(), *peer.ip());
        let media = async {
            let voice = call()?;
            let mut mic = voice.tracks();
            voice.voice(&factory, self.mic)?;
            let mut incoming_screen: Option<(Call, mpsc::UnboundedReceiver<MediaStreamTrack>)> = None;
            let mut sending: Option<(u64, Call)> = None;
            let mut request = None;
            let mut local = self.local.borrow_and_update().clone();
            send(Message::Status(local.status.clone()))?;
            if me < peer {
                send(Message::VoiceOffer(voice.offer().await?))?;
            }
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            let mut connected = false;
            let mut last_ok = Instant::now();
            loop {
                let input = tokio::select! {
                    _ = tick.tick() => Input::Tick,
                    Some(track) = mic.recv() => Input::Mic(track),
                    Some(track) = async {
                        match &mut incoming_screen {
                            Some((_, rx)) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    } => Input::Screen(track),
                    changed = self.local.changed() => { changed?; Input::Local },
                    Some(cmd) = commands.recv() => Input::Command(cmd),
                    Some(msg) = incoming.recv() => Input::Remote(msg),
                };
                match input {
                    Input::Tick => {
                        send(Message::Ping)?;
                        match voice.state() {
                            PeerConnectionState::Connected => {
                                last_ok = Instant::now();
                                if !connected {
                                    connected = true;
                                    emit(Event::Online(id.clone()))?;
                                }
                            }
                            PeerConnectionState::Failed | PeerConnectionState::Closed => bail!("语音连接中断"),
                            _ => ensure!(last_ok.elapsed() < Duration::from_secs(16), "语音连接超时"),
                        }
                        if let Some((_, start)) = request {
                            let state = incoming_screen.as_ref().map(|(call, _)| call.state());
                            if state == Some(PeerConnectionState::Connected) {
                                request = request.map(|(n, _)| (n, Instant::now()));
                            } else if Instant::now().duration_since(start) > Duration::from_secs(12) {
                                request = None;
                                incoming_screen = None;
                                send(Message::StopWatching)?;
                                emit(Event::WatchFailed(id.clone()))?;
                            }
                        }
                    }
                    Input::Mic(MediaStreamTrack::Audio(track)) => emit(Event::Audio(id.clone(), false, track))?,
                    Input::Mic(MediaStreamTrack::Video(_)) => bail!("语音通道不支持视频"),
                    Input::Screen(track) => match track {
                        MediaStreamTrack::Audio(track) => emit(Event::Audio(id.clone(), true, track))?,
                        MediaStreamTrack::Video(track) => emit(Event::Video(id.clone(), track))?,
                    },
                    Input::Local => {
                        let next = self.local.borrow_and_update().clone();
                        if next.stream_id != local.stream_id {
                            sending = None;
                        }
                        local = next;
                        send(Message::Status(local.status.clone()))?;
                    }
                    Input::Command(cmd) => {
                        match cmd {
                            Message::Watch(n) => {
                                request = Some((n, Instant::now()));
                                incoming_screen = None;
                            }
                            Message::StopWatching => {
                                request = None;
                                incoming_screen = None;
                            }
                            _ => {}
                        }
                        send(cmd)?;
                    }
                    Input::Remote(msg) => match msg {
                        Message::Ping => {}
                        Message::Members(peers) => {
                            ensure!(peers.len() <= super::LIMIT, "房间成员过多");
                            updates
                                .try_send(Update::Members(peer, peers))
                                .map_err(|_| anyhow::anyhow!("成员队列已满"))?;
                        }
                        Message::Status(status) => {
                            if !status.sharing {
                                incoming_screen = None;
                                request = None;
                            }
                            emit(Event::Status(id.clone(), status))?;
                        }
                        Message::Chat(n, text) => {
                            ensure!(text.len() <= 8192, "消息过长");
                            emit(Event::Chat(id.clone(), text))?;
                            send(Message::Ack(n))?;
                        }
                        Message::Ack(n) => updates
                            .try_send(Update::Ack(peer, n))
                            .map_err(|_| anyhow::anyhow!("回执队列已满"))?,
                        Message::VoiceOffer(offer) => {
                            ensure!(me > peer, "重复连接");
                            send(Message::VoiceAnswer(voice.answer(offer).await?))?;
                        }
                        Message::VoiceAnswer(answer) => voice.apply(answer, SdpType::Answer).await?,
                        Message::Watch(n) => {
                            if let Some(feed) = &local.feed {
                                let mut screen = call()?;
                                screen.screen(&factory, feed)?;
                                send(Message::ScreenOffer(n, screen.offer().await?))?;
                                sending = Some((n, screen));
                            } else {
                                send(Message::Status(local.status.clone()))?;
                            }
                        }
                        Message::StopWatching => sending = None,
                        Message::ScreenOffer(n, offer) => {
                            if request.is_some_and(|(wanted, _)| wanted == n) {
                                let screen = call()?;
                                let tracks = screen.tracks();
                                send(Message::ScreenAnswer(n, screen.answer(offer).await?))?;
                                incoming_screen = Some((screen, tracks));
                            }
                        }
                        Message::ScreenAnswer(n, answer) => {
                            if let Some((sent, screen)) = &sending
                                && n == *sent
                            {
                                screen.apply(answer, SdpType::Answer).await?;
                            }
                        }
                    },
                }
            }
        };
        tokio::select! {
            r = reader => r,
            r = writer => r,
            r = media => r,
        }
    }
}
