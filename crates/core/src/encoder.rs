//! Hardware video encoding through Media Foundation transforms (NVENC, AMF,
//! Quick Sync all ship one), fed with NV12 D3D11 textures.

mod nvenc;
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex, Once, OnceLock};

use anyhow::{Context, Result, bail};
use log::{debug, info, warn};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, PWSTR};

use crate::bitstream::BitstreamFixer;
use crate::com::MtaUsage;
use crate::gpu::Gpu;
pub use loopcast_proto::VideoCodec;

/// Balanced-high quality hint for low-latency hardware MFTs (0 = fastest, 100 = highest quality).
const QUALITY_VS_SPEED: u32 = 70;

pub(crate) fn mf_subtype(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MFVideoFormat_AV1,
    }
}

/// Match priority for pairing an encoder MFT with a specific DXGI adapter.
/// Returns `None` when the encoder explicitly belongs to a different adapter or vendor.
pub(crate) fn encoder_priority_for_adapter(
    adapter_luid: Option<u64>,
    mft_name: &str,
    target_luid: u64,
    target_vendor_id: u32,
) -> Option<u8> {
    if adapter_luid == Some(target_luid) {
        Some(0)
    } else if adapter_luid.is_some() {
        None
    } else {
        match crate::gpu::vendor_id_from_name(mft_name) {
            Some(vid) if vid == target_vendor_id => Some(1),
            Some(_) => None,
            None => Some(2),
        }
    }
}

fn encode_codec_cache() -> &'static Mutex<HashMap<Option<u64>, Vec<VideoCodec>>> {
    static CACHE: OnceLock<Mutex<HashMap<Option<u64>, Vec<VideoCodec>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns cached hardware encode codecs for `luid` if already probed.
pub(crate) fn cached_hardware_encode_codecs_for_gpu(luid: u64) -> Option<Vec<VideoCodec>> {
    encode_codec_cache().lock().unwrap().get(&Some(luid)).cloned()
}

/// Probes available hardware encoder codecs in preferred order (`AV1 > HEVC > H.264`).
pub fn detect_hardware_encode_codecs() -> Vec<VideoCodec> {
    detect_hardware_encode_codecs_for_gpu(None)
}

/// Probes available hardware encoder codecs, restricting to `preferred_luid` when set
/// (falling back to automatic probing if that GPU cannot encode any supported codec).
pub fn detect_hardware_encode_codecs_for_gpu(preferred_luid: Option<u64>) -> Vec<VideoCodec> {
    if let Some(cached) = encode_codec_cache().lock().unwrap().get(&preferred_luid).cloned() {
        return cached;
    }
    let cfg = EncoderConfig {
        width: 1280,
        height: 720,
        fps: 30,
        bitrate_bps: 3_000_000,
    };
    let probed = if let Some(luid) = preferred_luid {
        let on_gpu = Gpu::new(Some(luid))
            .map(|gpu| {
                VideoCodec::PREFERRED_ORDER
                    .into_iter()
                    .filter(|&codec| {
                        encoder_candidates(codec).is_ok_and(|list| {
                            let mut matching: Vec<_> = list
                                .into_iter()
                                .filter_map(|info| {
                                    let prio = encoder_priority_for_adapter(
                                        info.adapter_luid,
                                        &info.name,
                                        gpu.luid,
                                        gpu.vendor_id,
                                    )?;
                                    Some((prio, info))
                                })
                                .collect();
                            matching.sort_by_key(|(prio, _)| *prio);
                            matching
                                .into_iter()
                                .any(|(_, info)| HardwareEncoder::new(&info, &gpu, cfg).is_ok())
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if on_gpu.is_empty() {
            warn!(
                "encoder: preferred GPU (luid={luid:#x}) supports no hardware encode codecs; falling back to automatic probing"
            );
            detect_hardware_encode_codecs_for_gpu(None)
        } else {
            on_gpu
        }
    } else {
        VideoCodec::PREFERRED_ORDER
            .into_iter()
            .filter(|&codec| {
                encoder_candidates(codec).is_ok_and(|list| {
                    list.iter().any(|info| {
                        crate::gpu::candidate_adapter_luids(info.adapter_luid, &info.name)
                            .into_iter()
                            .any(|luid| Gpu::new(luid).is_ok_and(|gpu| HardwareEncoder::new(info, &gpu, cfg).is_ok()))
                    })
                })
            })
            .collect()
    };
    encode_codec_cache()
        .lock()
        .unwrap()
        .insert(preferred_luid, probed.clone());
    probed
}

/// Rate-control parameters derived from a congestion-control target bitrate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateControlTargets {
    pub mean_bps: u32,
    pub peak_bps: u32,
    pub hrd_buffer_bytes: u32,
}

/// Relative bitrate efficiency factor compared to H.264 baseline (`1.0`).
/// AV1 (~0.65x) and HEVC (~0.78x) deliver equal or better perceptual clarity
/// at significantly lower bitrates, saving bandwidth and delaying quality
/// ladder downgrades on constrained links.
pub fn codec_bitrate_scale(codec: VideoCodec) -> f64 {
    match codec {
        VideoCodec::H264 => 1.0,
        VideoCodec::Hevc => 0.78,
        VideoCodec::Av1 => 0.65,
    }
}

/// Scales an H.264-calibrated bitrate budget (`bps`) for `codec`.
pub fn scale_bitrate_for_codec(bps: u32, codec: VideoCodec) -> u32 {
    if bps == 0 {
        return 0;
    }
    let scaled = (f64::from(bps) * codec_bitrate_scale(codec)).round() as u32;
    scaled.max(250_000.min(bps))
}

/// Computes Peak-Constrained VBR targets from a mean bitrate budget:
/// 1.25x peak ceiling and a 300 ms HRD buffer (`mean_bps * 3 / 80` bytes) so
/// static scenes save bandwidth while complex motion and IDRs stay sharp with
/// tighter frame-level latency for BBR/QUIC pacing.
pub fn rate_control_targets(mean_bps: u32) -> RateControlTargets {
    let mean = mean_bps.max(1);
    RateControlTargets {
        mean_bps: mean,
        peak_bps: mean.saturating_add(mean / 4),
        hrd_buffer_bytes: ((u64::from(mean) * 3) / 80).max(1) as u32,
    }
}

pub fn mf_startup() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            warn!("MFStartup failed: {e}");
        }
    });
}

pub struct EncoderInfo {
    pub name: String,
    pub codec: VideoCodec,
    pub adapter_luid: Option<u64>,
    activate: Option<IMFActivate>,
    // Drop the COM activation object before releasing the implicit MTA.
    _mta: Arc<MtaUsage>,
}

// SAFETY: IMFActivate objects returned by MFTEnumEx are free-threaded.
unsafe impl Send for EncoderInfo {}

/// Hardware encoder MFTs for `codec` taking NV12, best first.
pub fn hardware_encoders(codec: VideoCodec) -> Result<Vec<EncoderInfo>> {
    let mta = Arc::new(MtaUsage::acquire()?);
    mf_startup();
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: mf_subtype(codec),
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )
        .context("MFTEnumEx")?;
        let mut out = Vec::new();
        if !list.is_null() {
            for slot in std::slice::from_raw_parts_mut(list, count as usize) {
                let Some(activate) = slot.take() else { continue };
                let mut name = PWSTR::null();
                let mut len = 0u32;
                let name = if activate
                    .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut len)
                    .is_ok()
                {
                    let s = name.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(name.0 as _));
                    s
                } else {
                    format!("unknown {} encoder", codec.name())
                };
                let adapter_luid = activate.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok();
                out.push(EncoderInfo {
                    name,
                    codec,
                    adapter_luid,
                    activate: Some(activate),
                    _mta: mta.clone(),
                });
            }
            CoTaskMemFree(Some(list as _));
        }
        Ok(out)
    }
}

/// Include NVIDIA devices even when the driver exposes no MFT for this codec.
/// Keep the public MFT list (and stored Settings indices) stable.
pub fn encoder_candidates(codec: VideoCodec) -> Result<Vec<EncoderInfo>> {
    let mut list = hardware_encoders(codec)?;
    for adapter in crate::gpu::hardware_adapters()? {
        if adapter.vendor_id == 0x10de
            && !list.iter().any(|e| {
                e.adapter_luid == Some(adapter.luid)
                    || (e.adapter_luid.is_none() && crate::gpu::vendor_id_from_name(&e.name) == Some(0x10de))
            })
        {
            list.push(EncoderInfo {
                name: format!("NVIDIA NVENC {}", codec.name()),
                codec,
                adapter_luid: Some(adapter.luid),
                activate: None,
                _mta: Arc::new(MtaUsage::acquire()?),
            });
        }
    }
    list.sort_by_key(|e| crate::gpu::vendor_id_from_name(&e.name) != Some(0x10de));
    Ok(list)
}

/// Hardware H.264 encoder MFTs taking NV12, best first.
pub fn hardware_h264_encoders() -> Result<Vec<EncoderInfo>> {
    hardware_encoders(VideoCodec::H264)
}

#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
}

pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// Sample time in 100 ns units, as passed to [`H264Encoder::encode`].
    pub time_100ns: i64,
}

pub struct HardwareEncoder {
    pub name: String,
    pub codec_kind: VideoCodec,
    pub config: EncoderConfig,
    backend: Backend,
}

enum Backend {
    Native(Box<nvenc::Nvenc>),
    Mf(MfEncoder),
}

impl HardwareEncoder {
    pub fn new(info: &EncoderInfo, gpu: &Gpu, config: EncoderConfig) -> Result<Self> {
        if gpu.vendor_id == 0x10de {
            match nvenc::Nvenc::new(gpu, info.codec, config) {
                Ok(enc) => {
                    return Ok(Self {
                        name: format!("NVIDIA NVENC (native) {}", info.codec.name()),
                        codec_kind: info.codec,
                        config,
                        backend: Backend::Native(Box::new(enc)),
                    });
                }
                Err(e) if info.activate.is_none() => return Err(e),
                Err(e) => warn!(
                    "native {} NVENC failed on {} ({e:#}), trying MF",
                    info.codec.name(),
                    gpu.name
                ),
            }
        }
        Self::new_mf(info, gpu, config)
    }

    pub(crate) fn new_mf(info: &EncoderInfo, gpu: &Gpu, config: EncoderConfig) -> Result<Self> {
        let backend = Backend::Mf(MfEncoder::new(info, gpu, config)?);
        Ok(Self {
            name: info.name.clone(),
            codec_kind: info.codec,
            config,
            backend,
        })
    }

    pub fn poll(&mut self, out: &mut Vec<EncodedFrame>) -> Result<bool> {
        match &mut self.backend {
            Backend::Native(_) => Ok(true),
            Backend::Mf(enc) => enc.poll(out),
        }
    }

    pub fn encode(
        &mut self,
        texture: &ID3D11Texture2D,
        time_100ns: i64,
        keyframe: bool,
        out: &mut Vec<EncodedFrame>,
    ) -> Result<()> {
        match &mut self.backend {
            Backend::Native(enc) => enc.encode(texture, time_100ns, keyframe, out),
            Backend::Mf(enc) => enc.encode(texture, time_100ns, keyframe, out),
        }
    }

    pub(crate) fn in_use(&self, texture: &ID3D11Texture2D) -> bool {
        matches!(&self.backend,Backend::Mf(enc) if enc.in_flight.iter().any(|(_,t)|t==texture))
    }

    pub fn set_bitrate(&mut self, bps: u32) {
        match &mut self.backend {
            Backend::Native(enc) => {
                if let Err(e) = enc.set_bitrate(bps.max(1)) {
                    warn!("native NVENC bitrate change failed: {e:#}")
                }
            }
            Backend::Mf(enc) => enc.set_bitrate(bps),
        }
    }

    pub fn bitrate(&self) -> u32 {
        match &self.backend {
            Backend::Native(enc) => enc.bitrate(),
            Backend::Mf(enc) => enc.bitrate(),
        }
    }
}

pub(crate) fn set_bt709(t: &IMFMediaType) -> windows::core::Result<()> {
    unsafe {
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)
    }
}

struct MfEncoder {
    config: EncoderConfig,
    in_flight: Vec<(i64, ID3D11Texture2D)>,
    transform: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    codec: Option<ICodecAPI>,
    _manager: IMFDXGIDeviceManager,
    need_input: u32,
    provides_samples: bool,
    output_size: u32,
    scratch_sample: Option<(IMFSample, IMFMediaBuffer)>,
    fixer: BitstreamFixer,
    bitrate: u32,
    peak_constrained_vbr: bool,
    dynamic_max_bitrate: bool,
    dynamic_buffer_size: bool,
}

/// Convenience alias for H.264 callers.
pub type H264Encoder = HardwareEncoder;

// SAFETY: the encoder is created and used on a single dedicated thread; it is
// only moved there once.
unsafe impl Send for HardwareEncoder {}

fn set_u32(codec: &ICodecAPI, key: &GUID, value: u32) -> windows::core::Result<()> {
    let v = VARIANT::from(value);
    unsafe { codec.SetValue(key, &v) }
}

fn set_bool(codec: &ICodecAPI, key: &GUID, value: bool) -> windows::core::Result<()> {
    let v = VARIANT::from(value);
    unsafe { codec.SetValue(key, &v) }
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

impl MfEncoder {
    fn new(info: &EncoderInfo, gpu: &Gpu, config: EncoderConfig) -> Result<Self> {
        mf_startup();
        unsafe {
            let activate = info.activate.as_ref().context("no matching MF encoder")?;
            let transform: IMFTransform = activate.ActivateObject().context("ActivateObject")?;
            // Detach immediately so `info.activate` neither retains the old MFT
            // across `Drop` (holding an NVENC session open) nor hands back a
            // shut-down transform when recreating the encoder on a resolution change.
            let _ = activate.DetachObject();
            let attrs = transform.GetAttributes()?;
            let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
            if is_async {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);

            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("no DXGI device manager")?;
            manager.ResetDevice(&gpu.device, token)?;
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("encoder rejected our D3D11 device (different GPU?)")?;

            let codec: Option<ICodecAPI> = transform.cast().ok();
            let targets = rate_control_targets(config.bitrate_bps);
            let mut peak_constrained_vbr = false;
            let mut dynamic_max_bitrate = false;
            let mut dynamic_buffer_size = false;
            if let Some(c) = &codec {
                // Rate control mode must be set before the output type.
                // Prefer Peak-Constrained VBR so static/low-motion screens use less
                // bandwidth while complex scenes and IDRs can burst cleanly up to
                // 1.25x within a 300 ms HRD buffer; fall back to CBR if rejected.
                match set_u32(
                    c,
                    &CODECAPI_AVEncCommonRateControlMode,
                    eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32,
                ) {
                    Ok(()) => {
                        peak_constrained_vbr = true;
                        info!("encoder accepted PeakConstrainedVBR");
                    }
                    Err(e) => {
                        debug!("PeakConstrainedVBR not accepted ({e}); falling back to CBR");
                        if let Err(e2) = set_u32(
                            c,
                            &CODECAPI_AVEncCommonRateControlMode,
                            eAVEncCommonRateControlMode_CBR.0 as u32,
                        ) {
                            debug!("CBR not accepted: {e2}");
                        }
                    }
                }
                let _ = set_u32(c, &CODECAPI_AVEncCommonMeanBitRate, targets.mean_bps);
                // For H.264 the HRD buffer is expressed in bytes. Budget 300 ms at
                // the mean rate; support varies by MFT and mode.
                match set_u32(c, &CODECAPI_AVEncCommonBufferSize, targets.hrd_buffer_bytes) {
                    Ok(()) => {
                        info!("encoder accepted HRD buffer {} bytes", targets.hrd_buffer_bytes);
                        dynamic_buffer_size = true;
                    }
                    Err(e) => info!("encoder rejected HRD buffer: {e}"),
                }
                let peak = if peak_constrained_vbr {
                    targets.peak_bps
                } else {
                    targets.mean_bps
                };
                match set_u32(c, &CODECAPI_AVEncCommonMaxBitRate, peak) {
                    Ok(()) => {
                        info!("encoder accepted peak bitrate {peak} bps");
                        dynamic_max_bitrate = true;
                    }
                    Err(e) => info!("encoder rejected peak bitrate: {e}"),
                }
                match set_u32(c, &CODECAPI_AVEncCommonQualityVsSpeed, QUALITY_VS_SPEED) {
                    Ok(()) => info!("encoder accepted QualityVsSpeed={QUALITY_VS_SPEED}"),
                    Err(e) => debug!("encoder rejected QualityVsSpeed: {e}"),
                }
                let _ = set_bool(c, &CODECAPI_AVLowLatencyMode, true);
                let _ = set_u32(c, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
                // Bound recovery time even if a PLI is lost.
                let _ = set_u32(c, &CODECAPI_AVEncMPVGOPSize, config.fps * 4);
            }

            let out = MFCreateMediaType()?;
            set_bt709(&out)?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out.SetGUID(&MF_MT_SUBTYPE, &mf_subtype(info.codec))?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, targets.mean_bps)?;
            out.SetUINT64(&MF_MT_FRAME_SIZE, pack(config.width, config.height))?;
            out.SetUINT64(&MF_MT_FRAME_RATE, pack(config.fps, 1))?;
            out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            match info.codec {
                VideoCodec::H264 => {
                    out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
                }
                VideoCodec::Hevc => {
                    let _ = out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32);
                }
                VideoCodec::Av1 => {
                    let _ = out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncAV1VProfile_Main_420_8.0 as u32);
                }
            }
            transform
                .SetOutputType(0, &out, 0)
                .with_context(|| format!("SetOutputType({})", info.codec.name()))?;

            let inp = MFCreateMediaType()?;
            set_bt709(&inp)?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(config.width, config.height))?;
            inp.SetUINT64(&MF_MT_FRAME_RATE, pack(config.fps, 1))?;
            inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &inp, 0).context("SetInputType(NV12)")?;

            let stream_info = transform.GetOutputStreamInfo(0)?;
            let provides_samples = stream_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)
                != 0;

            let mut fixer = BitstreamFixer::new(info.codec);
            if let Ok(cur) = transform.GetOutputCurrentType(0) {
                fixer_from_type(&mut fixer, &cur);
            }

            transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let events = if is_async {
                Some(transform.cast::<IMFMediaEventGenerator>()?)
            } else {
                None
            };
            info!(
                "encoder: {} ({}x{}@{} {} kbps, {})",
                info.name,
                config.width,
                config.height,
                config.fps,
                config.bitrate_bps / 1000,
                if is_async { "async" } else { "sync" }
            );
            Ok(Self {
                in_flight: Vec::new(),
                config,
                transform,
                events,
                codec,
                _manager: manager,
                need_input: 0,
                provides_samples,
                output_size: stream_info.cbSize.max(config.width * config.height),
                scratch_sample: None,
                fixer,
                bitrate: targets.mean_bps,
                peak_constrained_vbr,
                dynamic_max_bitrate,
                dynamic_buffer_size,
            })
        }
    }

    /// Pumps encoder events, collecting finished frames into `out`.
    /// Returns whether the encoder is ready for another input frame.
    pub fn poll(&mut self, out: &mut Vec<EncodedFrame>) -> Result<bool> {
        let Some(events) = self.events.clone() else {
            return Ok(true);
        };
        loop {
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(e) => return Err(e).context("encoder GetEvent"),
            };
            unsafe { event.GetStatus()?.ok() }.context("encoder event failed")?;
            let kind = unsafe { event.GetType()? };
            if kind == METransformNeedInput.0 as u32 {
                self.need_input += 1;
            } else if kind == METransformHaveOutput.0 as u32 {
                self.drain_one(out)?;
            } else {
                debug!("encoder event {kind}");
            }
        }
        Ok(self.need_input > 0)
    }

    pub fn encode(
        &mut self,
        texture: &ID3D11Texture2D,
        time_100ns: i64,
        keyframe: bool,
        out: &mut Vec<EncodedFrame>,
    ) -> Result<()> {
        if keyframe {
            if let Some(c) = &self.codec {
                if let Err(e) = set_u32(c, &CODECAPI_AVEncVideoForceKeyFrame, 1) {
                    warn!("ForceKeyFrame failed: {e}")
                }
            } else {
                warn!("ForceKeyFrame unavailable: encoder has no ICodecAPI")
            }
        }
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
            if let Ok(b2) = buffer.cast::<IMF2DBuffer>()
                && let Ok(len) = b2.GetContiguousLength()
            {
                let _ = buffer.SetCurrentLength(len);
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time_100ns)?;
            sample.SetSampleDuration(10_000_000 / self.config.fps as i64)?;
            self.transform.ProcessInput(0, &sample, 0).context("ProcessInput")?;
        }
        self.in_flight.push((time_100ns, texture.clone()));
        if self.events.is_some() {
            self.need_input = self.need_input.saturating_sub(1);
        } else {
            // Synchronous MFT: pull everything that is ready now.
            while self.drain_one(out)? {}
        }
        Ok(())
    }

    /// Target bitrate from congestion control; applied without restarting.
    pub fn set_bitrate(&mut self, bps: u32) {
        let targets = rate_control_targets(bps);
        // Small fluctuations in the bandwidth estimate do not warrant a
        // driver reconfiguration. Compare against the last accepted rate.
        if targets.mean_bps == self.bitrate || targets.mean_bps.abs_diff(self.bitrate) < self.bitrate / 10 {
            return;
        }
        if let Some(c) = &self.codec {
            match set_u32(c, &CODECAPI_AVEncCommonMeanBitRate, targets.mean_bps) {
                Ok(()) => {
                    debug!("bitrate {} -> {} kbps", self.bitrate / 1000, targets.mean_bps / 1000);
                    self.bitrate = targets.mean_bps;
                    if self.dynamic_max_bitrate {
                        let peak = if self.peak_constrained_vbr {
                            targets.peak_bps
                        } else {
                            targets.mean_bps
                        };
                        if let Err(e) = set_u32(c, &CODECAPI_AVEncCommonMaxBitRate, peak) {
                            info!("encoder rejected runtime peak bitrate update: {e}");
                            self.dynamic_max_bitrate = false;
                        }
                    }
                    if self.dynamic_buffer_size
                        && let Err(e) = set_u32(c, &CODECAPI_AVEncCommonBufferSize, targets.hrd_buffer_bytes)
                    {
                        info!("encoder rejected runtime HRD buffer update: {e}");
                        self.dynamic_buffer_size = false;
                    }
                }
                Err(e) => warn!("bitrate change rejected: {e}"),
            }
        }
    }

    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }

    /// Runs one ProcessOutput. Returns false when the MFT needs more input.
    fn drain_one(&mut self, out: &mut Vec<EncodedFrame>) -> Result<bool> {
        unsafe {
            let sample = if self.provides_samples {
                None
            } else {
                let (s, buf) = match &self.scratch_sample {
                    Some(pair) => pair,
                    None => {
                        let s = MFCreateSample()?;
                        let buf = MFCreateMemoryBuffer(self.output_size)?;
                        s.AddBuffer(&buf)?;
                        self.scratch_sample.insert((s, buf))
                    }
                };
                buf.SetCurrentLength(0)?;
                Some(s.clone())
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
            let sample = ManuallyDrop::take(&mut buffers[0].pSample);
            ManuallyDrop::drop(&mut buffers[0].pEvents);
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let t = self.transform.GetOutputAvailableType(0, 0)?;
                    self.transform.SetOutputType(0, &t, 0)?;
                    fixer_from_type(&mut self.fixer, &t);
                    self.scratch_sample = None;
                    return Ok(true);
                }
                Err(e) => return Err(e).context("ProcessOutput"),
            }
            let Some(sample) = sample else {
                bail!("encoder returned no sample")
            };
            // No B frames: output completion also retires any earlier inputs
            // silently dropped by the transform.
            let time = sample
                .GetSampleTime()
                .unwrap_or_else(|_| self.in_flight.first().map_or(0, |p| p.0));
            self.in_flight.retain(|(pts, _)| *pts > time);
            let clean_point = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut ptr, None, Some(&mut len))?;
            let au = std::slice::from_raw_parts(ptr, len as usize);
            let fixed = self.fixer.fix(au, clean_point);
            buffer.Unlock()?;
            if !fixed.data.is_empty() {
                out.push(EncodedFrame {
                    data: fixed.data,
                    keyframe: fixed.keyframe,
                    time_100ns: time,
                });
            }
            Ok(true)
        }
    }
}

fn fixer_from_type(fixer: &mut BitstreamFixer, t: &IMFMediaType) {
    unsafe {
        let Ok(size) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else {
            return;
        };
        let mut blob = vec![0u8; size as usize];
        if t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None).is_ok() {
            fixer.set_sequence_header(&blob);
        }
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            if let Some(e) = &self.events {
                let _ = e.cast::<IMFShutdown>().map(|s| s.Shutdown());
            }
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peak_constrained_vbr_targets_scale_and_saturate() {
        let t = rate_control_targets(8_000_000);
        assert_eq!(t.mean_bps, 8_000_000);
        assert_eq!(t.peak_bps, 10_000_000); // 1.25x peak ceiling
        assert_eq!(t.hrd_buffer_bytes, 300_000); // 300 ms at 8 Mbps

        let zero = rate_control_targets(0);
        assert_eq!(zero.mean_bps, 1);
        assert_eq!(zero.peak_bps, 1);
        assert_eq!(zero.hrd_buffer_bytes, 1);

        let max = rate_control_targets(u32::MAX);
        assert_eq!(max.mean_bps, u32::MAX);
        assert_eq!(max.peak_bps, u32::MAX);
        assert_eq!(max.hrd_buffer_bytes, ((u64::from(u32::MAX) * 3) / 80) as u32);
    }

    #[test]
    fn codec_bitrate_scaling_reflects_av1_and_hevc_efficiency() {
        assert_eq!(scale_bitrate_for_codec(8_000_000, VideoCodec::H264), 8_000_000);
        assert_eq!(scale_bitrate_for_codec(8_000_000, VideoCodec::Hevc), 6_240_000);
        assert_eq!(scale_bitrate_for_codec(8_000_000, VideoCodec::Av1), 5_200_000);
        assert_eq!(scale_bitrate_for_codec(0, VideoCodec::Av1), 0);
    }

    #[test]
    fn encoder_priority_strictly_matches_selected_adapter_and_vendor() {
        // Exact LUID match wins (0), different LUID is rejected (None).
        assert_eq!(
            encoder_priority_for_adapter(Some(200), "NVIDIA H.264 Encoder MFT", 200, 0x10DE),
            Some(0)
        );
        assert_eq!(
            encoder_priority_for_adapter(Some(100), "Intel Quick Sync H.264", 200, 0x10DE),
            None
        );
        // Optimus-style MFT with no LUID matches by vendor (1) and rejects other vendors.
        assert_eq!(
            encoder_priority_for_adapter(None, "NVIDIA H.264 Encoder MFT", 200, 0x10DE),
            Some(1)
        );
        assert_eq!(
            encoder_priority_for_adapter(None, "Intel Quick Sync H.264", 200, 0x10DE),
            None
        );
        // Generic MFT with neither LUID nor vendor name is tried last (2).
        assert_eq!(
            encoder_priority_for_adapter(None, "Hardware H.264 MFT", 200, 0x10DE),
            Some(2)
        );
    }

    #[test]
    fn video_codec_metadata_and_preference_order() {
        assert_eq!(
            VideoCodec::PREFERRED_ORDER,
            [VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
        );
        assert_eq!(mf_subtype(VideoCodec::H264), MFVideoFormat_H264);
        assert_eq!(mf_subtype(VideoCodec::Hevc), MFVideoFormat_HEVC);
        assert_eq!(mf_subtype(VideoCodec::Av1), MFVideoFormat_AV1);
        assert_eq!(VideoCodec::H264.name(), "H.264");
        assert_eq!(VideoCodec::Hevc.name(), "HEVC");
        assert_eq!(VideoCodec::Av1.name(), "AV1");
    }

    /// `cargo test -p loopcast-core -- --ignored --nocapture hardware_encoder_probe`
    #[test]
    #[ignore = "requires GPU hardware encoder"]
    fn hardware_encoder_probe() {
        for codec in VideoCodec::PREFERRED_ORDER {
            let list = hardware_encoders(codec).expect("MFTEnumEx");
            println!("{}: {} hardware MFT(s)", codec.name(), list.len());
            for enc in &list {
                println!("  - {} (luid={:?})", enc.name, enc.adapter_luid);
            }
        }
        let h264 = hardware_h264_encoders().expect("h264 encoders");
        let info = h264.first().expect("at least one hardware H.264 MFT");
        let gpu = Gpu::new(info.adapter_luid).expect("D3D11 device");
        let mut enc = H264Encoder::new(
            info,
            &gpu,
            EncoderConfig {
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_bps: 8_000_000,
            },
        )
        .expect("init H264Encoder");
        println!("H264 init ok: {}", enc.name);
        enc.set_bitrate(4_000_000);
        assert_eq!(enc.bitrate(), 4_000_000);
        println!("H264 after set_bitrate: {}", enc.bitrate());
    }
}
