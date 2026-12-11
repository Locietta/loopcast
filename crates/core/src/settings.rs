//! Persistent user settings (`%APPDATA%\loopcast\config.toml`).
//!
//! CONTRACT (see docs/DESIGN.md): the struct layout is shared by WP-room (UI)
//! and WP-shell (persistence). Adding fields is fine (always `#[serde(default)]`);
//! renaming/removing needs orchestrator approval.

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::voice::{InputMode, VoiceConfig};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// LiveKit Meet site that issues tokens, e.g. `https://meet.example.com`.
    pub meet_url: String,
    pub display_name: String,
    pub last_room: String,
    /// Most recent first, at most 10.
    pub recent_rooms: Vec<String>,
    pub voice: VoiceSettings,
    pub share: ShareSettings,
    pub hotkeys: HotkeySettings,
    /// Per-person volumes keyed by display name (identities change every join).
    pub volumes: BTreeMap<String, VolumeSettings>,
    pub ui: UiSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            meet_url: String::new(),
            display_name: std::env::var("USERNAME").unwrap_or_default(),
            last_room: String::new(),
            recent_rooms: Vec::new(),
            voice: VoiceSettings::default(),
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
    PushToTalk,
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
                VoiceMode::PushToTalk => InputMode::PushToTalk,
                VoiceMode::AlwaysOn => InputMode::AlwaysOn,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShareAudio {
    /// The shared window's process tree (monitor shares fall back to system).
    App,
    /// Everything except loopcast itself.
    System,
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShareSettings {
    /// `Profile::label()` of the preset, e.g. "1080p30".
    pub profile: String,
    /// Overrides the preset bitrate when set.
    pub bitrate_mbps: Option<f32>,
    /// Encoder friendly name; `None` = automatic.
    pub encoder: Option<String>,
    pub cursor: bool,
    pub audio: ShareAudio,
}

impl Default for ShareSettings {
    fn default() -> Self {
        Self {
            profile: "1080p30".into(),
            bitrate_mbps: None,
            encoder: None,
            cursor: true,
            audio: ShareAudio::App,
        }
    }
}

/// Accelerator strings such as `"Ctrl+Shift+M"` or `"F13"`; `None` = unbound.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeySettings {
    pub toggle_mute: Option<String>,
    pub toggle_deafen: Option<String>,
    pub push_to_talk: Option<String>,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub chat_open: bool,
    /// Closing the main window hides it to the tray while in a room.
    pub close_to_tray: bool,
    pub notification_sounds: bool,
    /// The one-time "still connected in the tray" explanation was shown.
    pub tray_notice_shown: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            chat_open: true,
            close_to_tray: true,
            notification_sounds: true,
            tray_notice_shown: false,
        }
    }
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
    /// `%APPDATA%\loopcast\config.toml` (debug builds with
    /// `LOOPCAST_DEV_PROFILE=<p>`: `%APPDATA%\loopcast-dev-<p>\config.toml`).
    pub fn path() -> PathBuf {
        let dir = match dev_profile() {
            Some(p) => format!("loopcast-dev-{p}"),
            None => "loopcast".to_owned(),
        };
        dirs::config_dir()
            .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
            .unwrap_or_else(std::env::temp_dir)
            .join(dir)
            .join("config.toml")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::path())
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
            && let Ok(config) = toml::from_str(text)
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
        file.persist(path).context("无法替换配置文件")?;
        Ok(())
    }

    pub fn remember_room(&mut self, room: &str) {
        self.last_room = room.to_owned();
        self.recent_rooms.retain(|old| old != room);
        self.recent_rooms.insert(0, room.to_owned());
        self.recent_rooms.truncate(10);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_replace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings/config.toml");
        let mut settings = Settings::load_from(&path);
        assert_eq!(settings, Settings::default());
        settings.remember_room("周末");
        settings.voice.input_device = Some("麦克风 A".into());
        settings.save_to(&path).unwrap();
        assert_eq!(Settings::load_from(&path), settings);
        settings.voice.input_device = None;
        settings.save_to(&path).unwrap();
        assert_eq!(Settings::load_from(&path), settings);
    }

    #[test]
    fn tolerates_unknown_and_missing_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "future = 7\n[voice]\nnew_option = true\ninput_gain = 1.5\n").unwrap();
        let mut expected = Settings::default();
        expected.voice.input_gain = 1.5;
        assert_eq!(Settings::load_from(&path), expected);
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
    fn recent_rooms_move_to_front_and_expire() {
        let mut settings = Settings::default();
        for i in 0..12 {
            settings.remember_room(&i.to_string());
        }
        settings.remember_room("5");
        assert_eq!(settings.last_room, "5");
        assert_eq!(
            settings.recent_rooms,
            ["5", "11", "10", "9", "8", "7", "6", "4", "3", "2"]
        );
    }
}
