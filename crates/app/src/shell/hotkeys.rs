use std::cell::RefCell;
use std::io;
use std::ptr::{null, null_mut};
use std::sync::mpsc as sync;
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, bail, ensure};
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use loopcast_core::settings::HotkeySettings;
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::HotkeyEvent;
use super::accelerator::Accelerator;

#[derive(Default)]
struct Bindings {
    toggles: Vec<(Accelerator, HotkeyEvent)>,
    ptt: Option<Accelerator>,
}

impl Bindings {
    fn parse(settings: &HotkeySettings) -> Result<Self> {
        let parse = |s: &Option<String>| s.as_deref().map(Accelerator::parse).transpose();
        let ptt = parse(&settings.push_to_talk)?;
        let mut toggles = Vec::new();
        for (setting, event) in [
            (&settings.toggle_mute, HotkeyEvent::ToggleMute),
            (&settings.toggle_deafen, HotkeyEvent::ToggleDeafen),
        ] {
            if let Some(key) = parse(setting)? {
                ensure!(!key.mouse(), "鼠标侧键仅支持按键说话");
                ensure!(
                    Some(key) != ptt && !toggles.iter().any(|(other, _)| key == *other),
                    "多个操作使用了相同的快捷键"
                );
                toggles.push((key, event));
            }
        }
        Ok(Self { toggles, ptt })
    }
}

struct Press {
    binding: Accelerator,
    held: bool,
    speaking: bool,
    tx: UnboundedSender<HotkeyEvent>,
}

const MOD_KEYS: [(u32, u16, u16); 4] = [
    (MOD_CONTROL, VK_LCONTROL, VK_RCONTROL),
    (MOD_SHIFT, VK_LSHIFT, VK_RSHIFT),
    (MOD_ALT, VK_LMENU, VK_RMENU),
    (MOD_WIN, VK_LWIN, VK_RWIN),
];

fn down(key: u16) -> bool {
    unsafe { GetAsyncKeyState(i32::from(key)) < 0 }
}

impl Press {
    fn release(&mut self) {
        if self.speaking {
            self.speaking = false;
            let _ = self.tx.unbounded_send(HotkeyEvent::PushToTalk(false));
        }
    }

    fn input(&mut self, key: u16, pressed: bool) {
        if key != self.binding.key {
            // Releasing a required modifier ends the chord even before the main key is up.
            if self.speaking
                && !pressed
                && MOD_KEYS.iter().any(|&(mask, left, right)| {
                    self.binding.modifiers & mask != 0
                        && ((key == left && !down(right)) || (key == right && !down(left)))
                })
            {
                self.release();
            }
            return;
        }
        if !pressed {
            self.held = false;
            self.release();
        } else if !self.held {
            let modifiers = MOD_KEYS
                .iter()
                .filter(|&&(_, l, r)| down(l) || down(r))
                .fold(0, |bits, (m, _, _)| bits | m);
            self.press(modifiers);
        }
    }

    fn press(&mut self, modifiers: u32) {
        self.held = true;
        if modifiers & self.binding.modifiers == self.binding.modifiers {
            self.speaking = true;
            let _ = self.tx.unbounded_send(HotkeyEvent::PushToTalk(true));
        }
    }
}

#[cfg(test)]
#[test]
fn ptt_allows_unrelated_modifiers_but_requires_the_configured_chord() {
    for (binding, modifiers, active) in [
        ("F13", MOD_SHIFT, true),
        ("Mouse4", MOD_CONTROL | MOD_SHIFT, true),
        ("Alt+Mouse5", MOD_ALT | MOD_SHIFT, true),
        ("Alt+Mouse5", MOD_SHIFT, false),
    ] {
        let (tx, mut events) = mpsc::unbounded();
        let mut press = Press {
            binding: Accelerator::parse(binding).unwrap(),
            held: false,
            speaking: false,
            tx,
        };
        press.press(modifiers);
        assert_eq!(press.speaking, active);
        press.input(press.binding.key, false);
        assert!(!press.held && !press.speaking);
        if active {
            assert_eq!(events.try_recv().unwrap(), HotkeyEvent::PushToTalk(true));
            assert_eq!(events.try_recv().unwrap(), HotkeyEvent::PushToTalk(false));
        }
        assert!(events.try_recv().is_err());
    }
}

thread_local! {
    static PRESS: RefCell<Option<Press>> = const { RefCell::new(None) };
}

fn input(key: u16, pressed: bool) {
    PRESS.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.input(key, pressed);
        }
    });
}

unsafe extern "system" fn keyboard(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let msg = message as u32;
        if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP) {
            // SAFETY: HC_ACTION gives a KBDLLHOOKSTRUCT valid during the callback.
            let key = unsafe { (*(data as *const KBDLLHOOKSTRUCT)).vkCode } as u16;
            input(key, matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN));
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, message, data) }
}

unsafe extern "system" fn mouse(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && matches!(message as u32, WM_XBUTTONDOWN | WM_XBUTTONUP) {
        let button = unsafe { (*(data as *const MSLLHOOKSTRUCT)).mouseData } >> 16;
        let key = if button == 1 { VK_XBUTTON1 } else { VK_XBUTTON2 };
        input(key, message as u32 == WM_XBUTTONDOWN);
    }
    unsafe { CallNextHookEx(null_mut(), code, message, data) }
}

struct Hook(HHOOK);

impl Hook {
    fn new(kind: WINDOWS_HOOK_ID, callback: HOOKPROC) -> Result<Self> {
        let handle = unsafe { SetWindowsHookExW(kind, callback, GetModuleHandleW(null()), 0) };
        ensure!(!handle.is_null(), "无法监听按键说话：{}", io::Error::last_os_error());
        Ok(Self(handle))
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        unsafe { UnhookWindowsHookEx(self.0) };
    }
}

struct Shortcut {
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
    hooks: Vec<Hook>,
    bindings: Bindings,
}

impl Registered {
    fn update(&mut self, bindings: Bindings, tx: &UnboundedSender<HotkeyEvent>) -> Result<()> {
        // Stage additions first. RAII unwinds only the additions on conflict,
        // preserving all previous bindings, including an active PTT press.
        let mut additions: Vec<Shortcut> = Vec::new();
        for &(key, _) in &bindings.toggles {
            if self.shortcuts.iter().any(|s| s.key == key) {
                continue;
            }
            let id = (1..=4)
                .find(|id| !self.shortcuts.iter().chain(&additions).any(|s| s.id == *id))
                .context("快捷键注册数量已达上限")?;
            if unsafe { RegisterHotKey(null_mut(), id, key.modifiers | MOD_NOREPEAT, u32::from(key.key)) } == 0 {
                bail!("无法注册快捷键，可能已被占用：{}", io::Error::last_os_error());
            }
            additions.push(Shortcut { key, id });
        }
        if bindings.ptt != self.bindings.ptt {
            let mut hooks = Vec::new();
            if let Some(key) = bindings.ptt {
                if !key.mouse() || key.modifiers != 0 {
                    hooks.push(Hook::new(WH_KEYBOARD_LL, Some(keyboard))?);
                }
                if key.mouse() {
                    hooks.push(Hook::new(WH_MOUSE_LL, Some(mouse))?);
                }
            }
            PRESS.with_borrow_mut(|state| {
                if let Some(old) = state {
                    old.release();
                }
                *state = bindings.ptt.map(|binding| Press {
                    binding,
                    tx: tx.clone(),
                    held: false,
                    speaking: false,
                });
            });
            self.hooks = hooks;
        }
        self.shortcuts
            .retain(|s| bindings.toggles.iter().any(|(k, _)| *k == s.key));
        self.shortcuts.extend(additions);
        self.bindings = bindings;
        Ok(())
    }

    fn toggle(&self, id: i32, tx: &UnboundedSender<HotkeyEvent>) {
        if let Some(shortcut) = self.shortcuts.iter().find(|s| s.id == id)
            && let Some((_, event)) = self.bindings.toggles.iter().find(|(key, _)| *key == shortcut.key)
        {
            let _ = tx.unbounded_send(*event);
        }
    }
}

const REBIND: u32 = WM_APP + 1;
type Update = (Bindings, sync::Sender<Result<()>>);

pub struct Hotkeys {
    worker: Option<JoinHandle<()>>,
    thread_id: u32,
    updates: sync::Sender<Update>,
}

impl Hotkeys {
    pub fn new(settings: &HotkeySettings) -> Result<(Self, UnboundedReceiver<HotkeyEvent>)> {
        let bindings = Bindings::parse(settings)?;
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
                let result = registered.update(bindings, &tx);
                let ok = result.is_ok();
                if ready.send(result.map(|()| unsafe { GetCurrentThreadId() })).is_err() || !ok {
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
                                let _ = reply.send(registered.update(bindings, &tx));
                            }
                        }
                        WM_HOTKEY => registered.toggle(msg.wParam as i32, &tx),
                        _ => unsafe {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        },
                    }
                }
                PRESS.with_borrow_mut(|state| {
                    if let Some(mut old) = state.take() {
                        old.release();
                    }
                });
            })
            .context("无法启动快捷键线程")?;
        let thread_id = started.recv().context("快捷键线程已退出")??;
        Ok((
            Self {
                worker: Some(worker),
                thread_id,
                updates,
            },
            events,
        ))
    }

    pub fn update(&mut self, settings: &HotkeySettings) -> Result<()> {
        let bindings = Bindings::parse(settings)?;
        let (reply, result) = sync::channel();
        ensure!(
            unsafe { PostThreadMessageW(self.thread_id, REBIND, 0, 0) } != 0,
            "无法更新快捷键：{}",
            io::Error::last_os_error()
        );
        self.updates
            .send((bindings, reply))
            .map_err(|_| anyhow::anyhow!("快捷键线程已退出"))?;
        result.recv().context("快捷键线程已退出")?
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
