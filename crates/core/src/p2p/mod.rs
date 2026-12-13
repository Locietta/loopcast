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
    Online(String),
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
            subscriptions: subscriptions.clone(),
            me,
            secret,
            network,
            listener,
            hello: Hello {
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
    Open(Option<SocketAddrV4>, usize, Result<Box<Established>>),
    Closed(SocketAddrV4, bool, Result<()>),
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

impl Manager {
    fn connect(
        &self,
        jobs: &mut JoinSet<Job>,
        target: Option<SocketAddrV4>,
        accepted: Option<TcpStream>,
        retry: usize,
    ) {
        let key = self.secret;
        let local = self.me;
        let hello = Hello {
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
                Ok(Established {
                    peer,
                    hello,
                    stream,
                    tx,
                    rx,
                })
            };
            let result = timeout(Duration::from_secs(8), open)
                .await
                .context("连接超时，请检查 EasyTier 和防火墙")
                .and_then(|r| r);
            Job::Open(target, retry, result.map(Box::new))
        });
    }
    async fn run(mut self, seed: Option<SocketAddrV4>, mut commands: mpsc::Receiver<Chat>) -> Result<()> {
        let mut jobs = JoinSet::new();
        let mut peers = HashMap::<SocketAddrV4, mpsc::Sender<Message>>::new();
        let mut dialing = HashSet::new();
        let mut joining = seed;
        let (updates, mut incoming) = mpsc::channel(128);
        let factory = PeerConnectionFactory::default();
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
                        let est = match result {
                            Ok(est) => *est,
                            Err(e) if joining.is_some() => {
                                return Err(e.context("无法加入，请检查 EasyTier 或请在线成员重新邀请"));
                            }
                            Err(_) => {
                                if let Some(addr) = target
                                    && !peers.contains_key(&addr)
                                    && retry < RETRY_SECONDS.len()
                                    && dialing.insert(addr)
                                {
                                    if retry == 0 {
                                        self.tx.send(Event::Notice("部分成员未连接，正在重试".into())).await?;
                                    }
                                    self.connect(&mut jobs, Some(addr), None, retry + 1);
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
                            stream: est.stream,
                            tx: est.tx,
                            rx: est.rx,
                            me: self.me,
                            peer,
                            factory: factory.clone(),
                            mic: self.mic.clone(),
                            updates: updates.clone(),
                            local: self.status.clone(),
                            subscription: self.subscriptions.add(peer),
                        };
                        peers.insert(peer, tx);
                        self.tx.send(Event::Joined(peer.to_string(), est.hello.name)).await?;
                        jobs.spawn(async move { Job::Closed(peer, target.is_some(), link.run(rx).await) });
                    }
                    Job::Closed(peer, dialed, result) => {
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
                        if let Err(e) = result {
                            log::debug!("P2P link closed: {e}");
                            if dialed && dialing.insert(peer) {
                                self.connect(&mut jobs, Some(peer), None, 1);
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
            name: "publisher".into(),
            room: "test".into(),
            port: addr.port(),
        };
        let mut guest = Mesh::start("guest".into(), String::new(), Some(&wire::invite(addr, &key)), None)?;
        let (mut socket, _) = listener.accept().await?;
        let (remote, mut tx, mut rx) = wire::handshake(&mut socket, &key, &hello).await?;
        let factory = PeerConnectionFactory::default();
        let voice = rtc::Call::new(&factory, ip, ip)?;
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
        while !matches!(guest.events.recv().await.context("mesh ended")?, Event::Online(_)) {}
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
        wire::handshake(&mut socket, &key, &hello).await?;
        while !matches!(guest.events.recv().await.context("mesh ended")?, Event::Left(_)) {}
        while !matches!(guest.events.recv().await.context("mesh ended")?, Event::Joined(_, _)) {}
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
