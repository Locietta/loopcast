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
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a pop-out keeps showing "直播已结束" before it closes.
const POPOUT_ENDED_LINGER: Duration = Duration::from_secs(4);

use crate::shell::links::{relay_invite, relay_server};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::WindowExt;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{DialogAction, DialogFooter};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::v_flex;
use gpui_kit::*;
use log::{info, warn};
use loopcast_core::quic::{DEFAULT_RELAY_SERVER, MAX_ROOM_BYTES, format_relay_invite};
use loopcast_core::room::{ClientConfig, Command, Connection, Event, ParticipantInfo, RoomClient, RoomState, WatchEnd};
use loopcast_core::settings::{
    CloseAction, HotkeySettings, RecentRoom, Settings, SettingsWriter, ShareAudio, VolumeSettings, dev_profile,
};
use loopcast_core::share::ShareEnd;
use loopcast_core::sources::CaptureTarget;
use loopcast_core::view::{FrameMailbox, RemoteVideo};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::chat::{ChatEvent, ChatPanel};
use crate::popout::PopoutWindow;
use crate::settings_view::{SettingsEvent, SettingsTab, SettingsView};
use crate::share_picker::{PickerEvent, SharePicker};
use crate::shell::{HotkeyEvent, Hotkeys, NotificationEvent, Notifications, Tray, TrayEvent, TrayState};
use crate::video_adapter::{open_popout, video_view};
use crate::video_view::{DisplaySizeChanged, Presentation, VideoView};
use crate::win32::{enable_dark_frame, is_window_foreground, set_window_visible, window_hwnd};

fn room_invite(state: &RoomState) -> Option<String> {
    state
        .relay_server
        .as_deref()
        .map(|server| format_relay_invite(server, &state.room))
}

fn close_prompt_description(room: &str, sharing: bool) -> String {
    let live = if sharing { "，直播也会继续" } else { "" };
    let end = if sharing { "结束直播、" } else { "" };
    format!(
        "最小化到托盘后，你仍在「{room}」中，麦克风保持当前状态{live}。\n\
         直接退出会{end}离开房间并关闭 loopcast。\n\
         可在「设置 → 常规」中恢复每次询问。"
    )
}

fn stage_presentation(
    identity: &str,
    focus: Option<&str>,
    popped: bool,
    reconnecting: bool,
    window_visible: bool,
) -> Presentation {
    if popped {
        Presentation::PoppedOut
    } else if !window_visible || reconnecting || focus.is_some_and(|focused| identity != focused) {
        Presentation::Hidden
    } else {
        Presentation::Visible
    }
}

fn restore_recent(settings: &mut Settings, entry: RecentRoom, index: usize, restore_last: bool) {
    if settings.recent_relay_rooms.contains(&entry) {
        return;
    }
    if restore_last
        && settings.last_relay_room.is_empty()
        && relay_server(&settings.relay_addr).as_ref() == Some(&entry.server)
    {
        settings.last_relay_room.clone_from(&entry.room);
    }
    let rooms = &mut settings.recent_relay_rooms;
    rooms.insert(index.min(rooms.len()), entry);
    rooms.truncate(10);
}

fn picker_still_current(state: &RoomState, replacing: Option<u64>) -> bool {
    match replacing {
        Some(id) => state.live_share_id == Some(id),
        None => state.share.is_off(),
    }
}

fn chat_in_view(window_foreground: bool, chat_visible: bool, fullscreen_stage: bool) -> bool {
    window_foreground && chat_visible && !fullscreen_stage
}

fn should_notify_chat(
    enabled: bool,
    target: Option<CaptureTarget>,
    is_local: bool,
    is_new: bool,
    in_view: bool,
) -> bool {
    enabled && !matches!(target, Some(CaptureTarget::Monitor(_))) && !is_local && is_new && !in_view
}

struct Watched {
    video: RemoteVideo,
    view: Entity<VideoView>,
    /// Last value passed to `RemoteVideo::set_max_size`.
    max_size: Option<Option<(u32, u32)>>,
}

struct Preview {
    view: Entity<VideoView>,
    /// Last value passed to `RoomClient::set_preview_max_size`.
    max_size: Option<Option<(u32, u32)>>,
}

#[derive(Clone)]
struct VolumeControl {
    slider: Entity<SliderState>,
    last_audible: Rc<Cell<f32>>,
}

impl VolumeControl {
    fn set(&self, percent: f32, window: &mut Window, cx: &mut App) {
        self.slider.update(cx, |slider, cx| {
            slider.set_value(percent, window, cx);
            // Programmatic changes do not emit slider events.
            cx.emit(SliderEvent::Release(slider.value()));
        });
    }

    fn toggle_mute(&self, window: &mut Window, cx: &mut App) {
        let current = self.slider.read(cx).value().start();
        let next = if current > 0. { 0. } else { self.last_audible.get() };
        self.set(next, window, cx);
    }
}

struct VolumeSliders {
    voice: VolumeControl,
    stream: VolumeControl,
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

    relay_input: Entity<InputState>,
    room_input: Entity<InputState>,
    relay_secret: Entity<InputState>,
    name_input: Entity<InputState>,
    join_scroll: ScrollHandle,
    editing_name: bool,
    relay_before_edit: Option<SharedString>,
    join_error: Option<SharedString>,
    /// Server requested at join time, retained until Joined or Left even if Settings changes.
    pending_join: Option<String>,

    chat: Entity<ChatPanel>,
    watched: HashMap<String, Watched>,
    preview: Option<Preview>,
    share_source: Option<String>,
    share_target: Option<CaptureTarget>,
    switching_from_screen: bool,
    share_audio_target: Option<loopcast_core::audio::AudioTarget>,
    share_details: bool,
    /// Identity whose stream fills the stage.
    focus: Option<String>,
    sidebar_collapsed: Option<bool>,
    hovered_stream: Option<String>,
    over_stream_controls: Option<String>,
    video_controls_until: Option<Instant>,
    volume_open: Option<String>,
    /// Stream identities whose persistent FPS/resolution stats badge is enabled.
    stream_stats: HashSet<String>,
    photos: HashMap<String, Arc<RenderImage>>,
    sliders: HashMap<String, VolumeSliders>,
    input_level: f32,
    /// The microphone gate is open: other people hear us right now.
    transmitting: bool,
    /// Pop-out video windows by stream identity (local identity = preview).
    popouts: HashMap<String, PopoutWindow>,
    /// Reserve the stream while the native window is opening.
    opening_popouts: HashSet<EntityId>,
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
    notifications: Option<Notifications>,
    hwnd: Option<isize>,
    window_visible: bool,
    quitting: bool,
    settings_view: Option<WeakEntity<SettingsView>>,
    close_prompt_open: bool,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// Room client preferences from the saved settings.
pub fn client_config(settings: &Settings) -> ClientConfig {
    ClientConfig {
        photo: settings.photo.as_str().into(),
        avatar: settings.avatar,
        voice: settings.audio.to_config(),
        input_gain: settings.audio.input_gain,
        volumes: settings.volumes.clone(),
        cues: settings.ui.notification_sounds,
        video_gpu: settings.share.gpu.clone(),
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
        let relay_input = input(&settings.relay_addr, DEFAULT_RELAY_SERVER, window, cx);
        let room_input = input(&settings.last_relay_room, "输入房间名或粘贴邀请链接", window, cx);
        let relay_secret = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("选填"));
        let name_input = input(&settings.display_name, "朋友们看到的名字", window, cx);
        let chat = cx.new(|cx| ChatPanel::new(client.clone(), settings.ui.chat_open, window, cx));

        let mut subscriptions = Vec::new();
        for input in [&relay_input, &name_input, &room_input, &relay_secret] {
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
        let notifications = match Notifications::new() {
            Ok((notifications, rx)) => {
                tasks.push(Self::drain(rx, window, cx, Self::on_notification));
                Some(notifications)
            }
            Err(e) => {
                warn!("Windows notifications unavailable: {e:#}");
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
        subscriptions.push(cx.observe_window_visibility(window, |this, visibility, _, cx| {
            let visible = visibility.is_visible();
            if this.window_visible != visible {
                this.window_visible = visible;
                this.update_video_sizes(cx);
                if visible {
                    cx.notify();
                }
            }
        }));
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            // Losing focus can leave stale hover flags if Windows does not
            // deliver a mouse-leave event to the inline stream overlay.
            if window.is_window_active() {
                if this.chat.read(cx).unread > 0 {
                    this.chat.update(cx, |_, cx| cx.notify());
                }
            } else {
                let had_tile_hover = this.hovered_stream.take().is_some();
                let had_controls_hover = this.over_stream_controls.take().is_some();
                if this.focus.is_some() && this.volume_open.is_none() {
                    this.leave_video_controls();
                }
                if (had_tile_hover || had_controls_hover) && this.window_visible {
                    cx.notify();
                }
            }
        }));
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.should_close(window, cx))
                .unwrap_or(true)
        });
        let weak = cx.entity().downgrade();
        let main_window = window.window_handle();
        // gpui runs these synchronously inside `update_window`, possibly while
        // we are being updated (closing a pop-out ourselves): defer.
        subscriptions.push(cx.on_window_closed(move |cx, closed| {
            let weak = weak.clone();
            cx.defer(move |cx| {
                let _ = main_window.update(cx, |_, window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.lingering.retain(|_, p| p.handle.window_id() != closed);
                        let Some(id) = this
                            .popouts
                            .iter()
                            .find(|(_, p)| p.handle.window_id() == closed)
                            .map(|(id, _)| id.clone())
                        else {
                            return;
                        };
                        let popout = this.popouts.remove(&id).unwrap();
                        this.set_stream_stats(&id, popout.view.read(cx).show_stats(cx), cx);
                        if popout.view.read(cx).return_requested(cx) {
                            this.set_focus(Some(id), cx);
                            this.show_window(window, cx);
                        }
                        this.update_video_sizes(cx);
                        cx.notify();
                    });
                });
            });
        }));

        let mut this = Self {
            client,
            settings,
            writer,
            state: Arc::default(),
            focus_handle: cx.focus_handle(),
            relay_input,
            room_input,
            relay_secret,
            name_input,
            join_scroll: ScrollHandle::new(),
            editing_name: false,
            relay_before_edit: None,
            join_error: None,
            pending_join: None,
            chat,
            watched: HashMap::new(),
            preview: None,
            share_source: None,
            share_target: None,
            switching_from_screen: false,
            share_audio_target: None,
            share_details: false,
            focus: None,
            sidebar_collapsed: None,
            hovered_stream: None,
            over_stream_controls: None,
            video_controls_until: None,
            volume_open: None,
            stream_stats: HashSet::new(),
            photos: HashMap::new(),
            sliders: HashMap::new(),
            input_level: 0.0,
            transmitting: false,
            popouts: HashMap::new(),
            opening_popouts: HashSet::new(),
            lingering: HashMap::new(),
            stage_size: Rc::default(),
            invite_copied: None,
            window_title: String::new(),
            updates: None,
            tray,
            hotkeys,
            notifications,
            hwnd,
            window_visible: window.is_visible(),
            quitting: false,
            settings_view: None,
            close_prompt_open: false,
            _tasks: tasks,
            _subscriptions: subscriptions,
        };
        this.update_tray();
        this.sync_window_title(window);
        this.focus_join_field(window, cx);
        // Debug builds: `LOOPCAST_DEV_ROOM_INPUT=<text>` types into the room
        // field (e.g. an invite link), without joining.
        if let Some(text) = dev_env("LOOPCAST_DEV_ROOM_INPUT")
            && !this.take_invite(&text, window, cx)
        {
            this.room_input.update(cx, |i, cx| i.set_value(text, window, cx));
        }
        // Debug builds: `LOOPCAST_DEV_AUTOJOIN=<room>` joins right away (UI testing).
        if let Some(room) = dev_env("LOOPCAST_DEV_AUTOJOIN") {
            if !this.take_invite(&room, window, cx) {
                this.room_input.update(cx, |i, cx| i.set_value(room, window, cx));
            }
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
        rx: futures::channel::mpsc::UnboundedReceiver<crate::shell::links::Invitation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._tasks.push(Self::drain(rx, window, cx, |this, link, window, cx| {
            this.show_window(window, cx);
            if this.is_joining() || this.state.in_room() {
                window.push_notification(Notification::warning("请先离开当前房间，再打开邀请链接"), cx);
                return;
            }
            this.take_invite(&link.0, window, cx);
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

    /// Refresh the mic meter and transmit indicator while audio is active.
    fn poll_levels(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(80)).await;
                let alive = this.update(cx, |this, cx| {
                    if !this.window_visible {
                        return;
                    }
                    let controls_pinned = this.focus.is_some()
                        && (this.over_stream_controls == this.focus || this.volume_open == this.focus);
                    if !controls_pinned && this.video_controls_until.is_some_and(|t| t <= Instant::now()) {
                        this.video_controls_until = None;
                        cx.notify();
                    }
                    if !this.state.in_room() && !this.state.mic_test {
                        return;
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

    fn stage_video(mailbox: FrameMailbox, window: &mut Window, cx: &mut Context<Self>) -> Entity<VideoView> {
        let view = video_view(mailbox, window, cx);
        cx.subscribe(&view, |this, _, _: &DisplaySizeChanged, cx| this.update_video_sizes(cx))
            .detach();
        view
    }

    fn stage_view(&self, identity: &str) -> Option<&Entity<VideoView>> {
        if identity == self.state.local_identity {
            self.preview.as_ref().map(|p| &p.view)
        } else {
            self.watched.get(identity).map(|w| &w.view)
        }
    }

    fn update_video_sizes(&mut self, cx: &mut App) {
        let reconnecting = self.stage_reconnecting();
        let window_visible = self.window_visible;
        let mut sync = |identity: &str, view: &Entity<VideoView>| {
            let popped = self.popouts.contains_key(identity) || self.opening_popouts.contains(&view.entity_id());
            let focus = self.focus.as_deref();
            let mode = stage_presentation(identity, focus, popped, reconnecting, window_visible);
            view.update(cx, |v, cx| v.set_presentation(mode, cx));
            if popped || focus == Some(identity) {
                None
            } else {
                view.read(cx).display_size()
            }
        };
        for (identity, w) in &mut self.watched {
            let want = sync(identity, &w.view);
            if w.max_size != Some(want) {
                w.video.set_max_size(want);
                w.max_size = Some(want);
            }
        }
        if let Some(preview) = &mut self.preview {
            let want = sync(&self.state.local_identity, &preview.view);
            if preview.max_size != Some(want) {
                self.client.set_preview_max_size(want);
                preview.max_size = Some(want);
            }
        }
    }

    fn pop_out_stream(&mut self, identity: &str, cx: &mut Context<Self>) {
        if let Some(p) = self.popouts.get(identity) {
            let _ = p.handle.update(cx, |_, window, _| window.activate_window());
            return;
        }
        let (Some(p), Some(view)) = (self.state.participant(identity), self.stage_view(identity)) else {
            return;
        };
        let local = p.is_local;
        let title = if local {
            "我的直播预览".to_string()
        } else {
            format!("{} 的直播", p.name)
        };
        let mailbox = view.read(cx).mailbox().clone();
        let view_id = view.entity_id();
        if !self.opening_popouts.insert(view_id) {
            return;
        }
        self.close_lingering(identity, cx);
        self.update_video_sizes(cx);
        let initial_stats = self.stream_stats.contains(identity);
        let task = open_popout(title, mailbox, local, initial_stats, cx);
        let identity = identity.to_owned();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.opening_popouts.remove(&view_id);
                match result {
                    Ok(popout)
                        if this
                            .stage_view(&identity)
                            .is_some_and(|view| view.entity_id() == view_id) =>
                    {
                        this.popouts.insert(identity, popout);
                    }
                    Ok(stale) => close_window(stale.handle, cx),
                    Err(error) => warn!("opening video window: {error:#}"),
                }
                this.update_video_sizes(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Closes the pop-out of `identity` (also one still showing "直播已结束").
    fn close_popout(&mut self, identity: &str, cx: &mut App) {
        if let Some(p) = self.popouts.remove(identity) {
            let stats = p.view.read(cx).show_stats(cx);
            self.set_stream_stats(identity, stats, cx);
            close_window(p.handle, cx);
            self.update_video_sizes(cx);
        }
        self.close_lingering(identity, cx);
    }

    fn set_stream_stats(&mut self, identity: &str, enabled: bool, cx: &mut App) {
        if enabled {
            self.stream_stats.insert(identity.to_owned());
        } else {
            self.stream_stats.remove(identity);
        }
        // Remote streams display their live resolution & FPS directly in VideoView.
        // Local streams render encoded ShareStats in stage.rs so grid preview
        // downscaling never replaces the real stream resolution.
        if identity != self.state.local_identity
            && let Some(w) = self.watched.get(identity)
        {
            w.view.update(cx, |v, cx| v.set_show_stats(enabled, cx));
        }
    }

    fn toggle_stream_stats(&mut self, identity: &str, cx: &mut Context<Self>) {
        let next = !self.stream_stats.contains(identity);
        self.set_stream_stats(identity, next, cx);
        cx.notify();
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
        let previous_focus = self.focus.clone();
        let sync_video = matches!(
            ev,
            Event::WatchStarted { .. }
                | Event::WatchEnded { .. }
                | Event::ShareStarted { .. }
                | Event::ShareStopped { .. }
        );
        match ev {
            Event::StateChanged => {
                let old = std::mem::replace(&mut self.state, self.client.state());
                self.photos.retain(|id, image| {
                    let keep = old
                        .participant(id)
                        .zip(self.state.participant(id))
                        .is_some_and(|(a, b)| Arc::ptr_eq(&a.photo, &b.photo));
                    if !keep {
                        let _ = window.drop_image(image.clone());
                    }
                    keep
                });
                for p in &self.state.participants {
                    if !p.photo.is_empty()
                        && !self.photos.contains_key(&p.identity)
                        && let Some(img) = crate::settings_view::photo_image(&p.photo)
                    {
                        self.photos.insert(p.identity.clone(), img);
                    }
                }
                self.on_state_transition(&old, window, cx);
                let was_focused = self.focus.is_some();
                self.prune();
                if was_focused != self.focus.is_some() || old.connection != self.state.connection {
                    self.update_video_sizes(cx);
                }
                self.update_tray();
                self.dev_autowatch();
                self.sync_window_title(window);
                let online = self.state.connection == Connection::Connected;
                self.chat.update(cx, |c, cx| c.set_online(online, cx));
            }
            Event::Joined { room } => {
                if !self.state.room.is_empty() && self.state.room != room {
                    self.chat.update(cx, |c, cx| c.clear(window, cx));
                    self.clear_chat_notifications();
                }
                info!("joined room");
                self.relay_secret.update(cx, |i, cx| i.set_value("", window, cx));
                self.join_error = None;
                if let Some(server) = self.pending_join.take() {
                    self.settings.remember_relay_room(&server, &room);
                }
                self.save_settings(cx);
                self.dev_after_join(window, cx);
            }
            Event::Left { error } => {
                let pending = self.pending_join.take().is_some();
                let error_is_password = pending && error.as_deref() == Some("房间密钥不匹配");
                let retry = pending && error.as_deref().is_some_and(|e| !join::join_rejected(e));
                if !retry {
                    self.relay_secret.update(cx, |i, cx| i.set_value("", window, cx));
                }
                self.join_error = error.map(|e| join::disconnect_message(pending, e));
                self.close_all_popouts(cx);
                self.input_level = 0.;
                self.transmitting = false;
                self.watched.clear();
                self.preview = None;
                self.share_source = None;
                self.share_target = None;
                self.switching_from_screen = false;
                self.share_audio_target = None;
                self.share_details = false;
                self.client.set_preview_max_size(None);
                self.focus = None;
                self.hovered_stream = None;
                self.over_stream_controls = None;
                self.video_controls_until = None;
                self.volume_open = None;
                self.stream_stats.clear();
                self.sidebar_collapsed = None;
                self.sliders.clear();
                self.chat.update(cx, |c, cx| c.clear(window, cx));
                self.clear_chat_notifications();
                if error_is_password {
                    self.relay_secret.update(cx, |i, cx| i.focus(window, cx));
                } else {
                    self.focus_join_field(window, cx);
                }
            }
            Event::Chat(m) => {
                let (is_local, sender, text) = (m.is_local, m.name.clone(), m.text.clone());
                let window_foreground = self.window_visible
                    && self
                        .hwnd
                        .map_or_else(|| window.is_window_active(), is_window_foreground);
                let chat_visible = self.chat.read(cx).visible;
                let fullscreen_stage = window.is_fullscreen() && self.focus.is_some();
                let in_view = chat_in_view(window_foreground, chat_visible, fullscreen_stage);
                let reading = in_view && !window.has_active_dialog(cx);
                let is_new = self.chat.update(cx, |c, cx| c.push(m, reading, cx));
                if should_notify_chat(
                    self.settings.ui.chat_notifications && !self.switching_from_screen,
                    self.share_target,
                    is_local,
                    is_new,
                    in_view,
                ) && let Some(notifications) = &self.notifications
                {
                    let silent = !self.settings.ui.notification_sounds || self.state.deafened;
                    notifications.show_chat(sender, text, self.state.room.clone(), silent);
                }
            }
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
                let view = Self::stage_video(video.mailbox(), window, cx);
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
                self.stream_stats.remove(&identity);
                if self.hovered_stream.as_deref() == Some(identity.as_str()) {
                    self.hovered_stream = None;
                }
                if self.over_stream_controls.as_deref() == Some(identity.as_str()) {
                    self.over_stream_controls = None;
                }
                if self.volume_open.as_deref() == Some(identity.as_str()) {
                    self.volume_open = None;
                }
                if self.focus.as_deref() == Some(identity.as_str()) {
                    self.focus = None;
                }
            }
            Event::ShareStarted { preview, .. } => {
                self.switching_from_screen = false;
                let view = Self::stage_video(preview, window, cx);
                self.preview = Some(Preview { view, max_size: None });
            }
            Event::ShareStopped { reason } => {
                let was_live = self.clear_local_preview(reason.is_some(), cx);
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
            Event::ShareStats(_) => return,
            Event::Error(e) => window.push_notification(Notification::error(e), cx),
            Event::Notice(e) => window.push_notification(Notification::warning(e), cx),
        }
        if previous_focus != self.focus || sync_video {
            self.sync_audio_focus();
        }
        if sync_video {
            self.update_video_sizes(cx);
        }
        if self.hovered_stream.as_ref().is_some_and(|id| !self.is_stream_tile(id)) {
            self.hovered_stream = None;
        }
        if self
            .over_stream_controls
            .as_ref()
            .is_some_and(|id| !self.is_stream_tile(id))
        {
            self.over_stream_controls = None;
        }
        if self.volume_open.as_ref().is_some_and(|id| !self.is_stream_tile(id)) {
            self.volume_open = None;
        }
        if self.focus.is_none() && window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        if self.window_visible {
            cx.notify();
        }
    }

    /// Toasts for changes the user did not cause: back online. (A watched
    /// stream ending is told by `WatchEnded`, which knows why.)
    fn on_state_transition(&mut self, old: &RoomState, window: &mut Window, cx: &mut Context<Self>) {
        // A disconnect can reject StartShare before the client emits ShareStopped.
        if self.state.connection != Connection::Connected && self.state.share.is_off() {
            self.share_target = None;
            self.switching_from_screen = false;
        }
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
                true,
                loopcast_core::settings::ShareAudio::None,
                self.settings.share.gpu.clone(),
            );
            self.client.send(Command::StartShare(options));
        }
        match dev_env("LOOPCAST_DEV_DIALOG").as_deref() {
            Some("tray") => self.show_close_prompt(window, cx),
            Some("leave") => self.confirm_leave(false, window, cx),
            _ => {}
        }
    }

    /// Drops per-participant UI state for people who left.
    fn prune(&mut self) {
        let present: std::collections::HashSet<&str> =
            self.state.participants.iter().map(|p| p.identity.as_str()).collect();
        self.sliders.retain(|id, _| present.contains(id.as_str()));
        let state = &self.state;
        self.stream_stats.retain(|id| {
            state
                .participant(id)
                .is_some_and(|p| if p.is_local { !state.share.is_off() } else { p.streaming })
        });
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
            TrayEvent::StopShare => self.client.send(Command::StopShare),
            TrayEvent::Leave | TrayEvent::Quit if !self.client.state().share.is_off() => {
                self.show_window(window, cx);
                self.confirm_leave(ev == TrayEvent::Quit, window, cx);
            }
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

    fn on_notification(&mut self, ev: NotificationEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            NotificationEvent::OpenChat => {
                self.show_window(window, cx);
                if self.state.in_room() {
                    if window.is_fullscreen() {
                        window.toggle_fullscreen();
                    }
                    self.set_chat_open(true, window, cx);
                    self.chat.update(cx, |c, cx| c.jump_to_latest(cx));
                }
            }
        }
    }

    fn clear_chat_notifications(&self) {
        if let Some(notifications) = &self.notifications {
            notifications.clear_chat();
        }
    }

    fn update_tray(&mut self) {
        let s = &self.state;
        let tray_state = TrayState {
            in_room: s.in_room(),
            room: s.room.clone(),
            muted: s.mic_muted,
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
            && self.settings.ui.close_action != CloseAction::Quit
            && self.tray.is_some()
            && let Some(hwnd) = self.hwnd
        {
            if self.settings.ui.close_action == CloseAction::Tray {
                self.hide_to_tray(hwnd, cx);
            } else {
                self.show_close_prompt(window, cx);
            }
            return false;
        }
        if !self.quitting && self.settings.ui.confirm_live_exit && !self.client.state().share.is_off() {
            if !self.close_prompt_open {
                self.close_prompt_open = true;
                let app = cx.entity().downgrade();
                window.defer(cx, move |window, cx| {
                    let _ = app.update(cx, |this, cx| this.confirm_leave(true, window, cx));
                });
            }
            return false;
        }
        info!("main window close requested");
        self.quitting = true;
        self.clear_chat_notifications();
        self.notifications = None;
        self.tray = None;
        self.close_all_popouts(cx);
        self.client.send(Command::Leave);
        true
    }

    fn hide_to_tray(&mut self, hwnd: isize, cx: &mut Context<Self>) {
        self.client.send(Command::SetMicTest(false));
        self.window_visible = false;
        self.update_video_sizes(cx);
        set_window_visible(hwnd, false);
    }

    fn remember_close_action(&mut self, action: CloseAction, cx: &mut Context<Self>) {
        self.settings.ui.close_action = action;
        // A settings dialog underneath this prompt may still emit its snapshot.
        if let Some(view) = &self.settings_view {
            let _ = view.update(cx, |view, cx| view.sync_close_action(action, cx));
        }
        self.save_settings(cx);
    }

    fn show_close_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Another dialog (e.g. Settings) may be open: this one goes on top.
        if self.close_prompt_open {
            return;
        }
        self.close_prompt_open = true;
        let app = cx.entity().downgrade();
        // From the client: right after `Joined` our snapshot may lag behind.
        let state = self.client.state();
        let remember = Rc::new(Cell::new(false));
        let description = close_prompt_description(&state.room, !state.share.is_off());
        window.defer(cx, move |window, cx| {
            window.open_alert_dialog(cx, move |alert, _, _| {
                let app = app.clone();
                let closed = app.clone();
                let quit = app.clone();
                let checked = remember.clone();
                let remember_quit = remember.clone();
                let remember_tray = remember.clone();
                alert
                    .title("关闭 loopcast 窗口？")
                    .description(description.clone())
                    .width(px(440.))
                    .close_button(true)
                    .child(
                        Checkbox::new("remember-close")
                            .label("不再询问")
                            .checked(remember.get())
                            .on_click(move |value, window, _| {
                                checked.set(*value);
                                window.refresh();
                            }),
                    )
                    // Escape and × must dismiss without saving either choice.
                    .footer(
                        DialogFooter::new()
                            .child(Button::new("quit").label("直接退出").on_click(move |_, _, cx| {
                                let _ = quit.update(cx, |this, cx| {
                                    if remember_quit.get() {
                                        this.remember_close_action(CloseAction::Quit, cx);
                                    }
                                    this.quit(cx);
                                });
                            }))
                            .child(
                                div().flex_none().child(
                                    DialogAction::new().child(Button::new("tray").primary().label("最小化到托盘")),
                                ),
                            ),
                    )
                    .on_ok(move |_, _, cx| {
                        let _ = app.update(cx, |this, cx| {
                            if let Some(hwnd) = this.hwnd {
                                if remember_tray.get() {
                                    this.remember_close_action(CloseAction::Tray, cx);
                                }
                                this.hide_to_tray(hwnd, cx);
                            }
                        });
                        true
                    })
                    .on_close(move |_, _, cx| {
                        let _ = closed.update(cx, |this, _| this.close_prompt_open = false);
                    })
            });
        });
    }

    fn show_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(hwnd) = self.hwnd {
            set_window_visible(hwnd, true);
        }
        if !self.window_visible {
            self.window_visible = true;
            self.update_video_sizes(cx);
            cx.notify();
        }
        // gpui defers this to its executor (and handles the foreground lock).
        window.activate_window();
        if self.chat.read(cx).visible && !(window.is_fullscreen() && self.focus.is_some()) {
            self.clear_chat_notifications();
        }
    }

    fn quit(&mut self, cx: &mut Context<Self>) {
        info!("quit requested");
        self.quitting = true;
        self.clear_chat_notifications();
        self.notifications = None;
        self.tray = None;
        self.client.send(Command::Leave);
        // Destroy every GPUI window before exiting the event loop so
        // gpui-fast's popup host releases its pooled Win32 popup HWNDs while
        // thread-local storage is still alive (avoids a WM_NCDESTROY panic
        // during ExitProcess / LdrShutdownProcess).
        cx.defer(|cx| {
            for handle in cx.windows() {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
            cx.quit();
        });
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
            InputEvent::PressEnter { .. } if *input == self.relay_input => self.finish_server_edit(window, cx),
            InputEvent::PressEnter { .. } if *input == self.name_input => self.finish_name_edit(window, cx),
            InputEvent::PressEnter { .. } => self.join(window, cx),
            InputEvent::Change => {
                self.join_error = None;
                if *input == self.room_input {
                    let value = input.read(cx).value();
                    if !self.take_invite(value.trim(), window, cx) && !self.relay_secret.read(cx).value().is_empty() {
                        self.relay_secret.update(cx, |i, cx| i.set_value("", window, cx));
                    }
                } else if *input == self.relay_input {
                    self.relay_before_edit
                        .get_or_insert_with(|| self.settings.relay_addr.clone().into());
                    self.relay_secret.update(cx, |i, cx| i.set_value("", window, cx));
                }
                cx.notify();
            }
            _ => {}
        }
    }

    fn take_invite(&mut self, value: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((server, room)) = relay_invite(value.trim()) else {
            return false;
        };
        self.relay_input.update(cx, |i, cx| i.set_value(server, window, cx));
        self.room_input.update(cx, |i, cx| i.set_value(room, window, cx));
        self.relay_before_edit = None;
        self.relay_secret.update(cx, |i, cx| i.set_value("", window, cx));
        self.join_error = None;
        self.focus_join_field(window, cx);
        cx.notify();
        true
    }

    fn focus_join_field(&self, window: &mut Window, cx: &mut Context<Self>) {
        let field = if self.name_input.read(cx).value().trim().is_empty() {
            &self.name_input
        } else if relay_server(&self.relay_input.read(cx).value()).is_none() {
            &self.relay_input
        } else {
            &self.room_input
        };
        field.update(cx, |i, cx| i.focus(window, cx));
    }

    fn is_joining(&self) -> bool {
        self.pending_join.is_some() || self.state.connection == Connection::Connecting
    }

    fn join(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_joining() || self.state.connection != Connection::Idle {
            return;
        }
        let name = self.name_input.read(cx).value().trim().to_owned();
        let room = self.room_input.read(cx).value().trim().to_owned();
        let server = relay_server(&self.relay_input.read(cx).value());
        let error = if let Some(error) = crate::settings_view::name_error(&name) {
            self.editing_name = true;
            Some((error, &self.name_input))
        } else if server.is_none() {
            Some(("请输入有效的服务器地址", &self.relay_input))
        } else if room.is_empty() {
            Some(("请填写房间名", &self.room_input))
        } else if room.contains("://") || room.starts_with("loopcast:") {
            Some(("邀请链接无效，请重新复制", &self.room_input))
        } else if room.len() > MAX_ROOM_BYTES {
            Some(("房间名过长，请缩短", &self.room_input))
        } else {
            None
        };
        if let Some((message, field)) = error {
            field.update(cx, |i, cx| i.focus(window, cx));
            self.join_error = Some(message.into());
            cx.notify();
            return;
        }
        self.settings.display_name.clone_from(&name);
        self.editing_name = false;
        self.relay_before_edit = None;
        let server = server.expect("validated relay server");
        self.pending_join = Some(server.clone());
        join::set_server(&mut self.settings, &server);
        let command = Command::Join {
            server,
            cert_sha256: self.settings.relay_cert_sha256.clone(),
            room,
            secret: self.relay_secret.read(cx).value().to_string(),
            name,
        };
        // Keep the masked input available for a same-destination network retry.
        self.join_error = None;
        self.save_settings(cx);
        // Queue mute before Join so the publication starts in the selected state.
        self.client.send(Command::SetDeafened(false));
        self.client.send(Command::SetMuted(self.settings.ui.join_muted));
        self.client.send(command);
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

    fn join_recent(&mut self, entry: &RecentRoom, double_click: bool, window: &mut Window, cx: &mut Context<Self>) {
        let same_server = relay_server(&self.relay_input.read(cx).value()).as_deref() == Some(&entry.server);
        if !same_server || self.room_input.read(cx).value().as_ref() != entry.room {
            self.relay_secret.update(cx, |i, cx| i.set_value("", window, cx));
            self.room_input
                .update(cx, |i, cx| i.set_value(entry.room.clone(), window, cx));
        }
        self.relay_input
            .update(cx, |i, cx| i.set_value(entry.server.clone(), window, cx));
        self.relay_before_edit = None;
        self.join_error = None;
        if double_click {
            self.join(window, cx);
        } else {
            self.relay_secret.update(cx, |i, cx| i.focus(window, cx));
        }
        cx.notify();
    }

    fn forget_recent(&mut self, entry: &RecentRoom, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.settings.recent_relay_rooms.iter().position(|r| r == entry) else {
            return;
        };
        let last = self.settings.last_relay_room.clone();
        self.settings.forget_relay_room(entry);
        let restore_last = last != self.settings.last_relay_room;
        let entry = entry.clone();
        let app = cx.entity().downgrade();
        window.push_notification(
            Notification::info(format!("已移除「{}」 · 点击撤销", entry.room)).on_click(move |_, _, cx| {
                let _ = app.update(cx, |this, cx| {
                    restore_recent(&mut this.settings, entry.clone(), index, restore_last);
                    this.save_settings(cx);
                    cx.notify();
                });
            }),
            cx,
        );
        self.save_settings(cx);
        cx.notify();
    }

    // -- room actions -------------------------------------------------------------

    fn copy_invite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(url) = room_invite(&self.state) else {
            window.push_notification(Notification::warning("邀请链接暂不可用"), cx);
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(url));
        window.push_notification(
            Notification::success(match self.state.protected {
                Some(true) => "邀请链接已复制，请另行发送房间密码",
                Some(false) => "邀请链接已复制，当前房间无密码",
                None => "邀请链接已复制，如有密码请另行发送",
            }),
            cx,
        );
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
        if open {
            self.clear_chat_notifications();
        }
        self.save_settings(cx);
        cx.notify();
    }

    fn watch(&mut self, identity: &str, cx: &mut Context<Self>) {
        self.client.send(Command::Watch(identity.to_string()));
        self.set_focus(Some(identity.to_string()), cx);
        cx.notify();
    }

    fn unwatch(&mut self, identity: &str, cx: &mut Context<Self>) {
        self.client.send(Command::Unwatch(identity.to_string()));
        cx.notify();
    }

    fn audio_focus(&self) -> Option<&str> {
        self.focus
            .as_deref()
            .filter(|id| self.settings.ui.focus_audio && self.watched.contains_key(*id))
    }

    fn sync_audio_focus(&self) {
        self.client
            .send(Command::FocusAudio(self.audio_focus().map(str::to_owned)));
    }

    fn select_stream(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.watched.contains_key(id) {
            self.close_popout(id, cx);
            self.set_focus(Some(id.to_owned()), cx);
        } else {
            self.watch(id, cx);
        }
    }

    fn set_focus(&mut self, focus: Option<String>, cx: &mut Context<Self>) {
        if self.focus != focus {
            self.focus = focus;
            self.sync_audio_focus();
            self.over_stream_controls = None;
            self.volume_open = None;
            self.update_video_sizes(cx);
            if self.focus.is_some() {
                self.reveal_video_controls(cx);
            } else {
                self.video_controls_until = None;
            }
            cx.notify();
        }
    }

    /// Leaving ends a share: ask first while sharing.
    fn request_leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.share.is_off() {
            self.client.send(Command::Leave);
        } else {
            self.confirm_leave(false, window, cx);
        }
    }

    fn confirm_leave(&mut self, quit: bool, window: &mut Window, cx: &mut Context<Self>) {
        let app = cx.entity().downgrade();
        let (title, description, action) = if quit {
            ("退出 loopcast？", "退出会结束直播并离开房间。", "退出 loopcast")
        } else {
            ("离开房间？", "你正在直播，离开房间会同时结束直播。", "离开")
        };
        window.open_alert_dialog(cx, move |alert, _, _| {
            let app = app.clone();
            let closed = app.clone();
            alert
                .on_close(move |_, _, cx| {
                    if quit {
                        let _ = closed.update(cx, |this, _| this.close_prompt_open = false);
                    }
                })
                .title(title)
                .description(description)
                .width(px(400.))
                .show_cancel(true)
                .ok_text(action)
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("取消")
                .on_ok(move |_, _, cx| {
                    let _ = app.update(cx, |this, cx| {
                        if quit {
                            this.quit(cx);
                        } else {
                            this.client.send(Command::Leave);
                        }
                    });
                    true
                })
        });
    }

    fn clear_local_preview(&mut self, ended: bool, cx: &mut Context<Self>) -> bool {
        self.share_source = None;
        self.share_target = None;
        self.switching_from_screen = false;
        self.share_audio_target = None;
        self.share_details = false;
        // No preview yet: the share never went live.
        let was_live = self.preview.take().is_some();
        self.client.set_preview_max_size(None);
        let local_identity = self.state.local_identity.clone();
        // Stopped by us: close the preview pop-out; otherwise let it
        // say "直播已结束" for a moment.
        if ended {
            self.end_popout(&local_identity, cx);
        } else {
            self.close_popout(&local_identity, cx);
        }
        // Remove after `close_popout` so closing a pop-out that had
        // stats enabled cannot re-insert `local_identity` for the next share.
        self.stream_stats.remove(&local_identity);
        if self.hovered_stream.as_deref() == Some(local_identity.as_str()) {
            self.hovered_stream = None;
        }
        if self.over_stream_controls.as_deref() == Some(local_identity.as_str()) {
            self.over_stream_controls = None;
        }
        if self.focus.as_deref() == Some(local_identity.as_str()) {
            self.focus = None;
        }
        was_live
    }

    fn open_share_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let replacing = self.state.live_share_id;
        let share = self.settings.share.clone();
        let pause = self
            .state
            .share_pause
            .clone()
            .filter(|_| matches!(self.share_target, Some(CaptureTarget::Monitor(_))));
        let paused = pause.is_some();
        let picker = cx.new(|cx| {
            if let Some(flag) = pause {
                flag.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                cx.on_release_in(window, move |_, window, _| {
                    // Resume only after the dialog has left the rendered window.
                    window.on_next_frame(move |w, _| {
                        w.refresh();
                        w.on_next_frame(move |_, _| {
                            flag.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                        })
                    });
                })
                .detach();
            }
            SharePicker::new(share, replacing.is_some(), window, cx)
        });
        cx.subscribe_in(&picker, window, move |this, _, ev: &PickerEvent, window, cx| match ev {
            PickerEvent::Start {
                options,
                preset,
                audio,
                source_title,
            } => {
                let current = this.client.state();
                if !picker_still_current(&current, replacing) {
                    window.close_dialog(cx);
                    window.push_notification(Notification::warning("直播状态已变化，请重新选择共享内容"), cx);
                    return;
                }
                if current.connection != Connection::Connected {
                    window.close_dialog(cx);
                    window.push_notification(Notification::warning("连接恢复后请重新选择共享内容"), cx);
                    return;
                }
                this.settings.share.preset = preset.clone();
                match options.video.target {
                    CaptureTarget::Window(_) => this.settings.share.audio = *audio,
                    CaptureTarget::Monitor(_) => this.settings.share.screen_audio = *audio == ShareAudio::System,
                }
                this.save_settings(cx);
                let command = if let Some(share_id) = replacing {
                    let screen = matches!(this.share_target, Some(CaptureTarget::Monitor(_)));
                    this.clear_local_preview(false, cx);
                    this.switching_from_screen = screen;
                    Command::SwitchShare {
                        share_id,
                        options: options.clone(),
                    }
                } else {
                    Command::StartShare(options.clone())
                };
                this.share_target = Some(options.video.target);
                if matches!(options.video.target, CaptureTarget::Monitor(_)) {
                    this.clear_chat_notifications();
                }
                this.share_source = Some(source_title.clone());
                this.share_audio_target = options.audio;
                this.client.send(command);
                window.close_dialog(cx);
            }
        })
        .detach();
        window.open_dialog(cx, move |dialog, _, _| {
            let images = picker.clone();
            dialog
                .title(if paused {
                    "画面和设备声音已暂停 · 取消恢复，切换后需重新观看"
                } else if replacing.is_some() {
                    "切换共享内容 · 确认后观众需重新观看"
                } else {
                    "共享屏幕"
                })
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
        self.open_settings_tab(SettingsTab::Voice, window, cx);
    }

    fn open_settings_tab(&mut self, tab: SettingsTab, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| {
            SettingsView::new(
                self.settings.clone(),
                self.client.clone(),
                self.updates.clone(),
                window,
                cx,
            )
        });
        self.settings_view = Some(view.downgrade());
        view.update(cx, |v, cx| v.select_tab(tab, cx));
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
                // Enter inside Settings never closes it (text fields handle Enter).
                .on_ok(|_, _, _| false)
                .on_close(move |_, window, cx| {
                    client.send(Command::SetMicTest(false));
                    closing.update(cx, |v, cx| v.finish_edits(window, cx));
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
        if old.audio != new.audio {
            if old.audio.input_gain != new.audio.input_gain {
                self.client.send(Command::SetInputGain(new.audio.input_gain));
            }
            let (a, b) = (old.audio.to_config(), new.audio.to_config());
            if a != b {
                self.client.send(Command::ApplyAudio(b));
            }
        }
        if old.share.gpu != new.share.gpu {
            self.client.send(Command::ApplyVideoGpu(new.share.gpu.clone()));
        }
        if old.ui.auto_update != new.ui.auto_update
            && let Some(updates) = &self.updates
        {
            updates.enable(new.ui.auto_update);
        }
        if old.ui.notification_sounds != new.ui.notification_sounds {
            self.client.send(Command::SetCues(new.ui.notification_sounds));
        }
        if old.ui.chat_notifications && !new.ui.chat_notifications {
            self.clear_chat_notifications();
        }
        if old.relay_addr != new.relay_addr {
            self.relay_before_edit = None;
            self.join_error = None;
            self.relay_input
                .update(cx, |i, cx| i.set_value(new.relay_addr.clone(), window, cx));
            self.relay_secret.update(cx, |i, cx| i.set_value("", window, cx));
        }
        if old.display_name != new.display_name || old.avatar != new.avatar || old.photo != new.photo {
            self.client.send(Command::SetProfile {
                name: new.display_name.clone(),
                photo: new.photo.as_str().into(),
                avatar: new.avatar,
            });
        }
        if old.display_name != new.display_name {
            self.editing_name = false;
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
        let vol = p.volume;
        let mk = |v: f32, cx: &mut Context<Self>| VolumeControl {
            last_audible: Rc::new(Cell::new(if v > 0. { v * 100. } else { 100. })),
            slider: cx.new(|_| {
                SliderState::new()
                    .min(0.0)
                    .max(200.0)
                    .step(5.0)
                    .default_value(v * 100.0)
            }),
        };
        let voice = mk(vol.voice, cx);
        let stream = mk(vol.stream, cx);
        let sub = |control: &VolumeControl, cx: &mut Context<Self>| {
            let identity = p.identity.clone();
            let last_audible = control.last_audible.clone();
            cx.subscribe(&control.slider, move |this, _, ev: &SliderEvent, cx| {
                let (value, persist) = match ev {
                    SliderEvent::Change(v) => (v.start(), false),
                    SliderEvent::Release(v) => (v.start(), true),
                };
                if persist && value > 0. {
                    last_audible.set(value);
                }
                let Some(member) = this.state.participant(&identity) else {
                    return;
                };
                let Some(sliders) = this.sliders.get(&identity) else {
                    return;
                };
                let volume = VolumeSettings {
                    voice: sliders.voice.slider.read(cx).value().start() / 100.,
                    stream: sliders.stream.slider.read(cx).value().start() / 100.,
                };
                if !member.duplicate_name {
                    this.settings.volumes.insert(member.name.clone(), volume);
                    if persist {
                        this.save_settings(cx);
                    }
                }
                this.client.send(Command::SetVolume {
                    identity: identity.clone(),
                    volume,
                });
                cx.notify();
            })
        };
        let subs = [sub(&voice, cx), sub(&stream, cx)];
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
        self.video_controls_until = Some(Instant::now() + Duration::from_millis(2500));
    }

    fn leave_video_controls(&mut self) {
        if self.video_controls_until.is_some() {
            self.video_controls_until = Some(Instant::now() + Duration::from_millis(150));
        }
    }

    fn toggle_video_fullscreen(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.set_focus(Some(id.to_owned()), cx);
        self.reveal_video_controls(cx);
        window.focus(&self.focus_handle, cx);
        window.toggle_fullscreen();
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.focus.clone()
            && ev.keystroke.modifiers == Modifiers::default()
            && !self.popouts.contains_key(&id)
        {
            let toggle = match ev.keystroke.key.as_str() {
                "f11" => true,
                "f" => self.focus_handle.is_focused(window),
                "escape" => window.is_fullscreen(),
                _ => false,
            };
            if toggle {
                if !ev.is_held {
                    self.toggle_video_fullscreen(&id, window, cx);
                }
                cx.stop_propagation();
                return;
            }
        }
        if ev.keystroke.key != "escape" {
            return;
        }
        if self.is_joining() {
            self.cancel_join(cx);
            cx.stop_propagation();
        } else if self.state.connection == Connection::Idle && self.cancel_join_edit(window, cx) {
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
    if to.relay_addr != from.relay_addr {
        join::set_server(to, &from.relay_addr);
    }
    to.photo.clone_from(&from.photo);
    to.avatar = from.avatar;
    to.display_name.clone_from(&from.display_name);
    to.audio.clone_from(&from.audio);
    to.share.clone_from(&from.share);
    to.hotkeys.clone_from(&from.hotkeys);
    to.ui.close_action = from.ui.close_action;
    to.ui.confirm_live_exit = from.ui.confirm_live_exit;
    to.ui.notification_sounds = from.ui.notification_sounds;
    to.ui.chat_notifications = from.ui.chat_notifications;
    to.ui.auto_update = from.ui.auto_update;
}

/// Closes a pop-out window (no-op if the user already closed it).
fn close_window(handle: AnyWindowHandle, cx: &mut App) {
    let _ = handle.update(cx, |_, window, _| window.remove_window());
}

#[cfg(test)]
mod tests {
    use super::take_dialog_fields;
    use loopcast_core::settings::Settings;

    #[test]
    fn close_prompt_explains_what_happens_to_a_live_share() {
        let live = super::close_prompt_description("测试房间", true);
        assert!(live.contains("直播也会继续"));
        assert!(live.contains("直接退出会结束直播"));
        let voice = super::close_prompt_description("测试房间", false);
        assert!(!voice.contains("直播"));
        assert!(voice.contains("直接退出会离开房间并关闭 loopcast"));
    }

    #[test]
    fn settings_dialog_keeps_other_fields() {
        let mut app = Settings::default();
        // The dialog opened with this snapshot…
        let mut dialog = app.clone();
        // …then the app joined a room and the user opened the chat.
        app.ui.chat_open = true;
        app.ui.join_muted = true;
        app.volumes.insert("小明".into(), Default::default());
        app.remember_relay_room(super::DEFAULT_RELAY_SERVER, "游戏");
        // Edits in the dialog.
        dialog.share.audio = loopcast_core::settings::ShareAudio::None;
        dialog.share.gpu = Some("NVIDIA GeForce RTX 4070 Laptop GPU".into());
        dialog.display_name = "新名字".into();
        dialog.audio.noise_suppression = false;
        dialog.hotkeys.toggle_mute = Some("Ctrl+M".into());
        assert!(dialog.ui.confirm_live_exit);
        dialog.ui.confirm_live_exit = false;
        dialog.ui.close_action = super::CloseAction::Quit;
        dialog.ui.chat_notifications = false;
        take_dialog_fields(&mut app, &dialog);
        assert_eq!(app.display_name, "新名字");
        assert!(!app.audio.noise_suppression);
        assert_eq!(app.hotkeys.toggle_mute.as_deref(), Some("Ctrl+M"));
        assert_eq!(app.ui.close_action, super::CloseAction::Quit);
        assert!(!app.ui.confirm_live_exit);
        assert!(!app.ui.chat_notifications);
        assert_eq!(app.recent_relay_rooms[0].room, "游戏");
        assert_eq!(app.last_relay_room, "游戏");
        assert!(app.ui.chat_open && app.ui.join_muted);
        assert!(app.volumes.contains_key("小明"));
        assert_eq!(app.share.audio, loopcast_core::settings::ShareAudio::None);
        assert_eq!(app.share.gpu.as_deref(), Some("NVIDIA GeForce RTX 4070 Laptop GPU"));
    }

    #[test]
    fn focus_hides_other_tiles_without_taking_over_popouts() {
        use super::{Presentation::*, stage_presentation};
        for id in ["me", "peer"] {
            assert_eq!(stage_presentation(id, None, false, false, true), Visible);
            assert_eq!(stage_presentation(id, Some(id), false, false, true), Visible);
            assert_eq!(stage_presentation(id, Some("other"), false, false, true), Hidden);
            assert_eq!(stage_presentation(id, Some("other"), true, false, true), PoppedOut);
            assert_eq!(stage_presentation(id, None, false, true, true), Hidden);
            assert_eq!(stage_presentation(id, None, true, true, true), PoppedOut);
            // Minimized / hidden-to-tray / cloaked main window hides stage tiles
            // while leaving popped-out windows visible.
            assert_eq!(stage_presentation(id, None, false, false, false), Hidden);
            assert_eq!(stage_presentation(id, Some(id), false, false, false), Hidden);
            assert_eq!(stage_presentation(id, None, true, false, false), PoppedOut);
        }
    }

    #[test]
    fn stale_picker_cannot_restart_or_replace_a_different_stream() {
        let mut state = super::RoomState::default();
        assert!(super::picker_still_current(&state, None));
        assert!(!super::picker_still_current(&state, Some(7)));
        state.share = loopcast_core::room::ShareState::Starting;
        assert!(!super::picker_still_current(&state, None));
        state.live_share_id = Some(8);
        assert!(!super::picker_still_current(&state, Some(7)));
        assert!(super::picker_still_current(&state, Some(8)));
    }

    #[test]
    fn undo_removal_preserves_newer_joins() {
        let mut settings = Settings::default();
        settings.remember_relay_room(super::DEFAULT_RELAY_SERVER, "周末");
        let entry = settings.recent_relay_rooms[0].clone();
        settings.forget_relay_room(&entry);
        super::restore_recent(&mut settings, entry.clone(), 0, true);
        assert_eq!(settings.last_relay_room, "周末");
        settings.forget_relay_room(&entry);
        settings.remember_relay_room(super::DEFAULT_RELAY_SERVER, "游戏");
        super::restore_recent(&mut settings, entry.clone(), 1, true);
        super::restore_recent(&mut settings, entry, 1, true);
        assert_eq!(settings.last_relay_room, "游戏");
        assert_eq!(settings.recent_relay_rooms.len(), 2);
    }

    #[test]
    fn chat_notification_policy() {
        use super::{CaptureTarget, chat_in_view, should_notify_chat};
        let incoming = |target| should_notify_chat(true, Some(target), false, true, false);
        assert!(!incoming(CaptureTarget::Monitor(1)));
        assert!(incoming(CaptureTarget::Window(1)));
        assert!(!should_notify_chat(false, None, false, true, false));
        assert!(!should_notify_chat(true, None, true, true, false));
        assert!(!should_notify_chat(true, None, false, false, false));
        let notify = |foreground, visible, fullscreen| {
            should_notify_chat(true, None, false, true, chat_in_view(foreground, visible, fullscreen))
        };
        assert!(notify(false, false, false));
        assert!(notify(false, true, false));
        assert!(notify(true, false, false));
        assert!(notify(true, true, true));
        assert!(!notify(true, true, false));
    }
}
