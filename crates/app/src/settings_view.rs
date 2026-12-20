// Settings dialog: 语音 / 直播 / 快捷键 / 常规. Every change is emitted as a
// full `Settings` copy. Text stays local until Enter, blur or dialog close.

use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::dialog::{Cancel, Confirm};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme, Disableable, IndexPath, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::component::{WindowExt, notification::Notification};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use loopcast_core::gpu::{self, GpuAdapter};
use loopcast_core::room::{Command, RoomClient};
use loopcast_core::settings::{CloseAction, HotkeySettings, Settings, VoiceMode};
use loopcast_core::voice::{self, AudioDevice};

use crate::presets::{AUDIO_CHOICES, PRESETS, audio_index, bitrate_summary, preset_index};
use crate::shell;

type Choice = Entity<SelectState<Vec<SharedString>>>;

pub enum SettingsEvent {
    Changed { settings: Settings, persist: bool },
}

impl EventEmitter<SettingsEvent> for SettingsView {}

pub(crate) const AVATARS: [&str; 9] = ["首字", "🐱", "🐶", "🐼", "🦊", "🐸", "🐧", "🌙", "🚀"];

pub(crate) fn name_error(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() {
        Some("请填写昵称")
    } else if name.trim().chars().any(char::is_control) {
        Some("昵称不能包含控制字符")
    } else if name.trim().len() > loopcast_core::quic::MAX_DISPLAY_NAME_BYTES {
        Some("昵称过长，请缩短")
    } else {
        None
    }
}

const MODES: [(VoiceMode, &str); 2] = [
    (VoiceMode::VoiceActivity, "语音激活"),
    (VoiceMode::AlwaysOn, "始终开启"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Voice,
    Share,
    Hotkeys,
    General,
}

const TABS: [(SettingsTab, &str); 4] = [
    (SettingsTab::Voice, "语音"),
    (SettingsTab::Share, "直播"),
    (SettingsTab::Hotkeys, "快捷键"),
    (SettingsTab::General, "常规"),
];

fn bitrate_value(text: &str) -> Result<Option<f32>, &'static str> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse::<f32>()
        .ok()
        .filter(|value| (0.5..=50.).contains(value))
        .map(Some)
        .ok_or("请输入 0.5 到 50 之间的数字，或留空使用自动码率。")
}

fn server_value(text: &str) -> Result<String, &'static str> {
    shell::links::relay_server(text).ok_or("请输入有效的服务器地址")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeyField {
    Mute,
    Deafen,
}

impl HotkeyField {
    fn get(self, h: &HotkeySettings) -> Option<String> {
        match self {
            HotkeyField::Mute => h.toggle_mute.clone(),
            HotkeyField::Deafen => h.toggle_deafen.clone(),
        }
    }

    fn set(self, h: &mut HotkeySettings, v: Option<String>) {
        match self {
            HotkeyField::Mute => h.toggle_mute = v,
            HotkeyField::Deafen => h.toggle_deafen = v,
        }
    }
}

/// gpui reports these keys without modifiers.
fn is_modifier_key(key: &str) -> bool {
    matches!(key, "control" | "shift" | "alt" | "platform" | "function" | "")
}

/// Shifted US-layout punctuation (gpui reports shift+` as `~` without the
/// shift modifier) and the key it is on.
const SHIFTED: [(char, char); 21] = [
    ('~', '`'),
    ('!', '1'),
    ('@', '2'),
    ('#', '3'),
    ('$', '4'),
    ('%', '5'),
    ('^', '6'),
    ('&', '7'),
    ('*', '8'),
    ('(', '9'),
    (')', '0'),
    ('_', '-'),
    ('+', '='),
    ('{', '['),
    ('}', ']'),
    ('|', '\\'),
    (':', ';'),
    ('"', '\''),
    ('<', ','),
    ('>', '.'),
    ('?', '/'),
];

/// Shell accelerator name of a gpui key, and whether it implies Shift.
fn key_name(key: &str) -> Option<(String, bool)> {
    let named = match key {
        "space" => "Space",
        "tab" => "Tab",
        "enter" => "Enter",
        "escape" => "Esc",
        "backspace" => "Backspace",
        "insert" => "Insert",
        "delete" => "Delete",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "left" => "Left",
        "right" => "Right",
        "up" => "Up",
        "down" => "Down",
        "capslock" => "CapsLock",
        _ => "",
    };
    if !named.is_empty() {
        return Some((named.into(), false));
    }
    if let Some(n) = key.strip_prefix('f').and_then(|n| n.parse::<u8>().ok())
        && (1..=24).contains(&n)
    {
        return Some((format!("F{n}"), false));
    }
    let mut chars = key.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    if c.is_ascii_alphanumeric() {
        return Some((c.to_ascii_uppercase().to_string(), false));
    }
    if "`;,./[]\\'-=".contains(c) {
        return Some((c.to_string(), false));
    }
    SHIFTED
        .iter()
        .find(|(shifted, _)| *shifted == c)
        .map(|(_, base)| (base.to_string(), true))
}

/// `Ctrl+Alt+Shift+Win+<key>` in the shell's canonical modifier order.
fn with_modifiers(m: &Modifiers, shift: bool, key: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if m.control {
        parts.push("Ctrl");
    }
    if m.alt {
        parts.push("Alt");
    }
    if m.shift || shift {
        parts.push("Shift");
    }
    if m.platform {
        parts.push("Win");
    }
    parts.push(key);
    parts.join("+")
}

/// Accelerator string such as `Ctrl+Shift+M` or ``Alt+` `` from a gpui
/// keystroke, using the key names the shell's parser accepts; `None` for a
/// lone modifier or a key it cannot bind.
pub fn accelerator(k: &Keystroke) -> Option<String> {
    if is_modifier_key(&k.key) {
        return None;
    }
    let (key, shift) = key_name(&k.key)?;
    Some(with_modifiers(&k.modifiers, shift, &key))
}

pub struct SettingsView {
    photo: Option<std::sync::Arc<RenderImage>>,
    choosing_photo: bool,
    settings: Settings,
    client: RoomClient,
    updates: Option<crate::update::Updater>,
    tab: SettingsTab,
    focus: FocusHandle,
    focus_tab: bool,

    inputs: Vec<AudioDevice>,
    outputs: Vec<AudioDevice>,
    input_select: Choice,
    output_select: Choice,
    mode_select: Choice,
    gain: Entity<SliderState>,
    threshold: Entity<SliderState>,
    level: f32,
    /// Last seen mic-test state, so the button follows the client.
    mic_test: bool,

    advanced_video: bool,
    advanced_audio: bool,
    before_reset: Option<loopcast_core::settings::VoiceSettings>,
    testing_output: bool,
    gpus: Vec<GpuAdapter>,
    gpu_select: Choice,
    preset_select: Choice,
    share_audio: Choice,
    bitrate: Entity<InputState>,

    capturing: Option<HotkeyField>,
    hotkey_error: Option<SharedString>,
    capture_focus: FocusHandle,
    /// CapsLock state when capturing started (CapsLock only toggles it).
    capture_capslock: bool,

    server: Entity<InputState>,
    name: Entity<InputState>,
    edited: Vec<Entity<InputState>>,

    _subs: Vec<Subscription>,
    _devices: Task<()>,
    _meter: Task<()>,
    refreshing: bool,
}

fn select(labels: Vec<SharedString>, ix: usize, window: &mut Window, cx: &mut App) -> Choice {
    cx.new(|cx| SelectState::new(labels, Some(IndexPath::new(ix)), window, cx))
}

fn selected(s: &Choice, cx: &App) -> usize {
    s.read(cx).selected_index(cx).map(|i| i.row).unwrap_or(0)
}

// Endpoint IDs survive reordering and distinguish identical USB headsets.
fn device_choices(devices: &[AudioDevice], pinned: Option<&str>) -> (Vec<SharedString>, usize) {
    let mut labels = vec![SharedString::from("系统默认")];
    let mut selected = None;
    for (i, device) in devices.iter().enumerate() {
        let label = if devices.iter().any(|d| d.id != device.id && d.name == device.name) {
            let n = devices[..=i].iter().filter(|d| d.name == device.name).count();
            format!("{} · {n}", device.name)
        } else {
            device.name.clone()
        };
        if device.is_default {
            labels[0] = format!("系统默认 · {label}").into();
        }
        if Some(device.id.as_str()) == pinned {
            selected = Some(labels.len());
        }
        labels.push(label.into());
    }
    if pinned.is_some() && selected.is_none() {
        selected = Some(labels.len());
        labels.push("已选设备未连接".into());
    }
    (labels, selected.unwrap_or(0))
}

#[derive(Debug, PartialEq, Eq)]
enum GpuControl<'a> {
    Hidden,
    Automatic(&'a str),
    Select,
}

fn gpu_control<'a>(adapters: &'a [GpuAdapter], pinned: Option<&str>) -> GpuControl<'a> {
    // Always let users reset a saved GPU, even if disconnected.
    if pinned.is_some_and(|s| !s.trim().is_empty()) {
        return GpuControl::Select;
    }
    match adapters {
        [] => GpuControl::Hidden,
        [gpu] => GpuControl::Automatic(&gpu.name),
        _ => GpuControl::Select,
    }
}

fn gpu_choices(adapters: &[GpuAdapter], pinned: Option<&str>) -> (Vec<SharedString>, usize) {
    let mut labels = vec![SharedString::from("自动（推荐）")];
    let mut selected = None;
    let pinned = pinned.map(str::trim).filter(|s| !s.is_empty());
    for (i, adapter) in adapters.iter().enumerate() {
        let key = gpu::adapter_key(adapters, i);
        let label = if adapters.iter().filter(|a| a.name == adapter.name).count() > 1 {
            let n = adapters[..=i].iter().filter(|a| a.name == adapter.name).count();
            format!("{} · {n}", adapter.name)
        } else {
            adapter.name.clone()
        };
        if Some(key.as_str()) == pinned {
            selected = Some(labels.len());
        }
        labels.push(label.into());
    }
    if let Some(saved) = pinned
        && selected.is_none()
    {
        selected = Some(labels.len());
        labels.push(format!("{saved}（未连接）").into());
    }
    (labels, selected.unwrap_or(0))
}

impl SettingsView {
    pub fn new(
        settings: Settings,
        client: RoomClient,
        updates: Option<crate::update::Updater>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let v = &settings.audio;
        let input_select = select(vec!["系统默认".into()], 0, window, cx);
        let output_select = select(vec!["系统默认".into()], 0, window, cx);
        let mode_ix = MODES.iter().position(|(m, _)| *m == v.mode).unwrap_or(0);
        let mode_select = select(MODES.iter().map(|(_, l)| (*l).into()).collect(), mode_ix, window, cx);
        let gain = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(200.0)
                .step(5.0)
                .default_value(v.input_gain * 100.0)
        });
        let threshold = cx.new(|_| {
            SliderState::new()
                .min(-80.0)
                .max(-10.0)
                .step(1.0)
                .default_value(v.vad_threshold_db)
        });
        let gpu_select = select(vec!["自动（推荐）".into()], 0, window, cx);
        let preset_select = select(
            PRESETS.iter().map(|p| p.title.into()).collect(),
            preset_index(&settings.share.preset),
            window,
            cx,
        );
        let share_audio = select(
            AUDIO_CHOICES.iter().map(|(_, label)| (*label).into()).collect(),
            audio_index(settings.share.audio),
            window,
            cx,
        );
        let bitrate = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("根据画质自动调整")
                .default_value(settings.share.bitrate_mbps.map(|b| b.to_string()).unwrap_or_default())
        });
        let server = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(loopcast_core::quic::DEFAULT_RELAY_SERVER)
                .default_value(settings.relay_addr.clone())
        });
        let name = cx.new(|cx| InputState::new(window, cx).default_value(settings.display_name.clone()));

        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(
            &input_select,
            window,
            |this, _, _: &SelectEvent<Vec<SharedString>>, _, cx| {
                let ix = selected(&this.input_select, cx);
                if ix > this.inputs.len() {
                    return;
                }
                this.settings.audio.input_device =
                    ix.checked_sub(1).and_then(|i| this.inputs.get(i)).map(|d| d.id.clone());
                this.changed(true, cx);
            },
        ));
        subs.push(cx.subscribe_in(
            &output_select,
            window,
            |this, _, _: &SelectEvent<Vec<SharedString>>, _, cx| {
                let ix = selected(&this.output_select, cx);
                if ix > this.outputs.len() {
                    return;
                }
                this.settings.audio.output_device = ix
                    .checked_sub(1)
                    .and_then(|i| this.outputs.get(i))
                    .map(|d| d.id.clone());
                this.changed(true, cx);
            },
        ));
        subs.push(cx.subscribe_in(
            &mode_select,
            window,
            |this, _, _: &SelectEvent<Vec<SharedString>>, _, cx| {
                this.settings.audio.mode = MODES[selected(&this.mode_select, cx).min(MODES.len() - 1)].0;
                this.changed(true, cx);
            },
        ));
        subs.push(cx.subscribe(&gain, |this, _, ev: &SliderEvent, cx| {
            let (v, persist) = slider_value(ev);
            this.settings.audio.input_gain = v / 100.0;
            this.changed(persist, cx);
        }));
        subs.push(cx.subscribe(&threshold, |this, _, ev: &SliderEvent, cx| {
            let (v, persist) = slider_value(ev);
            this.settings.audio.vad_threshold_db = v;
            this.changed(persist, cx);
        }));
        subs.push(cx.subscribe_in(
            &gpu_select,
            window,
            |this, _, _: &SelectEvent<Vec<SharedString>>, window, cx| {
                let ix = selected(&this.gpu_select, cx);
                if ix > this.gpus.len() {
                    return;
                }
                // Retire the disconnected entry once the user replaces it.
                if let Some(saved) = this.settings.share.gpu.as_deref()
                    && gpu::resolve_adapter(&this.gpus, saved).is_none()
                {
                    let (labels, _) = gpu_choices(&this.gpus, None);
                    this.gpu_select.update(cx, |s, cx| s.set_items(labels, window, cx));
                }
                this.settings.share.gpu = ix.checked_sub(1).map(|i| gpu::adapter_key(&this.gpus, i));
                this.changed(true, cx);
            },
        ));
        subs.push(cx.subscribe_in(
            &preset_select,
            window,
            |this, _, _: &SelectEvent<Vec<SharedString>>, _, cx| {
                let ix = selected(&this.preset_select, cx).min(PRESETS.len() - 1);
                this.settings.share.preset = PRESETS[ix].key.to_string();
                this.changed(true, cx);
            },
        ));
        subs.push(
            cx.subscribe(&share_audio, |this, _, _: &SelectEvent<Vec<SharedString>>, cx| {
                this.settings.share.audio = AUDIO_CHOICES[selected(&this.share_audio, cx)].0;
                this.changed(true, cx);
            }),
        );
        for field in [&bitrate, &server, &name] {
            subs.push(
                cx.subscribe_in(field, window, |this, input, ev: &InputEvent, window, cx| match ev {
                    InputEvent::Change => {
                        if !this.edited.contains(input) {
                            this.edited.push(input.clone());
                        }
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } | InputEvent::Blur => {
                        this.finish_input(input, matches!(ev, InputEvent::Blur), window, cx);
                    }
                    _ => {}
                }),
            );
        }
        let capture_focus = cx.focus_handle();
        subs.push(cx.on_blur(&capture_focus, window, |this, _, cx| this.cancel_capture(cx)));
        subs.push(cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.cancel_capture(cx);
            }
        }));
        cx.on_release(|this, _| this.client.send(Command::SetMicTest(false)))
            .detach();
        cx.on_release_in(window, |this: &mut Self, w, _| {
            if let Some(image) = this.photo.take() {
                let _ = w.drop_image(image);
            }
        })
        .detach();
        Self {
            photo: photo_image(&settings.photo),
            choosing_photo: false,
            settings,
            client,
            updates,
            tab: SettingsTab::Voice,
            focus: cx.focus_handle(),
            focus_tab: true,
            inputs: Vec::new(),
            outputs: Vec::new(),
            input_select,
            output_select,
            mode_select,
            gain,
            threshold,
            level: 0.0,
            mic_test: false,
            advanced_video: false,
            advanced_audio: false,
            before_reset: None,
            testing_output: false,
            gpus: Vec::new(),
            gpu_select,
            preset_select,
            share_audio,
            bitrate,
            capturing: None,
            hotkey_error: None,
            capture_focus,
            capture_capslock: false,
            server,
            name,
            edited: Vec::new(),
            _subs: subs,
            _devices: Self::load_devices(window, cx),
            _meter: Self::poll_meter(cx),
            refreshing: true,
        }
    }

    /// Audio and GPU device enumeration off the UI thread.
    fn load_devices(window: &mut Window, cx: &mut Context<Self>) -> Task<()> {
        let work = cx.background_spawn(async move {
            let inputs = voice::input_devices().unwrap_or_else(|e| {
                log::warn!("input devices: {e:#}");
                Vec::new()
            });
            let outputs = voice::output_devices().unwrap_or_else(|e| {
                log::warn!("output devices: {e:#}");
                Vec::new()
            });
            let gpus = gpu::hardware_adapters().unwrap_or_else(|e| {
                log::warn!("gpu adapters: {e:#}");
                Vec::new()
            });
            (inputs, outputs, gpus)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (inputs, outputs, gpus) = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let mut fill = |sel: &Choice, (labels, ix): (Vec<SharedString>, usize)| {
                    sel.update(cx, |s, cx| {
                        s.set_items(labels, window, cx);
                        s.set_selected_index(Some(IndexPath::new(ix)), window, cx);
                    });
                };
                fill(
                    &this.input_select,
                    device_choices(&inputs, this.settings.audio.input_device.as_deref()),
                );
                fill(
                    &this.output_select,
                    device_choices(&outputs, this.settings.audio.output_device.as_deref()),
                );
                fill(&this.gpu_select, gpu_choices(&gpus, this.settings.share.gpu.as_deref()));
                this.inputs = inputs;
                this.outputs = outputs;
                this.gpus = gpus;
                this.refreshing = false;
                cx.notify();
            });
        })
    }

    fn poll_meter(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(50)).await;
                let ok = this.update(cx, |this, cx| {
                    if this.tab == SettingsTab::General
                        && let Some(updates) = &mut this.updates
                        && updates.status.has_changed().unwrap_or(false)
                    {
                        updates.status.borrow_and_update();
                        cx.notify();
                    }
                    if this.tab != SettingsTab::Voice {
                        return;
                    }
                    let state = this.client.state();
                    let mic_test = state.mic_test;
                    let level = if state.in_room() || mic_test {
                        this.client.input_level()
                    } else {
                        0.
                    };
                    if (level - this.level).abs() > 0.005 || mic_test != this.mic_test {
                        this.level = level;
                        this.mic_test = mic_test;
                        cx.notify();
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        })
    }

    pub fn sync_close_action(&mut self, action: CloseAction, cx: &mut Context<Self>) {
        self.settings.ui.close_action = action;
        cx.notify();
    }

    pub fn select_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        if self.tab == SettingsTab::Voice && tab != SettingsTab::Voice {
            self.client.send(Command::SetMicTest(false));
        }
        self.tab = tab;
        self.capturing = None;
        self.focus_tab = true;
        cx.notify();
    }

    fn cancel_capture(&mut self, cx: &mut Context<Self>) {
        if self.capturing.take().is_some() {
            cx.notify();
        }
    }

    fn begin_capture(&mut self, field: HotkeyField, window: &mut Window, cx: &mut Context<Self>) {
        self.capturing = Some(field);
        self.hotkey_error = None;
        self.capture_capslock = window.capslock().on;
        window.focus(&self.capture_focus, cx);
        cx.notify();
    }

    fn changed(&mut self, persist: bool, cx: &mut Context<Self>) {
        if !recommended_audio(&self.settings.audio) {
            self.before_reset = None;
        }
        cx.emit(SettingsEvent::Changed {
            settings: self.settings.clone(),
            persist,
        });
        cx.notify();
    }

    // Enter keeps invalid text visible for correction. Leaving the field restores
    // the last committed value, never an intermediate valid prefix.
    fn finish_input(&mut self, input: &Entity<InputState>, leaving: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.edited.contains(input) {
            return;
        }
        let raw = input.read(cx).value();
        let (valid, changed, display) = if input == &self.bitrate {
            let value = bitrate_value(&raw);
            let old = self.settings.share.bitrate_mbps;
            self.settings.share.bitrate_mbps = value.unwrap_or(old);
            let new = self.settings.share.bitrate_mbps;
            (
                value.is_ok(),
                new != old,
                new.map(|b| b.to_string()).unwrap_or_default(),
            )
        } else if input == &self.server {
            let value = server_value(&raw);
            let changed = value.as_ref().is_ok_and(|server| *server != self.settings.relay_addr);
            let valid = value.is_ok();
            if let Ok(server) = value {
                self.settings.relay_addr = server;
            }
            (valid, changed, self.settings.relay_addr.clone())
        } else {
            let valid = name_error(&raw).is_none();
            let changed = valid && raw.trim() != self.settings.display_name;
            if changed {
                self.settings.display_name = raw.trim().to_owned();
            }
            (valid, changed, self.settings.display_name.clone())
        };
        if !valid && !leaving {
            return;
        }
        self.edited.retain(|field| field != input);
        if display != raw.as_ref() {
            input.update(cx, |i, cx| i.set_value(display, window, cx));
        }
        if changed {
            self.changed(true, cx);
        } else {
            cx.notify();
        }
    }

    pub fn finish_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for input in self.edited.clone() {
            self.finish_input(&input, true, window, cx);
        }
    }

    /// The app rejected the hotkeys (e.g. already taken by another program)
    /// and kept `hotkeys`.
    pub fn hotkeys_rejected(&mut self, hotkeys: HotkeySettings, error: String, cx: &mut Context<Self>) {
        self.settings.hotkeys = hotkeys;
        self.hotkey_error = Some(error.into());
        cx.notify();
    }

    fn on_capture_key(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.capturing else { return };
        if ev.keystroke.key == "tab" {
            self.cancel_capture(cx);
            return;
        }
        cx.stop_propagation();
        if ev.keystroke.key == "escape" && !ev.keystroke.modifiers.modified() {
            self.capturing = None;
            cx.notify();
            return;
        }
        if is_modifier_key(&ev.keystroke.key) {
            return;
        }
        match accelerator(&ev.keystroke) {
            Some(acc) => self.capture(field, acc, cx),
            None => {
                self.hotkey_error = Some(format!("不支持这个按键：{}", ev.keystroke.key).into());
                cx.notify();
            }
        }
    }

    /// CapsLock produces no key event in gpui, only a capslock state change.
    fn on_capture_modifiers(&mut self, ev: &ModifiersChangedEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.capturing else { return };
        if ev.capslock.on != self.capture_capslock {
            self.capture_capslock = ev.capslock.on;
            self.capture(field, with_modifiers(&ev.modifiers, false, "CapsLock"), cx);
        }
    }

    fn capture(&mut self, field: HotkeyField, acc: String, cx: &mut Context<Self>) {
        match shell::normalize_accelerator(&acc) {
            Ok(acc) => {
                field.set(&mut self.settings.hotkeys, Some(acc));
                self.hotkey_error = None;
                self.capturing = None;
                self.changed(true, cx);
            }
            Err(e) => {
                self.hotkey_error = Some(format!("{acc}：{e:#}").into());
                cx.notify();
            }
        }
    }

    // -- rendering ---------------------------------------------------------------

    fn section(title: &'static str, description: &'static str, cx: &App) -> Div {
        v_flex()
            .gap_1()
            .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
            .when(!description.is_empty(), |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(description),
                )
            })
    }

    fn error(message: &'static str, cx: &App) -> Div {
        div().text_xs().text_color(cx.theme().danger).child(message)
    }

    fn row(label: &'static str, control: impl IntoElement, cx: &App) -> Div {
        h_flex()
            .gap_3()
            .items_center()
            .child(
                div()
                    .w(px(136.))
                    .flex_none()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(label),
            )
            .child(div().flex_1().min_w_0().child(control))
    }

    fn switch(
        id: &'static str,
        label: &'static str,
        checked: bool,
        cx: &mut Context<Self>,
        set: fn(&mut Settings, bool),
    ) -> impl IntoElement + use<> {
        let entity = cx.entity().downgrade();
        Switch::new(id).label(label).checked(checked).on_click(move |v, _, cx| {
            let v = *v;
            let _ = entity.update(cx, |this, cx| {
                set(&mut this.settings, v);
                this.changed(true, cx);
            });
        })
    }

    fn render_voice(&mut self, cx: &mut Context<Self>) -> Div {
        let t = cx.theme().clone();
        let v = self.settings.audio.clone();
        let db = if self.level > 0.0 {
            (20.0 * self.level.log10()).max(-80.0)
        } else {
            -80.0
        };
        let to_pos = |db: f32| ((db + 80.0) / 80.0).clamp(0.0, 1.0);
        let over = db >= v.vad_threshold_db;
        let meter = div()
            .relative()
            .w_full()
            .h(px(8.))
            .rounded_full()
            .bg(t.muted)
            .child(div().h_full().rounded_full().w(relative(to_pos(db))).bg(if over {
                t.success
            } else {
                t.muted_foreground
            }))
            .when(v.mode == VoiceMode::VoiceActivity, |d| {
                d.child(
                    div()
                        .absolute()
                        .top(px(-3.))
                        .left(relative(to_pos(v.vad_threshold_db)))
                        .w(px(2.))
                        .h(px(14.))
                        .bg(t.foreground),
                )
            });
        let state = self.client.state();
        let mic_test = state.mic_test;
        v_flex()
            .gap_2()
            .child(
                h_flex().justify_between().child(Self::section("麦克风", "", cx)).child(
                    Button::new("refresh-devices")
                        .small()
                        .ghost()
                        .icon(gpui_kit::component::IconName::RefreshCw)
                        .label("刷新设备")
                        .loading(self.refreshing)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.refreshing = true;
                            this._devices = Self::load_devices(window, cx);
                            cx.notify();
                        })),
                ),
            )
            .child(Self::row("输入设备", Select::new(&self.input_select), cx))
            .child(Self::row(
                "输入音量",
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Slider::new(&self.gain)))
                    .child(
                        div()
                            .w(px(48.))
                            .text_sm()
                            .child(format!("{:.0}%", v.input_gain * 100.0)),
                    ),
                cx,
            ))
            .child(Self::row(
                "输入电平",
                if mic_test || (state.in_room() && !state.mic_muted) {
                    meter
                } else {
                    div()
                        .text_xs()
                        .text_color(t.muted_foreground)
                        .child(if state.in_room() {
                            "已静音，开始测试可查看输入电平"
                        } else {
                            "开始麦克风测试后显示输入电平"
                        })
                },
                cx,
            ))
            .child(Self::row(
                "麦克风测试",
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("mic-test")
                            .small()
                            .when(mic_test, |b| b.danger())
                            .disabled(state.deafened && !mic_test)
                            .label(if mic_test { "停止测试" } else { "开始测试" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.client.send(Command::SetMicTest(!mic_test));
                                cx.notify();
                            })),
                    )
                    .child(div().text_xs().text_color(t.muted_foreground).child(if state.deafened {
                        "耳机已静音，请先恢复收听再测试"
                    } else if mic_test {
                        "正在测试，房间成员暂时听不到你"
                    } else {
                        "测试时仅自己能听到麦克风声音"
                    })),
                cx,
            ))
            .child(Self::section("扬声器", "", cx))
            .child(Self::row(
                "输出设备",
                h_flex()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(Select::new(&self.output_select)))
                    .child(
                        Button::new("speaker-test")
                            .small()
                            .label(if self.testing_output {
                                "正在播放…"
                            } else {
                                "播放测试音"
                            })
                            .loading(self.testing_output)
                            .disabled(self.testing_output)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.testing_output = true;
                                cx.notify();
                                let device = this.settings.audio.output_device.clone();
                                let task = cx.background_spawn(async move { voice::test_speaker(device) });
                                cx.spawn_in(window, async move |this, cx| {
                                    let result = task.await;
                                    let _ = this.update_in(cx, |this, window, cx| {
                                        this.testing_output = false;
                                        if result.is_err() {
                                            window.push_notification(
                                                Notification::error("无法播放测试音，请检查输出设备"),
                                                cx,
                                            );
                                        }
                                        cx.notify();
                                    });
                                })
                                .detach();
                            })),
                    ),
                cx,
            ))
            .child(Self::section(
                "发言",
                if v.mode == VoiceMode::VoiceActivity {
                    "环境噪声较大时可提高开麦阈值"
                } else {
                    ""
                },
                cx,
            ))
            .child(Self::row("发言方式", Select::new(&self.mode_select), cx))
            .when(v.mode == VoiceMode::VoiceActivity, |d| {
                d.child(Self::row(
                    "开麦阈值",
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().child(Slider::new(&self.threshold)))
                        .child(
                            div()
                                .w(px(64.))
                                .text_sm()
                                .child(format!("{:.0} dB", v.vad_threshold_db)),
                        ),
                    cx,
                ))
            })
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        Button::new("audio-more")
                            .small()
                            .ghost()
                            .label("高级音频处理")
                            .icon(if self.advanced_audio {
                                gpui_kit::assets::IconName::ChevronDown
                            } else {
                                gpui_kit::assets::IconName::ChevronRight
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.advanced_audio = !this.advanced_audio;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("reset-audio")
                            .small()
                            .label(if self.before_reset.is_some() {
                                "撤销重置"
                            } else {
                                "恢复推荐设置"
                            })
                            .disabled(self.before_reset.is_none() && recommended_audio(&v))
                            .tooltip(if self.before_reset.is_some() {
                                "恢复重置前的音频设置，保留当前设备"
                            } else {
                                "重置音量、发言方式和音频处理，保留设备选择"
                            })
                            .on_click(cx.listener(|this, _, w, cx| {
                                if let Some(mut previous) = this.before_reset.take() {
                                    previous.input_device = this.settings.audio.input_device.take();
                                    previous.output_device = this.settings.audio.output_device.take();
                                    this.settings.audio = previous;
                                } else {
                                    this.before_reset = Some(this.settings.audio.clone());
                                    reset_audio(&mut this.settings.audio);
                                }
                                let v = &this.settings.audio;
                                let index = MODES.iter().position(|(mode, _)| *mode == v.mode).unwrap_or(0);
                                this.mode_select
                                    .update(cx, |s, cx| s.set_selected_index(Some(IndexPath::new(index)), w, cx));
                                this.gain.update(cx, |s, cx| s.set_value(v.input_gain * 100., w, cx));
                                this.threshold
                                    .update(cx, |s, cx| s.set_value(v.vad_threshold_db, w, cx));
                                this.changed(true, cx);
                            })),
                    ),
            )
            .when(self.advanced_audio, |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("外放时可开启回声消除。背景嘈杂时试试降噪，音量忽大忽小时可开启自动增益。"),
                )
                .child(Self::row(
                    "音频处理",
                    h_flex()
                        .flex_wrap()
                        .gap_4()
                        .child(Self::switch("aec", "回声消除", v.echo_cancellation, cx, |s, v| {
                            s.audio.echo_cancellation = v
                        }))
                        .child(Self::switch("ns", "降噪", v.noise_suppression, cx, |s, v| {
                            s.audio.noise_suppression = v
                        }))
                        .child(Self::switch("agc", "自动增益", v.auto_gain_control, cx, |s, v| {
                            s.audio.auto_gain_control = v
                        })),
                    cx,
                ))
            })
    }

    fn render_share(&mut self, cx: &mut Context<Self>) -> Div {
        let cursor = self.settings.share.cursor;
        v_flex()
            .gap_3()
            .child(Self::section("直播画面", "下次直播或观看时生效", cx))
            .child(Self::row("默认画质", Select::new(&self.preset_select), cx))
            .child(Self::row(
                "",
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(bitrate_summary(
                        &PRESETS[preset_index(&self.settings.share.preset)],
                        self.settings.share.bitrate_mbps,
                    ))
                    .when(self.settings.share.bitrate_mbps.is_some(), |d| {
                        d.child(
                            Button::new("auto-bitrate")
                                .xsmall()
                                .ghost()
                                .label("恢复自动")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.bitrate.update(cx, |i, cx| i.set_value("", window, cx));
                                    this.settings.share.bitrate_mbps = None;
                                    this.changed(true, cx);
                                })),
                        )
                    }),
                cx,
            ))
            .children(match gpu_control(&self.gpus, self.settings.share.gpu.as_deref()) {
                _ if self.refreshing => None,
                GpuControl::Hidden => None,
                GpuControl::Automatic(name) => Some(Self::row(
                    "GPU",
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("自动 · {name}")),
                    cx,
                )),
                GpuControl::Select => Some(Self::row("GPU", Select::new(&self.gpu_select), cx)),
            })
            .child(Self::row("共享窗口时的声音", Select::new(&self.share_audio), cx))
            .child(Self::row(
                "共享屏幕时的声音",
                Self::switch(
                    "screen-audio",
                    "共享系统声音（含通知音）",
                    self.settings.share.screen_audio,
                    cx,
                    |s, enabled| s.share.screen_audio = enabled,
                ),
                cx,
            ))
            .child(Self::row(
                "鼠标指针",
                Self::switch("cursor", "直播画面中显示鼠标", cursor, cx, |s, v| {
                    s.share.cursor = v
                }),
                cx,
            ))
            .child(
                Button::new("advanced-video")
                    .small()
                    .ghost()
                    .icon(if self.advanced_video {
                        gpui_kit::assets::IconName::ChevronDown
                    } else {
                        gpui_kit::assets::IconName::ChevronRight
                    })
                    .label("高级编码设置")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.advanced_video = !this.advanced_video;
                        cx.notify();
                    })),
            )
            .when(self.advanced_video, |d| {
                d.child(Self::row(
                    "码率上限",
                    h_flex()
                        .gap_2()
                        .child(div().w(px(160.)).child(Input::new(&self.bitrate)))
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("0.5–50 Mbps，留空自动调整"),
                        ),
                    cx,
                ))
                .children(
                    bitrate_value(&self.bitrate.read(cx).value())
                        .err()
                        .map(|msg| Self::row("", Self::error(msg, cx), cx)),
                )
            })
    }

    fn render_hotkeys(&mut self, cx: &mut Context<Self>) -> Div {
        let t = cx.theme().clone();
        let field = |this: &mut Self, f: HotkeyField, id: &'static str, cx: &mut Context<Self>| {
            let capturing = this.capturing == Some(f);
            let current = f.get(&this.settings.hotkeys);
            h_flex()
                .gap_2()
                .child(
                    Button::new(id)
                        .w(px(200.))
                        .when(capturing, |b| b.primary())
                        .label(if capturing {
                            "请按下按键…（Esc 取消）".to_string()
                        } else {
                            current.clone().unwrap_or_else(|| "未设置".into())
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.begin_capture(f, window, cx);
                        })),
                )
                .when(current.is_some(), |d| {
                    d.child(
                        Button::new((id, 1usize))
                            .ghost()
                            .small()
                            .label("清除")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                f.set(&mut this.settings.hotkeys, None);
                                this.changed(true, cx);
                            })),
                    )
                })
        };
        let mute = field(self, HotkeyField::Mute, "hk-mute", cx);
        let deafen = field(self, HotkeyField::Deafen, "hk-deafen", cx);
        v_flex()
            .gap_3()
            .child(Self::section("全局快捷键", "", cx))
            .track_focus(&self.capture_focus)
            .tab_stop(self.capturing.is_some())
            // The dialog binds Enter to Confirm, which is dispatched before
            // key-down listeners: bind Enter itself while capturing.
            .on_action(cx.listener(|this, _: &Confirm, window, cx| {
                if let Some(field) = this.capturing
                    && this.capture_focus.is_focused(window)
                {
                    cx.stop_propagation();
                    this.capture(field, "Enter".into(), cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_key_down(cx.listener(Self::on_capture_key))
            .on_modifiers_changed(cx.listener(Self::on_capture_modifiers))
            .child(Self::row("麦克风静音", mute, cx))
            .child(Self::row("耳机静音（同时关闭麦克风）", deafen, cx))
            .children(
                self.hotkey_error
                    .clone()
                    .map(|e| div().text_sm().text_color(t.danger).child(e)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(t.muted_foreground)
                    .child("切换到其他程序后仍可使用。"),
            )
            .child(Self::section("窗口快捷键", "仅在 loopcast 内生效", cx))
            .child(Self::row("F11", "聚焦画面时切换全屏", cx))
            .child(Self::row("Esc", "退出全屏、取消聚焦或关闭对话框", cx))
            .child(Self::row("Enter", "加入房间、发送消息或确认所选共享来源", cx))
    }

    fn choose_photo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.choosing_photo = true;
        cx.notify();
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("选择头像".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = match picker.await {
                Ok(Ok(Some(paths))) if !paths.is_empty() => {
                    Some(cx.background_spawn(async move { load_photo(&paths[0]) }).await)
                }
                Ok(Ok(_)) => None,
                _ => Some(None),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.choosing_photo = false;
                match result {
                    Some(Some(data)) => {
                        if let Some(image) = this.photo.take() {
                            let _ = window.drop_image(image);
                        }
                        this.photo = photo_image(&data);
                        this.settings.photo = data;
                        this.settings.avatar = 0;
                        this.changed(true, cx);
                    }
                    Some(None) => window.push_notification(
                        Notification::error("无法读取头像，请选择 10 MB 以内的 PNG、JPEG 或 WebP 图片"),
                        cx,
                    ),
                    None => (),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_general(&mut self, cx: &mut Context<Self>) -> Div {
        use crate::update::Status;
        const ACTIONS: [(CloseAction, &str); 3] = [
            (CloseAction::Ask, "每次询问"),
            (CloseAction::Tray, "最小化到托盘"),
            (CloseAction::Quit, "直接退出"),
        ];
        let ui = self.settings.ui.clone();
        let status = self
            .updates
            .as_ref()
            .map(|u| u.status.borrow().clone())
            .unwrap_or(Status::Development);
        let update_controls = match status {
            Status::Scoop => h_flex().child("由 Scoop 管理 · scoop update loopcast"),
            Status::Development => h_flex().child("开发版"),
            _ => {
                let check = matches!(status, Status::Idle | Status::Current | Status::Failed);
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(Self::switch(
                        "auto-update",
                        "自动更新",
                        ui.auto_update,
                        cx,
                        |s, v| s.ui.auto_update = v,
                    ))
                    .when(check, |d| {
                        d.child(
                            Button::new("update-check")
                                .small()
                                .label(if matches!(status, Status::Current) {
                                    "已是最新版"
                                } else {
                                    status.label()
                                })
                                .tooltip("检查稳定版，有更新时下载并在退出后安装")
                                .on_click(cx.listener(|this, _, _, _| {
                                    if let Some(updates) = &this.updates {
                                        updates.check_now();
                                    }
                                })),
                        )
                    })
                    .when(!check, |d| {
                        d.child(div().text_sm().child(match &status {
                            Status::Ready(version, _) => format!("退出后安装 {version}"),
                            _ => status.label().to_owned(),
                        }))
                    })
            }
        };
        let state = self.client.state();
        let hint = if !state.in_room() {
            ""
        } else if state.profiles {
            "修改后同步给房间成员"
        } else {
            "中继暂不支持同步资料，昵称下次入房生效，头像仅自己可见"
        };
        let mut avatars = h_flex().gap_1().flex_wrap();
        for (index, &label) in AVATARS.iter().enumerate() {
            avatars = avatars.child(
                Button::new(("avatar", index))
                    .small()
                    .label(label)
                    .disabled(self.choosing_photo)
                    .selected(self.photo.is_none() && self.settings.avatar as usize == index)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(image) = this.photo.take() {
                            let _ = window.drop_image(image);
                        }
                        this.settings.photo.clear();
                        this.settings.avatar = index as u8;
                        this.changed(true, cx);
                    })),
            );
        }
        v_flex()
            .gap_3()
            .child(Self::section("个人资料", hint, cx))
            .child(Self::row(
                "头像",
                h_flex()
                    .gap_2()
                    .items_center()
                    .children(
                        self.photo
                            .iter()
                            .map(|photo| img(photo.clone()).size(px(36.)).rounded_full()),
                    )
                    .child(
                        Button::new("upload-avatar")
                            .small()
                            .label("选择图片")
                            .disabled(self.choosing_photo)
                            .loading(self.choosing_photo)
                            .on_click(cx.listener(|this, _, w, cx| this.choose_photo(w, cx))),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("居中裁剪，选择后同步缩略图"),
                    ),
                cx,
            ))
            .child(Self::row("", avatars, cx))
            .child(Self::row("昵称", Input::new(&self.name), cx))
            .when_some(name_error(&self.name.read(cx).value()), |view, error| {
                view.child(Self::row("", Self::error(error, cx), cx))
            })
            .child(Self::section(
                "房间",
                if state.in_room() {
                    "中继服务器下次入房生效"
                } else {
                    ""
                },
                cx,
            ))
            .child(Self::row("中继服务器", Input::new(&self.server), cx))
            .children(
                server_value(&self.server.read(cx).value())
                    .err()
                    .map(|msg| Self::row("", Self::error(msg, cx), cx)),
            )
            .child(Self::row(
                "邀请链接",
                h_flex().child(
                    Button::new("invite-links")
                        .small()
                        .label(if shell::links::enabled() {
                            "取消关联"
                        } else {
                            "用 Loopcast 打开"
                        })
                        .tooltip("在 Windows 中关联 loopcast:// 链接，打开后仍需确认加入")
                        .on_click(cx.listener(|_, _, window, cx| {
                            if let Err(e) = shell::links::toggle() {
                                window.push_notification(Notification::error(format!("更新链接关联失败：{e}")), cx);
                            }
                            cx.notify();
                        })),
                ),
                cx,
            ))
            .child(Self::section("桌面与通知", "", cx))
            .child(Self::row(
                "在房间中关闭窗口",
                TabBar::new("close-action")
                    .segmented()
                    .selected_index(
                        ACTIONS
                            .iter()
                            .position(|(action, _)| *action == ui.close_action)
                            .unwrap(),
                    )
                    .children(ACTIONS.iter().map(|(_, label)| Tab::new().label(*label)))
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        this.settings.ui.close_action = ACTIONS[*ix].0;
                        this.changed(true, cx);
                    })),
                cx,
            ))
            .when(ui.close_action == CloseAction::Quit, |d| {
                d.child(Self::row(
                    "直播时关闭窗口",
                    Self::switch(
                        "confirm-live-exit",
                        "退出前确认结束直播",
                        ui.confirm_live_exit,
                        cx,
                        |s, v| s.ui.confirm_live_exit = v,
                    ),
                    cx,
                ))
            })
            .child(Self::row(
                "提示音",
                Self::switch(
                    "sounds",
                    "进出房间、开关麦、开关直播时播放提示音",
                    ui.notification_sounds,
                    cx,
                    |s, v| s.ui.notification_sounds = v,
                ),
                cx,
            ))
            .child(Self::row(
                "聊天通知",
                Self::switch(
                    "chat-notifications",
                    "收到房间聊天消息时显示 Windows 通知",
                    ui.chat_notifications,
                    cx,
                    |s, v| s.ui.chat_notifications = v,
                ),
                cx,
            ))
            .child(Self::section("关于与更新", "", cx))
            .child(Self::row(
                concat!("版本 ", env!("CARGO_PKG_VERSION")),
                update_controls,
                cx,
            ))
            .child(Self::row(
                "日志",
                h_flex().child(
                    Button::new("logs")
                        .small()
                        .label("打开日志目录")
                        .on_click(|_, _, cx| cx.open_with_system(&shell::log_dir())),
                ),
                cx,
            ))
    }
}

fn load_photo(path: &std::path::Path) -> Option<String> {
    use std::io::Read;
    const MAX: u64 = 10 * 1024 * 1024;
    let mut data = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() as u64 > MAX {
        return None;
    }
    decode_photo(&data)
}

fn decode_photo(data: &[u8]) -> Option<String> {
    use image::ImageDecoder;
    use loopcast_core::quic::AVATAR_SIDE as SIDE;
    use std::fmt::Write;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    if !matches!(
        reader.format()?,
        image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP
    ) {
        return None;
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    if decoder.total_bytes() > 128 * 1024 * 1024 {
        return None;
    }
    let orientation = decoder.orientation().ok()?;
    let mut image = image::DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    let side = image.width().min(image.height());
    let square = image
        .crop_imm((image.width() - side) / 2, (image.height() - side) / 2, side, side)
        .resize_exact(SIDE, SIDE, image::imageops::FilterType::Triangle)
        .into_rgba8();
    let mut out = String::with_capacity((SIDE * SIDE * 8) as usize);
    for pixel in square.pixels() {
        let [r, g, b, a] = pixel.0;
        write!(out, "{b:02x}{g:02x}{r:02x}{a:02x}").ok()?;
    }
    Some(out)
}

pub(crate) fn photo_image(data: &str) -> Option<std::sync::Arc<RenderImage>> {
    use loopcast_core::quic::{AVATAR_SIDE as SIDE, valid_photo};
    if data.is_empty() || !valid_photo(data) {
        return None;
    }
    let pixels = (0..data.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&data[i..i + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let image = image::RgbaImage::from_raw(SIDE, SIDE, pixels)?;
    Some(std::sync::Arc::new(RenderImage::new([image::Frame::new(image)])))
}

fn recommended_audio(audio: &loopcast_core::settings::VoiceSettings) -> bool {
    let mut recommended = audio.clone();
    reset_audio(&mut recommended);
    audio == &recommended
}

fn reset_audio(audio: &mut loopcast_core::settings::VoiceSettings) {
    *audio = loopcast_core::settings::VoiceSettings {
        input_device: audio.input_device.take(),
        output_device: audio.output_device.take(),
        ..Default::default()
    };
}

fn slider_value(ev: &SliderEvent) -> (f32, bool) {
    match ev {
        SliderEvent::Change(v) => (v.start(), false),
        SliderEvent::Release(v) => (v.start(), true),
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_tab) {
            if let Some(field) = self.capturing {
                self.begin_capture(field, window, cx);
            } else {
                window.focus(&self.focus, cx);
            }
        } else if self.capturing.is_some() && !self.capture_focus.is_focused(window) {
            // GPUI omits the focus path from blur events in an inactive window.
            self.capturing = None;
        }
        let body = match self.tab {
            SettingsTab::Voice => self.render_voice(cx),
            SettingsTab::Share => self.render_share(cx),
            SettingsTab::Hotkeys => self.render_hotkeys(cx),
            SettingsTab::General => self.render_general(cx),
        };
        v_flex()
            .w_full()
            .gap_4()
            .track_focus(&self.focus)
            .on_action(|_: &Confirm, _, cx| cx.stop_propagation())
            .on_action(cx.listener(|this, _: &Cancel, window, cx| {
                if this.capturing.is_some() && this.capture_focus.is_focused(window) {
                    this.cancel_capture(cx);
                    cx.stop_propagation();
                } else {
                    cx.propagate();
                }
            }))
            .child(
                TabBar::new("settings-tabs")
                    .segmented()
                    .selected_index(self.tab as usize)
                    .children(TABS.iter().map(|(_, label)| Tab::new().label(*label)))
                    .on_click(cx.listener(|this, ix: &usize, _, cx| this.select_tab(TABS[*ix].0, cx))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("更改自动保存，文本按 Enter 或移开焦点确认"),
            )
            .child(
                div()
                    .id(("settings-body", self.tab as usize))
                    .max_h(px((f32::from(window.viewport_size().height) - 240.).clamp(160., 620.)))
                    .overflow_y_scroll()
                    .child(body.pb_1()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::accelerator;
    use gpui_kit::Keystroke;

    #[test]
    fn photo_crop_preserves_color_and_rejects_malformed_input() {
        let mut src = image::RgbaImage::from_pixel(240, 80, image::Rgba([0, 0, 0, 255]));
        for (x, _, pixel) in src.enumerate_pixels_mut() {
            if (80..160).contains(&x) {
                *pixel = image::Rgba([255, 128, 0, 255]);
            }
        }
        let mut png = std::io::Cursor::new(Vec::new());
        src.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let data = super::decode_photo(png.get_ref()).unwrap();
        assert!(data == "0080ffff".repeat(80 * 80));
        assert!(super::photo_image(&data).is_some());
        assert!(super::photo_image(&data[1..]).is_none());
        assert!(super::decode_photo(b"invalid").is_none());
    }

    #[test]
    fn reset_preserves_devices() {
        let mut v = loopcast_core::settings::VoiceSettings {
            input_device: Some("mic".into()),
            output_device: Some("speaker".into()),
            input_gain: 0.,
            mode: super::VoiceMode::AlwaysOn,
            ..Default::default()
        };
        assert!(!super::recommended_audio(&v));
        super::reset_audio(&mut v);
        assert!(super::recommended_audio(&v));
        assert_eq!(v.input_device.as_deref(), Some("mic"));
        assert_eq!(v.output_device.as_deref(), Some("speaker"));
        assert_eq!(v.input_gain, 1.);
        assert_eq!(v.mode, super::VoiceMode::VoiceActivity);
    }

    #[test]
    fn audio_selection_preserves_ids_and_disconnected_devices() {
        let devices = ["a", "b"].map(|id| super::AudioDevice {
            id: id.into(),
            name: "USB".into(),
            is_default: id == "a",
        });
        let (labels, ix) = super::device_choices(&devices, Some("b"));
        assert_eq!(ix, 2);
        assert_ne!(labels[1], labels[2]);
        assert_eq!(super::device_choices(&devices, None).1, 0);
        assert_eq!(super::device_choices(&devices, Some("missing")).1, 3);
    }

    #[test]
    fn gpu_control_keeps_saved_preferences_resettable() {
        use super::{GpuAdapter, GpuControl, gpu_control as control};
        let gpu = GpuAdapter {
            luid: 1,
            vendor_id: 0x10de,
            name: "RTX 4070".into(),
        };
        let single = [gpu.clone()];
        let dual = [
            gpu,
            GpuAdapter {
                luid: 2,
                vendor_id: 0x8086,
                name: "Intel Arc".into(),
            },
        ];
        assert_eq!(control(&[], None), GpuControl::Hidden);
        assert_eq!(control(&single, None), GpuControl::Automatic("RTX 4070"));
        assert_eq!(control(&single, Some("  ")), GpuControl::Automatic("RTX 4070"));
        assert_eq!(control(&dual, None), GpuControl::Select);
        assert_eq!(control(&single, Some("RTX 4070")), GpuControl::Select);
        assert_eq!(control(&single, Some("RTX 4070 #2")), GpuControl::Select);
        assert_eq!(control(&[], Some("RTX 4070")), GpuControl::Select);
    }

    #[test]
    fn gpu_selection_lists_auto_adapters_duplicates_and_disconnected() {
        let adapters = [1, 2].map(|luid| super::GpuAdapter {
            luid,
            vendor_id: 0x10de,
            name: "RTX".into(),
        });
        assert_eq!(super::gpu_choices(&adapters, None).1, 0);
        let (labels, ix) = super::gpu_choices(&adapters, Some("RTX #2"));
        assert_eq!(ix, 2);
        assert_ne!(labels[1], labels[2]);

        let (labels, ix) = super::gpu_choices(&adapters, Some("Arc"));
        assert_eq!(ix, 3);
        assert!(labels[ix].contains("Arc"));
    }

    #[test]
    fn validates_bitrate_and_server_edits() {
        assert_eq!(super::bitrate_value("  "), Ok(None));
        for value in [0.5, 12.75, 50.] {
            assert_eq!(super::bitrate_value(&value.to_string()), Ok(Some(value)));
        }
        for invalid in ["0", "50.1", "NaN", "无"] {
            assert!(super::bitrate_value(invalid).is_err());
        }
        assert_eq!(
            super::server_value(" https://Relay.Example.com:7885/ ").unwrap(),
            "relay.example.com"
        );
    }

    #[test]
    fn accelerator_key_names() {
        // Built directly: `Keystroke::parse` treats some punctuation specially.
        let acc = |s: &str| {
            let (mods, key) = s.rsplit_once('-').filter(|(_, k)| !k.is_empty()).unwrap_or(("", s));
            let modifiers = gpui_kit::Modifiers {
                control: mods.contains("ctrl"),
                alt: mods.contains("alt"),
                shift: mods.contains("shift"),
                platform: mods.contains("platform"),
                function: false,
            };
            accelerator(&Keystroke {
                modifiers,
                key: key.into(),
                key_char: None,
            })
        };
        assert_eq!(acc("ctrl-escape").as_deref(), Some("Ctrl+Esc"));
        assert_eq!(acc("pageup").as_deref(), Some("PageUp"));
        assert_eq!(acc("space").as_deref(), Some("Space"));
        assert_eq!(acc("f").as_deref(), Some("F"));
        assert_eq!(acc("f24").as_deref(), Some("F24"));
        assert_eq!(acc("ctrl-;").as_deref(), Some("Ctrl+;"));
        assert_eq!(acc("ctrl-\\").as_deref(), Some("Ctrl+\\"));
        // gpui reports shift+` as `~` without the shift modifier.
        assert_eq!(acc("~").as_deref(), Some("Shift+`"));
        assert_eq!(acc("ctrl-?").as_deref(), Some("Ctrl+Shift+/"));
        assert_eq!(acc("shift-+").as_deref(), Some("Shift+="));
        assert_eq!(acc("platform-alt-m").as_deref(), Some("Alt+Win+M"));
        // Lone modifiers and unbindable keys.
        assert_eq!(acc("shift"), None);
        assert_eq!(acc("menu"), None);
    }
}
