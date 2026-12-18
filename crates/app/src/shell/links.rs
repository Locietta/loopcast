//! Optional per-user Windows link association for the portable client.
//! Incoming links only populate the form. Never join, switch rooms or enable audio here.
use anyhow::{Result, ensure};
use futures::channel::mpsc;
use std::{io::Write, time::Duration};
use tokio::{io::AsyncReadExt, net::windows::named_pipe::ServerOptions, runtime::Handle};
use windows_registry::CURRENT_USER;

pub struct Invitation(pub String);

impl std::fmt::Debug for Invitation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Invitation([redacted])")
    }
}

const CLASS: &str = r"Software\Classes\loopcast";
const OPEN: &str = r"shell\open\command";

fn command() -> Result<String> {
    let path = std::env::current_exe()?;
    Ok(format!(r#""{}" "%1""#, path.display()))
}

pub fn enabled() -> bool {
    let Ok(cmd) = command() else {
        return false;
    };
    CURRENT_USER
        .open(CLASS)
        .and_then(|k| k.open(OPEN))
        .and_then(|k| k.get_string(""))
        .is_ok_and(|s| s == cmd)
}

pub fn toggle() -> Result<()> {
    if enabled() {
        CURRENT_USER.remove_tree(CLASS)?;
    } else {
        if let Ok(existing) = CURRENT_USER.open(CLASS) {
            ensure!(
                existing.get_string("").is_ok_and(|v| v == "URL:Loopcast"),
                "此链接类型已被其他程序使用"
            );
        }
        let key = CURRENT_USER.create(CLASS)?;
        key.set_string("", "URL:Loopcast")?;
        key.set_string("URL Protocol", "")?;
        key.create(OPEN)?.set_string("", command()?)?;
    }
    Ok(())
}

fn pipe_name() -> String {
    let profile = loopcast_core::settings::dev_profile().unwrap_or_default();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    use std::hash::{Hash, Hasher};
    std::env::var_os("USERPROFILE").hash(&mut hasher);
    format!(r"\\.\pipe\loopcast-invites-{}-{profile}", hasher.finish())
}

// Up to 256 room bytes, each escaped as three ASCII characters, plus the address.
const MAX_LINK_BYTES: usize = 1100;

// The core parser validates hosts (rustls DNS names or IP literals).
pub(crate) fn relay_server(raw: &str) -> Option<String> {
    loopcast_core::quic::normalize_relay_server(raw)
}

pub(crate) fn relay_invite(raw: &str) -> Option<(String, String)> {
    loopcast_core::quic::parse_relay_invite(raw)
}

fn parse_link(value: String) -> Option<Invitation> {
    if value.len() > MAX_LINK_BYTES {
        return None;
    }
    relay_invite(&value).map(|_| Invitation(value))
}

fn launch_link() -> Option<Invitation> {
    std::env::args_os().nth(1)?.into_string().ok().and_then(parse_link)
}

/// Forward a second launch to the UI already running in the tray.
pub fn forward() -> Result<()> {
    if let Some(link) = launch_link() {
        send_to(&pipe_name(), &link)?;
    }
    Ok(())
}

fn send_to(name: &str, link: &Invitation) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    let mut pipe = std::fs::OpenOptions::new()
        .write(true)
        .security_qos_flags(0x0001_0000) // SECURITY_IDENTIFICATION
        .open(name)?;
    pipe.write_all(link.0.as_bytes())?;
    Ok(())
}

pub fn listen(rt: &Handle) -> mpsc::UnboundedReceiver<Invitation> {
    let (tx, rx) = mpsc::unbounded();
    if let Some(link) = launch_link() {
        let _ = tx.unbounded_send(link);
    }
    receive(rt, pipe_name(), tx);
    rx
}

fn receive(rt: &Handle, name: String, tx: mpsc::UnboundedSender<Invitation>) {
    rt.spawn(async move {
        let Ok(mut pipe) = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .access_outbound(false)
            .create(name)
        else {
            log::warn!("邀请链接转发不可用");
            return;
        };
        while pipe.connect().await.is_ok() {
            let mut value = String::new();
            let mut read = (&mut pipe).take(MAX_LINK_BYTES as u64 + 1);
            let result = tokio::time::timeout(Duration::from_secs(2), read.read_to_string(&mut value)).await;
            let _ = pipe.disconnect();
            if let Ok(Ok(_)) = result
                && let Some(link) = parse_link(value)
                && tx.unbounded_send(link).is_err()
            {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    #[test]
    fn invitation_debug_redacts_room_and_server() {
        let link = parse_link("loopcast://relay.example.org/private".into()).unwrap();
        assert_eq!(format!("{link:?}"), "Invitation([redacted])");
    }

    #[test]
    fn rejects_incomplete_or_oversized_links() {
        for link in [
            "loopcast://relay/127.0.0.1:7885/周末",
            "loopcast://127.0.0.1:7885/%E6%",
            "loopcast://bad host/test",
            "loopcast://127.0.0.1:1234/",
            "loopcast://非法服务器地址/room",
            "https://example.org/rooms/old",
        ] {
            assert!(parse_link(link.into()).is_none(), "{link}");
        }
        assert!(parse_link("x".repeat(MAX_LINK_BYTES + 1)).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forwards_invites_without_registering_a_protocol() {
        let name = format!("{}-test-{}", pipe_name(), std::process::id());
        let (tx, mut rx) = mpsc::unbounded();
        receive(&Handle::current(), name.clone(), tx);
        let relay = loopcast_core::quic::format_relay_invite("relay.example.org", &"星".repeat(85));
        assert!(relay.len() > 128);
        let link = parse_link(relay).unwrap();
        tokio::time::timeout(Duration::from_secs(4), async {
            while send_to(&name, &link).is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(rx.next().await.is_some_and(|i| i.0 == link.0));
        })
        .await
        .unwrap();
    }
}
