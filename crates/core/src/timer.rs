//! Process-wide ref-counted 1 ms Windows multimedia timer resolution guard
//! and MMCSS thread priority registration helpers.
//!
//! Windows 11 scopes `timeBeginPeriod` per process and defaults to 15.625 ms
//! ticks when no active request is held, which quantizes 60 fps encode pacing,
//! 1–3 ms QUIC datagram scheduler/NACK wakes, and A/V sync waits.

use std::sync::Mutex;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW};
use windows::core::{PCWSTR, w};

#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(u_period: u32) -> u32;
    fn timeEndPeriod(u_period: u32) -> u32;
}

static ACTIVE_GUARDS: Mutex<usize> = Mutex::new(0);

/// Holds a 1 ms Windows timer resolution request until dropped.
pub struct HighResTimerGuard {
    acquired: bool,
}

impl HighResTimerGuard {
    pub fn acquire() -> Self {
        let mut count = ACTIVE_GUARDS.lock().unwrap();
        if *count == 0 {
            // TIMERR_NOERROR == 0
            if unsafe { timeBeginPeriod(1) } != 0 {
                return Self { acquired: false };
            }
        }
        *count += 1;
        Self { acquired: true }
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if !self.acquired {
            return;
        }
        let mut count = ACTIVE_GUARDS.lock().unwrap();
        *count = count.saturating_sub(1);
        if *count == 0 {
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}

/// RAII guard for Windows MMCSS thread scheduling (`AvSetMmThreadCharacteristicsW`).
pub struct MmcssGuard {
    handle: Option<HANDLE>,
}

impl MmcssGuard {
    fn enter(task: PCWSTR) -> Self {
        let mut index = 0u32;
        let handle = unsafe { AvSetMmThreadCharacteristicsW(task, &mut index) }.ok();
        Self { handle }
    }

    /// Registers the current thread with the Windows `"Capture"` MMCSS profile.
    pub fn capture() -> Self {
        Self::enter(w!("Capture"))
    }

    /// Registers the current thread with the Windows `"Pro Audio"` MMCSS profile.
    pub fn pro_audio() -> Self {
        Self::enter(w!("Pro Audio"))
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_guards_balance_refcount() {
        let g1 = HighResTimerGuard::acquire();
        let g2 = HighResTimerGuard::acquire();
        assert!(g1.acquired && g2.acquired);
        drop(g1);
        drop(g2);
    }
}
