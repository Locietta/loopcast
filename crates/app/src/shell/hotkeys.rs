use std::io;
use std::ptr::null_mut;
use std::sync::mpsc as sync;
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, ensure};
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use loopcast_core::settings::HotkeySettings;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::HotkeyEvent;
use super::accelerator::Accelerator;

struct Shortcut {
    event: HotkeyEvent,
    key: Accelerator,
    id: i32,
}

impl Drop for Shortcut {
    fn drop(&mut self) {
        unsafe { UnregisterHotKey(null_mut(), self.id) };
    }
}

#[derive(Default)]
struct Registered {
    shortcuts: Vec<Shortcut>,
}

impl Registered {
    fn update(&mut self, settings: &HotkeySettings) -> Vec<String> {
        let mut errors = Vec::new();
        let mut wanted = Vec::new();
        for (id, event, label, raw) in [
            (
                1,
                HotkeyEvent::ToggleMute,
                "麦克风静音",
                settings.toggle_mute.as_deref(),
            ),
            (
                2,
                HotkeyEvent::ToggleDeafen,
                "耳机静音",
                settings.toggle_deafen.as_deref(),
            ),
        ] {
            let Some(raw) = raw else { continue };
            let key = Accelerator::parse(raw).and_then(|key| {
                ensure!(
                    !wanted.iter().any(|&(_, other, _, _, _)| other == key),
                    "多个操作使用了相同的快捷键"
                );
                Ok(key)
            });
            match key {
                Ok(key) => wanted.push((id, key, event, label, raw)),
                Err(err) => errors.push(format!("{label}（{raw}）：{err}")),
            }
        }

        // Release changed shortcuts before registering either replacement, including swaps.
        self.shortcuts
            .retain(|s| wanted.iter().any(|&(id, key, _, _, _)| s.id == id && s.key == key));
        for (id, key, event, label, raw) in wanted {
            if self.shortcuts.iter().any(|s| s.id == id) {
                continue;
            }
            if unsafe { RegisterHotKey(null_mut(), id, key.modifiers | MOD_NOREPEAT, u32::from(key.key)) } == 0 {
                errors.push(format!(
                    "{label}（{raw}）：无法注册快捷键，可能已被占用（{}）",
                    io::Error::last_os_error()
                ));
            } else {
                self.shortcuts.push(Shortcut { id, key, event });
            }
        }
        errors
    }

    fn toggle(&self, id: i32, tx: &UnboundedSender<HotkeyEvent>) {
        if let Some(shortcut) = self.shortcuts.iter().find(|s| s.id == id) {
            let _ = tx.unbounded_send(shortcut.event);
        }
    }
}

const REBIND: u32 = WM_APP + 1;
type Update = (HotkeySettings, sync::Sender<Vec<String>>);

pub struct Hotkeys {
    startup_errors: Vec<String>,
    worker: Option<JoinHandle<()>>,
    thread_id: u32,
    updates: sync::Sender<Update>,
}

impl Hotkeys {
    pub fn new(settings: &HotkeySettings) -> Result<(Self, UnboundedReceiver<HotkeyEvent>)> {
        let bindings = settings.clone();
        let (tx, events) = mpsc::unbounded();
        let (updates, commands) = sync::channel::<Update>();
        let (ready, started) = sync::channel();
        let worker = thread::Builder::new()
            .name("loopcast-hotkeys".into())
            .spawn(move || {
                let mut msg = MSG::default();
                // Create a thread message queue before publishing its ID.
                unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE) };
                let mut registered = Registered::default();
                let errors = registered.update(&bindings);
                if ready.send((unsafe { GetCurrentThreadId() }, errors)).is_err() {
                    return;
                }
                loop {
                    let status = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
                    if status <= 0 {
                        break;
                    }
                    match msg.message {
                        REBIND => {
                            if let Ok((bindings, reply)) = commands.recv() {
                                let _ = reply.send(registered.update(&bindings));
                            }
                        }
                        WM_HOTKEY => registered.toggle(msg.wParam as i32, &tx),
                        _ => unsafe {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        },
                    }
                }
            })
            .context("无法启动快捷键线程")?;
        let (thread_id, startup_errors) = started.recv().context("快捷键线程已退出")?;
        Ok((
            Self {
                startup_errors,
                worker: Some(worker),
                thread_id,
                updates,
            },
            events,
        ))
    }

    pub fn take_errors(&mut self) -> Vec<String> {
        std::mem::take(&mut self.startup_errors)
    }

    pub fn update(&mut self, settings: &HotkeySettings) -> Result<()> {
        let (reply, result) = sync::channel();
        ensure!(
            unsafe { PostThreadMessageW(self.thread_id, REBIND, 0, 0) } != 0,
            "无法更新快捷键：{}",
            io::Error::last_os_error()
        );
        self.updates
            .send((settings.clone(), reply))
            .map_err(|_| anyhow::anyhow!("快捷键线程已退出"))?;
        let errors = result.recv().context("快捷键线程已退出")?;
        ensure!(errors.is_empty(), "{}", errors.join("；"));
        Ok(())
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        if unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) } != 0
            && let Some(worker) = self.worker.take()
        {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicts_and_parse_errors_leave_other_bindings_active() {
        let (mut owner, _) = Hotkeys::new(&HotkeySettings::default()).unwrap();
        // Pick two unused shortcuts without assuming the user's desktop bindings.
        let mut available = (13..=24).map(|n| format!("Ctrl+Shift+Alt+F{n}")).filter(|key| {
            owner
                .update(&HotkeySettings {
                    toggle_mute: Some(key.clone()),
                    ..Default::default()
                })
                .is_ok()
        });
        let free = available.next().unwrap();
        let occupied = available.next().unwrap();

        let mixed = HotkeySettings {
            toggle_mute: Some(occupied.clone()),
            toggle_deafen: Some(free.clone()),
        };
        let (mut worker, _) = Hotkeys::new(&mixed).unwrap();
        let startup = worker.take_errors();
        assert_eq!(startup.len(), 1);
        assert!(startup.iter().any(|s| s.contains("静音") && s.contains(&occupied)));
        assert!(worker.take_errors().is_empty());

        let probe = mixed.clone();
        let invalid = HotkeySettings {
            toggle_mute: Some("invalid".into()),
            ..mixed.clone()
        };
        assert!(worker.update(&invalid).unwrap_err().to_string().contains("invalid"));
        assert!(owner.update(&probe).unwrap_err().to_string().contains(&free));

        let previous = HotkeySettings::default();
        worker.update(&previous).unwrap();
        let error = worker.update(&mixed).unwrap_err().to_string();
        assert!(error.contains(&occupied));
        assert!(owner.update(&probe).unwrap_err().to_string().contains(&free));
        worker.update(&previous).unwrap();
        owner.update(&probe).unwrap();
    }
}
