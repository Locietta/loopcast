//! TEMPORARY shim — delete this file, its `mod` line in `main.rs` and the
//! `use crate::hotkeys_shim::HotkeysShim` line in `app.rs` once the shell
//! branch (fix/shell) is merged: it adds the inherent
//! `Hotkeys::take_errors(&mut self) -> Vec<String>` (startup failures of
//! individual bindings), which then takes precedence over this trait method.

use crate::shell::Hotkeys;

pub trait HotkeysShim {
    fn take_errors(&mut self) -> Vec<String>;
}

impl HotkeysShim for Hotkeys {
    fn take_errors(&mut self) -> Vec<String> {
        Vec::new()
    }
}
