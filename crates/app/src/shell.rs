//! Desktop integration: tray icon, global hotkeys, single instance, logging.
//!
//! CONTRACT (see docs/DESIGN.md): signatures are shared by WP-room (caller,
//! owns the rest of the app) and WP-shell (implementation). Everything here is
//! independent of gpui; events are delivered over `futures` channels that the
//! UI drains with `cx.spawn`.
//!
//! Hotkeys contract:
//! - `Hotkeys::new(&bindings)` returns the worker and event receiver once the thread starts.
//!   Only a thread startup failure returns `Err`. Call `take_errors()` to drain startup binding errors.
//! - `update(&bindings)` applies every valid binding and disables failed or unset bindings.
//!   It returns `Err` naming all failed bindings in Chinese, or if the worker is unavailable.
//! - Save settings only on `Ok(())`. To revert a partial update, call `update(&previous_bindings)`.
#![allow(dead_code, unused_imports)]

#[path = "shell/accelerator.rs"]
mod accelerator;
#[path = "shell/hotkeys.rs"]
mod hotkeys;
#[path = "shell/instance.rs"]
mod instance;
#[path = "shell/links.rs"]
pub mod links;
#[path = "shell/logging.rs"]
mod logging;
#[path = "shell/notifications.rs"]
mod notifications;
#[path = "shell/tray.rs"]
mod tray;

pub use accelerator::normalize_accelerator;
pub use hotkeys::Hotkeys;
pub use instance::single_instance;
pub use logging::{init_logging, log_dir};
pub use notifications::Notifications;
pub use tray::Tray;

use futures::channel::mpsc::UnboundedReceiver;

pub enum Instance {
    /// We are the first instance; `activations` yields once per later launch
    /// attempt (the UI should show and focus the main window).
    Primary { activations: UnboundedReceiver<()> },
    /// Another instance is running and has been asked to show itself; exit now.
    Secondary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    ShowWindow,
    ToggleMute,
    ToggleDeafen,
    StopShare,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEvent {
    ToggleMute,
    ToggleDeafen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationEvent {
    OpenChat,
}
