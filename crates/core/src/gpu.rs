//! Direct3D 11 device shared by capture, colour conversion and the encoder.

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory4};
use windows::core::Interface;

/// Packs a LUID the way Media Foundation stores `MFT_ENUM_ADAPTER_LUID`.
pub fn luid_to_u64(luid: LUID) -> u64 {
    ((luid.HighPart as u32 as u64) << 32) | luid.LowPart as u64
}

fn u64_to_luid(v: u64) -> LUID {
    LUID {
        LowPart: v as u32,
        HighPart: (v >> 32) as u32 as i32,
    }
}

#[derive(Clone)]
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub luid: u64,
    pub name: String,
}

// SAFETY: ID3D11Device is free-threaded, and the immediate context is guarded by
// ID3D11Multithread::SetMultithreadProtected, which `Gpu::new` always enables.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

impl Gpu {
    /// Creates a device on the adapter with `luid`, or on the default adapter.
    pub fn new(luid: Option<u64>) -> Result<Self> {
        unsafe {
            let adapter: IDXGIAdapter1 = match luid {
                Some(l) => {
                    let factory: IDXGIFactory4 = CreateDXGIFactory1()?;
                    factory.EnumAdapterByLuid(u64_to_luid(l)).context("EnumAdapterByLuid")?
                }
                None => {
                    let factory: IDXGIFactory4 = CreateDXGIFactory1()?;
                    factory.EnumAdapters1(0).context("EnumAdapters1(0)")?
                }
            };
            let desc = adapter.GetDesc1()?;
            let name = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .to_string();

            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice")?;
            let device = device.context("no D3D11 device")?;
            let context = context.context("no D3D11 context")?;
            let mt: ID3D11Multithread = device.cast()?;
            let _ = mt.SetMultithreadProtected(true);

            Ok(Self {
                device,
                context,
                luid: luid_to_u64(desc.AdapterLuid),
                name,
            })
        }
    }
}
