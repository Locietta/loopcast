//! Desktop integration: tray icon, global hotkeys, single instance, logging.
//!
//! CONTRACT (see docs/DESIGN.md): signatures are shared by WP-room (caller,
//! owns the rest of the app) and WP-shell (implementation). Everything here is
//! independent of gpui; events are delivered over `futures` channels that the
//! UI drains with `cx.spawn`.
#![allow(dead_code)]

use anyhow::Result;
use futures::channel::mpsc::UnboundedReceiver;
use loopcast_core::settings::HotkeySettings;

/// Initializes `log` to stderr (debug builds) and a rotating file under
/// `%LOCALAPPDATA%\loopcast\logs`. Default filter `info,libwebrtc=off,livekit=warn`,
/// overridable by `RUST_LOG`. Call once, first thing in `main`.
pub fn init_logging() {
    todo!("work package: shell")
}

/// Directory containing the log files (for a "打开日志目录" button).
pub fn log_dir() -> std::path::PathBuf {
    todo!("work package: shell")
}

pub enum Instance {
    /// We are the first instance; `activations` yields once per later launch
    /// attempt (the UI should show and focus the main window).
    Primary { activations: UnboundedReceiver<()> },
    /// Another instance is running and has been asked to show itself; exit now.
    Secondary,
}

/// Single-instance guard (named mutex + a way to signal the primary).
pub fn single_instance() -> Result<Instance> {
    todo!("work package: shell")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    ShowWindow,
    ToggleMute,
    ToggleDeafen,
    Leave,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrayState {
    pub in_room: bool,
    pub room: String,
    pub muted: bool,
    pub deafened: bool,
    pub sharing: bool,
}

/// Notification-area icon with a context menu; left click = ShowWindow.
/// Must be created and used on the UI (main) thread.
pub struct Tray {
    // Implementation-defined fields.
}

impl Tray {
    pub fn new() -> Result<(Self, UnboundedReceiver<TrayEvent>)> {
        todo!("work package: shell")
    }

    /// Updates tooltip, icon variant (idle / in room / muted / sharing) and menu checks.
    pub fn set_state(&mut self, _state: &TrayState) {
        todo!("work package: shell")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEvent {
    ToggleMute,
    ToggleDeafen,
    /// Push-to-talk key went down (`true`) or up (`false`); works while
    /// another app (e.g. a fullscreen game) has focus.
    PushToTalk(bool),
}

/// System-wide hotkeys. Bindings are accelerator strings, see `HotkeySettings`.
pub struct Hotkeys {
    // Implementation-defined fields.
}

impl Hotkeys {
    pub fn new(_bindings: &HotkeySettings) -> Result<(Self, UnboundedReceiver<HotkeyEvent>)> {
        todo!("work package: shell")
    }

    /// Rebinds; returns a user-facing error for unparsable or already-taken keys.
    pub fn update(&mut self, _bindings: &HotkeySettings) -> Result<()> {
        todo!("work package: shell")
    }
}

/// Parses/normalizes an accelerator string (e.g. "ctrl+shift+m" -> "Ctrl+Shift+M").
pub fn normalize_accelerator(_s: &str) -> Result<String> {
    todo!("work package: shell")
}
