//! Small Win32 helpers for things gpui 0.3 does not expose per window.
//!
//! Every function takes the raw `HWND` (as `isize`, from [`window_hwnd`]) and
//! only *posts* or applies attributes, never sending messages synchronously:
//! gpui's window procedure borrows the app, which the caller (inside an
//! `update`) already holds.

use gpui_kit::Window;
use windows::Win32::Foundation::HWND;

fn hwnd(h: isize) -> HWND {
    HWND(h as *mut std::ffi::c_void)
}

/// The window's `HWND`, if it is a Win32 window.
pub fn window_hwnd(window: &Window) -> Option<isize> {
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
pub fn set_window_visible(h: isize, visible: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{IsIconic, SW_HIDE, SW_RESTORE, SW_SHOW, ShowWindowAsync};
    let hwnd = hwnd(h);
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

/// Forces the dark DWM frame (1px border / shadow tint) regardless of the
/// system light/dark setting; gpui follows the OS theme, our UI is always dark.
#[allow(dead_code)] // TEMP until WP-stage/WP-chrome use it
pub fn enable_dark_frame(h: isize) {
    use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    use windows::core::BOOL;
    let on = BOOL(1);
    // SAFETY: attribute write on our own window; size matches the BOOL.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd(h),
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &on as *const BOOL as *const _,
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

/// Keeps the window above all non-topmost windows (or undoes that).
/// `SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE` sends no size/activate messages.
#[allow(dead_code)] // TEMP until WP-chrome uses it
pub fn set_always_on_top(h: isize, on_top: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };
    // SAFETY: z-order change on our own top-level window.
    unsafe {
        let _ = SetWindowPos(
            hwnd(h),
            Some(if on_top { HWND_TOPMOST } else { HWND_NOTOPMOST }),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}
