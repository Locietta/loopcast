//! Persistent user settings (`%APPDATA%\loopcast\config.toml`).
//!
//! CONTRACT (see docs/DESIGN.md): the struct layout is shared by WP-room (UI)
//! and WP-shell (persistence). Adding fields is fine (always `#[serde(default)]`);
//! renaming/removing needs orchestrator approval.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;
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
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            chat_open: true,
            close_to_tray: true,
            notification_sounds: true,
        }
    }
}

impl Settings {
    /// `%APPDATA%\loopcast\config.toml`.
    pub fn path() -> PathBuf {
        todo!("work package: shell")
    }

    /// Loads settings; a missing file yields defaults, a corrupt file is backed
    /// up next to it and defaults are returned (never fails the app start).
    pub fn load() -> Self {
        todo!("work package: shell")
    }

    /// Atomic write (temp file + rename).
    pub fn save(&self) -> Result<()> {
        todo!("work package: shell")
    }

    /// Moves `room` to the front of `recent_rooms` and sets `last_room`.
    pub fn remember_room(&mut self, _room: &str) {
        todo!("work package: shell")
    }
}
