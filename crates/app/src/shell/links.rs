//! Optional per-user Windows link association for the portable client.
//! Incoming links only populate the form. Never join, switch rooms or enable audio here.
use anyhow::{Result, ensure};
use futures::channel::mpsc;
use loopcast_core::room::Invitation;
use std::{io::Write, time::Duration};
use tokio::{io::AsyncReadExt, net::windows::named_pipe::ServerOptions, runtime::Handle};
use windows_registry::CURRENT_USER;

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

fn launch_link() -> Option<Invitation> {
    std::env::args_os()
        .nth(1)?
        .into_string()
        .ok()
        .and_then(Invitation::parse)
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
            let mut read = (&mut pipe).take(128);
            let _ = tokio::time::timeout(Duration::from_secs(2), read.read_to_string(&mut value)).await;
            let _ = pipe.disconnect();
            if let Some(link) = Invitation::parse(value)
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forwards_invites_without_registering_a_protocol() {
        let name = format!("{}-test-{}", pipe_name(), std::process::id());
        let (tx, mut rx) = mpsc::unbounded();
        receive(&Handle::current(), name.clone(), tx);
        let link = Invitation::parse(format!("loopcast://10.0.0.2:12345/{}", "a".repeat(64))).unwrap();
        for _ in 0..2 {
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
}
