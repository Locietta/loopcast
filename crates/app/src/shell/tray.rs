use std::cell::RefCell;

use anyhow::{Context, Result, ensure};
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use super::{TrayEvent, TrayState};

// tray-icon's click handler is process-wide and can only be installed once.
// On Windows the owning UI thread dispatches both tray and menu callbacks.
thread_local! {
    static EVENTS: RefCell<Option<UnboundedSender<TrayEvent>>> = const { RefCell::new(None) };
}

fn send(event: TrayEvent) {
    let _ = EVENTS.try_with(|cell| {
        if let Some(tx) = cell.borrow().as_ref() {
            let _ = tx.unbounded_send(event);
        }
    });
}

fn icon(state: &TrayState) -> Result<Icon> {
    let color = if state.muted || state.deafened {
        [224, 75, 76, 255]
    } else if state.in_room {
        [33, 176, 112, 255]
    } else {
        [110, 122, 138, 255]
    };
    let mut rgba = Vec::with_capacity(32 * 32 * 4);
    for y in 0..32_i32 {
        for x in 0..32_i32 {
            let pixel = if state.sharing && (x - 25).pow(2) + (y - 6).pow(2) < 30 {
                [255, 200, 45, 255]
            } else if [9, 16, 23]
                .into_iter()
                .zip([4, 9, 6])
                .any(|(center, height)| (x - center).abs() <= 1 && (y - 16).abs() <= height)
            {
                [255; 4]
            } else if (x - 16).pow(2) + (y - 16).pow(2) <= 225 {
                color
            } else {
                [0; 4]
            };
            rgba.extend(pixel);
        }
    }
    Ok(Icon::from_rgba(rgba, 32, 32)?)
}

pub struct Tray {
    icon: TrayIcon,
    mute: CheckMenuItem,
    deafen: CheckMenuItem,
    stop_share: MenuItem,
    leave: MenuItem,
    state: TrayState,
}

impl Tray {
    pub fn new() -> Result<(Self, UnboundedReceiver<TrayEvent>)> {
        ensure!(EVENTS.with_borrow(Option::is_none), "托盘图标已创建");
        let menu = Menu::new();
        let show = MenuItem::with_id("loopcast.show", "显示主窗口", true, None);
        let mute = CheckMenuItem::with_id("loopcast.mute", "麦克风静音", false, false, None);
        let deafen = CheckMenuItem::with_id("loopcast.deafen", "耳机静音（同时关闭麦克风）", false, false, None);
        let stop_share = MenuItem::with_id("loopcast.stop-share", "停止共享", false, None);
        let leave = MenuItem::with_id("loopcast.leave", "离开房间", false, None);
        let quit = MenuItem::with_id("loopcast.quit", "退出 loopcast", true, None);
        menu.append_items(&[&show, &mute, &deafen, &stop_share, &leave, &quit])?;
        let state = TrayState::default();
        let (tx, rx) = mpsc::unbounded();
        TrayIconEvent::set_event_handler(Some(|event| {
            if let TrayIconEvent::Click {
                id,
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
                && id.as_ref() == "loopcast.desktop"
            {
                send(TrayEvent::ShowWindow);
            }
        }));
        let icon = TrayIconBuilder::new()
            .with_id("loopcast.desktop")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("loopcast · 未加入房间")
            .with_icon(icon(&state)?)
            .build()
            .context("无法创建托盘图标")?;
        MenuEvent::set_event_handler(Some(|event: MenuEvent| {
            let action = match event.id.as_ref() {
                "loopcast.show" => TrayEvent::ShowWindow,
                "loopcast.mute" => TrayEvent::ToggleMute,
                "loopcast.deafen" => TrayEvent::ToggleDeafen,
                "loopcast.stop-share" => TrayEvent::StopShare,
                "loopcast.leave" => TrayEvent::Leave,
                "loopcast.quit" => TrayEvent::Quit,
                _ => return,
            };
            send(action);
        }));
        EVENTS.set(Some(tx));
        Ok((
            Self {
                icon,
                mute,
                deafen,
                stop_share,
                leave,
                state,
            },
            rx,
        ))
    }

    pub fn set_state(&mut self, state: &TrayState) {
        self.mute.set_checked(state.muted || state.deafened);
        self.deafen.set_checked(state.deafened);
        if self.state == *state {
            return;
        }
        self.mute.set_enabled(state.in_room);
        self.deafen.set_enabled(state.in_room);
        self.stop_share.set_enabled(state.sharing);
        self.leave.set_enabled(state.in_room);
        let status = if state.deafened {
            "耳机已静音"
        } else if state.muted {
            "麦克风已静音"
        } else {
            "已连接"
        };
        let tip = if state.in_room {
            format!(
                "loopcast · {} · {status}{}",
                state.room,
                if state.sharing { " · 直播中" } else { "" }
            )
        } else {
            "loopcast · 未加入房间".into()
        };
        if let Err(e) = self.icon.set_tooltip(Some(tip)) {
            log::warn!("更新托盘提示失败：{e}");
        }
        if let Err(e) = icon(state).and_then(|i| Ok(self.icon.set_icon(Some(i))?)) {
            log::warn!("更新托盘图标失败：{e}");
        }
        self.state.clone_from(state);
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        let _ = EVENTS.try_with(|cell| {
            *cell.borrow_mut() = None;
        });
    }
}
