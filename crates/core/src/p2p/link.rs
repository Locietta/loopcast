//! One authenticated TCP signaling link per participant pair. Media is WebRTC.
use super::{
    Event, Local, Update,
    rtc::{Call, Description},
    wire::{Cipher, Message},
};
use anyhow::{Result, bail, ensure};
use livekit::webrtc::{audio_source::native::NativeAudioSource, prelude::*};
use std::{net::SocketAddrV4, pin::Pin, time::Duration};
use tokio::{
    net::TcpStream,
    sync::{mpsc, watch},
    time::{Instant, timeout},
};

pub(super) struct Link {
    pub ice_tcp: bool,
    pub stream: TcpStream,
    pub tx: Cipher,
    pub rx: Cipher,
    pub me: SocketAddrV4,
    pub peer: SocketAddrV4,
    pub factory: PeerConnectionFactory,
    pub voice: Voice,
    pub updates: mpsc::Sender<Update>,
    pub local: watch::Receiver<Local>,
    pub subscription: watch::Receiver<bool>,
}

pub(super) struct Voice {
    call: Call,
    tracks: mpsc::UnboundedReceiver<MediaStreamTrack>,
    early: Vec<Message>,
}

impl Voice {
    pub(super) async fn connect(
        est: &mut super::Established,
        me: SocketAddrV4,
        factory: &PeerConnectionFactory,
        mic: NativeAudioSource,
    ) -> Result<Self> {
        let peer = est.peer;
        let call = Call::new(factory, *me.ip(), *peer.ip(), est.hello.ice_tcp)?;
        let tracks = call.tracks();
        call.voice(factory, mic)?;
        let mut early = Vec::new();
        if me < peer {
            est.tx
                .send(&mut est.stream, &Message::VoiceOffer(call.offer().await?))
                .await?;
        }
        loop {
            match est.rx.recv(&mut est.stream).await? {
                Message::VoiceOffer(offer) if me > peer => {
                    let answer = call.answer(offer).await?;
                    est.tx.send(&mut est.stream, &Message::VoiceAnswer(answer)).await?;
                    break;
                }
                Message::VoiceAnswer(answer) if me < peer => {
                    call.apply(answer, SdpType::Answer).await?;
                    break;
                }
                // Legacy clients can send presence and introductions before SDP.
                Message::Ping => {}
                msg @ (Message::Status(_) | Message::Members(_) | Message::Chat(_, _)) if early.len() < 16 => {
                    early.push(msg)
                }
                _ => bail!("语音协商顺序异常"),
            }
        }
        loop {
            match call.state() {
                PeerConnectionState::Connected => break,
                PeerConnectionState::Failed | PeerConnectionState::Closed => bail!("语音通道不可用"),
                _ => tokio::time::sleep(Duration::from_millis(25)).await,
            }
        }
        Ok(Self { call, tracks, early })
    }
}

// Poll screen setup alongside voice and signaling. Replacing a job drops its
// unfinished Call, including when the remote stops watching during ICE gathering.
type Setup<T> = Pin<Box<dyn Future<Output = (u64, Result<T>)> + Send>>;
type Sending = (Call, Option<Description>);
type Receiving = (Call, mpsc::UnboundedReceiver<MediaStreamTrack>, Description);

fn setup<T: 'static>(n: u64, work: impl Future<Output = Result<T>> + Send + 'static) -> Setup<T> {
    Box::pin(async move {
        let result = timeout(Duration::from_secs(8), work)
            .await
            .unwrap_or_else(|e| Err(e.into()));
        (n, result)
    })
}

async fn complete<T>(job: &mut Option<Setup<T>>) -> (u64, Result<T>) {
    match job {
        Some(f) => f.await,
        None => std::future::pending().await,
    }
}

enum Input {
    Tick,
    Mic(MediaStreamTrack),
    Screen(MediaStreamTrack),
    Local,
    Command(Message),
    Subscription,
    SendReady(u64, Result<Sending>),
    ReceiveReady(u64, Result<Receiving>),
    Remote(Message),
}

impl Link {
    pub async fn run(mut self, mut commands: mpsc::Receiver<Message>) -> Result<()> {
        let (mut r, mut w) = self.stream.split();
        let (in_tx, mut incoming) = mpsc::channel(32);
        let (out, mut outgoing) = mpsc::channel(32);
        for msg in self.voice.early {
            in_tx.try_send(msg).map_err(|_| anyhow::anyhow!("入房消息过多"))?;
        }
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
        let tcp = self.ice_tcp;
        let media = async {
            let voice = self.voice.call;
            let mut mic = self.voice.tracks;
            let mut incoming_screen: Option<(Call, mpsc::UnboundedReceiver<MediaStreamTrack>)> = None;
            let mut sending: Option<(u64, Call)> = None;
            let mut viewer = false;
            let mut screen_ok = Instant::now();
            let mut request = None;
            let mut serial = 0;
            let mut outgoing_setup = None;
            let mut incoming_setup = None;
            let mut local = self.local.borrow_and_update().clone();
            send(Message::Status(local.status.clone()))?;
            let mut tick = tokio::time::interval(Duration::from_secs(2));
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
                    (n, result) = complete(&mut outgoing_setup) => Input::SendReady(n, result),
                    (n, result) = complete(&mut incoming_setup) => Input::ReceiveReady(n, result),
                    changed = self.subscription.changed() => { changed?; Input::Subscription },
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
                            }
                            PeerConnectionState::Failed | PeerConnectionState::Closed => bail!("语音连接中断"),
                            _ => ensure!(last_ok.elapsed() < Duration::from_secs(16), "语音连接超时"),
                        }
                        if let Some((n, screen)) = &sending {
                            if screen.state() == PeerConnectionState::Connected {
                                screen_ok = Instant::now();
                                if !viewer {
                                    viewer = true;
                                    emit(Event::Viewer(id.clone(), true))?;
                                }
                            } else if screen_ok.elapsed() > Duration::from_secs(16) {
                                send(Message::ScreenFailed(*n))?;
                                sending = None;
                            }
                        }
                        if let Some((_, start)) = request {
                            let state = incoming_screen.as_ref().map(|(call, _)| call.state());
                            if state == Some(PeerConnectionState::Connected) {
                                request = request.map(|(n, _)| (n, Instant::now()));
                            } else if Instant::now().duration_since(start) > Duration::from_secs(12) {
                                request = None;
                                incoming_setup = None;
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
                            outgoing_setup = None;
                            sending = None;
                        }
                        local = next;
                        send(Message::Status(local.status.clone()))?;
                    }
                    Input::Command(cmd) => send(cmd)?,
                    Input::Subscription => {
                        incoming_setup = None;
                        incoming_screen = None;
                        if *self.subscription.borrow_and_update() {
                            serial += 1;
                            request = Some((serial, Instant::now()));
                            send(Message::Watch(serial))?;
                        } else {
                            request = None;
                            send(Message::StopWatching)?;
                        }
                    }
                    Input::SendReady(n, result) => {
                        outgoing_setup = None;
                        match result {
                            Ok((screen, offer)) => {
                                if let Some(offer) = offer {
                                    send(Message::ScreenOffer(n, offer))?;
                                }
                                screen_ok = Instant::now();
                                sending = Some((n, screen));
                            }
                            Err(e) => {
                                log::debug!("P2P screen sender setup failed: {e}");
                                send(Message::ScreenFailed(n))?;
                            }
                        }
                    }
                    Input::ReceiveReady(n, result) => {
                        incoming_setup = None;
                        match result {
                            Ok((screen, tracks, answer)) => {
                                send(Message::ScreenAnswer(n, answer))?;
                                incoming_screen = Some((screen, tracks));
                            }
                            Err(e) => {
                                log::debug!("P2P screen receiver setup failed: {e}");
                                request = None;
                                send(Message::StopWatching)?;
                                emit(Event::WatchFailed(id.clone()))?;
                            }
                        }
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
                                incoming_setup = None;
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
                        Message::VoiceOffer(_) | Message::VoiceAnswer(_) => bail!("重复语音协商"),
                        Message::Watch(n) => {
                            sending = None;
                            outgoing_setup = None;
                            if let Some(feed) = local.feed.clone() {
                                let factory = factory.clone();
                                outgoing_setup = Some(setup(n, async move {
                                    let mut screen = Call::new(&factory, *me.ip(), *peer.ip(), tcp)?;
                                    screen.screen(&factory, &feed)?;
                                    let offer = screen.offer().await?;
                                    Ok((screen, Some(offer)))
                                }));
                            } else {
                                send(Message::Status(local.status.clone()))?;
                            }
                        }
                        Message::StopWatching => {
                            outgoing_setup = None;
                            sending = None;
                        }
                        Message::ScreenOffer(n, offer) => {
                            if request.is_some_and(|(wanted, _)| wanted == n) {
                                let factory = factory.clone();
                                incoming_setup = Some(setup(n, async move {
                                    let screen = Call::new(&factory, *me.ip(), *peer.ip(), tcp)?;
                                    let tracks = screen.tracks();
                                    let answer = screen.answer(offer).await?;
                                    Ok((screen, tracks, answer))
                                }));
                            }
                        }
                        Message::ScreenAnswer(n, answer) => {
                            if let Some((_, screen)) = sending.take_if(|(sent, _)| n == *sent) {
                                outgoing_setup = Some(setup(n, async move {
                                    screen.apply(answer, SdpType::Answer).await?;
                                    Ok((screen, None))
                                }));
                            }
                        }
                        Message::ScreenFailed(n) => {
                            if request.is_some_and(|(wanted, _)| wanted == n) {
                                incoming_setup = None;
                                incoming_screen = None;
                                request = None;
                                emit(Event::WatchFailed(id.clone()))?;
                            }
                        }
                    },
                }
                if viewer && sending.is_none() {
                    viewer = false;
                    emit(Event::Viewer(id.clone(), false))?;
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
