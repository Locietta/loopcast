//! All members accept authenticated introductions. The invitation issuer has
//! no forwarding duties and can leave once the peer links are established.
mod link;
mod network;
mod rtc;
mod wire;

use crate::share::Feed;
use anyhow::{Context, Result, bail, ensure};
use livekit::webrtc::{audio_source::native::NativeAudioSource, prelude::*};
use std::{
    collections::{HashMap, HashSet},
    net::{SocketAddr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpSocket, TcpStream},
    sync::{mpsc, watch},
    task::JoinSet,
    time::timeout,
};
use wire::{Cipher, Hello, Message, Secret};

const LIMIT: usize = 16;

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Presence {
    pub mic: bool,
    pub muted: bool,
    pub deafened: bool,
    pub sharing: bool,
    pub audio: bool,
}
pub(crate) fn valid_link(value: &str) -> bool {
    wire::parse(value).is_ok()
}

#[derive(Clone, Default)]
struct Local {
    status: Presence,
    feed: Option<Feed>,
    stream_id: u64,
}

pub(crate) enum Event {
    Ready(String, String),
    Joined(String, String),
    Status(String, Presence),
    Left(String),
    Audio(String, bool, RtcAudioTrack),
    Video(String, RtcVideoTrack),
    Chat(String, String),
    ChatResult(u64, String, bool),
    WatchFailed(String),
    Viewer(String, bool),
    Error(String),
    Notice(String),
    Routes(HashMap<std::net::Ipv4Addr, bool>),
}

enum Update {
    Ack(SocketAddrV4, u64),
    Members(SocketAddrV4, Vec<SocketAddrV4>),
    Event(SocketAddrV4, Event),
}
// Each link observes its latest subscription independently of the chat queues.
// Replacing a link always starts with a fresh, unsubscribed receiver.
#[derive(Default, Clone)]
struct Subscriptions(Arc<parking_lot::Mutex<HashMap<SocketAddrV4, watch::Sender<bool>>>>);

impl Subscriptions {
    fn add(&self, peer: SocketAddrV4) -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        self.0.lock().insert(peer, tx);
        rx
    }

    fn set(&self, peer: SocketAddrV4, on: bool) -> bool {
        self.0.lock().get(&peer).is_some_and(|tx| tx.send(on).is_ok())
    }

    fn remove(&self, peer: SocketAddrV4) {
        self.0.lock().remove(&peer);
    }
}

struct Chat(u64, String);

pub(crate) struct Mesh {
    pub events: mpsc::Receiver<Event>,
    pub invite: String,
    local: watch::Sender<Local>,
    commands: mpsc::Sender<Chat>,
    subscriptions: Subscriptions,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Mesh {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Mesh {
    pub fn start(name: String, room: String, invite: Option<&str>, mic: Option<NativeAudioSource>) -> Result<Self> {
        ensure!(
            !name.trim().is_empty() && name.len() <= 160 && room.len() <= 256,
            "昵称或房间名过长"
        );
        let network = network::detect()?;
        let (seed, secret) = if let Some(link) = invite {
            let (addr, secret) = wire::parse(link)?;
            ensure!(
                network.allows(*addr.ip()) && addr.port() >= 1024,
                "邀请地址不在当前 EasyTier 子网内"
            );
            (Some(addr), secret)
        } else {
            ensure!(!room.trim().is_empty(), "请填写房间名");
            (None, wire::random()?)
        };
        let listener = std::net::TcpListener::bind((network.ip, 0))?;
        listener.set_nonblocking(true)?;
        let me = SocketAddrV4::new(network.ip, listener.local_addr()?.port());
        let listener = TcpListener::from_std(listener)?;
        let (tx, events) = mpsc::channel(128);
        let (commands, rx) = mpsc::channel(64);
        let (local, status) = watch::channel(Local::default());
        let mic = mic.unwrap_or_else(|| NativeAudioSource::new(AudioSourceOptions::default(), 48000, 1, 0));
        let subscriptions = Subscriptions::default();
        let manager = Manager {
            factory: PeerConnectionFactory::default(),
            subscriptions: subscriptions.clone(),
            me,
            secret,
            network,
            listener,
            hello: Hello {
                ice_tcp: true,
                port: me.port(),
                room,
                name,
            },
            mic,
            status,
            tx: tx.clone(),
        };
        let task = tokio::spawn(async move {
            if let Err(e) = manager.run(seed, rx).await {
                log::debug!("P2P connection failed: {e:#}");
                let _ = tx.send(Event::Error(format!("P2P 连接失败：{e}"))).await;
            }
        });
        Ok(Self {
            events,
            invite: wire::invite(me, &secret),
            local,
            commands,
            subscriptions,
            task,
        })
    }
    pub fn publish(&self, status: Presence, feed: Option<Feed>) {
        self.local.send_if_modified(|s| {
            if s.status == status {
                return false;
            }
            if s.status.sharing != status.sharing {
                s.stream_id += 1;
            }
            s.status = status;
            s.feed = feed;
            true
        });
    }
    pub fn watch(&self, id: &str, on: bool) -> bool {
        id.parse().is_ok_and(|peer| self.subscriptions.set(peer, on))
    }
    pub fn chat(&self, id: u64, text: String) -> bool {
        text.len() <= 8192 && self.commands.try_send(Chat(id, text)).is_ok()
    }
}

struct Manager {
    factory: PeerConnectionFactory,
    subscriptions: Subscriptions,
    me: SocketAddrV4,
    network: network::Network,
    secret: Secret,
    listener: TcpListener,
    hello: Hello,
    mic: NativeAudioSource,
    status: watch::Receiver<Local>,
    tx: mpsc::Sender<Event>,
}
struct Established {
    peer: SocketAddrV4,
    hello: Hello,
    stream: TcpStream,
    tx: Cipher,
    rx: Cipher,
}
enum Job {
    Routes,
    Open(Option<SocketAddrV4>, usize, Result<Box<(Established, link::Voice)>>),
    Closed(SocketAddrV4, Option<usize>, Result<()>),
}

struct Pending {
    client_id: u64,
    text: String,
    waiting: HashSet<SocketAddrV4>,
    sent: tokio::time::Instant,
    delivered: bool,
}
impl Pending {
    fn resolve(&mut self, peer: SocketAddrV4, acknowledged: bool) -> Option<bool> {
        if !self.waiting.remove(&peer) {
            return None;
        }
        self.delivered |= acknowledged;
        self.waiting.is_empty().then_some(self.delivered)
    }
}

enum Input {
    Routes,
    Timeout,
    Incoming(TcpStream, SocketAddr),
    Job(Job),
    Peer(Update),
    Chat(Chat),
}
const RETRY_SECONDS: [u64; 5] = [2, 4, 8, 16, 30];

// A rapidly flapping link must not restart the retry sequence forever.
fn next_retry(previous: usize, online: Duration) -> usize {
    if online >= Duration::from_secs(30) {
        1
    } else {
        previous + 1
    }
}

impl Manager {
    fn connect(
        &self,
        jobs: &mut JoinSet<Job>,
        target: Option<SocketAddrV4>,
        accepted: Option<TcpStream>,
        retry: usize,
    ) {
        let factory = self.factory.clone();
        let mic = self.mic.clone();
        let key = self.secret;
        let local = self.me;
        let hello = Hello {
            ice_tcp: self.hello.ice_tcp,
            name: self.hello.name.clone(),
            room: self.hello.room.clone(),
            port: local.port(),
        };
        jobs.spawn(async move {
            if retry > 0 {
                tokio::time::sleep(Duration::from_secs(RETRY_SECONDS[retry - 1])).await;
            }
            let open = async {
                let mut stream = if let Some(socket) = accepted {
                    socket
                } else {
                    let socket = TcpSocket::new_v4()?;
                    socket.bind(SocketAddrV4::new(*local.ip(), 0).into())?;
                    socket.connect(target.unwrap().into()).await?
                };
                stream.set_nodelay(true)?;
                let SocketAddr::V4(mut peer) = stream.peer_addr()? else {
                    bail!("需要 IPv4")
                };
                let (hello, tx, rx) = wire::handshake(&mut stream, &key, &hello).await?;
                peer.set_port(hello.port);
                ensure!(target.is_none_or(|addr| addr == peer), "地址不匹配");
                Ok::<_, anyhow::Error>(Established {
                    peer,
                    hello,
                    stream,
                    tx,
                    rx,
                })
            };
            let result = async {
                let mut est = timeout(Duration::from_secs(8), open)
                    .await
                    .context("连接超时，请检查 EasyTier 和防火墙")??;
                // Finish ICE before advertising a participant or announcing the room.
                let voice = timeout(
                    Duration::from_secs(14),
                    link::Voice::connect(&mut est, local, &factory, mic),
                )
                .await
                .context("语音连接超时，请检查双方 EasyTier 与防火墙")?
                .context("无法建立语音连接，请双方更新客户端并检查 EasyTier")?;
                Ok(Box::new((est, voice)))
            }
            .await;
            Job::Open(target, retry, result)
        });
    }
    async fn run(mut self, seed: Option<SocketAddrV4>, mut commands: mpsc::Receiver<Chat>) -> Result<()> {
        let mut jobs = JoinSet::new();
        let mut peers = HashMap::<SocketAddrV4, mpsc::Sender<Message>>::new();
        let mut dialing = HashSet::new();
        let mut joining = seed;
        let (updates, mut incoming) = mpsc::channel(128);
        let mut serial = 0u64;
        let mut pending = HashMap::<u64, Pending>::new();
        let mut sweep = tokio::time::interval(Duration::from_millis(500));
        let mut routes = tokio::time::interval(Duration::from_secs(15));
        if let Some(addr) = seed {
            self.connect(&mut jobs, Some(addr), None, 0);
            dialing.insert(addr);
        } else {
            self.tx
                .send(Event::Ready(self.me.to_string(), self.hello.room.clone()))
                .await?;
        }
        loop {
            let input = tokio::select! {
                _ = routes.tick(), if !peers.is_empty() => Input::Routes,
                _ = sweep.tick(), if !pending.is_empty() => Input::Timeout,
                accepted = self.listener.accept(), if joining.is_none() && jobs.len() < LIMIT * 2 => {
                    let (socket, addr) = accepted?;
                    Input::Incoming(socket, addr)
                }
                Some(done) = jobs.join_next() => Input::Job(done?),
                Some(msg) = incoming.recv() => Input::Peer(msg),
                Some(command) = commands.recv() => Input::Chat(command),
            };
            match input {
                Input::Timeout => {
                    let expired: Vec<_> = pending
                        .iter()
                        .filter(|(_, p)| p.sent.elapsed() >= Duration::from_secs(9))
                        .map(|(&n, _)| n)
                        .collect();
                    for n in expired {
                        if let Some(p) = pending.remove(&n) {
                            self.tx.send(Event::ChatResult(p.client_id, p.text, false)).await?;
                        }
                    }
                }
                Input::Routes => {
                    let tx = self.tx.clone();
                    jobs.spawn(async move {
                        let _ = tx.send(Event::Routes(network::routes().await)).await;
                        Job::Routes
                    });
                }
                Input::Incoming(stream, addr) => {
                    if let SocketAddr::V4(from) = addr
                        && self.network.allows(*from.ip())
                        && peers.len() < LIMIT
                    {
                        self.connect(&mut jobs, None, Some(stream), 0);
                    }
                }
                Input::Job(done) => match done {
                    Job::Routes => {}
                    Job::Open(target, retry, result) => {
                        if let Some(addr) = target {
                            dialing.remove(&addr);
                        }
                        let (est, voice) = match result {
                            Ok(est) => *est,
                            Err(e) if joining.is_some() => {
                                log::warn!("P2P join failed: {e}");
                                return Err(e);
                            }
                            Err(e) => {
                                let Some(addr) = target.filter(|addr| !peers.contains_key(addr)) else {
                                    continue;
                                };
                                log::warn!("P2P reconnect attempt {retry} failed: {e}");
                                if retry < RETRY_SECONDS.len() {
                                    if retry == 0 {
                                        self.tx.send(Event::Notice("部分成员未连接，正在重试".into())).await?;
                                    }
                                    dialing.insert(addr);
                                    self.connect(&mut jobs, Some(addr), None, retry + 1);
                                } else {
                                    self.tx
                                        .send(Event::Notice("无法重新连接，请让在线成员重新邀请".into()))
                                        .await?;
                                }
                                continue;
                            }
                        };
                        let peer = est.peer;
                        if peer == self.me || peers.contains_key(&peer) || peers.len() >= LIMIT {
                            continue;
                        }
                        if joining.take().is_some() {
                            ensure!(!est.hello.room.is_empty(), "房间已关闭");
                            self.hello.room = est.hello.room;
                            self.tx
                                .send(Event::Ready(self.me.to_string(), self.hello.room.clone()))
                                .await?;
                        }
                        let (tx, rx) = mpsc::channel(64);
                        // Tell the newcomer who was already here. Only the newcomer
                        // dials those peers, so pairs cannot race two simultaneous opens.
                        if target.is_none() {
                            tx.try_send(Message::Members(peers.keys().copied().collect())).ok();
                        }
                        let link = link::Link {
                            ice_tcp: est.hello.ice_tcp,
                            stream: est.stream,
                            tx: est.tx,
                            rx: est.rx,
                            me: self.me,
                            peer,
                            factory: self.factory.clone(),
                            voice,
                            updates: updates.clone(),
                            local: self.status.clone(),
                            subscription: self.subscriptions.add(peer),
                        };
                        peers.insert(peer, tx);
                        self.tx.send(Event::Joined(peer.to_string(), est.hello.name)).await?;
                        jobs.spawn(async move {
                            let started = tokio::time::Instant::now();
                            let result = link.run(rx).await;
                            let next = next_retry(retry, started.elapsed());
                            Job::Closed(peer, target.map(|_| next), result)
                        });
                    }
                    Job::Closed(peer, next, result) => {
                        peers.remove(&peer);
                        self.subscriptions.remove(peer);
                        // A leave and a chat send can cross in flight. Only live
                        // recipients can still acknowledge the message.
                        let settled: Vec<_> = pending
                            .iter_mut()
                            .filter_map(|(&n, p)| p.resolve(peer, false).map(|ok| (n, ok)))
                            .collect();
                        for (n, ok) in settled {
                            if let Some(p) = pending.remove(&n) {
                                self.tx.send(Event::ChatResult(p.client_id, p.text, ok)).await?;
                            }
                        }
                        self.tx.send(Event::Left(peer.to_string())).await?;
                        if let Err(e) = result
                            && let Some(attempt) = next
                        {
                            log::info!("P2P link closed (retry {attempt}): {e}");
                            if attempt > RETRY_SECONDS.len() {
                                self.tx
                                    .send(Event::Notice("连接反复中断，请让在线成员重新邀请".into()))
                                    .await?;
                            } else if dialing.insert(peer) {
                                self.connect(&mut jobs, Some(peer), None, attempt);
                            }
                        }
                    }
                },
                Input::Peer(msg) => match msg {
                    Update::Ack(peer, n) => {
                        if let Some(p) = pending.get_mut(&n)
                            && p.resolve(peer, true).is_some()
                        {
                            let p = pending.remove(&n).unwrap();
                            self.tx.send(Event::ChatResult(p.client_id, p.text, true)).await?;
                        }
                    }
                    Update::Event(peer, e) => {
                        if peers.contains_key(&peer) {
                            self.tx.send(e).await?;
                        }
                    }
                    Update::Members(from, members) => {
                        if peers.contains_key(&from) {
                            for peer in members {
                                if peer != self.me
                                    && self.network.allows(*peer.ip())
                                    && peer.port() >= 1024
                                    && peers.len() + dialing.len() < LIMIT
                                    && !peers.contains_key(&peer)
                                    && dialing.insert(peer)
                                {
                                    self.connect(&mut jobs, Some(peer), None, 0);
                                }
                            }
                        }
                    }
                },
                Input::Chat(Chat(id, text)) => {
                    if peers.is_empty() || pending.len() >= 64 || peers.values().any(|tx| tx.capacity() == 0) {
                        self.tx.send(Event::ChatResult(id, text, false)).await?;
                        continue;
                    }
                    serial += 1;
                    for tx in peers.values() {
                        let _ = tx.try_send(Message::Chat(serial, text.clone()));
                    }
                    pending.insert(
                        serial,
                        Pending {
                            client_id: id,
                            text,
                            waiting: peers.keys().copied().collect(),
                            sent: tokio::time::Instant::now(),
                            delivered: false,
                        },
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn latest_subscription_survives_bursts_and_resets_on_reconnect() {
        let subscriptions = Subscriptions::default();
        let peer = "10.0.0.2:1234".parse().unwrap();
        let mut rx = subscriptions.add(peer);
        for i in 0..1000 {
            assert!(subscriptions.set(peer, i % 2 == 0));
        }
        assert!(rx.has_changed().unwrap());
        assert!(!*rx.borrow_and_update());
        assert!(subscriptions.set(peer, true));
        subscriptions.remove(peer);
        assert!(!subscriptions.set(peer, true));
        assert!(!*subscriptions.add(peer).borrow());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[ignore = "requires a running EasyTier adapter"]
    async fn screen_failure_and_reconnect() -> Result<()> {
        timeout(Duration::from_secs(35), exercise_recovery()).await?
    }

    async fn exercise_recovery() -> Result<()> {
        let ip = network::detect()?.ip;
        let listener = TcpListener::bind((ip, 0)).await?;
        let addr = SocketAddrV4::new(ip, listener.local_addr()?.port());
        let key = wire::random()?;
        let hello = Hello {
            ice_tcp: false,
            name: "publisher".into(),
            room: "test".into(),
            port: addr.port(),
        };
        let mut guest = Mesh::start("guest".into(), String::new(), Some(&wire::invite(addr, &key)), None)?;
        let (mut socket, _) = listener.accept().await?;
        let (remote, mut tx, mut rx) = wire::handshake(&mut socket, &key, &hello).await?;
        // Legacy publishers announce their share before negotiating voice.
        let status = Presence {
            sharing: true,
            ..Default::default()
        };
        tx.send(&mut socket, &Message::Status(status.clone())).await?;
        let factory = PeerConnectionFactory::default();
        let voice = rtc::Call::new(&factory, ip, ip, false)?;
        voice.voice(
            &factory,
            NativeAudioSource::new(AudioSourceOptions::default(), 48000, 1, 0),
        )?;
        if hello.port < remote.port {
            tx.send(&mut socket, &Message::VoiceOffer(voice.offer().await?)).await?;
        }
        loop {
            match rx.recv(&mut socket).await? {
                Message::VoiceOffer(offer) => {
                    tx.send(&mut socket, &Message::VoiceAnswer(voice.answer(offer).await?))
                        .await?;
                    break;
                }
                Message::VoiceAnswer(answer) => {
                    voice.apply(answer, SdpType::Answer).await?;
                    break;
                }
                _ => {}
            }
        }
        assert!(matches!(guest.events.recv().await, Some(Event::Ready(_, _))));
        assert!(matches!(
            guest.events.recv().await,
            Some(Event::Joined(id, name)) if id == addr.to_string() && name == "publisher"
        ));
        loop {
            match guest.events.recv().await.context("mesh ended")? {
                Event::Status(_, s) => {
                    assert_eq!(s, status);
                    break;
                }
                Event::Audio(_, false, _) | Event::Routes(_) => {}
                _ => bail!("unexpected event before initial status"),
            }
        }
        ensure!(guest.watch(&addr.to_string(), true));
        loop {
            if let Message::Watch(n) = rx.recv(&mut socket).await? {
                let invalid = serde_json::from_str(r#"{"sdp":"","candidates":[]}"#)?;
                tx.send(&mut socket, &Message::ScreenOffer(n, invalid)).await?;
                break;
            }
        }
        while !matches!(guest.events.recv().await.context("mesh ended")?, Event::WatchFailed(_)) {}
        while !matches!(rx.recv::<Message>(&mut socket).await?, Message::StopWatching) {}
        tx.send(&mut socket, &Message::Chat(1, "test".into())).await?;
        while !matches!(rx.recv::<Message>(&mut socket).await?, Message::Ack(1)) {}
        assert_eq!(voice.state(), PeerConnectionState::Connected);

        // Drop the established link and reject the first retry. The second
        // reconnect must authenticate and rejoin without another invitation.
        drop(socket);
        drop(listener.accept().await?);
        let (mut socket, _) = listener.accept().await?;
        let (remote, tx, rx) = wire::handshake(&mut socket, &key, &hello).await?;
        let mut rejoined = Established {
            peer: SocketAddrV4::new(ip, remote.port),
            hello: remote,
            stream: socket,
            tx,
            rx,
        };
        let _voice = link::Voice::connect(
            &mut rejoined,
            addr,
            &factory,
            NativeAudioSource::new(AudioSourceOptions::default(), 48000, 1, 0),
        )
        .await?;
        while !matches!(guest.events.recv().await.context("mesh ended")?, Event::Left(_)) {}
        while !matches!(guest.events.recv().await.context("mesh ended")?, Event::Joined(_, _)) {}
        Ok(())
    }

    #[test]
    fn reconnect_budget_only_resets_after_stable_media() {
        let mut attempt = 0;
        for _ in 0..=RETRY_SECONDS.len() {
            attempt = next_retry(attempt, Duration::from_secs(2));
        }
        assert!(attempt > RETRY_SECONDS.len());
        assert_eq!(next_retry(4, Duration::from_secs(30)), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[ignore = "requires a running EasyTier adapter"]
    async fn signaling_alone_never_announces_a_peer() -> Result<()> {
        let ip = network::detect()?.ip;
        let listener = TcpListener::bind((ip, 0)).await?;
        let addr = SocketAddrV4::new(ip, listener.local_addr()?.port());
        let key = wire::random()?;
        let mut guest = Mesh::start("guest".into(), String::new(), Some(&wire::invite(addr, &key)), None)?;
        let (mut socket, _) = timeout(Duration::from_secs(5), listener.accept()).await??;
        let hello = Hello {
            ice_tcp: true,
            name: "host".into(),
            room: "test".into(),
            port: addr.port(),
        };
        wire::handshake(&mut socket, &key, &hello).await?;
        // Old behavior reported Ready and Joined even though no media was exchanged.
        assert!(timeout(Duration::from_millis(300), guest.events.recv()).await.is_err());
        drop(socket);
        assert!(matches!(
            timeout(Duration::from_secs(5), guest.events.recv()).await?,
            Some(Event::Error(_))
        ));

        // The inviter must also stay quiet when a guest repeatedly connects
        // and closes the control socket without establishing voice.
        let mut host = Mesh::start("host".into(), "test".into(), None, None)?;
        assert!(matches!(host.events.recv().await, Some(Event::Ready(_, _))));
        let (addr, key) = wire::parse(&host.invite)?;
        let hello = Hello {
            ice_tcp: true,
            name: "guest".into(),
            room: String::new(),
            port: listener.local_addr()?.port(),
        };
        for _ in 0..2 {
            let mut socket = TcpStream::connect(addr).await?;
            timeout(Duration::from_secs(5), wire::handshake(&mut socket, &key, &hello)).await??;
            assert!(timeout(Duration::from_millis(300), host.events.recv()).await.is_err());
        }
        assert!(timeout(Duration::from_millis(300), host.events.recv()).await.is_err());
        Ok(())
    }

    #[test]
    fn delivery_survives_departure_in_either_order() {
        let a = "10.0.0.2:1234".parse().unwrap();
        let b = "10.0.0.3:1234".parse().unwrap();
        let pending = || Pending {
            client_id: 1,
            text: String::new(),
            waiting: HashSet::from([a, b]),
            sent: tokio::time::Instant::now(),
            delivered: false,
        };
        let mut p = pending();
        assert_eq!(p.resolve(a, false), None);
        assert_eq!(p.resolve(a, true), None);
        assert_eq!(p.resolve(b, true), Some(true));
        let mut p = pending();
        assert_eq!(p.resolve(b, true), None);
        assert_eq!(p.resolve(a, false), Some(true));
        let mut p = pending();
        assert_eq!(p.resolve(a, false), None);
        assert_eq!(p.resolve(b, false), Some(false));
    }
}
