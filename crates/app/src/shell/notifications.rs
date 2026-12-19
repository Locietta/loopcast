//! Native Windows 11 toast notifications for incoming room chat messages.
//!
//! Uses WinRT `ToastNotificationManager` on a dedicated MTA worker thread so
//! the GPUI UI thread never blocks on shell IPC, and registers a per-user
//! `HKCU\Software\Classes\AppUserModelId` entry so the portable executable can
//! deliver notifications without a Start Menu installer shortcut.

use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc as sync;
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result};
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager, ToastNotifier};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::core::{HSTRING, IInspectable, w};
use windows_registry::CURRENT_USER;

use super::NotificationEvent;

const AUMID: &str = "Loopcast.Desktop";
const AUMID_KEY: &str = r"Software\Classes\AppUserModelId\Loopcast.Desktop";
const DISPLAY_NAME: &str = "Loopcast";
const CHAT_GROUP: &str = "chat";
const MAX_ACTIVE_TOASTS: usize = 16;
const MAX_SENDER_CHARS: usize = 64;
const MAX_BODY_CHARS: usize = 240;
const MAX_ROOM_CHARS: usize = 64;

const ICON_BYTES: &[u8] = include_bytes!("../../assets/loopcast.ico");

enum NotifyCmd {
    ShowChat {
        sender: String,
        text: String,
        room: String,
        silent: bool,
    },
    ClearChat,
}

struct WinRtApartment;

impl WinRtApartment {
    fn enter() -> Result<Self> {
        // SAFETY: paired with RoUninitialize on the same worker thread in Drop.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.context("RoInitialize")?;
        Ok(Self)
    }
}

impl Drop for WinRtApartment {
    fn drop(&mut self) {
        // SAFETY: one successful RoInitialize on this thread; WinRT objects
        // are dropped before this guard.
        unsafe { RoUninitialize() };
    }
}

pub struct Notifications {
    tx: Option<sync::Sender<NotifyCmd>>,
    worker: Option<JoinHandle<()>>,
}

impl Notifications {
    pub fn new() -> Result<(Self, UnboundedReceiver<NotificationEvent>)> {
        // Best-effort process AUMID binding; toast calls also pass AUMID explicitly.
        if let Err(e) = unsafe { SetCurrentProcessExplicitAppUserModelID(w!("Loopcast.Desktop")) } {
            log::debug!("SetCurrentProcessExplicitAppUserModelID: {e}");
        }
        if let Err(e) = register_aumid() {
            log::warn!("注册 Windows 通知标识失败：{e:#}");
        }

        let (events_tx, events_rx) = mpsc::unbounded();
        let (cmd_tx, cmd_rx) = sync::channel();
        let (ready_tx, ready_rx) = sync::channel();

        let worker = thread::Builder::new()
            .name("loopcast-notify".into())
            .spawn(move || run_worker(cmd_rx, events_tx, ready_tx))
            .context("无法启动通知线程")?;

        ready_rx.recv().context("通知线程已退出")??;
        Ok((
            Self {
                tx: Some(cmd_tx),
                worker: Some(worker),
            },
            events_rx,
        ))
    }

    pub fn show_chat(&self, sender: String, text: String, room: String, silent: bool) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(NotifyCmd::ShowChat {
                sender,
                text,
                room,
                silent,
            });
        }
    }

    pub fn clear_chat(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(NotifyCmd::ClearChat);
        }
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_worker(
    rx: sync::Receiver<NotifyCmd>,
    events: UnboundedSender<NotificationEvent>,
    ready: sync::Sender<Result<()>>,
) {
    let _rt = match WinRtApartment::enter() {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let aumid = HSTRING::from(AUMID);
    let notifier = match ToastNotificationManager::CreateToastNotifierWithId(&aumid) {
        Ok(n) => n,
        Err(e) => {
            let _ = ready.send(Err(e).context("无法创建 Windows 通知器"));
            return;
        }
    };
    let _ = ready.send(Ok(()));

    let group = HSTRING::from(CHAT_GROUP);
    let mut active: VecDeque<ToastNotification> = VecDeque::with_capacity(MAX_ACTIVE_TOASTS);
    let mut seq: u64 = 0;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            NotifyCmd::ShowChat {
                sender,
                text,
                room,
                silent,
            } => {
                seq = seq.wrapping_add(1);
                let xml = build_chat_toast_xml(&sender, &text, &room, silent);
                match show_toast(&notifier, &xml, &group, seq, &events) {
                    Ok(toast) => {
                        if active.len() >= MAX_ACTIVE_TOASTS {
                            active.pop_front();
                        }
                        active.push_back(toast);
                    }
                    Err(e) => log::warn!("显示聊天通知失败：{e:#}"),
                }
            }
            NotifyCmd::ClearChat => {
                active.clear();
                if let Ok(history) = ToastNotificationManager::History() {
                    let _ = history.RemoveGroupWithId(&group, &aumid);
                }
            }
        }
    }
    active.clear();
}

fn show_toast(
    notifier: &ToastNotifier,
    xml: &str,
    group: &HSTRING,
    seq: u64,
    events: &UnboundedSender<NotificationEvent>,
) -> Result<ToastNotification> {
    let doc = XmlDocument::new().context("XmlDocument::new")?;
    doc.LoadXml(&HSTRING::from(xml)).context("XmlDocument::LoadXml")?;
    let toast = ToastNotification::CreateToastNotification(&doc).context("CreateToastNotification")?;
    let tag = HSTRING::from(format!("c-{seq}"));
    let _ = toast.SetGroup(group);
    let _ = toast.SetTag(&tag);
    let tx = events.clone();
    let _ = toast.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(
        move |_, _| {
            let _ = tx.unbounded_send(NotificationEvent::OpenChat);
            Ok(())
        },
    ));
    notifier.Show(&toast).context("ToastNotifier::Show")?;
    Ok(toast)
}

fn ensure_icon_file() -> Option<PathBuf> {
    let path = loopcast_core::settings::Settings::directory()
        .join("config")
        .join("loopcast.ico");
    if path.is_file()
        && fs::metadata(&path)
            .ok()
            .is_some_and(|m| m.len() == ICON_BYTES.len() as u64)
    {
        return Some(path);
    }
    let parent = path.parent()?;
    fs::create_dir_all(parent).ok()?;
    fs::write(&path, ICON_BYTES).ok()?;
    Some(path)
}

fn register_aumid() -> Result<()> {
    let key = CURRENT_USER.create(AUMID_KEY).context("create AppUserModelId key")?;
    key.set_string("DisplayName", DISPLAY_NAME)?;
    key.set_string("IconBackgroundColor", "0")?;
    key.set_u32("ShowInSettings", 1)?;

    // Avoid overwriting an existing portable release icon path when running a
    // temporary dev profile unless the registered icon is missing.
    let existing_valid = key
        .get_string("IconUri")
        .ok()
        .is_some_and(|p| !p.is_empty() && PathBuf::from(p).is_file());
    if (loopcast_core::settings::dev_profile().is_none() || !existing_valid)
        && let Some(icon) = ensure_icon_file()
        && let Some(icon) = icon.to_str()
    {
        let _ = key.set_string("IconUri", icon);
    }
    Ok(())
}

/// Strips XML 1.0 illegal control characters, collapses whitespace runs cleanly
/// for single-line notification previews, and truncates on character boundaries.
fn sanitize_snippet(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    let mut prev_space = false;

    for ch in raw.trim().chars() {
        let ch = if ch == '\r' || ch == '\n' || ch == '\t' {
            ' '
        } else if ch.is_control() {
            continue;
        } else {
            ch
        };
        if ch == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }
    if truncated {
        while out.ends_with(' ') {
            out.pop();
        }
        out.push('…');
    }
    out
}

fn xml_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn build_chat_toast_xml(sender: &str, text: &str, room: &str, silent: bool) -> String {
    let sender = sanitize_snippet(sender, MAX_SENDER_CHARS);
    let sender = if sender.is_empty() { "成员" } else { sender.as_str() };
    let body = sanitize_snippet(text, MAX_BODY_CHARS);
    let room = sanitize_snippet(room, MAX_ROOM_CHARS);

    let mut xml = String::from(r#"<toast><visual><binding template="ToastGeneric">"#);
    xml.push_str("<text>");
    xml.push_str(&xml_escape(sender));
    xml.push_str("</text>");
    if !body.is_empty() {
        xml.push_str("<text>");
        xml.push_str(&xml_escape(&body));
        xml.push_str("</text>");
    }
    if !room.is_empty() {
        xml.push_str(r#"<text placement="attribution">"#);
        xml.push_str(&xml_escape(&room));
        xml.push_str("</text>");
    }
    xml.push_str("</binding></visual>");
    if silent {
        xml.push_str(r#"<audio silent="true"/>"#);
    }
    xml.push_str("</toast>");
    xml
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_xml_and_strips_control_chars() {
        let xml = build_chat_toast_xml("A<B>&\"'C", "hello\x00\x07\n\tworld  !", "房间<1>", false);
        assert!(xml.contains("<text>A&lt;B&gt;&amp;&quot;&apos;C</text>"));
        assert!(xml.contains("<text>hello world !</text>"));
        assert!(xml.contains(r#"<text placement="attribution">房间&lt;1&gt;</text>"#));
        assert!(!xml.contains("silent=\"true\""));
    }

    #[test]
    fn respects_silent_and_omits_empty_room() {
        let xml = build_chat_toast_xml("", "你好", "", true);
        assert!(xml.contains("<text>成员</text>"));
        assert!(xml.contains("<text>你好</text>"));
        assert!(!xml.contains("attribution"));
        assert!(xml.contains(r#"<audio silent="true"/>"#));
    }

    #[test]
    fn truncates_long_unicode_messages_on_char_boundary() {
        let long = "测".repeat(MAX_BODY_CHARS + 20);
        let snippet = sanitize_snippet(&long, MAX_BODY_CHARS);
        assert_eq!(snippet.chars().count(), MAX_BODY_CHARS + 1);
        assert!(snippet.ends_with('…'));
    }

    #[test]
    #[ignore = "sends a real Windows toast notification to the desktop"]
    fn sends_and_clears_real_toast() {
        register_aumid().unwrap();
        let _rt = WinRtApartment::enter().unwrap();
        let aumid = HSTRING::from(AUMID);
        let group = HSTRING::from(CHAT_GROUP);
        let notifier = ToastNotificationManager::CreateToastNotifierWithId(&aumid).unwrap();
        let (tx, _rx) = mpsc::unbounded();
        let xml = build_chat_toast_xml("测试成员", "这是一条测试聊天通知", "测试房间", true);
        let toast = show_toast(&notifier, &xml, &group, 1, &tx).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        ToastNotificationManager::History()
            .unwrap()
            .RemoveGroupWithId(&group, &aumid)
            .unwrap();
        drop(toast);
    }
}
