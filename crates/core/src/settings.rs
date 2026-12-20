//! Portable settings stored beside the executable.

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::voice::{InputMode, VoiceConfig};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentRoom {
    pub server: String,
    pub room: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub relay_addr: String,
    /// Optional pinned TLS certificate SHA-256 hex fingerprint for `relay_addr`.
    pub relay_cert_sha256: Option<String>,
    pub display_name: String,
    pub photo: String,
    pub avatar: u8,
    pub last_relay_room: String,
    /// Most recent first, at most 10 (QUIC relay rooms).
    pub recent_relay_rooms: Vec<RecentRoom>,
    #[serde(alias = "voice")]
    pub audio: VoiceSettings,
    pub share: ShareSettings,
    pub hotkeys: HotkeySettings,
    /// Per-person volumes keyed by display name (identities change every join).
    pub volumes: BTreeMap<String, VolumeSettings>,
    pub ui: UiSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            relay_addr: crate::quic::DEFAULT_RELAY_SERVER.into(),
            relay_cert_sha256: None,
            photo: String::new(),
            avatar: 0,
            display_name: std::env::var("USERNAME").unwrap_or_default(),
            last_relay_room: String::new(),
            recent_relay_rooms: Vec::new(),
            audio: VoiceSettings::default(),
            share: ShareSettings::default(),
            hotkeys: HotkeySettings::default(),
            volumes: BTreeMap::new(),
            ui: UiSettings::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceMode {
    VoiceActivity,
    AlwaysOn,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceSettings {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    /// Linear, 0.0..=2.0.
    pub input_gain: f32,
    pub mode: VoiceMode,
    pub vad_threshold_db: f32,
    pub echo_cancellation: bool,
    pub noise_suppression: bool,
    pub auto_gain_control: bool,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            input_device: None,
            output_device: None,
            input_gain: 1.0,
            mode: VoiceMode::VoiceActivity,
            vad_threshold_db: -50.0,
            echo_cancellation: true,
            noise_suppression: true,
            auto_gain_control: true,
        }
    }
}

impl VoiceSettings {
    pub fn to_config(&self) -> VoiceConfig {
        VoiceConfig {
            input_device: self.input_device.clone(),
            output_device: self.output_device.clone(),
            echo_cancellation: self.echo_cancellation,
            noise_suppression: self.noise_suppression,
            auto_gain_control: self.auto_gain_control,
            mode: match self.mode {
                VoiceMode::VoiceActivity => InputMode::VoiceActivity {
                    threshold_db: self.vad_threshold_db,
                },
                VoiceMode::AlwaysOn => InputMode::AlwaysOn,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShareAudio {
    /// The shared window's process tree.
    App,
    /// Everything except loopcast itself.
    System,
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShareSettings {
    /// `Profile::label()` of the preset, e.g. "1080p30".
    #[serde(alias = "profile")]
    pub preset: String,
    /// Overrides the preset bitrate when set.
    pub bitrate_mbps: Option<f32>,
    pub cursor: bool,
    pub audio: ShareAudio,
    /// Only explicit opt-in enables system playback for monitor shares.
    pub screen_audio: bool,
    /// Preferred DXGI hardware adapter key (see [`crate::gpu::adapter_key`]);
    /// `None` selects automatically.
    pub gpu: Option<String>,
}

impl Default for ShareSettings {
    fn default() -> Self {
        Self {
            preset: "1080p30".into(),
            bitrate_mbps: None,
            cursor: true,
            audio: ShareAudio::App,
            screen_audio: false,
            gpu: None,
        }
    }
}

/// Accelerator strings such as `"Ctrl+Shift+M"` or `"F13"`; `None` = unbound.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeySettings {
    pub toggle_mute: Option<String>,
    pub toggle_deafen: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VolumeSettings {
    pub voice: f32,
    pub stream: f32,
}

impl Default for VolumeSettings {
    fn default() -> Self {
        Self {
            voice: 1.0,
            stream: 1.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CloseAction {
    Ask,
    Tray,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub chat_open: bool,
    pub focus_audio: bool,
    pub join_muted: bool,
    /// Main window close behavior while in a room.
    pub close_action: CloseAction,
    pub confirm_live_exit: bool,
    pub notification_sounds: bool,
    /// Show a Windows toast notification for incoming room chat messages.
    pub chat_notifications: bool,
    pub auto_update: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            chat_open: false,
            focus_audio: false,
            join_muted: false,
            close_action: CloseAction::Ask,
            confirm_live_exit: true,
            notification_sounds: true,
            chat_notifications: true,
            auto_update: true,
        }
    }
}

/// Removes an enum value this build cannot read (written by a newer build or by
/// hand), so only that field falls back to its default instead of the whole
/// profile being reset.
fn drop_unknown<T: serde::de::DeserializeOwned>(table: &mut toml::Table, section: &str, key: &str) -> bool {
    let Some(section) = table.get_mut(section).and_then(|v| v.as_table_mut()) else {
        return false;
    };
    let unknown = section.get(key).is_some_and(|v| v.clone().try_into::<T>().is_err());
    if unknown {
        section.remove(key);
    }
    unknown
}

/// Debug builds only: `LOOPCAST_DEV_PROFILE=<name>` (ASCII alphanumerics,
/// `-`, `_`) isolates settings and the single-instance lock, so several dev
/// copies of the app can run side by side without touching the real profile.
pub fn dev_profile() -> Option<String> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var("LOOPCAST_DEV_PROFILE")
        .ok()
        .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
}

impl Settings {
    /// Resolve against the executable, even when launched via a shortcut or a Scoop shim.
    pub fn directory() -> PathBuf {
        let exe = std::env::current_exe().expect("Windows executable path");
        let root = exe.parent().expect("executable directory");
        match dev_profile() {
            Some(profile) => root.join("profiles").join(profile),
            None => root.to_owned(),
        }
    }

    pub fn path() -> PathBuf {
        Self::directory().join("config/config.toml")
    }

    pub fn load() -> Self {
        let path = Self::path();
        if !cfg!(debug_assertions)
            && let Some(old) = dirs::config_dir()
        {
            Self::import_legacy(&path, &old.join("loopcast/config.toml"));
        }
        Self::load_from(&path)
    }

    fn import_legacy(path: &Path, old: &Path) {
        if !matches!(path.try_exists(), Ok(false)) || !old.is_file() {
            return;
        }
        let import = || -> Result<()> {
            let bytes = fs::read(old)?;
            // An invalid legacy profile must not be moved, logged or silently overwritten.
            let text = std::str::from_utf8(&bytes).context("invalid legacy config")?;
            let settings = Self::parse(text).context("invalid legacy config")?;
            let migrated = toml::to_string_pretty(&settings)?;
            let parent = path.parent().context("missing settings directory")?;
            fs::create_dir_all(parent)?;
            let mut file = tempfile::NamedTempFile::new_in(parent)?;
            file.write_all(migrated.as_bytes())?;
            file.as_file().sync_all()?;
            file.persist_noclobber(path)?;
            Ok(())
        };
        match import() {
            Ok(()) => log::info!("imported previous settings into portable profile"),
            Err(e) => log::warn!("could not import previous settings: {e}"),
        }
    }

    fn parse(text: &str) -> Result<Self> {
        let mut table = toml::from_str::<toml::Table>(text)?;
        // A former hold-to-talk user, or a mode from a newer build, must never
        // start broadcasting.
        let section = if table.contains_key("audio") { "audio" } else { "voice" };
        let unknown_mode = drop_unknown::<VoiceMode>(&mut table, section, "mode");
        drop_unknown::<ShareAudio>(&mut table, "share", "audio");
        // Seeing the old tray notice was not consent to skip future prompts.
        let legacy_quit = table.get("ui").is_some_and(|ui| {
            ui.get("close_action").is_none() && ui.get("close_to_tray").and_then(|v| v.as_bool()) == Some(false)
        });
        drop_unknown::<CloseAction>(&mut table, "ui", "close_action");
        // Old profiles only recorded names. Bind them once to the saved endpoint.
        let saved_server = table
            .get("relay_addr")
            .and_then(|v| v.as_str())
            .unwrap_or(crate::quic::DEFAULT_RELAY_SERVER);
        let server = crate::quic::normalize_relay_server(saved_server);
        if let Some(rooms) = table.get_mut("recent_relay_rooms").and_then(|v| v.as_array_mut()) {
            rooms.retain_mut(|entry| {
                if let Some(room) = entry.as_str() {
                    let Some(server) = &server else { return false };
                    *entry = toml::Value::Table(toml::Table::from_iter([
                        ("room".into(), toml::Value::String(room.to_owned())),
                        ("server".into(), toml::Value::String(server.clone())),
                    ]));
                }
                true
            });
        }
        let mut settings: Self = table.try_into()?;
        if !loopcast_proto::valid_photo(&settings.photo) {
            settings.photo.clear();
        }
        settings.recent_relay_rooms.retain_mut(|entry| {
            let Some(server) = crate::quic::normalize_relay_server(&entry.server) else {
                return false;
            };
            entry.server = server;
            true
        });
        if legacy_quit {
            settings.ui.close_action = CloseAction::Quit;
        }
        settings.ui.join_muted |= unknown_mode;
        Ok(settings)
    }

    fn load_from(path: &Path) -> Self {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) => {
                if e.kind() != ErrorKind::NotFound {
                    log::warn!("无法读取配置 {}：{e}", path.display());
                }
                return Self::default();
            }
        };
        if let Ok(text) = std::str::from_utf8(&bytes)
            && let Ok(config) = Self::parse(text)
        {
            return config;
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let backup = path.with_extension(format!("toml.bad-{stamp}"));
        match fs::rename(path, &backup) {
            Ok(()) => log::warn!("配置损坏，原文件已保存至 {}", backup.display()),
            Err(e) => log::warn!("无法备份损坏的配置 {}：{e}", path.display()),
        }
        Self::default()
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::path())
    }

    fn save_to(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self).context("无法序列化配置")?;
        let dir = path.parent().context("配置目录无效")?;
        fs::create_dir_all(dir).context("无法创建配置目录")?;
        let mut file = tempfile::NamedTempFile::new_in(dir).context("无法创建临时配置文件")?;
        file.write_all(text.as_bytes()).context("无法写入配置")?;
        file.as_file().sync_all().context("无法同步配置")?;
        // A virus scanner or indexer may briefly hold the old file open
        // (ACCESS_DENIED / SHARING_VIOLATION on Windows): retry a little.
        let mut file = file;
        for attempt in 1.. {
            match file.persist(path) {
                Ok(_) => break,
                Err(e) if attempt < 5 => {
                    log::debug!("replacing {} (attempt {attempt}): {}", path.display(), e.error);
                    file = e.file;
                    std::thread::sleep(Duration::from_millis(50 * attempt));
                }
                Err(e) => return Err(e.error).context("无法替换配置文件"),
            }
        }
        Ok(())
    }

    pub fn remember_relay_room(&mut self, server: &str, room: &str) {
        if crate::quic::normalize_relay_server(&self.relay_addr).as_deref() == Some(server) {
            self.last_relay_room = room.to_owned();
        }
        let entry = RecentRoom {
            server: server.to_owned(),
            room: room.to_owned(),
        };
        self.recent_relay_rooms.retain(|old| old != &entry);
        self.recent_relay_rooms.insert(0, entry);
        self.recent_relay_rooms.truncate(10);
    }

    pub fn forget_relay_room(&mut self, entry: &RecentRoom) {
        self.recent_relay_rooms.retain(|old| old != entry);
        if self.last_relay_room == entry.room
            && crate::quic::normalize_relay_server(&self.relay_addr).as_deref() == Some(&entry.server)
        {
            self.last_relay_room.clear();
        }
    }
}

/// Writes settings on one background thread, latest wins: a save replaces
/// any save that has not started yet, so an older snapshot can never land
/// after a newer one and writes never race each other.
#[derive(Clone)]
pub struct SettingsWriter {
    inner: Arc<WriterInner>,
}

struct WriterInner {
    state: Mutex<WriterState>,
    changed: Condvar,
}

#[derive(Default)]
struct WriterState {
    pending: Option<Settings>,
    writing: bool,
    /// Completed writes (tests).
    written: u64,
}

impl SettingsWriter {
    /// Writer for [`Settings::path`].
    pub fn new() -> Self {
        Self::with_path(Settings::path())
    }

    fn with_path(path: PathBuf) -> Self {
        let inner = Arc::new(WriterInner {
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let worker = inner.clone();
        let spawned = std::thread::Builder::new()
            .name("loopcast-settings".into())
            .spawn(move || worker.run(&path));
        if let Err(e) = spawned {
            log::error!("settings writer thread: {e}");
        }
        Self { inner }
    }

    /// Queues `settings` for writing, replacing a queued older version.
    pub fn save(&self, settings: Settings) {
        self.inner.state.lock().unwrap().pending = Some(settings);
        self.inner.changed.notify_all();
    }

    /// Waits until everything queued is on disk; false on timeout.
    pub fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.inner.state.lock().unwrap();
        while state.pending.is_some() || state.writing {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = self.inner.changed.wait_timeout(state, left).unwrap().0;
        }
        true
    }
}

impl Default for SettingsWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl WriterInner {
    fn run(&self, path: &Path) {
        loop {
            let settings = {
                let mut state = self.state.lock().unwrap();
                loop {
                    if let Some(s) = state.pending.take() {
                        state.writing = true;
                        break s;
                    }
                    state = self.changed.wait(state).unwrap();
                }
            };
            if let Err(e) = settings.save_to(path) {
                log::warn!("saving settings: {e:#}");
            }
            let mut state = self.state.lock().unwrap();
            state.writing = false;
            state.written += 1;
            drop(state);
            self.changed.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn screen_audio_is_independent_of_window_audio() {
        for mode in ["app", "system", "none"] {
            let mut settings = Settings::parse(&format!("[share]\naudio = '{mode}'")).unwrap();
            assert!(!settings.share.screen_audio);
            settings.share.screen_audio = true;
            let saved = toml::to_string(&settings).unwrap();
            assert_eq!(Settings::parse(&saved).unwrap().share, settings.share);
        }
    }

    #[test]
    fn close_action_requires_an_explicit_preference() {
        let old = Settings::parse("[ui]\nclose_to_tray = true\ntray_notice_shown = true").unwrap();
        assert_eq!(old.ui.close_action, CloseAction::Ask);
        let quit = Settings::parse("[ui]\nclose_to_tray = false").unwrap();
        assert_eq!(quit.ui.close_action, CloseAction::Quit);
        let unknown = Settings::parse("[ui]\nclose_action = 'other'\nchat_open = true").unwrap();
        assert!(unknown.ui.chat_open);
        assert_eq!(unknown.ui.close_action, CloseAction::Ask);
        let mut settings = Settings::default();
        assert_eq!(settings.ui.close_action, CloseAction::Ask);
        for action in [CloseAction::Tray, CloseAction::Quit, CloseAction::Ask] {
            settings.ui.close_action = action;
            let saved = toml::to_string(&settings).unwrap();
            assert_eq!(Settings::parse(&saved).unwrap().ui.close_action, action);
        }
    }

    #[test]
    fn legacy_hold_key_migrates_to_muted_voice_activity() {
        let old = r#"
            display_name = "小林"
            [voice]
            mode = "push-to-talk"
            echo_cancellation = false
            [hotkeys]
            push_to_talk = "Mouse4"
            toggle_mute = "Ctrl+M"
            [ui]
            chat_open = true
        "#;
        let migrated = Settings::parse(old).unwrap();
        assert_eq!(migrated.audio.mode, VoiceMode::VoiceActivity);
        assert!(migrated.ui.join_muted && migrated.ui.chat_open);
        assert!(!migrated.audio.echo_cancellation);
        assert_eq!(migrated.hotkeys.toggle_mute.as_deref(), Some("Ctrl+M"));
        assert_eq!(migrated.display_name, "小林");
        let saved = toml::to_string(&migrated).unwrap();
        assert!(!saved.contains("push_to_talk"));
        assert_eq!(Settings::parse(&saved).unwrap(), migrated);
        assert!(
            !Settings::parse(&old.replace("push-to-talk", "always-on"))
                .unwrap()
                .ui
                .join_muted
        );
    }

    use super::*;

    #[test]
    fn round_trip_and_replace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings/config.toml");
        let mut settings = Settings::load_from(&path);
        assert_eq!(settings, Settings::default());
        settings.remember_relay_room(crate::quic::DEFAULT_RELAY_SERVER, "周末");
        settings.audio.input_device = Some("麦克风 A".into());
        settings.share.gpu = Some("NVIDIA GeForce RTX 4070 Laptop GPU".into());
        settings.save_to(&path).unwrap();
        assert_eq!(Settings::load_from(&path), settings);
        settings.audio.input_device = None;
        settings.share.gpu = None;
        settings.save_to(&path).unwrap();
        assert_eq!(Settings::load_from(&path), settings);
    }

    #[test]
    fn tolerates_unknown_and_missing_fields() {
        let text = "future = 7\n[voice]\nnew_option = true\ninput_gain = 1.5\n";
        let mut expected = Settings::default();
        expected.audio.input_gain = 1.5;
        assert_eq!(Settings::parse(text).unwrap(), expected);

        // Unknown enum values from a newer build only reset that field.
        let newer =
            "display_name = '小林'\n[audio]\nmode = 'hold-key'\n[share]\naudio = 'game-and-mic'\ncursor = false\n";
        let loaded = Settings::parse(newer).unwrap();
        assert_eq!(loaded.display_name, "小林");
        assert_eq!(loaded.audio.mode, VoiceMode::VoiceActivity);
        assert!(loaded.ui.join_muted);
        assert_eq!(loaded.share.audio, ShareAudio::App);
        assert!(!loaded.share.cursor);
    }

    #[test]
    fn portable_profile_imports_once_and_preserves_user_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("legacy.toml");
        let path = dir.path().join("config/config.toml");
        let legacy = "meet_url = 'https://old.invalid'\nlast_room = 'stale'\ndisplay_name = 'original'\n[share]\np2p_upload_mbps = 32.0\n[ui]\njoin_muted = true\n";
        fs::write(&old, legacy).unwrap();
        Settings::import_legacy(&path, &old);
        let written = fs::read_to_string(&path).unwrap();
        for obsolete in ["meet_url", "last_room", "p2p_upload_mbps"] {
            assert!(!written.contains(obsolete), "imported config kept {obsolete}");
        }
        let mut loaded = Settings::load_from(&path);
        assert_eq!(loaded.display_name, "original");
        assert!(loaded.ui.auto_update && loaded.ui.join_muted);
        loaded.ui.auto_update = false;
        loaded.save_to(&path).unwrap();
        Settings::import_legacy(&path, &old);
        assert_eq!(Settings::load_from(&path), loaded);
        assert_eq!(fs::read_to_string(old).unwrap(), legacy);
        assert!(Settings::path().starts_with(std::env::current_exe().unwrap().parent().unwrap()));
    }

    #[test]
    fn backs_up_corrupt_files_verbatim() {
        for bytes in [b"[broken".as_slice(), &[0xff]] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            fs::write(&path, bytes).unwrap();
            assert_eq!(Settings::load_from(&path), Settings::default());
            assert!(!path.exists());
            let backup = dir.path().read_dir().unwrap().next().unwrap().unwrap();
            assert!(backup.file_name().to_string_lossy().starts_with("config.toml.bad-"));
            assert_eq!(fs::read(backup.path()).unwrap(), bytes);
        }
    }

    #[test]
    fn writer_is_latest_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Queue both saves before starting the worker so they always overlap.
        let writer = SettingsWriter {
            inner: Arc::new(WriterInner {
                state: Mutex::default(),
                changed: Condvar::new(),
            }),
        };
        let save = |room: &str| {
            writer.save(Settings {
                last_relay_room: room.into(),
                ..Settings::default()
            })
        };
        save("old");
        save("latest");
        let worker = writer.inner.clone();
        let output = path.clone();
        std::thread::spawn(move || worker.run(&output));
        let timeout = Duration::from_secs(3);
        assert!(writer.flush(timeout));
        assert_eq!(writer.inner.state.lock().unwrap().written, 1);
        assert_eq!(Settings::load_from(&path).last_relay_room, "latest");

        save("again");
        assert!(writer.flush(timeout));
        assert_eq!(Settings::load_from(&path).last_relay_room, "again");
        // Only the config file is left (no temp files).
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn legacy_v03_preserves_audio_and_preset_without_obsolete_fields() {
        let text = r#"
            meet_url = "https://example.invalid"
            last_room = "old"
            recent_rooms = ["old"]
            display_name = "小林"
            relay_addr = "example.invalid"
            last_relay_room = "current"
            recent_relay_rooms = ["current"]
            [voice]
            input_gain = 1.5
            [share]
            profile = "1080p60"
            bitrate_mbps = 8.0
            encoder = "legacy"
            p2p_upload_mbps = 32.0
        "#;
        let settings = Settings::parse(text).unwrap();
        assert_eq!(settings.display_name, "小林");
        assert_eq!(settings.recent_relay_rooms[0].room, "current");
        assert_eq!(settings.recent_relay_rooms[0].server, "example.invalid");
        assert_eq!(settings.audio.input_gain, 1.5);
        assert_eq!(settings.share.preset, "1080p60");
        assert_eq!(settings.share.bitrate_mbps, Some(8.0));
        let saved = toml::to_string(&settings).unwrap();
        for obsolete in ["meet_url", "recent_rooms", "last_room", "encoder", "p2p_upload_mbps"] {
            assert!(!saved.contains(obsolete));
        }
        assert_eq!(Settings::parse(&saved).unwrap(), settings);
    }

    #[test]
    fn same_name_on_two_servers_round_trips_and_forgets_independently() {
        let mut settings = Settings {
            relay_addr: "a.example".into(),
            ..Settings::default()
        };
        settings.remember_relay_room("a.example", "周末");
        settings.remember_relay_room("b.example:8443", "周末");
        let mut saved = Settings::parse(&toml::to_string(&settings).unwrap()).unwrap();
        assert_eq!(saved, settings);
        assert_eq!(saved.recent_relay_rooms.len(), 2);
        saved.forget_relay_room(&settings.recent_relay_rooms[0]);
        assert_eq!(saved.last_relay_room, "周末");
        assert_eq!(saved.recent_relay_rooms[0].server, "a.example");
        saved.forget_relay_room(&settings.recent_relay_rooms[1]);
        assert!(saved.last_relay_room.is_empty() && saved.recent_relay_rooms.is_empty());
    }

    #[test]
    fn recent_rooms_move_to_front_and_expire() {
        let mut settings = Settings::default();
        for i in 0..12 {
            settings.remember_relay_room(crate::quic::DEFAULT_RELAY_SERVER, &i.to_string());
        }
        settings.remember_relay_room(crate::quic::DEFAULT_RELAY_SERVER, "5");
        assert_eq!(settings.last_relay_room, "5");
        assert_eq!(
            settings
                .recent_relay_rooms
                .iter()
                .map(|r| r.room.as_str())
                .collect::<Vec<_>>(),
            ["5", "11", "10", "9", "8", "7", "6", "4", "3", "2"]
        );
    }
}
