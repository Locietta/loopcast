//! Hardware H.264 encoding through Media Foundation transforms (NVENC, AMF,
//! Quick Sync all ship one), fed with NV12 D3D11 textures.

use std::mem::ManuallyDrop;
use std::sync::{Arc, Once};

use anyhow::{Context, Result, bail};
use log::{debug, info, warn};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, PWSTR};

use crate::com::MtaUsage;
use crate::gpu::Gpu;
use crate::h264::AnnexBFixer;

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
    pub adapter_luid: Option<u64>,
    activate: IMFActivate,
    // Drop the COM activation object before releasing the implicit MTA.
    _mta: Arc<MtaUsage>,
}

// SAFETY: IMFActivate objects returned by MFTEnumEx are free-threaded.
unsafe impl Send for EncoderInfo {}

/// Hardware H.264 encoder MFTs taking NV12, best first.
pub fn hardware_h264_encoders() -> Result<Vec<EncoderInfo>> {
    let mta = Arc::new(MtaUsage::acquire()?);
    mf_startup();
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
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
                    "unknown H.264 encoder".into()
                };
                let adapter_luid = activate.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok();
                out.push(EncoderInfo {
                    name,
                    adapter_luid,
                    activate,
                    _mta: mta.clone(),
                });
            }
            CoTaskMemFree(Some(list as _));
        }
        Ok(out)
    }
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

pub struct H264Encoder {
    pub name: String,
    pub config: EncoderConfig,
    transform: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    codec: Option<ICodecAPI>,
    _manager: IMFDXGIDeviceManager,
    need_input: u32,
    provides_samples: bool,
    output_size: u32,
    fixer: AnnexBFixer,
    bitrate: u32,
    dynamic_buffer_size: bool,
}

// SAFETY: the encoder is created and used on a single dedicated thread; it is
// only moved there once.
unsafe impl Send for H264Encoder {}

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

impl H264Encoder {
    pub fn new(info: &EncoderInfo, gpu: &Gpu, config: EncoderConfig) -> Result<Self> {
        mf_startup();
        unsafe {
            let transform: IMFTransform = info.activate.ActivateObject().context("ActivateObject")?;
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
            let mut dynamic_buffer_size = false;
            if let Some(c) = &codec {
                // Rate control mode must be set before the output type.
                if let Err(e) = set_u32(
                    c,
                    &CODECAPI_AVEncCommonRateControlMode,
                    eAVEncCommonRateControlMode_CBR.0 as u32,
                ) {
                    debug!("CBR not accepted: {e}");
                }
                let _ = set_u32(c, &CODECAPI_AVEncCommonMeanBitRate, config.bitrate_bps);
                // For H.264 the HRD buffer is expressed in bytes. Budget
                // 100 ms at the target rate; support varies by MFT and mode.
                let buffer_bytes = (config.bitrate_bps / 80).max(1);
                match set_u32(c, &CODECAPI_AVEncCommonBufferSize, buffer_bytes) {
                    Ok(()) => {
                        info!("encoder accepted HRD buffer {buffer_bytes} bytes");
                        dynamic_buffer_size = true;
                    }
                    Err(e) => info!("encoder rejected HRD buffer: {e}"),
                }
                match set_u32(c, &CODECAPI_AVEncCommonMaxBitRate, config.bitrate_bps) {
                    Ok(()) => info!("encoder accepted peak bitrate {} bps", config.bitrate_bps),
                    Err(e) => info!("encoder rejected peak bitrate: {e}"),
                }
                let _ = set_bool(c, &CODECAPI_AVLowLatencyMode, true);
                let _ = set_u32(c, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
                // Long GOP: receivers ask for keyframes (PLI) when they need one.
                let _ = set_u32(c, &CODECAPI_AVEncMPVGOPSize, config.fps * 60);
            }

            let out = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate_bps)?;
            out.SetUINT64(&MF_MT_FRAME_SIZE, pack(config.width, config.height))?;
            out.SetUINT64(&MF_MT_FRAME_RATE, pack(config.fps, 1))?;
            out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            // The passthrough offer advertises 42e01f. The desktop decoder accepts
            // High. On the RTX 4070 Laptop MFT, High gained 0.9 / 1.1 dB PSNR
            // over Constrained Baseline on 720p60 testsrc2 at 1.1 / 6 Mbps
            // (2026-12-12). Strict Baseline-only receivers need a compatible stream.
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            transform.SetOutputType(0, &out, 0).context("SetOutputType(H.264)")?;

            let inp = MFCreateMediaType()?;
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

            let mut fixer = AnnexBFixer::default();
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
                name: info.name.clone(),
                config,
                transform,
                events,
                codec,
                _manager: manager,
                need_input: 0,
                provides_samples,
                output_size: stream_info.cbSize.max(config.width * config.height),
                fixer,
                bitrate: config.bitrate_bps,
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
        if keyframe && let Some(c) = &self.codec {
            let _ = set_u32(c, &CODECAPI_AVEncVideoForceKeyFrame, 1);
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
        // Small fluctuations in the bandwidth estimate do not warrant a
        // driver reconfiguration. Compare against the last accepted rate.
        if bps == self.bitrate || bps.abs_diff(self.bitrate) < self.bitrate / 10 {
            return;
        }
        if let Some(c) = &self.codec {
            match set_u32(c, &CODECAPI_AVEncCommonMeanBitRate, bps) {
                Ok(()) => {
                    debug!("bitrate {} -> {} kbps", self.bitrate / 1000, bps / 1000);
                    self.bitrate = bps;
                    if self.dynamic_buffer_size
                        && let Err(e) = set_u32(c, &CODECAPI_AVEncCommonBufferSize, (bps / 80).max(1))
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
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                Some(s)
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
                    return Ok(true);
                }
                Err(e) => return Err(e).context("ProcessOutput"),
            }
            let Some(sample) = sample else {
                bail!("encoder returned no sample")
            };
            let time = sample.GetSampleTime().unwrap_or(0);
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut ptr, None, Some(&mut len))?;
            let au = std::slice::from_raw_parts(ptr, len as usize);
            let fixed = self.fixer.fix(au);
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

fn fixer_from_type(fixer: &mut AnnexBFixer, t: &IMFMediaType) {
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

impl Drop for H264Encoder {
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
