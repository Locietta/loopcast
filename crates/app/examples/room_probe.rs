//! Headless RoomClient probe: joins a room, logs participants/chat/events,
//! sends a chat message, optionally watches every stream, then leaves.
//!
//! `cargo run -p loopcast --example room_probe -- <room> [seconds] [name]`
//! (Meet URL from `LOOPCAST_MEET_URL`; use `loopcast-dev-room-*` rooms.)

use std::time::Duration;

use loopcast_core::room::{ClientConfig, Command, Event, JoinRequest, RoomClient};

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,libwebrtc=off,livekit=warn"))
        .init();
    // SAFETY: no other threads yet.
    unsafe { loopcast_core::clear_proxy_env() };
    let mut args = std::env::args().skip(1);
    let room = args.next().unwrap_or_else(|| "loopcast-dev-room-1".into());
    let seconds: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(30);
    let name = args.next().unwrap_or_else(|| "probe".into());
    let meet = std::env::var("LOOPCAST_MEET_URL")?;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async move {
        let (client, mut events) = RoomClient::spawn(&tokio::runtime::Handle::current(), ClientConfig::default());
        client.send(Command::Join(JoinRequest {
            meet_url: meet,
            room,
            name,
        }));
        let deadline = tokio::time::sleep(Duration::from_secs(seconds));
        tokio::pin!(deadline);
        let mut last = String::new();
        let mut chatted = false;
        loop {
            tokio::select! {
                _ = &mut deadline => break,
                ev = events.recv() => match ev {
                    None => break,
                    Some(Event::StateChanged) => {
                        let s = client.state();
                        let line = format!(
                            "{:?} room={} muted={} deafened={} | {}",
                            s.connection, s.room, s.muted, s.deafened,
                            s.participants.iter().map(|p| format!(
                                "{}{}{}{}{}",
                                p.name,
                                if p.is_local { "(me)" } else { "" },
                                if p.mic_muted { " [muted]" } else { "" },
                                if p.deafened { " [deaf]" } else { "" },
                                if p.streaming { " [live]" } else { "" },
                            )).collect::<Vec<_>>().join(", ")
                        );
                        if line != last {
                            println!("state: {line}");
                            last = line;
                        }
                        // Watch every stream that appears.
                        for p in s.participants.iter().filter(|p| p.streaming && !p.watched && !p.is_local) {
                            client.send(Command::Watch(p.identity.clone()));
                        }
                    }
                    Some(Event::Joined { room }) => {
                        println!("joined {room}");
                        if !chatted {
                            chatted = true;
                            client.send(Command::SendChat { id: 0, text: format!("probe 你好 https://example.com/{seconds}") });
                        }
                    }
                    Some(Event::Chat(m)) => println!("chat from {}{}: {}", m.name, if m.is_local { " (me)" } else { "" }, m.text),
                    Some(Event::Left { error }) => { println!("left: {error:?}"); break; }
                    Some(Event::ShareStats(_)) => {}
                    Some(other) => println!("event: {other:?}"),
                }
            }
        }
        client.send(Command::Leave);
        tokio::time::sleep(Duration::from_millis(500)).await;
    });
    Ok(())
}
