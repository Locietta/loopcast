//! Direct3D 11 device shared by capture, colour conversion and the encoder.

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1, IDXGIFactory4,
};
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
    pub vendor_id: u32,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterSummary {
    pub luid: u64,
    pub vendor_id: u32,
    pub name: String,
}

/// Infers PCI vendor ID from an MFT friendly name when `MFT_ENUM_ADAPTER_LUID` is absent
/// (common on NVIDIA Optimus / hybrid iGPU + dGPU laptops).
pub fn vendor_id_from_name(name: &str) -> Option<u32> {
    let lower = name.to_ascii_lowercase();
    if lower.contains("nvidia") || lower.contains("nvenc") {
        Some(0x10DE)
    } else if lower.contains("intel") || lower.contains("quick sync") || lower.contains("qsv") {
        Some(0x8086)
    } else if lower.contains("amd") || lower.contains("radeon") || lower.contains("amf") {
        Some(0x1002)
    } else {
        None
    }
}

/// Orders DXGI hardware adapters by best match for an MFT:
/// 1) exact `preferred_luid` match, 2) vendor ID match from `mft_name`, 3) remaining adapters.
pub fn order_adapter_luids(adapters: &[AdapterSummary], preferred_luid: Option<u64>, mft_name: &str) -> Vec<u64> {
    let vendor = vendor_id_from_name(mft_name);
    let mut out = Vec::with_capacity(adapters.len() + 1);
    let mut push = |luid: u64| {
        if !out.contains(&luid) {
            out.push(luid);
        }
    };
    if let Some(luid) = preferred_luid {
        push(luid);
    }
    if let Some(vid) = vendor {
        for a in adapters {
            if a.vendor_id == vid {
                push(a.luid);
            }
        }
    }
    for a in adapters {
        push(a.luid);
    }
    out
}

/// Enumerates non-software DXGI hardware adapters on this system.
pub fn hardware_adapters() -> Result<Vec<AdapterSummary>> {
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory1()?;
        let mut out = Vec::new();
        let mut idx = 0u32;
        loop {
            let adapter = match factory.EnumAdapters1(idx) {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e).context("EnumAdapters1"),
            };
            idx += 1;
            let desc = adapter.GetDesc1()?;
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            let name = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .to_string();
            out.push(AdapterSummary {
                luid: luid_to_u64(desc.AdapterLuid),
                vendor_id: desc.VendorId,
                name,
            });
        }
        Ok(out)
    }
}

/// Returns candidate DXGI hardware adapter LUIDs ordered for `mft_name` / `preferred_luid`.
pub fn candidate_adapter_luids(preferred_luid: Option<u64>, mft_name: &str) -> Vec<Option<u64>> {
    let adapters = hardware_adapters().unwrap_or_default();
    let ordered = order_adapter_luids(&adapters, preferred_luid, mft_name);
    if ordered.is_empty() {
        vec![preferred_luid]
    } else {
        ordered.into_iter().map(Some).collect()
    }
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
                vendor_id: desc.VendorId,
                name,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_matching_prioritizes_dgpu_on_hybrid_laptops_when_luid_is_none() {
        let adapters = vec![
            AdapterSummary {
                luid: 100,
                vendor_id: 0x8086,
                name: "Intel(R) Iris(R) Xe Graphics".into(),
            },
            AdapterSummary {
                luid: 200,
                vendor_id: 0x10DE,
                name: "NVIDIA GeForce RTX 4060 Laptop GPU".into(),
            },
        ];
        // NVIDIA MFT reporting luid=None must pick adapter 200 (0x10DE) before iGPU 100.
        assert_eq!(
            order_adapter_luids(&adapters, None, "NVIDIA H.264 Encoder MFT"),
            vec![200, 100]
        );
        // Intel MFT picks iGPU 100 first, still keeping 200 as fallback.
        assert_eq!(
            order_adapter_luids(&adapters, None, "Intel® Quick Sync Video H.264 Encoder MFT"),
            vec![100, 200]
        );
        // Explicit LUID wins over vendor name.
        assert_eq!(
            order_adapter_luids(&adapters, Some(100), "NVIDIA H.264 Encoder MFT"),
            vec![100, 200]
        );
        // Unknown generic name tries adapters in DXGI order.
        assert_eq!(
            order_adapter_luids(&adapters, None, "Hardware H.264 MFT"),
            vec![100, 200]
        );
    }
}
