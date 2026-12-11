//! Windows.Graphics.Capture (WGC) of a monitor or a window into D3D11 textures.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface};

use crate::gpu::Gpu;
use crate::sources::CaptureTarget;

const POOL_BUFFERS: i32 = 3;
const PIXEL_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

pub struct Frame {
    pub texture: ID3D11Texture2D,
    /// Size of the captured content; the texture can be larger after a resize.
    pub content_width: u32,
    pub content_height: u32,
    pub arrived: Instant,
    // Keeps the pool buffer alive until the frame is dropped.
    _frame: Direct3D11CaptureFrame,
}

// SAFETY: the texture belongs to the multithread-protected device in `Gpu`, and
// Direct3D11CaptureFrame is an agile WinRT object.
unsafe impl Send for Frame {}

/// Latest-frame mailbox between the WGC callback thread and the encoder thread.
#[derive(Default)]
pub struct FrameSlot {
    frame: Mutex<Option<Frame>>,
    cv: Condvar,
    closed: AtomicBool,
    error: Mutex<Option<windows::core::Error>>,
}

impl FrameSlot {
    fn put(&self, f: Frame) {
        // Replacing an unconsumed frame drops it and returns its buffer to the pool.
        *self.frame.lock().unwrap() = Some(f);
        self.cv.notify_one();
    }

    /// Waits up to `timeout` for a frame newer than the last taken one.
    pub fn take(&self, timeout: Duration) -> Option<Frame> {
        let guard = self.frame.lock().unwrap();
        let (mut guard, _) = self
            .cv
            .wait_timeout_while(guard, timeout, |f| f.is_none() && !self.closed.load(Ordering::Relaxed))
            .unwrap();
        guard.take()
    }

    pub(crate) fn take_latest(&self) -> Option<Frame> {
        self.frame.lock().unwrap().take()
    }

    pub(crate) fn check_error(&self) -> Result<()> {
        if let Some(err) = self.error.lock().unwrap().take() {
            return Err(err).context("WGC frame callback");
        }
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
pub(crate) struct SourceClosed;

impl std::fmt::Display for SourceClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("capture target was closed")
    }
}

impl std::error::Error for SourceClosed {}

pub struct Capture {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    item: GraphicsCaptureItem,
    pub slot: Arc<FrameSlot>,
}

fn create_item(target: CaptureTarget) -> Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    unsafe {
        Ok(match target {
            CaptureTarget::Monitor(h) => interop
                .CreateForMonitor(HMONITOR(h as *mut _))
                .context("CreateForMonitor")?,
            CaptureTarget::Window(h) => interop
                .CreateForWindow(HWND(h as *mut _))
                .context("CreateForWindow (window gone or not capturable?)")?,
        })
    }
}

fn pool_size(size: SizeInt32) -> SizeInt32 {
    SizeInt32 {
        Width: size.Width.max(2),
        Height: size.Height.max(2),
    }
}

// windows-core represents S_OK with a null interface as Error::empty().
fn optional_frame<T>(result: windows::core::Result<T>) -> windows::core::Result<Option<T>> {
    match result {
        Err(err) if err.code().is_ok() => Ok(None),
        frame => frame.map(Some),
    }
}

/// Current size of a capture target, used to pick the encoder resolution up front.
pub fn target_size(target: CaptureTarget) -> Result<(u32, u32)> {
    let s = pool_size(create_item(target)?.Size()?);
    Ok((s.Width as u32, s.Height as u32))
}

impl Capture {
    pub fn start(gpu: &Gpu, target: CaptureTarget, cursor: bool, max_fps: u32) -> Result<Self> {
        let item = create_item(target)?;
        let dxgi: IDXGIDevice = gpu.device.cast()?;
        let inspectable: IInspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? };
        let device: IDirect3DDevice = inspectable.cast()?;

        let size = pool_size(item.Size()?);
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, PIXEL_FORMAT, POOL_BUFFERS, size)?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(cursor);
        // Both are optional: borderless needs Windows 11, the interval 24H2.
        let _ = session.SetIsBorderRequired(false);
        // A zero interval lets the encoder clock sample the latest compositor frame.
        let _ = session.SetMinUpdateInterval(TimeSpan {
            Duration: 10_000_000i64.checked_div(max_fps as i64).unwrap_or(0),
        });

        let slot = Arc::new(FrameSlot::default());
        let last_size = Mutex::new(size);
        {
            // IDirect3DDevice is an agile WinRT object but windows-rs does not mark it Send.
            struct AgileDevice(IDirect3DDevice);
            unsafe impl Send for AgileDevice {}
            unsafe impl Sync for AgileDevice {}
            impl AgileDevice {
                fn get(&self) -> &IDirect3DDevice {
                    &self.0
                }
            }
            let slot = slot.clone();
            let device = AgileDevice(device.clone());
            pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
                move |pool, _| {
                    let result: windows::core::Result<()> = (|| {
                        let Some(pool) = pool.as_ref() else { return Ok(()) };
                        let Some(frame) = optional_frame(pool.TryGetNextFrame())? else {
                            return Ok(());
                        };
                        let content = pool_size(frame.ContentSize()?);
                        {
                            let mut last = last_size.lock().unwrap();
                            if content.Width != last.Width || content.Height != last.Height {
                                // Resize: rebuild the buffers; this frame is still usable.
                                pool.Recreate(device.get(), PIXEL_FORMAT, POOL_BUFFERS, content)?;
                                *last = content;
                            }
                        }
                        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                        let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
                        slot.put(Frame {
                            texture,
                            content_width: content.Width as u32,
                            content_height: content.Height as u32,
                            arrived: Instant::now(),
                            _frame: frame,
                        });
                        Ok(())
                    })();
                    if let Err(err) = result {
                        *slot.error.lock().unwrap() = Some(err);
                        slot.closed.store(true, Ordering::Release);
                        slot.cv.notify_all();
                    }
                    Ok(())
                },
            ))?;
        }
        {
            let slot = slot.clone();
            item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
                move |_, _| {
                    slot.closed.store(true, Ordering::Relaxed);
                    slot.cv.notify_all();
                    Ok(())
                },
            ))?;
        }
        session.StartCapture()?;
        Ok(Self {
            session,
            pool,
            item,
            slot,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        self.item
            .Size()
            .map(|s| (s.Width as u32, s.Height as u32))
            .unwrap_or((0, 0))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::E_FAIL;
    use windows::core::Error;

    #[test]
    fn empty_arrival_can_be_followed_by_a_frame() {
        assert_eq!(optional_frame::<u8>(Err(Error::empty())).unwrap(), None);
        assert_eq!(optional_frame(Ok(42)).unwrap(), Some(42));
        assert_eq!(
            optional_frame::<u8>(Err(Error::from_hresult(E_FAIL)))
                .unwrap_err()
                .code(),
            E_FAIL
        );
    }

    #[test]
    fn pool_dimensions_have_independent_minimums() {
        for (w, h, expected) in [(0, 0, (2, 2)), (1, 300, (2, 300)), (640, 480, (640, 480))] {
            let size = pool_size(SizeInt32 { Width: w, Height: h });
            assert_eq!((size.Width, size.Height), expected);
        }
    }
}
