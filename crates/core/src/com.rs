use std::marker::PhantomData;

use anyhow::Result;
use windows::Win32::System::Com::{CO_MTA_USAGE_COOKIE, CoDecrementMTAUsage, CoIncrementMTAUsage};

// CoUninitialize must run on the same thread as CoInitializeEx.
pub(crate) struct Apartment(PhantomData<*mut ()>);

impl Apartment {
    pub(crate) fn enter() -> Result<Self> {
        wasapi::initialize_mta().ok()?;
        Ok(Self(PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: one successful initialization on this thread. WASAPI objects are scoped inside it.
        unsafe { wasapi::deinitialize() }
    }
}

pub(crate) struct MtaUsage(CO_MTA_USAGE_COOKIE);

impl MtaUsage {
    pub(crate) fn acquire() -> Result<Self> {
        Ok(Self(unsafe { CoIncrementMTAUsage()? }))
    }
}

// SAFETY: COM explicitly allows increment and decrement on different threads.
unsafe impl Send for MtaUsage {}
unsafe impl Sync for MtaUsage {}
impl Drop for MtaUsage {
    fn drop(&mut self) {
        let _ = unsafe { CoDecrementMTAUsage(self.0) };
    }
}
