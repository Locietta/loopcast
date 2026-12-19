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

/// Whether the window is visible, not minimized, and currently in the foreground.
pub fn is_window_foreground(h: isize) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsIconic, IsWindowVisible};
    let hwnd = hwnd(h);
    // SAFETY: read-only Win32 queries on our own top-level window handle.
    unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() && GetForegroundWindow() == hwnd }
}

/// Keeps the window above all non-topmost windows (or undoes that).
/// `SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE` sends no size/activate messages.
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

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows::Win32::Foundation::{LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetClientRect, GetCursorPos, GetWindowRect, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCLIENT,
    HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, IDC_ARROW, IsIconic, IsWindowArranged, IsZoomed, LoadCursorW,
    SetCursor, WM_NCDESTROY, WM_NCHITTEST, WM_SETCURSOR, WM_SIZING, WMSZ_BOTTOM, WMSZ_BOTTOMLEFT, WMSZ_BOTTOMRIGHT,
    WMSZ_LEFT, WMSZ_RIGHT, WMSZ_TOP, WMSZ_TOPLEFT, WMSZ_TOPRIGHT, WindowFromPoint,
};

pub const MIN_CLIENT: (u32, u32) = (320, 180);

pub fn can_fit_stream(handle: isize) -> bool {
    let h = hwnd(handle);
    unsafe { !IsWindowArranged(h).as_bool() && !IsZoomed(h).as_bool() && !IsIconic(h).as_bool() }
}

// Only change the cursor while this window owns the point. Windows selects the
// appropriate cursor again on the next move (including moves into other apps).
pub fn set_cursor_hidden(handle: isize, hidden: bool) {
    unsafe {
        let mut point = POINT::default();
        if GetCursorPos(&mut point).is_ok() && WindowFromPoint(point) == hwnd(handle) {
            let cursor = if hidden {
                None
            } else {
                LoadCursorW(None, IDC_ARROW).ok()
            };
            SetCursor(cursor);
        }
    }
}

/// State the pop-out's window subclass reads.
#[derive(Default)]
struct PopoutState {
    /// Stream size, `width << 32 | height`.
    aspect: AtomicU64,
    /// Fullscreen idle: no cursor over the client area.
    cursor_hidden: AtomicBool,
}

pub struct StreamAspect(Arc<PopoutState>);

impl StreamAspect {
    pub fn install(handle: isize, width: u32, height: u32) -> Self {
        let aspect = Self(Arc::new(PopoutState::default()));
        aspect.set(width, height);
        let data = Box::into_raw(Box::new(aspect.0.clone()));
        // The HWND owns this reference until WM_NCDESTROY, even if gpui has
        // already released the view. A failed installation never takes ownership.
        unsafe {
            if !SetWindowSubclass(hwnd(handle), Some(popout_proc), 1, data as usize).as_bool() {
                drop(Box::from_raw(data));
                log::warn!("could not install pop-out aspect lock");
            }
        }
        aspect
    }

    pub fn set(&self, width: u32, height: u32) {
        self.0
            .aspect
            .store((u64::from(width) << 32) | u64::from(height), Ordering::Relaxed);
    }

    /// While hidden, `WM_SETCURSOR` over the client area keeps the cursor
    /// hidden (gpui restores its own cursor on every one that is not a
    /// mouse move). Call [`set_cursor_hidden`] as well for the change itself.
    pub fn set_cursor_hidden(&self, hidden: bool) {
        self.0.cursor_hidden.store(hidden, Ordering::Relaxed);
    }
}

/// Lets the resize borders win over a cached gpui Drag hitbox (the main
/// window's title bar), as the pop-out does.
pub fn install_border_hit_test(handle: isize) {
    // SAFETY: our own HWND, on its UI thread; no reference data.
    unsafe {
        if !SetWindowSubclass(hwnd(handle), Some(border_proc), 2, 0).as_bool() {
            log::warn!("could not install the resize border hit test");
        }
    }
}

/// The native resize border under the cursor, if any (not when maximized).
///
/// # Safety
/// `h` must be our window, on its UI thread.
unsafe fn border_hit(h: HWND, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    unsafe {
        if IsZoomed(h).as_bool() {
            return None;
        }
        // gpui checks the top grip, but a cached Drag hitbox can win
        // before DefWindowProc gets the side and bottom grips.
        let native = DefWindowProcW(h, WM_NCHITTEST, wp, lp);
        matches!(
            native.0 as u32,
            HTLEFT | HTRIGHT | HTBOTTOM | HTBOTTOMLEFT | HTBOTTOMRIGHT | HTTOP | HTTOPLEFT | HTTOPRIGHT
        )
        .then_some(native)
    }
}

unsafe extern "system" fn border_proc(
    h: HWND,
    message: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _data: usize,
) -> LRESULT {
    // SAFETY: only attached to our own HWND on its UI thread.
    unsafe {
        match message {
            WM_NCHITTEST => {
                if let Some(hit) = border_hit(h, wp, lp) {
                    return hit;
                }
            }
            WM_NCDESTROY => {
                let _ = RemoveWindowSubclass(h, Some(border_proc), id);
            }
            _ => {}
        }
        DefSubclassProc(h, message, wp, lp)
    }
}

unsafe extern "system" fn popout_proc(
    h: HWND,
    message: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    // SAFETY: only attached to our own HWND on its UI thread. Windows supplies a
    // writable outer RECT for WM_SIZING. Other messages keep gpui's procedure.
    unsafe {
        match message {
            WM_SIZING if lp.0 != 0 => {
                let packed = (&*(data as *const Arc<PopoutState>)).aspect.load(Ordering::Relaxed);
                let mut outer = RECT::default();
                let mut client = RECT::default();
                if GetWindowRect(h, &mut outer).is_ok() && GetClientRect(h, &mut client).is_ok() {
                    let delta = (
                        outer.right - outer.left - client.right,
                        outer.bottom - outer.top - client.bottom,
                    );
                    if lock_client_rect(
                        &mut *(lp.0 as *mut RECT),
                        wp.0 as u32,
                        ((packed >> 32) as u32, packed as u32),
                        delta,
                        GetDpiForWindow(h),
                    ) {
                        return LRESULT(1);
                    }
                }
            }
            WM_NCHITTEST => {
                if let Some(hit) = border_hit(h, wp, lp) {
                    return hit;
                }
            }
            WM_SETCURSOR
                if (lp.0 as u32 & 0xffff) == HTCLIENT
                    && (&*(data as *const Arc<PopoutState>))
                        .cursor_hidden
                        .load(Ordering::Relaxed) =>
            {
                SetCursor(None);
                return LRESULT(1);
            }
            WM_NCDESTROY => {
                let _ = RemoveWindowSubclass(h, Some(popout_proc), id);
                drop(Box::from_raw(data as *mut Arc<PopoutState>));
            }
            _ => {}
        }
        DefSubclassProc(h, message, wp, lp)
    }
}

fn lock_client_rect(rect: &mut RECT, edge: u32, frame: (u32, u32), delta: (i32, i32), dpi: u32) -> bool {
    if frame.0 == 0 || frame.1 == 0 {
        return false;
    }
    let aspect = f64::from(frame.0) / f64::from(frame.1);
    let width = f64::from(rect.right - rect.left - delta.0);
    let height = f64::from(rect.bottom - rect.top - delta.1);
    let scale = f64::from(dpi.max(1)) / 96.;
    let min_w = (f64::from(MIN_CLIENT.0) * scale).ceil();
    let min_h = (f64::from(MIN_CLIENT.1) * scale).ceil();
    let (cw, ch) = match edge {
        WMSZ_TOP | WMSZ_BOTTOM => {
            let h = height.max(min_h).max((min_w / aspect).ceil());
            ((h * aspect).round(), h)
        }
        WMSZ_LEFT | WMSZ_RIGHT | WMSZ_TOPLEFT | WMSZ_TOPRIGHT | WMSZ_BOTTOMLEFT | WMSZ_BOTTOMRIGHT => {
            // For corners project the pointer onto the aspect diagonal so
            // moving horizontally or vertically both move the dragged corner.
            let w = if matches!(edge, WMSZ_LEFT | WMSZ_RIGHT) {
                width
            } else {
                ((width * aspect + height) * aspect / (aspect * aspect + 1.)).round()
            };
            let w = w.max(min_w).max((min_h * aspect).ceil());
            (w, (w / aspect).round())
        }
        _ => return false,
    };
    let (w, h) = (cw as i32 + delta.0, ch as i32 + delta.1);
    if matches!(edge, WMSZ_LEFT | WMSZ_TOPLEFT | WMSZ_BOTTOMLEFT) {
        rect.left = rect.right - w;
    } else {
        rect.right = rect.left + w;
    }
    if matches!(edge, WMSZ_TOP | WMSZ_TOPLEFT | WMSZ_TOPRIGHT) {
        rect.top = rect.bottom - h;
    } else {
        rect.bottom = rect.top + h;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizing_preserves_client_aspect_minimum_and_opposite_anchor() {
        for dpi in [96, 144] {
            let delta = (16 * dpi as i32 / 96, 8 * dpi as i32 / 96);
            for edge in [
                WMSZ_LEFT,
                WMSZ_RIGHT,
                WMSZ_TOP,
                WMSZ_BOTTOM,
                WMSZ_TOPLEFT,
                WMSZ_TOPRIGHT,
                WMSZ_BOTTOMLEFT,
                WMSZ_BOTTOMRIGHT,
            ] {
                for frame in [(16, 9), (3, 4)] {
                    for width in [80, 771] {
                        let start = RECT {
                            left: -900,
                            top: 81,
                            right: -900 + width,
                            bottom: 374,
                        };
                        let mut rect = start;
                        assert!(lock_client_rect(&mut rect, edge, frame, delta, dpi));
                        let cw = rect.right - rect.left - delta.0;
                        let ch = rect.bottom - rect.top - delta.1;
                        assert!(cw >= (MIN_CLIENT.0 * dpi / 96) as i32 && ch >= (MIN_CLIENT.1 * dpi / 96) as i32);
                        assert!((cw * frame.1 as i32 - ch * frame.0 as i32).abs() <= frame.0.max(frame.1) as i32 / 2);
                        if matches!(edge, WMSZ_LEFT | WMSZ_TOPLEFT | WMSZ_BOTTOMLEFT) {
                            assert_eq!(rect.right, start.right);
                        } else {
                            assert_eq!(rect.left, start.left);
                        }
                        if matches!(edge, WMSZ_TOP | WMSZ_TOPLEFT | WMSZ_TOPRIGHT) {
                            assert_eq!(rect.bottom, start.bottom);
                        } else {
                            assert_eq!(rect.top, start.top);
                        }
                    }
                }
            }
        }
    }
}
