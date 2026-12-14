//! Root view: the self-drawn title bar, the join screen and the in-room layout
//! (participants sidebar, stage with tiles, chat panel, bottom control bar),
//! plus shell wiring (tray, hotkeys, single-instance activation, close-to-tray).
//!
//! Rendering lives in the submodules; this file owns the state and actions.

mod controls;
mod join;
mod sidebar;
#[cfg(test)]
mod smoke;
mod stage;
mod title_bar;
mod widgets;

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    ClientConfig, Command, Connection, Event, ParticipantInfo, RoomClient, RoomState, WatchEnd, invite_url,
};
use loopcast_core::settings::{HotkeySettings, Settings, SettingsWriter, VolumeSettings, dev_profile};
use loopcast_core::share::ShareEnd;
use loopcast_core::view::{FrameMailbox, RemoteVideo};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::chat::{ChatEvent, ChatPanel};
use crate::popout::PopoutWindow;
use crate::settings_view::{SettingsEvent, SettingsView};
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
    /// All settings writes go through here (one thread, latest wins).
    writer: SettingsWriter,
    state: Arc<RoomState>,
    /// Root focus target (Esc: cancel joining / leave focus mode).
    focus_handle: FocusHandle,

    p2p: bool,
    peer_input: Entity<InputState>,
    meet_input: Entity<InputState>,
    name_input: Entity<InputState>,
    room_input: Entity<InputState>,
    join_error: Option<SharedString>,
    /// The Meet address is shown as an editable field (first run, or the
    /// user clicked "更改"); otherwise it is a one-line summary.
    editing_server: bool,
    /// `Join` sent, the client has not reported `Connecting` yet.
    joining: bool,

    chat: Entity<ChatPanel>,
    watched: HashMap<String, Watched>,
    preview: Option<Preview>,
    /// Identity whose stream fills the stage.
    focus: Option<String>,
    sidebar_collapsed: Option<bool>,
    hovered_stream: Option<String>,
    video_controls_until: Option<Instant>,
    volume_open: Option<String>,
    sliders: HashMap<String, VolumeSliders>,
    input_level: f32,
    /// The microphone gate is open: other people hear us right now.
    transmitting: bool,
    /// Pop-out video windows by stream identity (local identity = preview).
    popouts: HashMap<String, PopoutWindow>,
    /// Pop-outs of ended streams showing "直播已结束" for a moment.
    lingering: HashMap<String, PopoutWindow>,
    /// Stage content size measured during the last paint (tile layout).
    stage_size: Rc<Cell<Option<Size<Pixels>>>>,
    /// "已复制" feedback on the invite buttons; the counter expires old timers.
    invite_copied: Option<u64>,
    window_title: String,

    updates: Option<crate::update::Updater>,
    tray: Option<Tray>,
    hotkeys: Option<Hotkeys>,
    hwnd: Option<isize>,
    quitting: bool,
    /// The one-time close-to-tray explanation is open.
    tray_notice_open: bool,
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
        writer: SettingsWriter,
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
        let peer_input = input("", "粘贴邀请加入，或留空创建房间", window, cx);
        let meet_input = input(&settings.meet_url, "https://meet.example.com 或邀请链接", window, cx);
        let name_input = input(&settings.display_name, "在房间里显示的名字", window, cx);
        let room_input = input(&settings.last_room, "房间名，或粘贴邀请链接", window, cx);
        let chat = cx.new(|cx| ChatPanel::new(client.clone(), settings.ui.chat_open, window, cx));

        let mut subscriptions = Vec::new();
        for input in [&meet_input, &name_input, &room_input, &peer_input] {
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
            // gpui's cached title-bar Drag hitbox would swallow the left
            // resize border next to it.
            crate::win32::install_border_hit_test(h);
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
                    this.popouts.retain(|_, p| p.handle.window_id() != closed);
                    this.lingering.retain(|_, p| p.handle.window_id() != closed);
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
            writer,
            state: Arc::default(),
            focus_handle: cx.focus_handle(),
            p2p: true,
            peer_input,
            meet_input,
            name_input,
            room_input,
            join_error: None,
            editing_server,
            joining: false,
            chat,
            watched: HashMap::new(),
            preview: None,
            focus: None,
            sidebar_collapsed: None,
            hovered_stream: None,
            video_controls_until: None,
            volume_open: None,
            sliders: HashMap::new(),
            input_level: 0.0,
            transmitting: false,
            popouts: HashMap::new(),
            lingering: HashMap::new(),
            stage_size: Rc::default(),
            invite_copied: None,
            window_title: String::new(),
            updates: None,
            tray,
            hotkeys,
            hwnd,
            quitting: false,
            tray_notice_open: false,
            _tasks: tasks,
            _subscriptions: subscriptions,
        };
        this.update_tray();
        this.sync_window_title(window);
        this.focus_join_field(window, cx);
        // Debug builds: `LOOPCAST_DEV_ROOM_INPUT=<text>` types into the room
        // field (e.g. an invite link), without joining.
        if let Some(text) = dev_env("LOOPCAST_DEV_ROOM_INPUT") {
            this.room_input
                .update(cx, |i, cx| i.set_value(text.clone(), window, cx));
            this.take_invite(&text, window, cx);
        }
        // Debug builds: `LOOPCAST_DEV_AUTOJOIN=<room>` joins right away (UI testing).
        if let Some(room) = dev_env("LOOPCAST_DEV_AUTOJOIN") {
            this.p2p = false;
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

    pub fn attach_updates(
        &mut self,
        updates: crate::update::Updater,
        failed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if failed {
            window.defer(cx, |window, cx| {
                window.push_notification(
                    Notification::error("更新失败，请关闭命令行版并检查安装目录的写入权限"),
                    cx,
                )
            });
        }
        let mut status = updates.status.clone();
        self.updates = Some(updates);
        self._tasks.push(cx.spawn(async move |this, cx| {
            while status.changed().await.is_ok() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        }));
    }

    pub fn attach_invites(
        &mut self,
        rx: futures::channel::mpsc::UnboundedReceiver<loopcast_core::room::Invitation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._tasks.push(Self::drain(rx, window, cx, |this, link, window, cx| {
            this.show_window(window, cx);
            if this.is_joining() || this.state.in_room() {
                window.push_notification(Notification::warning("请先离开当前房间，再打开邀请链接"), cx);
                return;
            }
            this.p2p = true;
            this.join_error = None;
            this.peer_input.update(cx, |i, cx| i.set_value(link.0, window, cx));
            this.focus_join_field(window, cx);
            cx.notify();
        }));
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
                    if this.video_controls_until.is_some_and(|t| t <= Instant::now()) {
                        this.video_controls_until = None;
                        cx.notify();
                    }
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
        if let Some(p) = self.popouts.get(&identity) {
            let _ = p.handle.update(cx, |_, window, _| window.activate_window());
            return;
        }
        self.close_lingering(&identity, cx);
        let task = open_popout(title, mailbox, cx);
        cx.spawn(async move |this, cx| {
            let Ok(popout) = task.await else { return };
            let _ = this.update(cx, |this, cx| {
                // The stream may have ended while the window opened.
                let live = this.watched.contains_key(&identity)
                    || (identity == this.state.local_identity && this.preview.is_some());
                if live {
                    if let Some(old) = this.popouts.insert(identity, popout) {
                        close_window(old.handle, cx);
                    }
                } else {
                    close_window(popout.handle, cx);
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

    /// Closes the pop-out of `identity` (also one still showing "直播已结束").
    fn close_popout(&mut self, identity: &str, cx: &mut App) {
        if let Some(p) = self.popouts.remove(identity) {
            close_window(p.handle, cx);
        }
        self.close_lingering(identity, cx);
    }

    fn close_lingering(&mut self, identity: &str, cx: &mut App) {
        if let Some(p) = self.lingering.remove(identity) {
            close_window(p.handle, cx);
        }
    }

    fn close_all_popouts(&mut self, cx: &mut App) {
        for (_, p) in self.popouts.drain().chain(self.lingering.drain()) {
            close_window(p.handle, cx);
        }
    }

    /// The stream of an open pop-out ended on the streamer's side: show
    /// "直播已结束" in it for a moment, then close it. Watching the same
    /// stream again, or leaving the room, closes it right away.
    fn end_popout(&mut self, identity: &str, cx: &mut Context<Self>) {
        let Some(p) = self.popouts.remove(identity) else {
            return;
        };
        p.view.update(cx, |v, cx| v.stream_ended(cx));
        let window_id = p.handle.window_id();
        if let Some(old) = self.lingering.insert(identity.to_string(), p) {
            close_window(old.handle, cx);
        }
        let identity = identity.to_string();
        // Debug builds: `LOOPCAST_DEV_LINGER=<seconds>` (screenshots).
        let linger = dev_env("LOOPCAST_DEV_LINGER")
            .and_then(|s| s.parse().ok())
            .map_or(POPOUT_ENDED_LINGER, Duration::from_secs);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(linger).await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .lingering
                    .get(&identity)
                    .is_some_and(|p| p.handle.window_id() == window_id)
                {
                    this.close_lingering(&identity, cx);
                }
            });
        })
        .detach();
    }

    // -- events ----------------------------------------------------------------

    fn on_event(&mut self, ev: Event, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            Event::StateChanged => {
                let old = std::mem::replace(&mut self.state, self.client.state());
                if self.state.connection != Connection::Idle {
                    self.joining = false;
                }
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
                if !self.p2p {
                    self.settings.remember_room(&room);
                } else {
                    self.peer_input.update(cx, |i, cx| i.set_value("", window, cx));
                }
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
                self.joining = false;
                self.close_all_popouts(cx);
                self.watched.clear();
                self.preview = None;
                self.focus = None;
                self.sidebar_collapsed = None;
                self.sliders.clear();
                self.chat.update(cx, |c, cx| c.clear(cx));
                self.focus_join_field(window, cx);
            }
            Event::Chat(m) => self.chat.update(cx, |c, cx| c.push(m, cx)),
            Event::ChatSent { id, message } => self.chat.update(cx, |c, cx| c.sent(id, message, cx)),
            Event::ChatFailed { id, text, error } => {
                // The failed message stays in the chat with 重试 / 复制.
                let visible = self.chat.read(cx).visible;
                if !visible {
                    window.push_notification(Notification::error(format!("消息未发送：{error}")), cx);
                }
                self.chat.update(cx, |c, cx| c.send_failed(id, text, error, cx));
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
            Event::WatchEnded { identity, name, reason } => {
                // The streamer stopped (or left): say so, and let an open
                // pop-out show it for a moment instead of vanishing. Our own
                // unwatch or leave closes it.
                let note = match reason {
                    WatchEnd::StreamEnded => Some(format!("{name} 已结束直播")),
                    WatchEnd::ParticipantLeft => Some(format!("{name} 已离开房间，直播已结束")),
                    WatchEnd::Lost => Some(format!("{name} 的直播画面已中断，可重新观看")),
                    WatchEnd::Unwatched | WatchEnd::Disconnected => None,
                };
                if let Some(note) = note {
                    window.push_notification(Notification::info(note), cx);
                }
                if reason.is_remote() {
                    self.end_popout(&identity, cx);
                } else {
                    self.close_popout(&identity, cx);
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
                // Stopped by us: close the preview pop-out; otherwise let it
                // say "直播已结束" for a moment.
                if reason.is_some() {
                    self.end_popout(&local_identity, cx);
                } else {
                    self.close_popout(&local_identity, cx);
                }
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
        if self.hovered_stream.as_ref().is_some_and(|id| !self.is_stream_tile(id)) {
            self.hovered_stream = None;
        }
        if self.volume_open != self.focus {
            self.volume_open = None;
        }
        if self.focus.is_none() && window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        cx.notify();
    }

    /// Toasts for changes the user did not cause: back online. (A watched
    /// stream ending is told by `WatchEnded`, which knows why.)
    fn on_state_transition(&mut self, old: &RoomState, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(old.connection, Connection::Reconnecting { .. }) && self.state.connection == Connection::Connected {
            window.push_notification(Notification::success("已重新连接"), cx);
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
                    self.chat.update(cx, |c, cx| c.send_text(m.to_string(), cx));
                }
            }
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
        info!("main window close requested");
        self.quitting = true;
        self.client.send(Command::Leave);
        true
    }

    /// One-time explanation of close-to-tray, shown instead of hiding.
    fn show_tray_notice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Another dialog (e.g. Settings) may be open: this one goes on top.
        if self.tray_notice_open {
            return;
        }
        self.tray_notice_open = true;
        let app = cx.entity().downgrade();
        // From the client: right after `Joined` our snapshot may lag behind.
        let room = self.client.state().room.clone();
        window.defer(cx, move |window, cx| {
            window.open_alert_dialog(cx, move |alert, _, _| {
                let app = app.clone();
                let closed = app.clone();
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
                            this.tray_notice_open = false;
                            this.settings.ui.tray_notice_shown = true;
                            this.save_settings(cx);
                            if let Some(hwnd) = this.hwnd {
                                set_window_visible(hwnd, false);
                            }
                        });
                        true
                    })
                    .on_close(move |_, _, cx| {
                        let _ = closed.update(cx, |this, _| this.tray_notice_open = false);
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
        info!("quit requested");
        self.quitting = true;
        self.client.send(Command::Leave);
        cx.quit();
    }

    /// Queues the settings for writing (latest wins, see [`SettingsWriter`]).
    pub fn save_settings(&self, _cx: &mut Context<Self>) {
        self.writer.save(self.settings.clone());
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
                let value = input.read(cx).value().to_string();
                if *input != self.name_input {
                    if value.trim().starts_with("loopcast://") {
                        self.p2p = true;
                        if *input != self.peer_input {
                            self.peer_input
                                .update(cx, |i, cx| i.set_value(value.trim().to_owned(), window, cx));
                            input.update(cx, |i, cx| i.set_value("", window, cx));
                        }
                        self.focus_join_field(window, cx);
                    } else if (!self.p2p && *input != self.peer_input)
                        || (*input == self.peer_input && value.trim().starts_with("http"))
                    {
                        self.take_invite(&value, window, cx);
                    }
                    cx.notify();
                }
                if self.join_error.take().is_some() {
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    /// A pasted invite link fills both the server and the room.
    fn take_invite(&mut self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((meet, room)) = join::parse_invite(value) {
            self.p2p = false;
            self.meet_input.update(cx, |i, cx| i.set_value(meet, window, cx));
            self.room_input.update(cx, |i, cx| i.set_value(room, window, cx));
            self.room_input.update(cx, |i, cx| i.focus(window, cx));
            cx.notify();
        }
    }

    /// Puts the cursor where the user most likely types next.
    fn focus_join_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let empty = |i: &Entity<InputState>, cx: &App| i.read(cx).value().trim().is_empty();
        let target = if self.p2p && self.peer_input.read(cx).value().trim().starts_with("loopcast://") {
            &self.name_input
        } else if self.p2p && !empty(&self.name_input, cx) {
            &self.peer_input
        } else if !self.p2p && self.editing_server && empty(&self.meet_input, cx) {
            &self.meet_input
        } else if empty(&self.name_input, cx) {
            &self.name_input
        } else {
            &self.room_input
        };
        target.update(cx, |i, cx| i.focus(window, cx));
    }

    /// Connecting, as far as the UI is concerned (also right after `join`,
    /// before the client reported it).
    fn is_joining(&self) -> bool {
        self.joining || self.state.connection == Connection::Connecting
    }

    fn join(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.joining || self.state.connection != Connection::Idle {
            return;
        }
        let read = |i: &Entity<InputState>, cx: &App| i.read(cx).value().trim().to_string();
        if self.p2p {
            let name = read(&self.name_input, cx);
            if name.is_empty() {
                self.join_error = Some("请填写昵称".into());
                self.focus_join_field(window, cx);
                cx.notify();
                return;
            }
            let raw = read(&self.peer_input, cx);
            let (room, invite) = if raw.starts_with("loopcast://") {
                (String::new(), Some(loopcast_core::room::Invitation(raw)))
            } else if raw.contains("://") || raw.starts_with("loopcast:") {
                self.join_error = Some("邀请链接无效，请重新复制".into());
                cx.notify();
                return;
            } else if raw.is_empty() {
                (format!("{name}的房间"), None)
            } else {
                (raw, None)
            };
            self.join_error = None;
            self.settings.display_name = name.clone();
            self.save_settings(cx);
            self.begin_join(Command::P2p { name, room, invite }, window, cx);
            return;
        }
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
        self.begin_join(
            Command::Join(loopcast_core::room::JoinRequest {
                meet_url: meet,
                room,
                name,
            }),
            window,
            cx,
        );
    }

    fn begin_join(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        // Queue mute before Join so the publication starts in the selected state.
        self.client.send(Command::SetDeafened(false));
        self.client.send(Command::SetMuted(self.settings.ui.join_muted));
        self.client.send(command);
        self.joining = true;
        // Esc cancels while connecting (the inputs are disabled meanwhile).
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn cancel_join(&mut self, cx: &mut Context<Self>) {
        if self.is_joining() {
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
        let url = self
            .state
            .p2p_invite
            .as_ref()
            .map(|i| i.0.clone())
            .unwrap_or_else(|| invite_url(&self.settings.meet_url, &self.state.room));
        cx.write_to_clipboard(ClipboardItem::new_string(url));
        window.push_notification(Notification::success("邀请链接已复制"), cx);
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
        self.reveal_video_controls(cx);
        cx.notify();
    }

    fn unwatch(&mut self, identity: &str, cx: &mut Context<Self>) {
        self.client.send(Command::Unwatch(identity.to_string()));
        cx.notify();
    }

    fn set_focus(&mut self, focus: Option<String>, cx: &mut Context<Self>) {
        if self.focus != focus {
            self.focus = focus;
            self.volume_open = None;
            self.reveal_video_controls(cx);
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
            dialog
                .title("共享屏幕")
                .w(px(780.))
                .child(picker.clone())
                // Enter on a source (the picker handles that itself and
                // closes the dialog once the share is requested) starts it;
                // Enter anywhere else (e.g. on the dialog's ×) must not.
                .on_ok(|_, _, _| false)
                .on_close(move |_, window, cx| {
                    for image in images.update(cx, |p, _| p.take_images()) {
                        let _ = window.drop_image(image);
                    }
                })
        });
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| {
            SettingsView::new(
                self.settings.clone(),
                self.client.clone(),
                self.updates.clone(),
                window,
                cx,
            )
        });
        cx.subscribe_in(&view, window, |this, view, ev: &SettingsEvent, window, cx| {
            if let Some((kept, error)) = this.apply_settings(ev, window, cx) {
                view.update(cx, |v, cx| v.hotkeys_rejected(kept, error, cx));
            }
        })
        .detach();
        let client = self.client.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let client = client.clone();
            let closing = view.clone();
            dialog
                .title("设置")
                .w(px(640.))
                .child(view.clone())
                // Enter inside Settings never closes it (edits save as typed).
                .on_ok(|_, _, _| false)
                .on_close(move |_, _, cx| {
                    client.send(Command::SetMicTest(false));
                    // Saves a text edit still waiting for its debounce.
                    closing.update(cx, |v, cx| v.flush(cx));
                })
        });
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
        // Only what the dialog edits: its snapshot is stale for the rest
        // (recent rooms, volumes, chat visibility, … may change meanwhile).
        let old = self.settings.clone();
        take_dialog_fields(&mut self.settings, settings);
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
        if old.ui.auto_update != new.ui.auto_update
            && let Some(updates) = &self.updates
        {
            updates.enable(new.ui.auto_update);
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

    fn reveal_video_controls(&mut self, cx: &mut Context<Self>) {
        if self.video_controls_until.is_none() {
            cx.notify();
        }
        self.video_controls_until = Some(Instant::now() + Duration::from_millis(2300));
    }

    fn toggle_video_fullscreen(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.set_focus(Some(id.to_owned()), cx);
        self.reveal_video_controls(cx);
        window.focus(&self.focus_handle, cx);
        window.toggle_fullscreen();
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.focus.clone()
            && (ev.keystroke.key == "f11" || (ev.keystroke.key == "escape" && window.is_fullscreen()))
            && !self.popouts.contains_key(&id)
        {
            if !ev.is_held {
                self.toggle_video_fullscreen(&id, window, cx);
            }
            cx.stop_propagation();
            return;
        }
        if ev.keystroke.key != "escape" {
            return;
        }
        if self.is_joining() {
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
        let full = in_room && window.is_fullscreen() && self.focus.is_some();
        let body = if full {
            self.render_stage(window, cx).into_any_element()
        } else if in_room {
            self.render_room(window, cx).into_any_element()
        } else {
            self.render_join(window, cx).into_any_element()
        };
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .children((!full).then(|| self.render_title_bar(window, cx)))
            .child(div().flex_1().min_h_0().child(body))
    }
}

/// Copies the fields the Settings dialog edits from its copy `from`.
fn take_dialog_fields(to: &mut Settings, from: &Settings) {
    to.meet_url.clone_from(&from.meet_url);
    to.display_name.clone_from(&from.display_name);
    to.voice.clone_from(&from.voice);
    to.share.profile.clone_from(&from.share.profile);
    to.share.bitrate_mbps = from.share.bitrate_mbps;
    to.share.encoder.clone_from(&from.share.encoder);
    to.share.cursor = from.share.cursor;
    to.hotkeys.clone_from(&from.hotkeys);
    to.ui.close_to_tray = from.ui.close_to_tray;
    to.ui.notification_sounds = from.ui.notification_sounds;
    to.ui.auto_update = from.ui.auto_update;
}

/// Closes a pop-out window (no-op if the user already closed it).
fn close_window(handle: AnyWindowHandle, cx: &mut App) {
    let _ = handle.update(cx, |_, window, _| window.remove_window());
}

#[cfg(test)]
mod tests {
    use super::{take_dialog_fields, window_title};
    use loopcast_core::settings::Settings;

    #[test]
    fn settings_dialog_keeps_other_fields() {
        let mut app = Settings::default();
        // The dialog opened with this snapshot…
        let mut dialog = app.clone();
        // …then the app joined a room and the user opened the chat.
        app.remember_room("周末");
        app.ui.chat_open = true;
        app.ui.join_muted = true;
        app.ui.tray_notice_shown = true;
        app.volumes.insert("小明".into(), Default::default());
        app.share.audio = loopcast_core::settings::ShareAudio::None;
        // Edits in the dialog.
        dialog.display_name = "新名字".into();
        dialog.voice.noise_suppression = false;
        dialog.hotkeys.toggle_mute = Some("Ctrl+M".into());
        dialog.ui.close_to_tray = false;
        take_dialog_fields(&mut app, &dialog);
        assert_eq!(app.display_name, "新名字");
        assert!(!app.voice.noise_suppression);
        assert_eq!(app.hotkeys.toggle_mute.as_deref(), Some("Ctrl+M"));
        assert!(!app.ui.close_to_tray);
        assert_eq!(app.recent_rooms, ["周末"]);
        assert_eq!(app.last_room, "周末");
        assert!(app.ui.chat_open && app.ui.join_muted);
        assert!(app.ui.tray_notice_shown);
        assert!(app.volumes.contains_key("小明"));
        assert_eq!(app.share.audio, loopcast_core::settings::ShareAudio::None);
    }

    #[test]
    fn titles() {
        // Tests run without LOOPCAST_DEV_PROFILE in CI; tolerate it locally.
        assert!(window_title(None).starts_with("loopcast"));
        assert!(window_title(Some("")).starts_with("loopcast"));
        assert!(window_title(Some("周末")).starts_with("loopcast · 周末"));
    }
}
