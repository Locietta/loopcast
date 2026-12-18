//! Direct3D 11 device shared by capture, colour conversion and the encoder.

use anyhow::{Context, Result};
use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_ADAPTERTYPE, D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID, D3DKMT_QUERYADAPTERINFO, D3DKMTCloseAdapter,
    D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo, KMTQAITYPE_ADAPTERTYPE,
};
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

/// A non-software DXGI hardware adapter enumerated on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuAdapter {
    pub luid: u64,
    pub vendor_id: u32,
    pub name: String,
}

/// Alias retained for internal adapter ordering callers.
pub type AdapterSummary = GpuAdapter;

/// Stable reboot-safe identifier for `adapters[index]`.
///
/// DXGI LUIDs are regenerated on every Windows boot, so preferences persist the
/// adapter's exact DXGI description (appending ` #2`, ` #3`, ... only when
/// multiple identical GPUs share the same name).
pub fn adapter_key(adapters: &[GpuAdapter], index: usize) -> String {
    let adapter = &adapters[index];
    let occurrence = adapters[..index]
        .iter()
        .filter(|other| other.name == adapter.name)
        .count();
    if occurrence == 0 {
        adapter.name.clone()
    } else {
        format!("{} #{}", adapter.name, occurrence + 1)
    }
}

/// Resolves a persisted GPU preference (from [`adapter_key`]) to a live adapter
/// on this boot, returning `None` if the adapter is absent.
pub fn resolve_adapter<'a>(adapters: &'a [GpuAdapter], preference: &str) -> Option<&'a GpuAdapter> {
    let pref = preference.trim();
    if pref.is_empty() {
        return None;
    }
    adapters
        .iter()
        .enumerate()
        .find(|(i, _)| adapter_key(adapters, *i) == pref)
        .map(|(_, a)| a)
}

/// Resolves an optional persisted GPU preference against current DXGI hardware
/// adapters, warning and returning `None` if an explicitly selected GPU is missing.
pub fn resolve_preferred_adapter(preference: Option<&str>) -> Option<GpuAdapter> {
    let pref = preference.map(str::trim).filter(|s| !s.is_empty())?;
    let adapters = match hardware_adapters() {
        Ok(list) => list,
        Err(e) => {
            log::warn!("gpu: failed to enumerate DXGI adapters for preference '{pref}': {e:#}");
            return None;
        }
    };
    match resolve_adapter(&adapters, pref) {
        Some(adapter) => Some(adapter.clone()),
        None => {
            log::warn!("gpu: preferred adapter '{pref}' is not connected; falling back to automatic selection");
            None
        }
    }
}

/// Convenience wrapper returning only the resolved adapter LUID for this boot.
pub fn resolve_preferred_luid(preference: Option<&str>) -> Option<u64> {
    resolve_preferred_adapter(preference).map(|a| a.luid)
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

// An indirect display driver can report the physical GPU's name and vendor via DXGI.
fn is_render_gpu(adapter_type: u32) -> bool {
    // D3DKMT_ADAPTERTYPE in d3dkmthk.h.
    const RENDER_SUPPORTED: u32 = 1 << 0;
    const SOFTWARE_DEVICE: u32 = 1 << 2;
    const INDIRECT_DISPLAY_DEVICE: u32 = 1 << 6;
    adapter_type & RENDER_SUPPORTED != 0 && adapter_type & (SOFTWARE_DEVICE | INDIRECT_DISPLAY_DEVICE) == 0
}

fn adapter_type(luid: LUID) -> Option<u32> {
    let mut open = D3DKMT_OPENADAPTERFROMLUID {
        AdapterLuid: luid,
        hAdapter: 0,
    };
    let mut flags = D3DKMT_ADAPTERTYPE::default();
    // SAFETY: The output buffer matches the query type and lives through the synchronous call.
    // Close the opened handle even when the query fails.
    unsafe {
        if D3DKMTOpenAdapterFromLuid(&mut open).is_err() {
            return None;
        }
        let status = D3DKMTQueryAdapterInfo(&mut D3DKMT_QUERYADAPTERINFO {
            hAdapter: open.hAdapter,
            Type: KMTQAITYPE_ADAPTERTYPE,
            pPrivateDriverData: (&raw mut flags).cast(),
            PrivateDriverDataSize: size_of::<D3DKMT_ADAPTERTYPE>() as u32,
        });
        let _ = D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER {
            hAdapter: open.hAdapter,
        });
        status.is_ok().then_some(flags.Anonymous.Value)
    }
}

/// Enumerates hardware render adapters in DXGI order, trusting DXGI if the KMT query fails.
pub fn hardware_adapters() -> Result<Vec<GpuAdapter>> {
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory1()?;
        let mut out = Vec::<GpuAdapter>::new();
        let mut idx = 0u32;
        loop {
            let adapter = match factory.EnumAdapters1(idx) {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e).context("EnumAdapters1"),
            };
            idx += 1;
            let desc = adapter.GetDesc1()?;
            let luid = luid_to_u64(desc.AdapterLuid);
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0
                || out.iter().any(|a| a.luid == luid)
                || adapter_type(desc.AdapterLuid).is_some_and(|flags| !is_render_gpu(flags))
            {
                continue;
            }
            let name = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .trim()
                .to_string();
            out.push(GpuAdapter {
                luid,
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
    fn render_gpu_requires_hardware_rendering_without_indirect_display() {
        assert!(is_render_gpu(0x231b)); // Discrete GPU
        assert!(!is_render_gpu(0x342)); // Indirect display mirror
        assert!(!is_render_gpu(0x105)); // Software renderer
        assert!(!is_render_gpu(0x2)); // Display only
        assert!(!is_render_gpu(0x41)); // Indirect display with render support
        assert!(is_render_gpu(0x1)); // Render only
    }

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

    #[test]
    fn adapter_keys_survive_reboot_luid_changes_and_fallback_when_absent() {
        let boot1 = vec![
            GpuAdapter {
                luid: 0x1001,
                vendor_id: 0x1002,
                name: "AMD Radeon(TM) Graphics".into(),
            },
            GpuAdapter {
                luid: 0x1002,
                vendor_id: 0x10DE,
                name: "NVIDIA GeForce RTX 4070 Laptop GPU".into(),
            },
        ];
        let saved = adapter_key(&boot1, 1);
        assert_eq!(saved, "NVIDIA GeForce RTX 4070 Laptop GPU");

        // Windows assigns brand-new LUIDs after reboot; name match resolves the new LUID.
        let boot2 = vec![
            GpuAdapter {
                luid: 0x9001,
                vendor_id: 0x1002,
                name: "AMD Radeon(TM) Graphics".into(),
            },
            GpuAdapter {
                luid: 0x9002,
                vendor_id: 0x10DE,
                name: "NVIDIA GeForce RTX 4070 Laptop GPU".into(),
            },
        ];
        let resolved = resolve_adapter(&boot2, &saved).expect("matches across reboot");
        assert_eq!(resolved.luid, 0x9002);
        assert_eq!(resolved.vendor_id, 0x10DE);

        // Unplugged eGPU or missing adapter resolves to None (graceful fallback to automatic).
        let igpu_only = vec![boot2[0].clone()];
        assert_eq!(resolve_adapter(&igpu_only, &saved), None);
        assert_eq!(resolve_adapter(&boot2, ""), None);
        assert_eq!(resolve_adapter(&boot2, "   "), None);
    }

    #[test]
    fn duplicate_identical_gpu_names_are_disambiguated() {
        let dual = vec![
            GpuAdapter {
                luid: 10,
                vendor_id: 0x10DE,
                name: "NVIDIA GeForce RTX 4090".into(),
            },
            GpuAdapter {
                luid: 20,
                vendor_id: 0x10DE,
                name: "NVIDIA GeForce RTX 4090".into(),
            },
        ];
        assert_eq!(adapter_key(&dual, 0), "NVIDIA GeForce RTX 4090");
        assert_eq!(adapter_key(&dual, 1), "NVIDIA GeForce RTX 4090 #2");
        assert_eq!(
            resolve_adapter(&dual, "NVIDIA GeForce RTX 4090").map(|a| a.luid),
            Some(10)
        );
        assert_eq!(
            resolve_adapter(&dual, "NVIDIA GeForce RTX 4090 #2").map(|a| a.luid),
            Some(20)
        );
        // Removing the second card makes the #2 preference absent rather than silently binding #1.
        assert_eq!(resolve_adapter(&dual[..1], "NVIDIA GeForce RTX 4090 #2"), None);
    }
}
