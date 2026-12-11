//! Root view: the self-drawn title bar, the join screen and the in-room layout
//! (participants sidebar, stage with tiles, chat panel, bottom control bar),
//! plus shell wiring (tray, hotkeys, single-instance activation, close-to-tray).
//!
//! Rendering lives in the submodules; this file owns the state and actions.

mod controls;
mod join;
mod sidebar;
mod stage;
mod title_bar;
mod widgets;

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// How long a pop-out keeps showing "直播已结束" before it closes.
const POPOUT_ENDED_LINGER: Duration = Duration::from_secs(4);

use gpui_kit::component::ActiveTheme;
use gpui_kit::component::WindowExt;
use gpui_kit::component::button::ButtonVariant;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::v_flex;
use gpui_kit::*;
use log::{info, warn};
use loopcast_core::room::{
    ClientConfig, Command, Connection, Event, ParticipantInfo, RoomClient, RoomState, invite_url,
};
use loopcast_core::settings::{HotkeySettings, Settings, VolumeSettings, dev_profile};
use loopcast_core::share::ShareEnd;
use loopcast_core::view::{FrameMailbox, RemoteVideo};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::chat::{ChatEvent, ChatPanel};
use crate::settings_view::{SettingsEvent, SettingsTab, SettingsView};
use crate::share_picker::{PickerEvent, SharePicker};
use crate::shell::{HotkeyEvent, Hotkeys, Tray, TrayEvent, TrayState};
use crate::video_adapter::{open_popout, video_view};
use crate::video_view::VideoView;
use crate::win32::{enable_dark_frame, set_window_visible, window_hwnd};

struct Watched {
    video: RemoteVideo,
    view: Entity<VideoView>,
    /// Last value passed to `RemoteVideo::set_max_size`.
    max_size: Option<Option<(u32, u32)>>,
}

struct Preview {
    mailbox: FrameMailbox,
    view: Entity<VideoView>,
}

struct VolumeSliders {
    voice: Entity<SliderState>,
    stream: Entity<SliderState>,
    _subs: [Subscription; 2],
}

pub struct LoopcastApp {
    client: RoomClient,
    pub settings: Settings,
    state: Arc<RoomState>,
    /// Root focus target (Esc: cancel joining / leave focus mode).
    focus_handle: FocusHandle,

    meet_input: Entity<InputState>,
    name_input: Entity<InputState>,
    room_input: Entity<InputState>,
    join_error: Option<SharedString>,
    /// The Meet address is shown as an editable field (first run, or the
    /// user clicked "更改"); otherwise it is a one-line summary.
    editing_server: bool,

    chat: Entity<ChatPanel>,
    watched: HashMap<String, Watched>,
    preview: Option<Preview>,
    /// Identity whose stream fills the stage.
    focus: Option<String>,
    sliders: HashMap<String, VolumeSliders>,
    input_level: f32,
    /// The microphone gate is open: other people hear us right now.
    transmitting: bool,
    /// Pop-out video windows by stream identity (local identity = preview).
    popouts: HashMap<String, AnyWindowHandle>,
    /// Stage content size measured during the last paint (tile layout).
    stage_size: Rc<Cell<Option<Size<Pixels>>>>,
    /// "已复制" feedback on the invite buttons; the counter expires old timers.
    invite_copied: Option<u64>,
    window_title: String,

    tray: Option<Tray>,
    hotkeys: Option<Hotkeys>,
    hwnd: Option<isize>,
    quitting: bool,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// Room client preferences from the saved settings.
pub fn client_config(settings: &Settings) -> ClientConfig {
    ClientConfig {
        voice: settings.voice.to_config(),
        input_gain: settings.voice.input_gain,
        volumes: settings.volumes.clone(),
        cues: settings.ui.notification_sounds,
    }
}

/// OS window title (taskbar, Alt-Tab): `loopcast · <room>` while in a room.
/// Debug builds with a dev profile append it, so test windows are easy to
/// tell apart (and to find for screenshots).
pub fn window_title(room: Option<&str>) -> String {
    let mut title = match room {
        Some(room) if !room.is_empty() => format!("loopcast · {room}"),
        _ => "loopcast".to_string(),
    };
    if let Some(p) = dev_profile() {
        title.push_str(&format!(" [dev:{p}]"));
    }
    title
}

fn dev_env(name: &str) -> Option<String> {
    if cfg!(debug_assertions) {
        std::env::var(name).ok()
    } else {
        None
    }
}

impl LoopcastApp {
    pub fn new(
        client: RoomClient,
        events: UnboundedReceiver<Event>,
        settings: Settings,
        activations: Option<futures::channel::mpsc::UnboundedReceiver<()>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = |value: &str, placeholder: &str, window: &mut Window, cx: &mut Context<Self>| {
            let (value, placeholder) = (value.to_string(), placeholder.to_string());
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
            })
        };
        let meet_input = input(&settings.meet_url, "https://meet.example.com 或邀请链接", window, cx);
        let name_input = input(&settings.display_name, "在房间里显示的名字", window, cx);
        let room_input = input(&settings.last_room, "房间名，或粘贴邀请链接", window, cx);
        let chat = cx.new(|cx| ChatPanel::new(client.clone(), settings.ui.chat_open, window, cx));

        let mut subscriptions = Vec::new();
        for input in [&meet_input, &name_input, &room_input] {
            subscriptions.push(cx.subscribe_in(input, window, Self::on_join_input));
        }
        subscriptions.push(
            cx.subscribe_in(&chat, window, |this, _, ev: &ChatEvent, window, cx| match ev {
                ChatEvent::Close => this.set_chat_open(false, window, cx),
            }),
        );

        let mut tasks = vec![Self::drain_events(events, window, cx), Self::poll_levels(cx)];

        let tray = match Tray::new() {
            Ok((tray, rx)) => {
                tasks.push(Self::drain(rx, window, cx, Self::on_tray));
                Some(tray)
            }
            Err(e) => {
                warn!("tray unavailable: {e:#}");
                None
            }
        };
        let mut hotkey_notices = Vec::new();
        let hotkeys = match Hotkeys::new(&settings.hotkeys) {
            Ok((mut hk, rx)) => {
                tasks.push(Self::drain(rx, window, cx, Self::on_hotkey));
                hotkey_notices = hk.take_errors();
                Some(hk)
            }
            Err(e) => {
                warn!("global hotkeys unavailable: {e:#}");
                hotkey_notices.push(format!("全局快捷键不可用：{e:#}"));
                None
            }
        };
        if !hotkey_notices.is_empty() {
            // The notification layer (gpui-kit Root) exists once the window is built.
            tasks.push(cx.spawn_in(window, async move |this, cx| {
                let _ = this.update_in(cx, |_, window, cx| {
                    for notice in hotkey_notices {
                        warn!("hotkeys: {notice}");
                        window.push_notification(Notification::warning(notice), cx);
                    }
                });
            }));
        }
        if let Some(rx) = activations {
            tasks.push(Self::drain(rx, window, cx, |this, _: (), window, cx| {
                this.show_window(window, cx)
            }));
        }

        let hwnd = window_hwnd(window);
        // Our UI is always dark; gpui follows the OS theme for the DWM frame
        // (border, shadow, snap preview) and re-applies it right after the
        // appearance callback, so ours goes in on the next frame.
        if let Some(h) = hwnd {
            enable_dark_frame(h);
        }
        subscriptions.push(window.observe_window_appearance(|window, _| {
            window.on_next_frame(|window, _| {
                if let Some(h) = window_hwnd(window) {
                    enable_dark_frame(h);
                }
            });
        }));
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.should_close(window, cx))
                .unwrap_or(true)
        });
        let weak = cx.entity().downgrade();
        // gpui runs these synchronously inside `update_window`, possibly while
        // we are being updated (closing a pop-out ourselves): defer.
        subscriptions.push(cx.on_window_closed(move |cx, closed| {
            let weak = weak.clone();
            cx.defer(move |cx| {
                let _ = weak.update(cx, |this, cx| {
                    let before = this.popouts.len();
                    this.popouts.retain(|_, h| h.window_id() != closed);
                    if this.popouts.len() != before {
                        cx.notify();
                    }
                });
            });
        }));

        let editing_server = join::normalize_meet_url(&settings.meet_url).is_none();
        let mut this = Self {
            client,
            settings,
            state: Arc::default(),
            focus_handle: cx.focus_handle(),
            meet_input,
            name_input,
            room_input,
            join_error: None,
            editing_server,
            chat,
            watched: HashMap::new(),
            preview: None,
            focus: None,
            sliders: HashMap::new(),
            input_level: 0.0,
            transmitting: false,
            popouts: HashMap::new(),
            stage_size: Rc::default(),
            invite_copied: None,
            window_title: String::new(),
            tray,
            hotkeys,
            hwnd,
            quitting: false,
            _tasks: tasks,
            _subscriptions: subscriptions,
        };
        this.update_tray();
        this.sync_window_title(window);
        this.focus_join_field(window, cx);
        // Debug builds: `LOOPCAST_DEV_AUTOJOIN=<room>` joins right away (UI testing).
        if let Some(room) = dev_env("LOOPCAST_DEV_AUTOJOIN") {
            this.room_input.update(cx, |i, cx| i.set_value(room, window, cx));
            this.join(window, cx);
        }
        this
    }

    /// Forwards a `futures` channel into `handler` on the UI thread.
    fn drain<T: 'static>(
        mut rx: futures::channel::mpsc::UnboundedReceiver<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
        handler: fn(&mut Self, T, &mut Window, &mut Context<Self>),
    ) -> Task<()> {
        use futures::StreamExt;
        cx.spawn_in(window, async move |this, cx| {
            while let Some(item) = rx.next().await {
                if this
                    .update_in(cx, |this, window, cx| handler(this, item, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    fn drain_events(mut rx: UnboundedReceiver<Event>, window: &mut Window, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn_in(window, async move |this, cx| {
            while let Some(ev) = rx.recv().await {
                if this
                    .update_in(cx, |this, window, cx| this.on_event(ev, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    /// Mic meter / transmit indicator refresh while the audio engine runs,
    /// and decode sizes of watched streams.
    fn poll_levels(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(80)).await;
                let alive = this.update(cx, |this, cx| {
                    this.update_video_sizes(cx);
                    let level = this.client.input_level();
                    let transmitting = this.client.is_transmitting();
                    let moved = (level - this.input_level).abs() > 0.02 || (level == 0.0) != (this.input_level == 0.0);
                    if transmitting != this.transmitting {
                        log::debug!("transmitting: {transmitting} (level {level:.3})");
                    }
                    if moved || transmitting != this.transmitting {
                        this.input_level = level;
                        this.transmitting = transmitting;
                        if this.state.in_room() {
                            cx.notify();
                        }
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
    }

    /// Small tiles get downscaled frames (cheaper conversion and upload); the
    /// focused tile and pop-outs get the full stream.
    fn update_video_sizes(&mut self, cx: &App) {
        for (identity, w) in &mut self.watched {
            let full = self.popouts.contains_key(identity) || self.focus.as_deref() == Some(identity.as_str());
            let want = if full { None } else { w.view.read(cx).display_size() };
            if w.max_size != Some(want) {
                log::debug!("max decode size for {identity}: {want:?}");
                w.video.set_max_size(want);
                w.max_size = Some(want);
            }
        }
    }

    fn open_popout(&mut self, identity: String, title: String, mailbox: FrameMailbox, cx: &mut Context<Self>) {
        if let Some(handle) = self.popouts.get(&identity) {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
            return;
        }
        let task = open_popout(title, mailbox, cx);
        cx.spawn(async move |this, cx| {
            let Ok((handle, _)) = task.await else { return };
            let _ = this.update(cx, |this, cx| {
                // The stream may have ended while the window opened.
                let live = this.watched.contains_key(&identity)
                    || (identity == this.state.local_identity && this.preview.is_some());
                if live {
                    if let Some(old) = this.popouts.insert(identity, handle) {
                        close_window(old, cx);
                    }
                } else {
                    close_window(handle, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Pop-out of a stream, titled with the streamer's display name.
    fn pop_out_stream(&mut self, identity: &str, cx: &mut Context<Self>) {
        let Some(p) = self.state.participant(identity) else {
            return;
        };
        let title = if p.is_local {
            "我的直播预览".to_string()
        } else {
            format!("{} 的直播", p.name)
        };
        let mailbox = if p.is_local {
            self.preview.as_ref().map(|p| p.mailbox.clone())
        } else {
            self.watched.get(identity).map(|w| w.video.mailbox.clone())
        };
        if let Some(mailbox) = mailbox {
            self.open_popout(identity.to_string(), title, mailbox, cx);
        }
    }

    fn close_popout(&mut self, identity: &str, cx: &mut App) {
        if let Some(handle) = self.popouts.remove(identity) {
            close_window(handle, cx);
        }
    }

    // -- events ----------------------------------------------------------------

    fn on_event(&mut self, ev: Event, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            Event::StateChanged => {
                let old = std::mem::replace(&mut self.state, self.client.state());
                self.on_state_transition(&old, window, cx);
                self.prune();
                self.update_tray();
                self.dev_autowatch();
                self.sync_window_title(window);
                let online = self.state.connection == Connection::Connected;
                self.chat.update(cx, |c, cx| c.set_online(online, cx));
            }
            Event::Joined { room } => {
                info!("joined {room}");
                self.join_error = None;
                self.settings.remember_room(&room);
                self.save_settings(cx);
                self.dev_after_join(window, cx);
            }
            Event::Left { error } => {
                if let Some(e) = &error
                    && e.contains("令牌")
                {
                    // Most likely a wrong Meet address: show it for editing.
                    self.editing_server = true;
                }
                self.join_error = error.map(Into::into);
                for (_, handle) in self.popouts.drain() {
                    close_window(handle, cx);
                }
                self.watched.clear();
                self.preview = None;
                self.focus = None;
                self.sliders.clear();
                self.chat.update(cx, |c, cx| c.clear(cx));
                self.focus_join_field(window, cx);
            }
            Event::Chat(m) => self.chat.update(cx, |c, cx| c.push(m, cx)),
            Event::ChatFailed { text, error } => {
                window.push_notification(Notification::error(format!("消息未发送：{error}")), cx);
                self.chat.update(cx, |c, cx| c.send_failed(text, window, cx));
            }
            Event::WatchStarted { identity, video } => {
                // A new subscription has a new mailbox; a pop-out of the old one would freeze.
                self.close_popout(&identity, cx);
                let view = video_view(video.mailbox.clone(), window, cx);
                self.watched.insert(
                    identity.clone(),
                    Watched {
                        video,
                        view,
                        max_size: None,
                    },
                );
                let dev_watch = dev_env("LOOPCAST_DEV_AUTOWATCH");
                if dev_watch.as_deref() == Some("popout") {
                    self.pop_out_stream(&identity, cx);
                }
                if self.focus.is_none() && dev_watch.as_deref() != Some("grid") {
                    self.focus = Some(identity);
                }
            }
            Event::WatchEnded { identity } => {
                // The streamer stopped (or left): let an open pop-out say so
                // for a moment instead of vanishing. Our own unwatch closes it.
                let remote_end = !self.state.participant(&identity).is_some_and(|p| p.streaming);
                match self.popouts.remove(&identity) {
                    Some(handle) if remote_end => {
                        let _ = handle.update(cx, |_, window, cx| {
                            window.dispatch_action(Box::new(crate::popout::StreamEnded), cx)
                        });
                        cx.spawn(async move |_, cx| {
                            cx.background_executor().timer(POPOUT_ENDED_LINGER).await;
                            cx.update(|cx| close_window(handle, cx));
                        })
                        .detach();
                    }
                    Some(handle) => close_window(handle, cx),
                    None => {}
                }
                self.watched.remove(&identity);
                if self.focus.as_deref() == Some(identity.as_str()) {
                    self.focus = None;
                }
            }
            Event::ShareStarted { preview, .. } => {
                let view = video_view(preview.clone(), window, cx);
                self.preview = Some(Preview { mailbox: preview, view });
            }
            Event::ShareStopped { reason } => {
                // No preview yet: the share never went live.
                let was_live = self.preview.take().is_some();
                let local_identity = self.state.local_identity.clone();
                self.close_popout(&local_identity, cx);
                if self.focus.as_deref() == Some(local_identity.as_str()) {
                    self.focus = None;
                }
                let note = match reason {
                    Some(ShareEnd::SourceClosed) => Some(Notification::info("被共享的窗口已关闭，直播已停止")),
                    Some(ShareEnd::Error(e)) if was_live => Some(Notification::error(format!("直播已停止：{e}"))),
                    Some(ShareEnd::Error(e)) => Some(Notification::error(format!("无法开始直播：{e}"))),
                    None => None,
                };
                if let Some(note) = note {
                    window.push_notification(note, cx);
                }
            }
            Event::ShareStats(_) => {}
            Event::Error(e) => window.push_notification(Notification::error(e), cx),
            Event::Notice(e) => window.push_notification(Notification::warning(e), cx),
        }
        cx.notify();
    }

    /// Toasts for changes the user did not cause: back online, a watched
    /// stream ended.
    fn on_state_transition(&mut self, old: &RoomState, window: &mut Window, cx: &mut Context<Self>) {
        let new = self.state.clone();
        if matches!(old.connection, Connection::Reconnecting { .. }) && new.connection == Connection::Connected {
            window.push_notification(Notification::success("已重新连接"), cx);
        }
        for p in &old.participants {
            if p.is_local || !p.streaming || !p.watched {
                continue;
            }
            match new.participant(&p.identity) {
                Some(now) if !now.streaming => {
                    window.push_notification(Notification::info(format!("{} 已结束直播", p.name)), cx)
                }
                // Not after our own disconnect (everyone "leaves" then).
                None if new.connection == Connection::Connected => {
                    window.push_notification(Notification::info(format!("{} 已离开房间，直播已结束", p.name)), cx)
                }
                _ => {}
            }
        }
    }

    fn sync_window_title(&mut self, window: &mut Window) {
        let room = matches!(
            self.state.connection,
            Connection::Connected | Connection::Reconnecting { .. }
        )
        .then_some(self.state.room.as_str());
        let title = window_title(room);
        if title != self.window_title {
            window.set_window_title(&title);
            self.window_title = title;
        }
    }

    /// Debug builds: `LOOPCAST_DEV_AUTOWATCH=1` watches every stream as it
    /// appears, `=popout` also pops it out, `=grid` keeps it out of focus
    /// (UI testing without clicking).
    fn dev_autowatch(&mut self) {
        if dev_env("LOOPCAST_DEV_AUTOWATCH").is_none() {
            return;
        }
        for p in &self.state.participants {
            if p.streaming && !p.is_local && !p.watched {
                self.client.send(Command::Watch(p.identity.clone()));
            }
        }
    }

    /// Debug builds, after joining (UI testing without clicking):
    /// - `LOOPCAST_DEV_CHAT=fake` fills the chat with sample history;
    ///   any other value is sent as real messages, separated by `|`.
    /// - `LOOPCAST_DEV_PTT=<seconds>` holds push-to-talk for that long.
    /// - `LOOPCAST_DEV_DIALOG=tray|leave` opens the close-to-tray notice or
    ///   the leave confirmation.
    /// - `LOOPCAST_DEV_SHARE=<title>` shares the first window whose title
    ///   contains it (720p30, no audio).
    fn dev_after_join(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match dev_env("LOOPCAST_DEV_CHAT").as_deref() {
            None | Some("") => {}
            Some("fake") => {
                let local = self.state.local_identity.clone();
                let me = self.settings.display_name.clone();
                self.chat.update(cx, |c, cx| c.dev_fill(&local, &me, cx));
            }
            Some(messages) => {
                for m in messages.split('|') {
                    self.client.send(Command::SendChat(m.to_string()));
                }
            }
        }
        if let Some(secs) = dev_env("LOOPCAST_DEV_PTT").and_then(|s| s.parse::<u64>().ok()) {
            self.client.send(Command::PushToTalk(true));
            let client = self.client.clone();
            cx.spawn(async move |_, cx| {
                cx.background_executor().timer(Duration::from_secs(secs)).await;
                client.send(Command::PushToTalk(false));
            })
            .detach();
        }
        // Windows only, never a monitor (the screen is private).
        if let Some(title) = dev_env("LOOPCAST_DEV_SHARE")
            && let Some(w) = loopcast_core::sources::windows()
                .into_iter()
                .find(|w| w.title.contains(&title))
        {
            use crate::presets::{PRESETS, PickedSource, preset_index, share_options};
            let source = PickedSource {
                target: loopcast_core::sources::CaptureTarget::Window(w.handle),
                pid: Some(w.pid),
            };
            let preset = &PRESETS[preset_index("720p30")];
            let options = share_options(
                &source,
                preset,
                None,
                None,
                true,
                loopcast_core::settings::ShareAudio::None,
            );
            self.client.send(Command::StartShare(options));
        }
        match dev_env("LOOPCAST_DEV_DIALOG").as_deref() {
            Some("tray") => self.show_tray_notice(window, cx),
            Some("leave") => self.confirm_leave(window, cx),
            _ => {}
        }
    }

    /// Drops per-participant UI state for people who left.
    fn prune(&mut self) {
        let present: std::collections::HashSet<&str> =
            self.state.participants.iter().map(|p| p.identity.as_str()).collect();
        self.sliders.retain(|id, _| present.contains(id.as_str()));
        if let Some(id) = &self.focus
            && !self.is_stream_tile(id)
        {
            self.focus = None;
        }
    }

    /// Whether `identity` currently has a stream tile (a remote stream, or our
    /// own share).
    fn is_stream_tile(&self, identity: &str) -> bool {
        self.state.participant(identity).is_some_and(|p| {
            if p.is_local {
                !self.state.share.is_off()
            } else {
                p.streaming
            }
        })
    }

    fn on_tray(&mut self, ev: TrayEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            TrayEvent::ShowWindow => self.show_window(window, cx),
            TrayEvent::ToggleMute => self.client.send(Command::ToggleMute),
            TrayEvent::ToggleDeafen => self.client.send(Command::ToggleDeafen),
            TrayEvent::Leave => self.client.send(Command::Leave),
            TrayEvent::Quit => self.quit(cx),
        }
    }

    fn on_hotkey(&mut self, ev: HotkeyEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        match ev {
            HotkeyEvent::ToggleMute => self.client.send(Command::ToggleMute),
            HotkeyEvent::ToggleDeafen => self.client.send(Command::ToggleDeafen),
            HotkeyEvent::PushToTalk(down) => self.client.send(Command::PushToTalk(down)),
        }
    }

    fn update_tray(&mut self) {
        let s = &self.state;
        let tray_state = TrayState {
            in_room: s.in_room(),
            room: s.room.clone(),
            muted: s.muted,
            deafened: s.deafened,
            sharing: !s.share.is_off(),
        };
        if let Some(t) = &mut self.tray {
            t.set_state(&tray_state);
        }
    }

    // -- window / shell ----------------------------------------------------------

    fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // Hiding needs a tray icon to come back from.
        if !self.quitting
            && self.state.in_room()
            && self.settings.ui.close_to_tray
            && self.tray.is_some()
            && let Some(hwnd) = self.hwnd
        {
            if self.settings.ui.tray_notice_shown {
                // No toast here: nobody would see it on the hidden window.
                set_window_visible(hwnd, false);
            } else {
                // First time: explain where the window goes (the mic stays live).
                self.show_tray_notice(window, cx);
            }
            return false;
        }
        self.quitting = true;
        self.client.send(Command::Leave);
        true
    }

    /// One-time explanation of close-to-tray, shown instead of hiding.
    fn show_tray_notice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let app = cx.entity().downgrade();
        // From the client: right after `Joined` our snapshot may lag behind.
        let room = self.client.state().room.clone();
        window.defer(cx, move |window, cx| {
            window.open_alert_dialog(cx, move |alert, _, _| {
                let app = app.clone();
                alert
                    .title("loopcast 将最小化到托盘")
                    .description(format!(
                        "关闭窗口后你仍在「{room}」的语音中，麦克风保持当前状态。\n\
                         可以从任务栏托盘图标重新打开窗口、静音或离开房间。\n\
                         不想这样？可在 设置 → 通用 中关闭“关闭窗口时最小化到托盘”。"
                    ))
                    .width(px(440.))
                    .show_cancel(true)
                    .ok_text("最小化到托盘")
                    .cancel_text("取消")
                    .on_ok(move |_, _, cx| {
                        let _ = app.update(cx, |this, cx| {
                            this.settings.ui.tray_notice_shown = true;
                            this.save_settings(cx);
                            if let Some(hwnd) = this.hwnd {
                                set_window_visible(hwnd, false);
                            }
                        });
                        true
                    })
            });
        });
    }

    fn show_window(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        if let Some(hwnd) = self.hwnd {
            set_window_visible(hwnd, true);
        }
        // gpui defers this to its executor (and handles the foreground lock).
        window.activate_window();
    }

    fn quit(&mut self, cx: &mut Context<Self>) {
        self.quitting = true;
        self.client.send(Command::Leave);
        cx.quit();
    }

    pub fn save_settings(&self, cx: &mut Context<Self>) {
        let s = self.settings.clone();
        cx.background_spawn(async move {
            if let Err(e) = s.save() {
                warn!("saving settings: {e:#}");
            }
        })
        .detach();
    }

    // -- join screen ----------------------------------------------------------------

    fn on_join_input(
        &mut self,
        input: &Entity<InputState>,
        ev: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev {
            InputEvent::PressEnter { .. } => self.join(window, cx),
            InputEvent::Change => {
                // A pasted invite link fills both the server and the room.
                let value = input.read(cx).value().to_string();
                if *input != self.name_input
                    && let Some((meet, room)) = join::parse_invite(&value)
                {
                    self.meet_input.update(cx, |i, cx| i.set_value(meet, window, cx));
                    self.room_input.update(cx, |i, cx| i.set_value(room, window, cx));
                    self.room_input.update(cx, |i, cx| i.focus(window, cx));
                }
                if self.join_error.take().is_some() {
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    /// Puts the cursor where the user most likely types next.
    fn focus_join_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let empty = |i: &Entity<InputState>, cx: &App| i.read(cx).value().trim().is_empty();
        let target = if self.editing_server && empty(&self.meet_input, cx) {
            &self.meet_input
        } else if empty(&self.name_input, cx) {
            &self.name_input
        } else {
            &self.room_input
        };
        target.update(cx, |i, cx| i.focus(window, cx));
    }

    fn join(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.connection != Connection::Idle {
            return;
        }
        let read = |i: &Entity<InputState>, cx: &App| i.read(cx).value().trim().to_string();
        let mut room = read(&self.room_input, cx);
        let mut meet_raw = read(&self.meet_input, cx);
        if let Some((m, r)) = join::parse_invite(&room) {
            (meet_raw, room) = (m, r);
        }
        let name = read(&self.name_input, cx);
        let meet = join::normalize_meet_url(&meet_raw);
        let error = match &meet {
            None if meet_raw.is_empty() => Some(("请填写 Meet 服务器地址", &self.meet_input)),
            None => Some(("Meet 服务器地址无效，例如 https://meet.example.com", &self.meet_input)),
            Some(_) if name.is_empty() => Some(("请填写昵称", &self.name_input)),
            Some(_) if room.is_empty() => Some(("请填写房间名", &self.room_input)),
            Some(_) => None,
        };
        if let Some((e, field)) = error {
            if std::ptr::eq(field, &self.meet_input) {
                self.editing_server = true;
            }
            field.clone().update(cx, |i, cx| i.focus(window, cx));
            self.join_error = Some(e.into());
            cx.notify();
            return;
        }
        let meet = meet.unwrap_or_default();
        if meet != meet_raw {
            self.meet_input
                .update(cx, |i, cx| i.set_value(meet.clone(), window, cx));
        }
        if room != read(&self.room_input, cx) {
            self.room_input
                .update(cx, |i, cx| i.set_value(room.clone(), window, cx));
        }
        self.join_error = None;
        self.editing_server = false;
        self.settings.meet_url = meet.clone();
        self.settings.display_name = name.clone();
        self.save_settings(cx);
        self.client.send(Command::Join(loopcast_core::room::JoinRequest {
            meet_url: meet,
            room,
            name,
        }));
        // Esc cancels while connecting (the inputs are disabled meanwhile).
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn cancel_join(&mut self, cx: &mut Context<Self>) {
        if self.state.connection == Connection::Connecting {
            self.client.send(Command::Leave);
            cx.notify();
        }
    }

    fn join_recent(&mut self, room: String, window: &mut Window, cx: &mut Context<Self>) {
        self.room_input.update(cx, |i, cx| i.set_value(room, window, cx));
        self.join(window, cx);
    }

    fn forget_recent(&mut self, room: &str, cx: &mut Context<Self>) {
        self.settings.recent_rooms.retain(|r| r != room);
        self.save_settings(cx);
        cx.notify();
    }

    // -- room actions -------------------------------------------------------------

    fn copy_invite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = invite_url(&self.settings.meet_url, &self.state.room);
        cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
        window.push_notification(Notification::success(url).title("邀请链接已复制"), cx);
        let id = self.invite_copied.map_or(0, |n| n + 1);
        self.invite_copied = Some(id);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |this, cx| {
                if this.invite_copied == Some(id) {
                    this.invite_copied = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn set_chat_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.ui.chat_open = open;
        self.chat.update(cx, |c, cx| c.set_visible(open, window, cx));
        self.save_settings(cx);
        cx.notify();
    }

    fn watch(&mut self, identity: &str, cx: &mut Context<Self>) {
        self.client.send(Command::Watch(identity.to_string()));
        self.focus = Some(identity.to_string());
        cx.notify();
    }

    fn unwatch(&mut self, identity: &str, cx: &mut Context<Self>) {
        self.client.send(Command::Unwatch(identity.to_string()));
        cx.notify();
    }

    fn set_focus(&mut self, focus: Option<String>, cx: &mut Context<Self>) {
        if self.focus != focus {
            self.focus = focus;
            cx.notify();
        }
    }

    /// Leaving ends a share: ask first while sharing.
    fn request_leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.share.is_off() {
            self.client.send(Command::Leave);
        } else {
            self.confirm_leave(window, cx);
        }
    }

    fn confirm_leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let client = self.client.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let client = client.clone();
            alert
                .title("离开房间？")
                .description("你正在直播，离开房间会同时结束直播。")
                .width(px(400.))
                .show_cancel(true)
                .ok_text("离开")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("取消")
                .on_ok(move |_, _, _| {
                    client.send(Command::Leave);
                    true
                })
        });
    }

    fn open_share_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let share = self.settings.share.clone();
        let picker = cx.new(|cx| SharePicker::new(share, window, cx));
        cx.subscribe_in(&picker, window, |this, _, ev: &PickerEvent, window, cx| match ev {
            PickerEvent::Start {
                options,
                profile,
                audio,
            } => {
                this.settings.share.profile = profile.clone();
                this.settings.share.audio = *audio;
                this.save_settings(cx);
                this.client.send(Command::StartShare(options.clone()));
                window.close_dialog(cx);
            }
        })
        .detach();
        window.open_dialog(cx, move |dialog, _, _| {
            let images = picker.clone();
            let confirm = picker.clone();
            dialog
                .title("共享屏幕")
                .w(px(780.))
                .child(picker.clone())
                // Enter starts the selected source; the picker closes the
                // dialog itself once the share is requested.
                .on_ok(move |_, _, cx| {
                    confirm.update(cx, |p, cx| p.try_start(cx));
                    false
                })
                .on_close(move |_, window, cx| {
                    for image in images.update(cx, |p, _| p.take_images()) {
                        let _ = window.drop_image(image);
                    }
                })
        });
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_at(None, window, cx);
    }

    fn open_settings_at(&mut self, tab: Option<SettingsTab>, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| SettingsView::new(self.settings.clone(), self.client.clone(), window, cx));
        cx.subscribe_in(&view, window, |this, view, ev: &SettingsEvent, window, cx| {
            if let Some((kept, error)) = this.apply_settings(ev, window, cx) {
                view.update(cx, |v, cx| v.hotkeys_rejected(kept, error, cx));
            }
        })
        .detach();
        if let Some(tab) = tab {
            view.update(cx, |v, cx| v.select_tab(tab, cx));
        }
        let client = self.client.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let client = client.clone();
            dialog
                .title("设置")
                .w(px(640.))
                .child(view.clone())
                // Enter inside Settings never closes it (edits save as typed).
                .on_ok(|_, _, _| false)
                .on_close(move |_, _, _| client.send(Command::SetMicTest(false)))
        });
    }

    /// Settings opened where the push-to-talk key is bound.
    fn open_hotkey_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_at(Some(SettingsTab::Hotkeys), window, cx);
    }

    /// Applies settings from the dialog. Hotkeys are registered before they
    /// are kept: on failure the previous ones are restored and returned with
    /// the error for the dialog to show.
    fn apply_settings(
        &mut self,
        ev: &SettingsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(HotkeySettings, String)> {
        let SettingsEvent::Changed { settings, persist } = ev;
        let old = std::mem::replace(&mut self.settings, settings.clone());
        // Flags the dialog does not know about.
        self.settings.ui.tray_notice_shown |= old.ui.tray_notice_shown;
        let mut rejected = None;
        if old.hotkeys != self.settings.hotkeys
            && let Err(error) = self.register_hotkeys(window, cx)
        {
            warn!("hotkeys rejected: {error}");
            self.settings.hotkeys = old.hotkeys.clone();
            if let Some(hk) = &mut self.hotkeys
                && let Err(e) = hk.update(&old.hotkeys)
            {
                warn!("restoring hotkeys: {e:#}");
            }
            rejected = Some((old.hotkeys.clone(), error));
        }
        let new = &self.settings;
        if old.voice != new.voice {
            if old.voice.input_gain != new.voice.input_gain {
                self.client.send(Command::SetInputGain(new.voice.input_gain));
            }
            let (a, b) = (old.voice.to_config(), new.voice.to_config());
            if a != b {
                self.client.send(Command::SetVoiceConfig(b));
            }
        }
        if old.ui.notification_sounds != new.ui.notification_sounds {
            self.client.send(Command::SetCues(new.ui.notification_sounds));
        }
        if old.meet_url != new.meet_url {
            let url = new.meet_url.clone();
            self.editing_server = join::normalize_meet_url(&url).is_none();
            self.meet_input.update(cx, |i, cx| i.set_value(url, window, cx));
        }
        if old.display_name != new.display_name {
            let name = new.display_name.clone();
            self.name_input.update(cx, |i, cx| i.set_value(name, window, cx));
        }
        if *persist {
            self.save_settings(cx);
        }
        cx.notify();
        rejected
    }

    /// Registers `self.settings.hotkeys`, starting the hotkey thread if it is
    /// not running yet.
    fn register_hotkeys(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        let wanted = self.settings.hotkeys.clone();
        if let Some(hk) = &mut self.hotkeys {
            return hk.update(&wanted).map_err(|e| format!("{e:#}"));
        }
        match Hotkeys::new(&wanted) {
            Ok((mut hk, rx)) => {
                self._tasks.push(Self::drain(rx, window, cx, Self::on_hotkey));
                let errors = hk.take_errors();
                self.hotkeys = Some(hk);
                if errors.is_empty() {
                    Ok(())
                } else {
                    Err(errors.join("；"))
                }
            }
            Err(e) => Err(format!("全局快捷键不可用：{e:#}")),
        }
    }

    fn ensure_sliders(&mut self, p: &ParticipantInfo, cx: &mut Context<Self>) {
        if p.is_local || self.sliders.contains_key(&p.identity) {
            return;
        }
        let vol = self.settings.volumes.get(&p.name).copied().unwrap_or_default();
        let mk = |v: f32, cx: &mut Context<Self>| {
            cx.new(|_| {
                SliderState::new()
                    .min(0.0)
                    .max(200.0)
                    .step(5.0)
                    .default_value(v * 100.0)
            })
        };
        let voice = mk(vol.voice, cx);
        let stream = mk(vol.stream, cx);
        let sub = |slider: &Entity<SliderState>, is_voice: bool, name: String, cx: &mut Context<Self>| {
            cx.subscribe(slider, move |this, _, ev: &SliderEvent, cx| {
                let (value, persist) = match ev {
                    SliderEvent::Change(v) => (v.start(), false),
                    SliderEvent::Release(v) => (v.start(), true),
                };
                let entry = this
                    .settings
                    .volumes
                    .entry(name.clone())
                    .or_insert_with(VolumeSettings::default);
                if is_voice {
                    entry.voice = value / 100.0;
                } else {
                    entry.stream = value / 100.0;
                }
                let volume = *entry;
                this.client.send(Command::SetVolume {
                    name: name.clone(),
                    volume,
                });
                if persist {
                    this.save_settings(cx);
                }
                cx.notify();
            })
        };
        let subs = [
            sub(&voice, true, p.name.clone(), cx),
            sub(&stream, false, p.name.clone(), cx),
        ];
        self.sliders.insert(
            p.identity.clone(),
            VolumeSliders {
                voice,
                stream,
                _subs: subs,
            },
        );
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.key != "escape" {
            return;
        }
        if self.state.connection == Connection::Connecting {
            self.cancel_join(cx);
            cx.stop_propagation();
        } else if self.focus.is_some() {
            self.set_focus(None, cx);
            cx.stop_propagation();
        }
    }
}

impl Render for LoopcastApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let in_room = matches!(
            self.state.connection,
            Connection::Connected | Connection::Reconnecting { .. }
        );
        let body = if in_room {
            self.render_room(window, cx).into_any_element()
        } else {
            self.render_join(window, cx).into_any_element()
        };
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .child(self.render_title_bar(window, cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}

/// Closes a pop-out window (no-op if the user already closed it).
fn close_window(handle: AnyWindowHandle, cx: &mut App) {
    let _ = handle.update(cx, |_, window, _| window.remove_window());
}

#[cfg(test)]
mod tests {
    use super::window_title;

    #[test]
    fn titles() {
        // Tests run without LOOPCAST_DEV_PROFILE in CI; tolerate it locally.
        assert!(window_title(None).starts_with("loopcast"));
        assert!(window_title(Some("")).starts_with("loopcast"));
        assert!(window_title(Some("周末")).starts_with("loopcast · 周末"));
    }
}
