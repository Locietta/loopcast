use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;

use anyhow::{Context, Result, bail};
use futures::channel::mpsc;
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{CreateMutexW, CreateSemaphoreW, ReleaseSemaphore, WaitForSingleObject};

use super::Instance;

fn own(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: the caller transfers its newly created kernel handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

pub fn single_instance() -> Result<Instance> {
    // Open the counting semaphore first: even simultaneous launches can signal
    // before the primary starts waiting, and rapid activations do not coalesce.
    let suffix = loopcast_core::settings::dev_profile()
        .map(|p| format!("-dev-{p}"))
        .unwrap_or_default();
    let wide = |name: &str| -> Vec<u16> { format!("Local\\{name}{suffix}").encode_utf16().chain([0]).collect() };
    let (semaphore_name, mutex_name) = (wide("loopcast-activation"), wide("loopcast-desktop"));
    let semaphore = own(unsafe { CreateSemaphoreW(null(), 0, i32::MAX, semaphore_name.as_ptr()) })
        .context("无法创建窗口唤醒信号")?;
    let raw = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
    let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let guard = own(raw).context("无法创建单实例互斥体")?;
    if existed {
        if unsafe { ReleaseSemaphore(semaphore.as_raw_handle(), 1, std::ptr::null_mut()) } == 0 {
            bail!("无法唤醒主窗口：{}", io::Error::last_os_error());
        }
        return Ok(Instance::Secondary);
    }

    let (tx, activations) = mpsc::unbounded();
    std::thread::Builder::new()
        .name("loopcast-activation".into())
        .spawn(move || {
            let _guard = guard;
            while !tx.is_closed() {
                match unsafe { WaitForSingleObject(semaphore.as_raw_handle(), 1000) } {
                    WAIT_OBJECT_0 => {
                        if tx.unbounded_send(()).is_err() {
                            break;
                        }
                    }
                    WAIT_TIMEOUT => (),
                    _ => {
                        log::error!("等待窗口唤醒信号失败：{}", io::Error::last_os_error());
                        break;
                    }
                }
            }
        })
        .context("无法启动窗口唤醒线程")?;
    Ok(Instance::Primary { activations })
}
