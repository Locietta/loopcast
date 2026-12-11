//! Root view: join screen and the in-room layout (participants sidebar,
//! stage with tiles, chat panel, bottom control bar) plus shell wiring
//! (tray, hotkeys, single-instance activation, close-to-tray).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::badge::Badge;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::popover::Popover;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use log::{info, warn};
use loopcast_core::room::{
    ClientConfig, Command, Connection, Event, JoinRequest, ParticipantInfo, Quality, RoomClient, RoomState, ShareState,
    invite_url,
};
use loopcast_core::settings::{HotkeySettings, Settings, VolumeSettings};
use loopcast_core::share::ShareEnd;
use loopcast_core::view::{FrameMailbox, RemoteVideo};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::chat::ChatPanel;
use crate::hotkeys_shim::HotkeysShim as _; // TEMPORARY, see hotkeys_shim.rs
use crate::settings_view::{SettingsEvent, SettingsView};
use crate::share_picker::{PickerEvent, SharePicker};
use crate::shell::{HotkeyEvent, Hotkeys, Tray, TrayEvent, TrayState};
use crate::video_adapter::{open_popout, video_view};
use crate::video_view::VideoView;

const SIDEBAR_W: f32 = 248.;
const CHAT_W: f32 = 300.;
const SPEAKING: u32 = 0x23a55a;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TileSize {
    Focus,
    Grid,
    Strip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tile {
    Person(String),
    Stream(String),
}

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

    meet_input: Entity<InputState>,
    name_input: Entity<InputState>,
    room_input: Entity<InputState>,
    join_error: Option<SharedString>,

    chat: Entity<ChatPanel>,
    watched: HashMap<String, Watched>,
    preview: Option<Preview>,
    focus: Option<Tile>,
    sliders: HashMap<String, VolumeSliders>,
    input_level: f32,
    /// Pop-out video windows by stream identity (local identity = preview).
    popouts: HashMap<String, AnyWindowHandle>,

    tray: Option<Tray>,
    hotkeys: Option<Hotkeys>,
    hwnd: Option<isize>,
    quitting: bool,
    _tasks: Vec<Task<()>>,
    _window_closed: Subscription,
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
        let meet_input = input(&settings.meet_url, "https://meet.example.com", window, cx);
        let name_input = input(&settings.display_name, "在房间里显示的名字", window, cx);
        let room_input = input(&settings.last_room, "房间名", window, cx);
        let chat = cx.new(|cx| ChatPanel::new(client.clone(), settings.ui.chat_open, window, cx));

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
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            weak.update(cx, |this, _| this.should_close()).unwrap_or(true)
        });
        let weak = cx.entity().downgrade();
        // gpui runs these synchronously inside `update_window`, possibly while
        // we are being updated (closing a pop-out ourselves): defer.
        let window_closed = cx.on_window_closed(move |cx, closed| {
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
        });

        let mut this = Self {
            client,
            settings,
            state: Arc::default(),
            meet_input,
            name_input,
            room_input,
            join_error: None,
            chat,
            watched: HashMap::new(),
            preview: None,
            focus: None,
            sliders: HashMap::new(),
            input_level: 0.0,
            popouts: HashMap::new(),
            tray,
            hotkeys,
            hwnd,
            quitting: false,
            _tasks: tasks,
            _window_closed: window_closed,
        };
        this.update_tray();
        // Debug builds: `LOOPCAST_DEV_AUTOJOIN=<room>` joins right away (UI testing).
        if cfg!(debug_assertions)
            && let Ok(room) = std::env::var("LOOPCAST_DEV_AUTOJOIN")
        {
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

    /// Mic meter refresh while the audio engine runs, and decode sizes of
    /// watched streams.
    fn poll_levels(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(80)).await;
                let alive = this.update(cx, |this, cx| {
                    this.update_video_sizes(cx);
                    let level = this.client.input_level();
                    if (level - this.input_level).abs() > 0.02 || (level == 0.0) != (this.input_level == 0.0) {
                        this.input_level = level;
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
            let full =
                self.popouts.contains_key(identity) || self.focus.as_ref() == Some(&Tile::Stream(identity.clone()));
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

    fn close_popout(&mut self, identity: &str, cx: &mut App) {
        if let Some(handle) = self.popouts.remove(identity) {
            close_window(handle, cx);
        }
    }

    // -- events ----------------------------------------------------------------

    fn on_event(&mut self, ev: Event, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            Event::StateChanged => {
                self.state = self.client.state();
                self.prune();
                self.update_tray();
                self.dev_autowatch();
            }
            Event::Joined { room } => {
                info!("joined {room}");
                self.join_error = None;
                self.settings.remember_room(&room);
                self.save_settings(cx);
            }
            Event::Left { error } => {
                self.join_error = error.map(Into::into);
                for (_, handle) in self.popouts.drain() {
                    close_window(handle, cx);
                }
                self.watched.clear();
                self.preview = None;
                self.focus = None;
                self.sliders.clear();
                self.chat.update(cx, |c, cx| c.clear(cx));
            }
            Event::Chat(m) => self.chat.update(cx, |c, cx| c.push(m, cx)),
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
                if cfg!(debug_assertions)
                    && std::env::var("LOOPCAST_DEV_AUTOWATCH").is_ok_and(|v| v == "popout")
                    && let Some(w) = self.watched.get(&identity)
                {
                    let mailbox = w.video.mailbox.clone();
                    self.open_popout(identity.clone(), format!("{identity} 的直播 — loopcast"), mailbox, cx);
                }
                let dev_grid =
                    cfg!(debug_assertions) && std::env::var("LOOPCAST_DEV_AUTOWATCH").is_ok_and(|v| v == "grid");
                if self.focus.is_none() && !dev_grid {
                    self.focus = Some(Tile::Stream(identity));
                }
            }

            Event::WatchEnded { identity } => {
                self.close_popout(&identity, cx);
                self.watched.remove(&identity);
                if self.focus == Some(Tile::Stream(identity)) {
                    self.focus = None;
                }
            }
            Event::ShareStarted { preview, .. } => {
                let view = video_view(preview.clone(), window, cx);
                self.preview = Some(Preview { mailbox: preview, view });
            }
            Event::ShareStopped { reason } => {
                self.preview = None;
                let local_identity = self.state.local_identity.clone();
                self.close_popout(&local_identity, cx);
                let local = Tile::Stream(local_identity);

                if self.focus.as_ref() == Some(&local) {
                    self.focus = None;
                }
                match reason {
                    Some(ShareEnd::SourceClosed) => {
                        window.push_notification(Notification::info("被共享的窗口已关闭，直播已停止"), cx)
                    }
                    Some(ShareEnd::Error(e)) => {
                        window.push_notification(Notification::error(format!("直播已停止：{e}")), cx)
                    }
                    None => {}
                }
            }
            Event::ShareStats(_) => {}
            Event::Error(e) => window.push_notification(Notification::error(e), cx),
            Event::Notice(e) => window.push_notification(Notification::warning(e), cx),
        }
        cx.notify();
    }

    /// Debug builds: `LOOPCAST_DEV_AUTOWATCH=1` watches every stream as it
    /// appears, `=popout` also pops it out, `=grid` keeps it out of focus
    /// (UI testing without clicking).
    fn dev_autowatch(&mut self) {
        if !cfg!(debug_assertions) || std::env::var_os("LOOPCAST_DEV_AUTOWATCH").is_none() {
            return;
        }
        for p in &self.state.participants {
            if p.streaming && !p.is_local && !p.watched {
                self.client.send(Command::Watch(p.identity.clone()));
            }
        }
    }

    /// Drops per-participant UI state for people who left.
    fn prune(&mut self) {
        let present: std::collections::HashSet<&str> =
            self.state.participants.iter().map(|p| p.identity.as_str()).collect();
        self.sliders.retain(|id, _| present.contains(id.as_str()));
        let focus_gone = match &self.focus {
            Some(Tile::Person(id)) => !present.contains(id.as_str()),
            Some(Tile::Stream(id)) => !self.state.participant(id).is_some_and(|p| p.streaming),
            None => false,
        };
        if focus_gone {
            self.focus = None;
        }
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

    fn should_close(&mut self) -> bool {
        // Hiding needs a tray icon to come back from.
        if !self.quitting
            && self.state.in_room()
            && self.settings.ui.close_to_tray
            && self.tray.is_some()
            && let Some(hwnd) = self.hwnd
        {
            // No toast here: nobody would see it on the hidden window.
            set_window_visible(hwnd, false);
            return false;
        }
        self.quitting = true;
        self.client.send(Command::Leave);
        true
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

    // -- actions -------------------------------------------------------------------

    fn join(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let meet = self
            .meet_input
            .read(cx)
            .value()
            .trim()
            .trim_end_matches('/')
            .to_string();
        let name = self.name_input.read(cx).value().trim().to_string();
        let room = self.room_input.read(cx).value().trim().to_string();
        let error = if meet.is_empty() {
            Some("请填写 Meet 服务器地址")
        } else if !(meet.starts_with("https://") || meet.starts_with("http://")) {
            Some("Meet 地址需要以 https:// 开头")
        } else if name.is_empty() {
            Some("请填写昵称")
        } else if room.is_empty() {
            Some("请填写房间名")
        } else {
            None
        };
        if let Some(e) = error {
            self.join_error = Some(e.into());
            cx.notify();
            return;
        }
        self.join_error = None;
        self.settings.meet_url = meet.clone();
        self.settings.display_name = name.clone();
        self.save_settings(cx);
        self.client.send(Command::Join(JoinRequest {
            meet_url: meet,
            room,
            name,
        }));
        cx.notify();
    }

    fn copy_invite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = invite_url(&self.settings.meet_url, &self.state.room);
        cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
        window.push_notification(Notification::success(format!("已复制邀请链接：{url}")), cx);
    }

    fn toggle_chat(&mut self, cx: &mut Context<Self>) {
        let open = !self.settings.ui.chat_open;
        self.settings.ui.chat_open = open;
        self.chat.update(cx, |c, cx| c.set_visible(open, cx));
        self.save_settings(cx);
        cx.notify();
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
                .on_close(move |_, window, cx| {
                    for image in images.update(cx, |p, _| p.take_images()) {
                        let _ = window.drop_image(image);
                    }
                })
        });
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| SettingsView::new(self.settings.clone(), self.client.clone(), window, cx));
        cx.subscribe_in(&view, window, |this, view, ev: &SettingsEvent, window, cx| {
            if let Some((kept, error)) = this.apply_settings(ev, window, cx) {
                view.update(cx, |v, cx| v.hotkeys_rejected(kept, error, cx));
            }
        })
        .detach();
        let client = self.client.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let client = client.clone();
            dialog
                .title("设置")
                .w(px(640.))
                .child(view.clone())
                .on_close(move |_, _, _| client.send(Command::SetMicTest(false)))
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
        let old = std::mem::replace(&mut self.settings, settings.clone());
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

    fn ensure_sliders(&mut self, p: &ParticipantInfo, window: &mut Window, cx: &mut Context<Self>) {
        if p.is_local || self.sliders.contains_key(&p.identity) {
            return;
        }
        let vol = self.settings.volumes.get(&p.name).copied().unwrap_or_default();
        let mk = |v: f32, window: &mut Window, cx: &mut Context<Self>| {
            let _ = window;
            cx.new(|_| {
                SliderState::new()
                    .min(0.0)
                    .max(200.0)
                    .step(5.0)
                    .default_value(v * 100.0)
            })
        };
        let voice = mk(vol.voice, window, cx);
        let stream = mk(vol.stream, window, cx);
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
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "?".into())
}

/// Stable per-name avatar color.
fn avatar_color(name: &str) -> Hsla {
    const PALETTE: [u32; 8] = [
        0x5865f2, 0x3ba55c, 0xfaa61a, 0xed4245, 0xeb459e, 0x1abc9c, 0x9b59b6, 0x00a8fc,
    ];
    // FNV-1a
    let h = name
        .bytes()
        .fold(0x811c9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x01000193));
    rgb(PALETTE[(h % PALETTE.len() as u32) as usize]).into()
}

fn avatar(p: &ParticipantInfo, size: Pixels, cx: &App) -> Div {
    let ring = if p.speaking {
        rgb(SPEAKING).into()
    } else {
        cx.theme().transparent
    };
    div()
        .flex_none()
        .size(size + px(6.))
        .rounded_full()
        .border_2()
        .border_color(ring)
        .p(px(1.))
        .child(
            div()
                .size_full()
                .rounded_full()
                .bg(avatar_color(&p.name))
                .flex()
                .items_center()
                .justify_center()
                .text_color(white())
                .text_size(size * 0.45)
                .font_weight(FontWeight::SEMIBOLD)
                .child(initial(&p.name)),
        )
}

fn small_icon(name: impl Into<Icon>, color: Hsla) -> Icon {
    name.into().small().text_color(color)
}

fn quality_icon(q: Quality, cx: &App) -> Option<Icon> {
    let t = cx.theme();
    match q {
        Quality::Excellent => Some(small_icon(Lucide::SignalHigh, t.success)),
        Quality::Good => Some(small_icon(Lucide::SignalMedium, t.success)),
        Quality::Poor => Some(small_icon(Lucide::SignalLow, t.warning)),
        Quality::Lost => Some(small_icon(Lucide::SignalZero, t.danger)),
        Quality::Unknown => None,
    }
}

fn quality_text(q: Quality) -> &'static str {
    match q {
        Quality::Excellent => "连接质量：极佳",
        Quality::Good => "连接质量：良好",
        Quality::Poor => "连接质量：较差",
        Quality::Lost => "连接质量：中断",
        Quality::Unknown => "连接质量：未知",
    }
}

fn live_badge(cx: &App) -> Div {
    div()
        .flex_none()
        .px_1p5()
        .rounded(px(4.))
        .bg(cx.theme().danger)
        .text_color(white())
        .text_xs()
        .font_weight(FontWeight::BOLD)
        .child("直播中")
}

fn status_icons(p: &ParticipantInfo, cx: &App) -> Div {
    let t = cx.theme();
    h_flex()
        .gap_1()
        .flex_none()
        .when(p.streaming, |d| d.child(live_badge(cx)))
        .when(p.mic_muted && !p.deafened, |d| {
            d.child(small_icon(Lucide::MicOff, t.danger))
        })
        .when(p.deafened, |d| d.child(small_icon(Lucide::HeadphoneOff, t.danger)))
}

impl LoopcastApp {
    fn render_join(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let connecting = self.state.connection == Connection::Connecting;
        let first_run = self.settings.meet_url.is_empty();
        let field = |label: &'static str, input: &Entity<InputState>| {
            v_flex()
                .gap_1()
                .child(div().text_sm().text_color(t.muted_foreground).child(label))
                .child(Input::new(input).disabled(connecting))
        };
        let recent = h_flex()
            .flex_wrap()
            .gap_1()
            .children(self.settings.recent_rooms.iter().take(8).enumerate().map(|(i, room)| {
                let room = room.clone();
                Button::new(("recent", i))
                    .xsmall()
                    .ghost()
                    .label(room.clone())
                    .disabled(connecting)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let room = room.clone();
                        this.room_input.update(cx, |i, cx| i.set_value(room, window, cx));
                    }))
            }));
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .bg(t.background)
            .child(
                v_flex()
                    .w(px(440.))
                    .gap_4()
                    .p_6()
                    .rounded_lg()
                    .border_1()
                    .border_color(t.border)
                    .bg(t.sidebar)
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_2xl().font_weight(FontWeight::BOLD).child("loopcast"))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(t.muted_foreground)
                                    .child("语音聊天与屏幕共享，与网页版 Meet 互通"),
                            ),
                    )
                    .when(first_run, |d| {
                        d.child(
                            div()
                                .text_sm()
                                .p_2()
                                .rounded_md()
                                .bg(t.accent)
                                .child("首次使用：请填写朋友给你的 Meet 服务器地址。"),
                        )
                    })
                    .child(field("Meet 服务器地址", &self.meet_input))
                    .child(field("昵称", &self.name_input))
                    .child(field("房间名", &self.room_input))
                    .when(!self.settings.recent_rooms.is_empty(), |d| {
                        d.child(
                            v_flex()
                                .gap_1()
                                .child(div().text_xs().text_color(t.muted_foreground).child("最近的房间"))
                                .child(recent),
                        )
                    })
                    .children(
                        self.join_error
                            .clone()
                            .map(|e| div().text_sm().text_color(t.danger).child(e)),
                    )
                    .child(
                        Button::new("join")
                            .primary()
                            .w_full()
                            .label(if connecting { "正在加入…" } else { "加入" })
                            .loading(connecting)
                            .disabled(connecting)
                            .on_click(cx.listener(|this, _, window, cx| this.join(window, cx))),
                    )
                    .child(
                        h_flex().justify_end().child(
                            Button::new("join-settings")
                                .ghost()
                                .small()
                                .icon(IconName::Settings)
                                .label("设置")
                                .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
                        ),
                    ),
            )
    }

    fn render_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let participants = self.state.participants.clone();
        for p in &participants {
            self.ensure_sliders(p, window, cx);
        }
        let mut list = v_flex().gap_0p5().p_2();
        for (i, p) in participants.iter().enumerate() {
            let row = h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .child(avatar(p, px(28.), cx))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_sm()
                        .text_color(if p.speaking { t.foreground } else { t.sidebar_foreground })
                        .child(if p.is_local {
                            format!("{}（我）", p.name)
                        } else {
                            p.name.clone()
                        }),
                )
                .child(status_icons(p, cx))
                .children(quality_icon(p.quality, cx));
            let item = ListItem::new(("participant", i)).py_1().px_1().rounded_md().child(row);
            match self.sliders.get(&p.identity) {
                Some(s) if !p.is_local => {
                    let (voice, stream) = (s.voice.clone(), s.stream.clone());
                    let name = p.name.clone();
                    let quality = quality_text(p.quality);
                    let vol = self.settings.volumes.get(&p.name).copied().unwrap_or_default();
                    let streaming = p.streaming;
                    list = list.child(
                        Popover::new(("participant-pop", i))
                            .trigger(item)
                            .content(move |_, _, cx| {
                                let muted = cx.theme().muted_foreground;
                                v_flex()
                                    .w(px(240.))
                                    .gap_3()
                                    .child(div().font_weight(FontWeight::SEMIBOLD).child(name.clone()))
                                    .child(div().text_xs().text_color(muted).child(quality))
                                    .child(
                                        v_flex()
                                            .gap_1()
                                            .child(
                                                h_flex()
                                                    .justify_between()
                                                    .text_sm()
                                                    .child("语音音量")
                                                    .child(format!("{:.0}%", vol.voice * 100.0)),
                                            )
                                            .child(Slider::new(&voice)),
                                    )
                                    .child(
                                        v_flex()
                                            .gap_1()
                                            .child(
                                                h_flex()
                                                    .justify_between()
                                                    .text_sm()
                                                    .child(if streaming {
                                                        "直播音量"
                                                    } else {
                                                        "直播音量（未在直播）"
                                                    })
                                                    .child(format!("{:.0}%", vol.stream * 100.0)),
                                            )
                                            .child(Slider::new(&stream)),
                                    )
                            }),
                    );
                }
                _ => list = list.child(item),
            }
        }

        let status = match self.state.connection {
            Connection::Connected => None,
            Connection::Reconnecting { attempt: 0 } => Some("网络中断，正在重连…".to_string()),
            Connection::Reconnecting { attempt } => Some(format!("正在重新加入房间（第 {attempt} 次）…")),
            Connection::Connecting => Some("正在连接…".to_string()),
            Connection::Idle => None,
        };
        v_flex()
            .w(px(SIDEBAR_W))
            .h_full()
            .flex_none()
            .bg(t.sidebar)
            .border_r_1()
            .border_color(t.sidebar_border)
            .child(
                v_flex()
                    .h(px(44.))
                    .px_3()
                    .justify_center()
                    .border_b_1()
                    .border_color(t.sidebar_border)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(small_icon(Lucide::Users, t.muted_foreground))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(self.state.room.clone()),
                            ),
                    ),
            )
            .children(status.map(|s| div().px_3().py_1().text_xs().bg(t.warning).text_color(black()).child(s)))
            .child(
                div()
                    .px_3()
                    .pt_3()
                    .text_xs()
                    .text_color(t.muted_foreground)
                    .child(format!("语音频道 — {} 人", participants.len())),
            )
            .child(
                div()
                    .id("participants")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(list),
            )
    }

    fn person_tile(&self, p: &ParticipantInfo, size: TileSize, cx: &mut Context<Self>) -> Stateful<Div> {
        let t = cx.theme().clone();
        let tile = Tile::Person(p.identity.clone());
        let avatar_size = match size {
            TileSize::Focus => px(120.),
            TileSize::Grid => px(64.),
            TileSize::Strip => px(36.),
        };
        div()
            .id(SharedString::from(format!("tile-p-{}", p.identity)))
            .relative()
            .rounded_lg()
            .overflow_hidden()
            .bg(t.secondary)
            .border_2()
            .border_color(if p.speaking {
                rgb(SPEAKING).into()
            } else {
                t.transparent
            })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.focus = if this.focus.as_ref() == Some(&tile) {
                    None
                } else {
                    Some(tile.clone())
                };
                cx.notify();
            }))
            .child(
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .pb(if size == TileSize::Strip { px(28.) } else { px(0.) })
                    .child(avatar(p, avatar_size, cx)),
            )
            .child(
                h_flex()
                    .absolute()
                    .bottom_2()
                    .left_2()
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .bg(hsla(0., 0., 0., 0.55))
                    .text_color(white())
                    .text_sm()
                    .child(p.name.clone())
                    .child(status_icons(p, cx)),
            )
    }

    fn stream_tile(&self, p: &ParticipantInfo, size: TileSize, cx: &mut Context<Self>) -> Stateful<Div> {
        let t = cx.theme().clone();
        let identity = p.identity.clone();
        let tile = Tile::Stream(identity.clone());
        let name = p.name.clone();
        let mut el = div()
            .id(SharedString::from(format!("tile-s-{identity}")))
            .relative()
            .rounded_lg()
            .overflow_hidden()
            .bg(black());

        // Content: local preview, a watched stream, or the "watch" card. A
        // popped-out stream is only drawn in its window (two views of one
        // mailbox would halve the frame rate of both).
        let popped = self.popouts.contains_key(&identity);
        let popped_card = |cx: &mut Context<Self>| {
            let id = identity.clone();
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .bg(t.secondary)
                .text_color(t.muted_foreground)
                .when(size != TileSize::Strip, |d| d.child("正在独立窗口中播放"))
                .child(
                    Button::new(SharedString::from(format!("popin-{id}")))
                        .small()
                        .icon(Lucide::PictureInPicture2)
                        .label("在这里显示")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.close_popout(&id, cx);
                            cx.notify();
                        })),
                )
        };
        let mut stats_line: Option<String> = None;
        if p.is_local {
            if let Some(pv) = &self.preview {
                if popped {
                    el = el.child(popped_card(cx));
                } else {
                    el = el.child(pv.view.clone());
                }
            }
            if let ShareState::Live { info, stats } = &self.state.share {
                stats_line = Some(format!(
                    "{}×{} · {:.0} fps · {:.1} Mbps（目标 {:.1}）",
                    info.width,
                    info.height,
                    stats.fps,
                    stats.video_kbps / 1000.0,
                    stats.target_kbps as f64 / 1000.0
                ));
            } else {
                el = el.child(
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .text_color(t.muted_foreground)
                        .child("正在开始直播…"),
                );
            }
        } else if let Some(w) = self.watched.get(&identity) {
            if popped {
                el = el.child(popped_card(cx));
            } else {
                el = el.child(w.view.clone());
            }
            let s = w.video.stats();
            if s.width > 0 {
                stats_line = Some(format!("{}×{} · {:.0} fps", s.width, s.height, s.fps));
            }
        } else if p.watched {
            el = el.child(
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .text_color(t.muted_foreground)
                    .child("正在连接直播…"),
            );
        } else {
            let id = identity.clone();
            el = el.child(
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .bg(t.secondary)
                    .when(size == TileSize::Strip, |d| d.pb(px(28.)))
                    .when(size != TileSize::Strip, |d| {
                        d.child(avatar(p, if size == TileSize::Focus { px(96.) } else { px(48.) }, cx))
                    })
                    .child(
                        Button::new(SharedString::from(format!("watch-{id}")))
                            .primary()
                            .when(size == TileSize::Strip, |b| b.small())
                            .icon(Lucide::ScreenShare)
                            .label("观看直播")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.client.send(Command::Watch(id.clone()));
                                this.focus = Some(Tile::Stream(id.clone()));
                                cx.notify();
                            })),
                    ),
            );
            return el
                .child(self.tile_caption(&name, true, None, cx))
                .border_1()
                .border_color(t.border);
        }

        // Clicking a live tile toggles focus.
        let focus_tile = tile.clone();
        el = el.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
            this.focus = if this.focus.as_ref() == Some(&focus_tile) {
                None
            } else {
                Some(focus_tile.clone())
            };
            cx.notify();
        }));

        let mailbox = if p.is_local {
            self.preview.as_ref().map(|p| p.mailbox.clone())
        } else {
            self.watched.get(&identity).map(|w| w.video.mailbox.clone())
        };
        let mut actions = h_flex().absolute().top_2().right_2().gap_1();
        if let Some(mailbox) = mailbox
            && !popped
        {
            let title = format!("{name} 的直播 — loopcast");
            let id = identity.clone();
            actions = actions.child(
                Button::new(SharedString::from(format!("popout-{identity}")))
                    .small()
                    .icon(Lucide::PictureInPicture2)
                    .tooltip("在新窗口中打开")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_popout(id.clone(), title.clone(), mailbox.clone(), cx);
                    })),
            );
        }

        if !p.is_local {
            let id = identity.clone();
            actions = actions.child(
                Button::new(SharedString::from(format!("unwatch-{identity}")))
                    .small()
                    .icon(IconName::Close)
                    .tooltip("停止观看")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.client.send(Command::Unwatch(id.clone()));
                        cx.notify();
                    })),
            );
        }
        el.child(actions).child(self.tile_caption(&name, true, stats_line, cx))
    }

    fn tile_caption(&self, name: &str, live: bool, stats: Option<String>, cx: &App) -> Div {
        h_flex()
            .absolute()
            .bottom_2()
            .left_2()
            .gap_2()
            .px_2()
            .py_0p5()
            .rounded_md()
            .bg(hsla(0., 0., 0., 0.6))
            .text_color(white())
            .text_sm()
            .when(live, |d| d.child(live_badge(cx)))
            .child(name.to_string())
            .children(stats.map(|s| div().text_xs().opacity(0.85).child(s)))
    }

    fn render_stage(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let participants = self.state.participants.clone();
        let mut tiles: Vec<(Tile, &ParticipantInfo)> = Vec::new();
        for p in &participants {
            if p.streaming || (p.is_local && !self.state.share.is_off()) {
                tiles.push((Tile::Stream(p.identity.clone()), p));
            }
        }
        for p in &participants {
            tiles.push((Tile::Person(p.identity.clone()), p));
        }

        let build = |this: &Self, tile: &Tile, p: &ParticipantInfo, size: TileSize, cx: &mut Context<Self>| match tile {
            Tile::Person(_) => this.person_tile(p, size, cx),
            Tile::Stream(_) => this.stream_tile(p, size, cx),
        };

        let content = match self.focus.clone().filter(|f| tiles.iter().any(|(t, _)| t == f)) {
            Some(focus) => {
                let (_, fp) = tiles.iter().find(|(t, _)| *t == focus).unwrap();
                let main = build(self, &focus, fp, TileSize::Focus, cx).size_full();
                let mut strip = h_flex().gap_2().h(px(112.)).flex_none();
                for (tile, p) in tiles.iter().filter(|(t, _)| *t != focus) {
                    strip = strip.child(
                        build(self, tile, p, TileSize::Strip, cx)
                            .w(px(180.))
                            .h_full()
                            .flex_none(),
                    );
                }
                v_flex()
                    .size_full()
                    .gap_2()
                    .p_3()
                    .child(div().flex_1().min_h_0().child(main))
                    .child(div().id("strip").overflow_x_scroll().child(strip))
                    .into_any_element()
            }
            None => {
                let mut grid = h_flex().flex_wrap().gap_3().p_3().justify_center().content_start();
                for (tile, p) in &tiles {
                    let (w, h) = match tile {
                        Tile::Stream(_) => (px(400.), px(225.)),
                        Tile::Person(_) => (px(240.), px(150.)),
                    };
                    grid = grid.child(build(self, tile, p, TileSize::Grid, cx).w(w).h(h).flex_none());
                }
                div()
                    .id("grid")
                    .size_full()
                    .overflow_y_scroll()
                    .child(v_flex().min_h_full().justify_center().child(grid))
                    .into_any_element()
            }
        };
        div().flex_1().min_w_0().h_full().bg(t.background).child(content)
    }

    fn render_bottom_bar(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let s = self.state.clone();
        let connected = s.connection == Connection::Connected;
        let level = if s.muted { 0.0 } else { self.input_level.clamp(0.0, 1.0) };
        let unread = self.chat.read(cx).unread;
        let chat_open = self.settings.ui.chat_open;

        let mic = v_flex()
            .items_center()
            .gap_0p5()
            .child(
                Button::new("mic")
                    .when(s.muted, |b| b.danger())
                    .icon(if s.muted {
                        Icon::from(Lucide::MicOff)
                    } else {
                        Icon::from(IconName::Mic)
                    })
                    .tooltip(if s.muted { "取消静音" } else { "静音" })
                    .on_click(cx.listener(|this, _, _, _| this.client.send(Command::ToggleMute))),
            )
            .child(
                div()
                    .w(px(32.))
                    .h(px(3.))
                    .rounded_full()
                    .bg(t.muted)
                    .child(div().h_full().rounded_full().w(px(32. * level)).bg(rgb(SPEAKING))),
            );
        let deafen = Button::new("deafen")
            .when(s.deafened, |b| b.danger())
            .icon(if s.deafened {
                Lucide::HeadphoneOff
            } else {
                Lucide::Headphones
            })
            .tooltip(if s.deafened {
                "取消闭麦"
            } else {
                "闭麦（听不到别人，也不发言）"
            });
        let deafen = deafen.on_click(cx.listener(|this, _, _, _| this.client.send(Command::ToggleDeafen)));

        let share = match &s.share {
            ShareState::Off => Button::new("share")
                .icon(Lucide::ScreenShare)
                .label("共享屏幕")
                .disabled(!connected)
                .on_click(cx.listener(|this, _, window, cx| this.open_share_picker(window, cx))),
            ShareState::Starting => Button::new("share").label("正在开始…").loading(true).disabled(true),
            ShareState::Live { .. } => Button::new("share")
                .warning()
                .icon(Lucide::ScreenShareOff)
                .label("停止共享")
                .on_click(cx.listener(|this, _, _, _| this.client.send(Command::StopShare))),
        };

        let chat_button = Button::new("chat")
            .when(chat_open, |b| b.secondary())
            .when(!chat_open, |b| b.ghost())
            .icon(Lucide::MessageSquare)
            .tooltip(if chat_open { "隐藏聊天" } else { "显示聊天" })
            .on_click(cx.listener(|this, _, _, cx| this.toggle_chat(cx)));
        let chat_button: AnyElement = if unread > 0 && !chat_open {
            Badge::new().count(unread).child(chat_button).into_any_element()
        } else {
            chat_button.into_any_element()
        };

        h_flex()
            .h(px(64.))
            .flex_none()
            .px_4()
            .gap_2()
            .items_center()
            .justify_between()
            .bg(t.sidebar)
            .border_t_1()
            .border_color(t.border)
            .child(
                h_flex()
                    .gap_2()
                    .w(px(SIDEBAR_W - 16.))
                    .child(
                        Button::new("settings")
                            .ghost()
                            .icon(IconName::Settings)
                            .tooltip("设置")
                            .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
                    )
                    .child(
                        Button::new("invite")
                            .ghost()
                            .icon(Lucide::Link)
                            .tooltip("复制邀请链接（网页版 Meet）")
                            .on_click(cx.listener(|this, _, window, cx| this.copy_invite(window, cx))),
                    ),
            )
            .child(h_flex().gap_3().items_center().child(mic).child(deafen).child(share))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .w(px(SIDEBAR_W - 16.))
                    .child(chat_button)
                    .child(
                        Button::new("leave")
                            .danger()
                            .icon(Lucide::PhoneOff)
                            .label("离开")
                            .on_click(cx.listener(|this, _, _, _| this.client.send(Command::Leave))),
                    ),
            )
    }
}

impl Render for LoopcastApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let in_room = matches!(
            self.state.connection,
            Connection::Connected | Connection::Reconnecting { .. }
        );
        if !in_room {
            return div().size_full().child(self.render_join(cx)).into_any_element();
        }
        let chat_open = self.settings.ui.chat_open;
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_sidebar(window, cx))
                    .child(self.render_stage(cx))
                    .when(chat_open, |d| {
                        d.child(div().w(px(CHAT_W)).h_full().flex_none().child(self.chat.clone()))
                    }),
            )
            .child(self.render_bottom_bar(cx))
            .into_any_element()
    }
}

// ---------------------------------------------------------------------------
// Win32 window visibility (gpui has no hide/show for a single window)
// ---------------------------------------------------------------------------

fn window_hwnd(window: &Window) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

/// Shows or hides the window without re-entering gpui: `ShowWindow` sends
/// `WM_SHOWWINDOW`/paint messages synchronously, and gpui handles those by
/// borrowing the app, which the caller (an `update`) already holds. The async
/// variant only posts the request to our message queue.
fn set_window_visible(hwnd: isize, visible: bool) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{IsIconic, SW_HIDE, SW_RESTORE, SW_SHOW, ShowWindowAsync};
    let hwnd = HWND(hwnd as *mut std::ffi::c_void);
    // SAFETY: plain Win32 calls on our own top-level window handle.
    unsafe {
        let cmd = if !visible {
            SW_HIDE
        } else if IsIconic(hwnd).as_bool() {
            SW_RESTORE
        } else {
            SW_SHOW
        };
        let _ = ShowWindowAsync(hwnd, cmd);
    }
}

/// Closes a pop-out window (no-op if the user already closed it).
fn close_window(handle: AnyWindowHandle, cx: &mut App) {
    let _ = handle.update(cx, |_, window, _| window.remove_window());
}
