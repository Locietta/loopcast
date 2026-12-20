//! Maps a `QuicSession` (loopcast-relay or QUIC hub) into the room actor's
//! shared participant snapshots, voice mixer, hardware video players, and chat.

use std::time::{SystemTime, UNIX_EPOCH};

use log::debug;
use loopcast_proto::{ClientMsg, PeerSnapshot};

use super::*;

fn peer_id_str(peer_id: u32) -> String {
    peer_id.to_string()
}

fn parse_peer_id(identity: &str) -> Option<u32> {
    identity.parse::<u32>().ok()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn apply_snapshot(target: &mut ParticipantInfo, snap: &PeerSnapshot) {
    target.avatar = snap.avatar;
    target.name = snap.display_name.clone();
    target.has_mic = snap.mic;
    target.mic_muted = !snap.mic || snap.muted;
    target.deafened = snap.deafened;
    target.streaming = snap.sharing;
    target.stream_audio = snap.sharing && snap.stream_audio;
    target.network = snap.network_stats();
}

impl Actor {
    fn mark_duplicates(&mut self, name: &str) {
        if self.participants.values().filter(|p| p.name == name).nth(1).is_some() {
            for p in self.participants.values_mut().filter(|p| p.name == name) {
                p.duplicate_name = true;
            }
        }
    }

    pub(super) fn sync_profile(&mut self) {
        let Some(target) = &self.target else { return };
        let Some(me) = self.participants.get_mut(&self.local_identity) else {
            return;
        };
        me.photo = self.config.photo.clone();
        me.avatar = self.config.avatar;
        if self.profiles
            && let Some(q) = &self.quic
        {
            me.name = target.name.clone();
            q.send(ClientMsg::Profile {
                photo: me.photo.to_string(),
                display_name: me.name.clone(),
                avatar: me.avatar,
            });
            let name = me.name.clone();
            self.mark_duplicates(&name);
        }
        self.dirty = true;
    }

    pub(super) fn start_quic(
        &mut self,
        server: String,
        cert_sha256: Option<String>,
        room: String,
        secret: String,
        name: String,
    ) {
        if self.target.is_some() {
            self.leave(None);
        }
        let display = crate::quic::normalize_relay_server(&server).unwrap_or_else(|| server.trim().to_string());
        self.quic_cert_sha256 = cert_sha256.clone();

        self.room_name = room.clone();
        self.target = Some(Arc::new(JoinRequest {
            server: display,
            cert_sha256,
            room,
            secret: Zeroizing::new(secret),
            name,
        }));
        self.connection = Connection::Connecting;
        self.dirty = true;
        self.start_join();
    }

    pub(super) fn start_join(&mut self) {
        let Some(target) = self.target.clone() else { return };
        let voice = self.ensure_voice();
        let video_gpu = self.config.video_gpu.clone();
        // Keeping the future on the actor makes leaving cancel the handshake
        // and release its copy of the target synchronously.
        self.connecting = Some(Box::pin(async move {
            tokio::time::timeout(
                Duration::from_secs(20),
                QuicSession::connect_borrowed(
                    &target.server,
                    target.cert_sha256.as_deref(),
                    target.room.clone(),
                    &target.secret,
                    target.name.clone(),
                    voice,
                    video_gpu,
                ),
            )
            .await
            .map_err(|_| anyhow::anyhow!("连接中继超时"))?
        }));
    }

    pub(super) fn on_quic_connected(&mut self, result: Result<QuicSession>) {
        match result {
            Ok(session) => {
                self.quic = Some(session);
                self.welcome_deadline = Some(Instant::now() + Duration::from_secs(10));
            }
            Err(e) => self.disconnected(format!("无法连接 QUIC 中继：{e:#}")),
        }
    }

    pub(super) fn refresh_quic(&mut self) {
        let Some(quic) = &self.quic else {
            return;
        };
        let (sharing, stream_audio, active_codec, encode_codecs) = match &self.share {
            Share::Live(s) => (
                true,
                s.has_audio(),
                s.active_codec(),
                Some(s.supported_codecs().to_vec()),
            ),
            _ => (false, false, None, None),
        };
        if matches!(self.share, Share::Off) {
            quic.clear_share();
        }
        let mic = self.voice.is_some();
        let muted = !mic || self.local.mic_muted();
        let deafened = self.local.deafened;
        quic.send(ClientMsg::Presence {
            mic,
            muted,
            deafened,
            sharing,
            share_id: if sharing { quic.share_id() } else { 0 },
            stream_audio,
            active_codec,
            encode_codecs,
        });
        if let Some(p) = self.participants.get_mut(&self.local_identity) {
            p.has_mic = mic;
            p.mic_muted = muted;
            p.deafened = deafened;
            p.streaming = sharing;
            p.stream_audio = sharing && stream_audio;
            self.dirty = true;
        }
    }

    pub(super) fn on_quic(&mut self, event: QuicEvent) {
        match event {
            QuicEvent::Welcome {
                protected,
                profiles,
                peer_id,
                room,
                peers,
                relay_mode: _,
                cert_sha256,
            } => {
                if let Some(session) = self.quic.as_mut()
                    && let Err(e) = session.attach_mic_sink()
                {
                    self.leave(Some(format!("无法初始化语音编码：{e:#}")));
                    return;
                }
                let id = peer_id_str(peer_id);
                self.welcome_deadline = None;
                self.protected = protected;
                self.profiles = profiles;
                self.room_name = room.clone();
                self.local_identity = id.clone();
                self.quic_cert_sha256 = cert_sha256.or(self.quic_cert_sha256.take());
                self.connection = Connection::Connected;
                self.local_network = self.quic.as_ref().map(QuicSession::sample_network_stats);
                let has_mic = self.voice.is_some();
                self.participants.insert(
                    id.clone(),
                    ParticipantInfo {
                        identity: id,
                        name: self.target.as_ref().map(|t| t.name.clone()).unwrap_or_default(),
                        is_local: true,
                        has_mic,
                        mic_muted: !has_mic || self.local.mic_muted(),
                        deafened: self.local.deafened,
                        network: self.local_network,
                        ..Default::default()
                    },
                );
                let mut counts = std::collections::HashMap::new();
                for snap in &peers {
                    *counts.entry(snap.display_name.clone()).or_insert(0) += 1;
                }
                for snap in peers {
                    if let Some(q) = &self.quic {
                        q.update_peer(&snap);
                    }
                    let pid = peer_id_str(snap.peer_id);
                    let mut info = ParticipantInfo {
                        identity: pid.clone(),
                        ..Default::default()
                    };
                    apply_snapshot(&mut info, &snap);
                    info.duplicate_name = counts[&info.name] > 1;
                    self.add_member(info);
                }
                self.refresh_quic();
                self.sync_profile();
                self.cue(Cue::SelfJoin);
                self.emit(Event::Joined { room });
                self.dirty = true;
            }
            QuicEvent::Photo(id, photo) => {
                if loopcast_proto::valid_photo(&photo)
                    && let Some(p) = self.participants.get_mut(&peer_id_str(id))
                    && !p.is_local
                {
                    p.photo = photo.into();
                    self.dirty = true;
                }
            }
            QuicEvent::PeerJoined(snap) => {
                if let Some(q) = &self.quic {
                    q.update_peer(&snap);
                }
                let pid = peer_id_str(snap.peer_id);
                let mut info = ParticipantInfo {
                    identity: pid.clone(),
                    ..Default::default()
                };
                apply_snapshot(&mut info, &snap);
                self.add_member(info);
                self.cue(Cue::PeerJoin);
                self.dirty = true;
            }
            QuicEvent::PeerUpdated(snap) => {
                let pid = peer_id_str(snap.peer_id);
                let changed = self.quic.as_ref().is_some_and(|q| q.update_peer(&snap));
                if changed || !snap.sharing {
                    self.unwatch(&pid, false, WatchEnd::StreamEnded);
                }
                if let Some(p) = self.participants.get_mut(&pid) {
                    let renamed = p.name != snap.display_name;
                    apply_snapshot(p, &snap);
                    if renamed {
                        self.mark_duplicates(&snap.display_name);
                    }
                    self.dirty = true;
                }
            }
            QuicEvent::PeerLeft(peer_id) => {
                if let Some(q) = &self.quic {
                    q.peer_left(peer_id);
                }
                let pid = peer_id_str(peer_id);
                self.unwatch(&pid, false, WatchEnd::ParticipantLeft);
                self.participants.remove(&pid);
                self.cue(Cue::PeerLeave);
                self.dirty = true;
            }
            QuicEvent::Chat { from_peer_id, id, text } => {
                let identity = peer_id_str(from_peer_id);
                let name = self
                    .participants
                    .get(&identity)
                    .map(ParticipantInfo::label)
                    .unwrap_or_else(|| identity.clone());
                self.emit(Event::Chat(ChatMessage {
                    id: format!("quic-{from_peer_id}-{id}"),
                    identity,
                    name,
                    text,
                    timestamp_ms: now_ms(),
                    is_local: false,
                }));
            }
            QuicEvent::ChatAck(id) => {
                if let Some((text, _)) = self.quic_pending_chats.remove(&id) {
                    let name = self
                        .participants
                        .get(&self.local_identity)
                        .map(ParticipantInfo::label)
                        .unwrap_or_default();
                    self.emit(Event::ChatSent {
                        id,
                        message: ChatMessage {
                            id: format!("quic-local-{id}"),
                            identity: self.local_identity.clone(),
                            name,
                            text,
                            timestamp_ms: now_ms(),
                            is_local: true,
                        },
                    });
                }
            }
            QuicEvent::WatchersChanged {
                count,
                negotiated_codec,
            } => {
                debug!("quic watchers: count={count}, codec={negotiated_codec:?}");
                self.dirty = true;
            }
            QuicEvent::WatchRejected {
                streamer_id,
                share_id: _,
                message,
            } => {
                let pid = peer_id_str(streamer_id);
                self.unwatch(&pid, false, WatchEnd::Lost);
                self.emit(Event::Error(message));
            }

            // A protocol error before Welcome rejects this join. Discard the
            // transport before its subsequent EOF can schedule another try.
            QuicEvent::Error(msg) if self.connection != Connection::Connected || msg == "房间密钥不匹配" => {
                self.leave(Some(msg));
            }
            QuicEvent::Error(msg) => {
                self.emit(Event::Error(msg));
            }
            QuicEvent::Disconnected(reason) => {
                self.disconnected(reason);
            }
        }
    }

    pub(super) fn watch(&mut self, identity: &str) {
        let Some(quic) = &self.quic else {
            return;
        };
        let Some(streamer_id) = parse_peer_id(identity) else {
            return;
        };
        let eligible = self
            .participants
            .get(identity)
            .is_some_and(|p| !p.is_local && p.streaming);
        if !eligible || self.watching.contains_key(identity) {
            return;
        }
        match quic.watch(streamer_id) {
            Ok(video) => {
                self.watching.insert(identity.to_owned(), video.clone());
                if let Some(p) = self.participants.get_mut(identity) {
                    p.watched = true;
                }
                self.emit(Event::WatchStarted {
                    identity: identity.to_owned(),
                    video,
                });
                self.dirty = true;
            }
            Err(e) => {
                self.emit(Event::Error(format!("无法启动硬件解码观看：{e:#}")));
            }
        }
    }

    pub(super) fn unwatch_quic(&mut self, identity: &str, notify_server: bool) {
        if let Some(p) = self.participants.get_mut(identity) {
            p.watched = false;
        }
        if let Some(quic) = &self.quic
            && let Some(streamer_id) = parse_peer_id(identity)
        {
            quic.unwatch(streamer_id, notify_server);
        }
    }

    pub(super) fn start_share(&mut self, opts: ShareOptions, replacing: Option<u64>) {
        match (&self.share, replacing) {
            (Share::Off, None) => {}
            (Share::Live(old), Some(id)) if old.share_id() == id => {}
            _ => return,
        }
        let Some(quic) = self.quic.as_ref().filter(|_| self.connection == Connection::Connected) else {
            self.emit(Event::Error("尚未连接到房间".into()));
            return;
        };
        // Allocate a fresh publication and detach the previous feedback before
        // releasing the old encoder. Never inherit subscriptions or audio.
        let start = quic.start_share(opts, self.preview_control.clone());
        let previous = std::mem::replace(&mut self.share, Share::Off);
        self.share = Share::Starting(self.rt.spawn(async move {
            if let Share::Live(old) = previous {
                old.stop().await?;
            }
            start.await
        }));
        if replacing.is_some() {
            self.refresh_quic();
        }
        self.dirty = true;
    }

    pub(super) fn on_quic_share_started(&mut self, result: Result<Box<QuicShare>>) {
        match result {
            Ok(share) => {
                self.share_stats = ShareStats {
                    width: share.info().width,
                    height: share.info().height,
                    target_fps: share.info().fps,
                    audio: share.has_audio(),
                    codec: share.active_codec(),
                    degraded: false,
                    ..Default::default()
                };
                self.emit(Event::ShareStarted {
                    info: share.info().clone(),
                    preview: share.preview(),
                });
                self.share = Share::Live(share);
                self.cue(Cue::StreamStart);
                self.refresh_quic();
            }
            Err(e) => {
                self.share = Share::Off;
                self.refresh_quic();
                self.emit(Event::ShareStopped {
                    reason: Some(ShareEnd::Error(format!("{e:#}"))),
                });
            }
        }
        self.dirty = true;
    }

    pub(super) fn send_chat(&mut self, id: u64, text: String) {
        let text = text.trim().to_owned();
        let error = if text.is_empty() {
            "消息为空"
        } else if text.len() > 8192 {
            "消息过长（最多 8192 字节）"
        } else if let Some(quic) = &self.quic
            && self.connection == Connection::Connected
        {
            self.quic_pending_chats.insert(id, (text.clone(), Instant::now()));
            quic.send(ClientMsg::Chat { id, text });
            return;
        } else {
            "尚未连接到房间"
        };
        self.emit(Event::ChatFailed {
            id,
            text,
            error: error.into(),
        });
    }

    pub(super) fn expire_quic_chats(&mut self) {
        // This is the room actor's periodic QUIC tick. Advertise runtime
        // loopback failure even if no microphone/presence event follows it.
        if let Share::Live(share) = &self.share
            && self
                .participants
                .get(&self.local_identity)
                .is_some_and(|p| p.stream_audio != share.has_audio())
        {
            self.refresh_quic();
        }
        if self.quic_pending_chats.is_empty() {
            return;
        }
        let now = Instant::now();
        let expired: Vec<u64> = self
            .quic_pending_chats
            .iter()
            .filter(|(_, (_, sent_at))| now.duration_since(*sent_at) >= Duration::from_secs(10))
            .map(|(&id, _)| id)
            .collect();
        for id in expired {
            if let Some((text, _)) = self.quic_pending_chats.remove(&id) {
                self.emit(Event::ChatFailed {
                    id,
                    text,
                    error: "发送超时".into(),
                });
            }
        }
    }
}
