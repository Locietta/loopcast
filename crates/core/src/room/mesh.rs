//! Map the mesh transport into the same snapshots, mixer and watches as LiveKit.
use super::*;
use crate::p2p::{Event as Peer, Mesh, Presence};

impl Actor {
    pub(super) fn start_mesh(&mut self, name: String, room: String, invite: Option<Invitation>) {
        if self.target.is_some() {
            self.leave(None);
        }
        self.generation += 1;
        self.target = Some(JoinRequest {
            meet_url: String::new(),
            room: room.clone(),
            name: name.clone(),
        });
        self.connection = Connection::Connecting;
        self.dirty = true;
        let mic = self.ensure_voice().map(|v| v.mic_source());
        match Mesh::start(name, room, invite.as_ref().map(|i| i.0.as_str()), mic) {
            Ok(mesh) => {
                self.mesh = Some(mesh);
                self.refresh_mesh();
            }
            Err(e) => self.leave(Some(e.to_string())),
        }
    }

    pub(super) fn refresh_mesh(&mut self) {
        let Some(mesh) = &self.mesh else {
            return;
        };
        let feed = match &self.share {
            Share::Live(share) => Some(share.feed.clone()),
            _ => None,
        };
        if let Some(feed) = &feed {
            feed.set_peer_count(self.participants.len().saturating_sub(1));
        }
        let status = Presence {
            mic: self.voice.is_some(),
            muted: self.voice.is_none() || self.local.mic_muted(),
            deafened: self.local.deafened,
            sharing: feed.is_some(),
            audio: feed.as_ref().is_some_and(|f| f.audio.is_some()),
        };
        if !status.sharing {
            for p in self.participants.values_mut() {
                p.watching_me = false;
            }
        }
        mesh.publish(status.clone(), feed);
        if let Some(p) = self.participants.get_mut(&self.local_identity) {
            set_presence(p, status);
            self.dirty = true;
        }
    }
    pub(super) fn on_mesh(&mut self, e: Peer) {
        match e {
            Peer::Ready(id, room) => {
                self.room_name = room.clone();
                self.local_identity = id.clone();
                self.connection = Connection::Connected;
                self.participants.insert(
                    id.clone(),
                    ParticipantInfo {
                        identity: id,
                        name: self.target.as_ref().unwrap().name.clone(),
                        is_local: true,
                        route: Some("P2P"),
                        ..Default::default()
                    },
                );
                self.refresh_mesh();
                self.cue(Cue::SelfJoin);
                self.emit(Event::Joined { room });
            }
            Peer::Joined(id, name) => {
                let p = ParticipantInfo {
                    identity: id.clone(),
                    name,
                    mic_muted: true,
                    route: Some("连接中"),
                    ..Default::default()
                };
                if let Some(v) = &self.voice {
                    self.apply_volumes_to(v, &p);
                }
                self.participants.insert(id, p);
                self.refresh_mesh();
                self.cue(Cue::PeerJoin);
            }
            Peer::Online(id) => {
                if let Some(p) = self.participants.get_mut(&id)
                    && p.route == Some("连接中")
                {
                    p.route = Some("P2P");
                }
            }
            Peer::Routes(map) => {
                for p in self
                    .participants
                    .values_mut()
                    .filter(|p| !p.is_local && p.route != Some("连接中"))
                {
                    if let Ok(addr) = p.identity.parse::<std::net::SocketAddrV4>() {
                        p.route = Some(match map.get(addr.ip()) {
                            Some(true) => "直连",
                            Some(false) => "中继",
                            None => "P2P",
                        });
                    }
                }
            }
            Peer::Status(id, status) => {
                if !status.sharing {
                    self.unwatch(&id, false, WatchEnd::StreamEnded);
                }
                if let Some(p) = self.participants.get_mut(&id) {
                    set_presence(p, status);
                }
            }
            Peer::Left(id) => {
                self.unwatch(&id, false, WatchEnd::ParticipantLeft);
                if let Some(v) = &self.voice {
                    v.remove_remote(&key(&id, StreamKind::Voice));
                }
                self.participants.remove(&id);
                self.refresh_mesh();
                self.cue(Cue::PeerLeave);
            }
            Peer::Viewer(id, connected) => {
                if let Some(p) = self.participants.get_mut(&id) {
                    p.watching_me = connected && matches!(self.share, Share::Live(_));
                }
            }
            Peer::WatchFailed(id) => self.unwatch(&id, true, WatchEnd::Lost),
            Peer::Audio(id, screen, track) => {
                if let Some(v) = &self.voice
                    && (!screen || self.watching.contains(&id))
                {
                    v.add_rtc(
                        key(
                            &id,
                            if screen {
                                StreamKind::ScreenAudio
                            } else {
                                StreamKind::Voice
                            },
                        ),
                        track,
                    );
                }
            }
            Peer::Video(identity, track) => {
                if self.watching.contains(&identity) {
                    let video = RemoteVideo::start_rtc(track);
                    if self.watching.attach(&identity, "p2p", video.clone()) {
                        self.emit(Event::WatchStarted { identity, video });
                    }
                }
            }
            Peer::Chat(identity, text) => {
                let msg = self.mesh_message(identity, text, false);
                self.emit(Event::Chat(msg));
            }
            Peer::ChatResult(id, text, true) => {
                let message = self.mesh_message(self.local_identity.clone(), text, true);
                self.emit(Event::ChatSent { id, message });
            }
            Peer::ChatResult(id, text, false) => self.emit(Event::ChatFailed {
                id,
                text,
                error: "没有其他在线成员或连接繁忙".into(),
            }),
            Peer::Error(e) => self.leave(Some(e)),
            Peer::Notice(e) => self.emit(Event::Notice(e)),
        }
        self.dirty = true;
    }
    fn mesh_message(&mut self, identity: String, text: String, is_local: bool) -> ChatMessage {
        self.chat_serial += 1;
        let name = self
            .participants
            .get(&identity)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| identity.clone());
        ChatMessage {
            id: format!("p2p-{}", self.chat_serial),
            identity,
            name,
            text,
            is_local,
            timestamp_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64,
        }
    }
}

fn set_presence(p: &mut ParticipantInfo, status: Presence) {
    p.has_mic = status.mic;
    p.mic_muted = status.muted;
    p.deafened = status.deafened;
    p.streaming = status.sharing;
    p.stream_audio = status.audio;
    p.speaking &= !status.muted;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn command_debug_redacts_invitation() {
        let link = format!("loopcast://10.2.3.4:2345/{}", "f".repeat(64));
        let command = Command::P2p {
            name: "test".into(),
            room: String::new(),
            invite: Invitation::parse(link.clone()),
        };
        assert!(!format!("{command:?}").contains(&link));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires an EasyTier adapter and Windows audio endpoints"]
    async fn mesh_client_lifecycle() -> Result<()> {
        let rt = Handle::current();
        let start = |name: &str, invite: Option<Invitation>| {
            let (client, events) = RoomClient::spawn(
                &rt,
                ClientConfig {
                    cues: false,
                    ..Default::default()
                },
            );
            client.send(Command::SetMuted(true));
            client.send(Command::P2p {
                name: name.into(),
                room: if invite.is_some() {
                    String::new()
                } else {
                    "测试".into()
                },
                invite,
            });
            (client, events)
        };
        let (creator, mut events) = start("创建者", None);
        tokio::time::timeout(Duration::from_secs(20), async {
            while creator.state().connection != Connection::Connected {
                if let Some(Event::Left { error }) = events.recv().await {
                    anyhow::bail!("creation failed {error:?}");
                }
            }
            let invite = creator.state().p2p_invite.clone().unwrap();
            let (guest, mut guest_events) = start("访客", Some(invite));
            while guest.state().participants.len() != 2 || creator.state().participants.len() != 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(guest.state().room, "测试");
            assert!(guest.state().muted && creator.state().muted);
            guest.send(Command::SetDeafened(true));
            while !creator
                .state()
                .participants
                .iter()
                .any(|p| p.deafened && p.name == "访客")
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            guest.send(Command::SendChat {
                id: 4,
                text: "收到".into(),
            });
            loop {
                if let Some(Event::ChatSent { id: 4, .. }) = guest_events.recv().await {
                    break;
                }
            }
            creator.shutdown().await;
            while guest.state().participants.len() != 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(guest.state().p2p_invite.is_some());
            guest.send(Command::Leave);
            while guest.state().in_room() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(guest.state().p2p_invite.is_none());
            guest.shutdown().await;
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }
}
