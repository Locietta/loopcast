//! Hardware video decoding (AV1, HEVC, H.264) through Media Foundation D3D11
//! transforms, converting decoded NV12 directly on the GPU into BGRA frames for
//! [`FrameMailbox`].

use std::collections::{HashMap, VecDeque};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use log::{debug, info, warn};
use loopcast_proto::VideoCodec;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, PWSTR};

use crate::com::MtaUsage;
use crate::convert::{BgraReadback, DirectSwapChain, InputViewRejected, device_lost, fit_bgra};
use crate::encoder::{mf_startup, mf_subtype};
use crate::gpu::Gpu;
use crate::view::{DirectSurface, FrameMailbox, GpuFrameMeta, RemoteVideoStats, VideoFrame};

pub struct DecoderInfo {
    pub name: String,
    pub codec: VideoCodec,
    pub adapter_luid: Option<u64>,
    activate: IMFActivate,
    _mta: Arc<MtaUsage>,
}

// SAFETY: IMFActivate objects returned by MFTEnumEx are free-threaded.
unsafe impl Send for DecoderInfo {}

/// Hardware decoder MFTs for `codec` outputting NV12, best first.
pub fn hardware_decoders(codec: VideoCodec) -> Result<Vec<DecoderInfo>> {
    let mta = Arc::new(MtaUsage::acquire()?);
    mf_startup();
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: mf_subtype(codec),
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )
        .context("MFTEnumEx(decoder)")?;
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
                    format!("unknown {} decoder", codec.name())
                };
                let adapter_luid = activate.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok();
                out.push(DecoderInfo {
                    name,
                    codec,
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

fn decode_codec_cache() -> &'static Mutex<HashMap<Option<u64>, Vec<VideoCodec>>> {
    static CACHE: OnceLock<Mutex<HashMap<Option<u64>, Vec<VideoCodec>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Probes available hardware decoder codecs in preferred order (`AV1 > HEVC > H.264`).
/// Require both a working D3D11-aware transform and an NV12 decoder profile.
pub fn detect_hardware_decode_codecs() -> Vec<VideoCodec> {
    detect_hardware_decode_codecs_for_gpu(None)
}

/// Probes available hardware decoder codecs, restricting to `preferred_luid` when set
/// (falling back to automatic probing if that GPU cannot decode any supported codec).
pub fn detect_hardware_decode_codecs_for_gpu(preferred_luid: Option<u64>) -> Vec<VideoCodec> {
    if let Some(cached) = decode_codec_cache().lock().unwrap().get(&preferred_luid).cloned() {
        return cached;
    }
    let probed = if let Some(luid) = preferred_luid {
        let mut gpu = None;
        let on_gpu: Vec<VideoCodec> = VideoCodec::PREFERRED_ORDER
            .into_iter()
            .filter(|&codec| build_decoder_strict(&mut gpu, luid, codec, 1280, 720, 30).is_ok())
            .collect();
        if on_gpu.is_empty() {
            warn!(
                "decoder: preferred GPU (luid={luid:#x}) supports no hardware decode codecs; falling back to automatic probing"
            );
            detect_hardware_decode_codecs_for_gpu(None)
        } else {
            on_gpu
        }
    } else {
        let mut gpu = None;
        VideoCodec::PREFERRED_ORDER
            .into_iter()
            .filter(|&codec| build_decoder(&mut gpu, codec, 1280, 720, 30).is_ok())
            .collect()
    };
    decode_codec_cache()
        .lock()
        .unwrap()
        .insert(preferred_luid, probed.clone());
    probed
}

fn supports_dxva(gpu: &Gpu, codec: VideoCodec) -> Result<bool> {
    let profile = match codec {
        VideoCodec::H264 => D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
        VideoCodec::Hevc => D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
        VideoCodec::Av1 => D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0,
    };
    let video: ID3D11VideoDevice = gpu.device.cast()?;
    Ok(unsafe { video.CheckVideoDecoderFormat(&profile, DXGI_FORMAT_NV12)? }.as_bool())
}

/// Enumerates hardware-preferred decoders, falling back to all registered MFTs
/// (Windows' inbox Microsoft H.264/HEVC/AV1 MFTs use D3D11 DXVA internally
/// even though they register as `MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT`).
pub fn preferred_decoders(codec: VideoCodec) -> Result<Vec<DecoderInfo>> {
    let mut hw = hardware_decoders(codec)?;
    // A registered hardware MFT can still reject this adapter. Keep the
    // D3D11-aware inbox candidates after it so trial creation can continue.
    for info in any_decoders(codec)? {
        if !hw
            .iter()
            .any(|d| d.name == info.name && d.adapter_luid == info.adapter_luid)
        {
            hw.push(info);
        }
    }
    Ok(hw)
}

fn any_decoders(codec: VideoCodec) -> Result<Vec<DecoderInfo>> {
    let mta = Arc::new(MtaUsage::acquire()?);
    mf_startup();
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: mf_subtype(codec),
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )
        .context("MFTEnumEx(any decoder)")?;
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
                    format!("unknown {} decoder", codec.name())
                };
                let adapter_luid = activate.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok();
                out.push(DecoderInfo {
                    name,
                    codec,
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

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

fn set_bool(codec: &ICodecAPI, key: &GUID, value: bool) -> windows::core::Result<()> {
    let v = VARIANT::from(value);
    unsafe { codec.SetValue(key, &v) }
}

/// Output from [`HardwareDecoder::decode_with_surface`].
pub enum DecodedOutput {
    /// CPU-readable BGRA frame (fallback or non-DirectComposition consumer).
    Cpu(VideoFrame),
    /// Frame presented directly to a GPU DirectComposition swap chain with zero CPU readback.
    GpuPresented(GpuFrameMeta),
}

pub struct HardwareDecoder {
    pub name: String,
    pub codec: VideoCodec,
    gpu: Gpu,
    transform: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    _manager: IMFDXGIDeviceManager,
    need_input: u32,
    provides_samples: bool,
    output_size: u32,
    width: u32,
    height: u32,
    /// Single-slice scratch NV12 texture for copying non-zero array slices from DXVA pools.
    scratch_nv12: Option<(u32, u32, ID3D11Texture2D)>,
    /// System-memory upload texture when an MFT outputs CPU NV12 buffers.
    upload_nv12: Option<(u32, u32, ID3D11Texture2D)>,
    readback: Option<BgraReadback>,
    direct_swap_chain: Option<DirectSwapChain>,
    direct_disabled: bool,
    copy_decoder_surface: bool,
    hidden: bool,
    pending_in_flight: usize,
    progress: Instant,
    completed: u64,
    layout: Nv12Layout,
}

// SAFETY: used exclusively on one dedicated decode thread.
unsafe impl Send for HardwareDecoder {}

impl HardwareDecoder {
    pub fn new(info: &DecoderInfo, gpu: &Gpu, width: u32, height: u32, fps: u32) -> Result<Self> {
        mf_startup();
        unsafe {
            let transform: IMFTransform = info.activate.ActivateObject().context("ActivateObject(decoder)")?;
            let _ = info.activate.DetachObject();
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
            anyhow::ensure!(
                attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0,
                "decoder is not D3D11 aware"
            );
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("decoder rejected D3D11 manager")?;

            if let Ok(c) = transform.cast::<ICodecAPI>() {
                let _ = set_bool(&c, &CODECAPI_AVLowLatencyMode, true);
            }

            let inp = MFCreateMediaType()?;
            crate::encoder::set_bt709(&inp)?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            inp.SetGUID(&MF_MT_SUBTYPE, &mf_subtype(info.codec))?;
            inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(width.max(2), height.max(2)))?;
            inp.SetUINT64(&MF_MT_FRAME_RATE, pack(fps.max(1), 1))?;
            inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform
                .SetInputType(0, &inp, 0)
                .with_context(|| format!("decoder SetInputType({})", info.codec.name()))?;

            let (out_w, out_h, layout) = select_nv12_output_type(&transform, width.max(2), height.max(2))?;
            let stream_info = transform.GetOutputStreamInfo(0)?;
            let provides_samples = stream_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)
                != 0;

            transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let events = if is_async {
                Some(transform.cast::<IMFMediaEventGenerator>()?)
            } else {
                None
            };
            info!(
                "decoder: {} ({} {}x{}, {}) on {}",
                info.name,
                info.codec.name(),
                out_w,
                out_h,
                if is_async { "async" } else { "sync" },
                gpu.name
            );
            Ok(Self {
                name: info.name.clone(),
                codec: info.codec,
                gpu: gpu.clone(),
                transform,
                events,
                _manager: manager,
                need_input: 0,
                provides_samples,
                output_size: stream_info.cbSize.max(out_w * out_h * 3 / 2),
                width: out_w,
                height: out_h,
                scratch_nv12: None,
                upload_nv12: None,
                readback: None,
                direct_swap_chain: None,
                direct_disabled: false,
                copy_decoder_surface: false,
                hidden: false,
                pending_in_flight: 0,
                progress: Instant::now(),
                completed: 0,
                layout,
            })
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Flushes any previously submitted frames so the initialized MFT can
    /// immediately decode a fresh IDR without paying cold-start creation again.
    fn flush(&mut self) -> Result<()> {
        if self.pending_in_flight == 0 && self.completed == 0 {
            return Ok(());
        }
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)
                .context("decoder flush")?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("decoder restart stream")?;
        }
        self.pending_in_flight = 0;
        self.need_input = 0;
        self.progress = Instant::now();
        Ok(())
    }

    /// Submits one encoded access unit and collects any immediately available
    /// BGRA frames into `out`, applying `max_size` downscaling on the GPU.
    pub fn decode(
        &mut self,
        data: &[u8],
        timestamp_us: i64,
        keyframe: bool,
        max_size: Option<(u32, u32)>,
        out: &mut Vec<VideoFrame>,
    ) -> Result<()> {
        let mut decoded = Vec::new();
        self.decode_with_surface(data, timestamp_us, keyframe, max_size, None, &mut decoded)?;
        for item in decoded {
            if let DecodedOutput::Cpu(frame) = item {
                out.push(frame);
            }
        }
        Ok(())
    }

    /// Submits one encoded access unit. When `direct` is `Some`, decoded NV12
    /// frames are blitted straight onto an `IDXGISwapChain1` bound to GPUI's
    /// DirectComposition visual with zero CPU readback; otherwise falls back
    /// to BGRA CPU frames.
    pub fn decode_with_surface(
        &mut self,
        data: &[u8],
        timestamp_us: i64,
        keyframe: bool,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
        out: &mut Vec<DecodedOutput>,
    ) -> Result<()> {
        self.wait_for_input(max_size, direct, out)?;
        self.submit(data, timestamp_us, keyframe, max_size, direct, out)
    }

    fn wait_for_input(
        &mut self,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
        out: &mut Vec<DecodedOutput>,
    ) -> Result<()> {
        self.poll_events(max_size, direct, out)?;
        // Async MFTs require an METransformNeedInput token before ProcessInput.
        if self.events.is_some() && self.need_input == 0 {
            let deadline = Instant::now() + Duration::from_millis(50);
            while self.need_input == 0 && Instant::now() < deadline {
                self.poll_events(max_size, direct, out)?;
                if self.need_input == 0 {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            if self.need_input == 0 {
                bail!("decoder METransformNeedInput timed out");
            }
        }
        Ok(())
    }

    fn submit(
        &mut self,
        data: &[u8],
        timestamp_us: i64,
        keyframe: bool,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
        out: &mut Vec<DecodedOutput>,
    ) -> Result<()> {
        unsafe {
            let buf = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            buf.Unlock()?;
            buf.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(timestamp_us * 10)?;
            if keyframe {
                let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
            }
            match self.transform.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    self.drain_all(max_size, direct, out)?;
                    self.transform
                        .ProcessInput(0, &sample, 0)
                        .context("decoder ProcessInput retry")?;
                }
                Err(e) => return Err(e).context("decoder ProcessInput"),
            }
        }

        if self.events.is_some() {
            self.need_input = self.need_input.saturating_sub(1);
            if self.pending_in_flight == 0 {
                self.progress = Instant::now()
            }
            self.pending_in_flight += 1;
            self.poll_events(max_size, direct, out)?;
        } else {
            self.drain_all(max_size, direct, out)?;
        }
        Ok(())
    }

    /// Drains any buffered frames after end-of-stream (primarily for tests).
    pub fn drain(&mut self, max_size: Option<(u32, u32)>, out: &mut Vec<VideoFrame>) -> Result<()> {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        let mut decoded = Vec::new();
        if self.events.is_some() {
            let deadline = Instant::now() + Duration::from_millis(200);
            while Instant::now() < deadline {
                self.poll_events(max_size, None, &mut decoded)?;
                std::thread::sleep(Duration::from_millis(2));
            }
        } else {
            self.drain_all(max_size, None, &mut decoded)?;
        }
        for item in decoded {
            if let DecodedOutput::Cpu(frame) = item {
                out.push(frame);
            }
        }
        Ok(())
    }

    fn poll_events(
        &mut self,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
        out: &mut Vec<DecodedOutput>,
    ) -> Result<()> {
        let Some(events) = self.events.clone() else {
            return Ok(());
        };
        loop {
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(e) => return Err(e).context("decoder GetEvent"),
            };
            unsafe { event.GetStatus()?.ok() }.context("decoder event failed")?;
            let kind = unsafe { event.GetType()? };
            if kind == METransformNeedInput.0 as u32 {
                self.need_input += 1;
            } else if kind == METransformHaveOutput.0 as u32 {
                self.drain_one(max_size, direct, out)?;
            } else if kind == METransformDrainComplete.0 as u32 {
                break;
            }
        }
        Ok(())
    }

    fn drain_all(
        &mut self,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
        out: &mut Vec<DecodedOutput>,
    ) -> Result<()> {
        while self.drain_one(max_size, direct, out)? {}
        Ok(())
    }

    fn drain_one(
        &mut self,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
        out: &mut Vec<DecodedOutput>,
    ) -> Result<bool> {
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
                    let (w, h, layout) = select_nv12_output_type(&self.transform, self.width, self.height)?;
                    self.layout = layout;
                    let info = self.transform.GetOutputStreamInfo(0)?;
                    self.provides_samples = info.dwFlags
                        & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                            | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)
                        != 0;
                    self.output_size = info.cbSize.max(w * h * 3 / 2);
                    if (w, h) != (self.width, self.height) {
                        info!("decoder stream change: {}x{} -> {}x{}", self.width, self.height, w, h);
                        self.width = w;
                        self.height = h;
                        self.readback = None;
                    }
                    return Ok(true);
                }
                Err(e) => return Err(e).context("decoder ProcessOutput"),
            }
            let Some(sample) = sample else {
                return Ok(true);
            };
            self.pending_in_flight = self.pending_in_flight.saturating_sub(1);
            self.progress = Instant::now();
            self.completed += 1;
            if self.hidden {
                return Ok(true);
            }
            let ts_us = sample.GetSampleTime().unwrap_or(0) / 10;
            if let Some(item) = self.output_sample(&sample, ts_us, max_size, direct)? {
                out.push(item);
            }
            Ok(true)
        }
    }

    unsafe fn output_sample(
        &mut self,
        sample: &IMFSample,
        timestamp_us: i64,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
    ) -> Result<Option<DecodedOutput>> {
        let buffer = unsafe { sample.GetBufferByIndex(0)? };
        let (nv12_tex, tex_w, tex_h, slice, decoder_surface) = if let Ok(dxgi_buf) = buffer.cast::<IMFDXGIBuffer>() {
            let mut raw_tex: Option<ID3D11Texture2D> = None;
            unsafe {
                dxgi_buf
                    .GetResource(
                        &ID3D11Texture2D::IID,
                        (&mut raw_tex as *mut Option<ID3D11Texture2D>).cast(),
                    )
                    .context("IMFDXGIBuffer::GetResource")?;
            }
            let tex = raw_tex.context("missing DXGI decoded texture")?;
            let subresource = unsafe { dxgi_buf.GetSubresourceIndex()? };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut desc) };
            anyhow::ensure!(
                desc.MipLevels == 1 && subresource < desc.ArraySize,
                "invalid DXVA subresource"
            );
            (tex, desc.Width, desc.Height, subresource, true)
        } else {
            let layout = self.layout;
            let tex = self.ensure_upload_nv12(layout.width, layout.height)?;
            let packed = copy_nv12(sample, layout)?;
            unsafe {
                self.gpu
                    .context
                    .UpdateSubresource(&tex, 0, None, packed.as_ptr().cast(), layout.width, 0)
            };
            (tex, layout.width, layout.height, 0, false)
        };

        let mut scratch = decoder_surface && self.copy_decoder_surface;
        loop {
            let (tex, index) = if scratch {
                let dst = self.ensure_scratch_nv12(tex_w, tex_h)?;
                unsafe {
                    self.gpu
                        .context
                        .CopySubresourceRegion(&dst, 0, 0, 0, 0, &nv12_tex, slice, None)
                };
                (dst, 0)
            } else {
                (nv12_tex.clone(), slice)
            };
            let output = self.present(&tex, index, (tex_w, tex_h), timestamp_us, max_size, direct);
            match output {
                Err(e) if decoder_surface && !scratch && !device_lost(&e) && e.is::<InputViewRejected>() => {
                    debug!("DXVA surface view unsupported, caching scratch-copy path");
                    self.copy_decoder_surface = true;
                    scratch = true;
                }
                other => return other,
            }
        }
    }

    fn present(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
        slice: u32,
        (tex_w, tex_h): (u32, u32),
        timestamp_us: i64,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
    ) -> Result<Option<DecodedOutput>> {
        let content = (self.width.min(tex_w), self.height.min(tex_h));
        if let Some(surface) = direct
            && !self.direct_disabled
        {
            let presented = (|| -> Result<()> {
                let sc = match &mut self.direct_swap_chain {
                    Some(sc) => sc,
                    None => self
                        .direct_swap_chain
                        .insert(DirectSwapChain::new(&self.gpu, (tex_w, tex_h), content)?),
                };
                sc.present_slice(nv12_tex, (tex_w, tex_h), content, slice, surface)
            })();
            match presented {
                Ok(()) => {
                    return Ok(Some(DecodedOutput::GpuPresented(GpuFrameMeta {
                        width: content.0,
                        height: content.1,
                        timestamp_us,
                    })));
                }
                Err(e) if device_lost(&e) || (e.is::<InputViewRejected>() && !self.copy_decoder_surface) => {
                    return Err(e);
                }
                Err(e) => {
                    warn!("zero-copy DirectComposition presentation unavailable ({e:#}); falling back to CPU readback");
                    self.direct_swap_chain = None;
                    self.direct_disabled = true;
                }
            }
        }

        let target = match max_size {
            Some((mw, mh)) => fit_bgra(content, (round_up_64(mw.max(2)), round_up_64(mh.max(2)))),
            None => content,
        };
        let recreate = self.readback.as_ref().is_none_or(|r| r.output_size() != target);
        if recreate {
            self.readback = Some(BgraReadback::new_nv12(&self.gpu, (tex_w, tex_h), target)?);
        }
        let reader = self.readback.as_mut().unwrap();
        reader.submit_slice(nv12_tex, content, timestamp_us, slice)?;
        Ok(reader.finish(true)?.map(DecodedOutput::Cpu))
    }

    fn ensure_scratch_nv12(&mut self, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        if let Some((sw, sh, tex)) = &self.scratch_nv12
            && *sw == w
            && *sh == h
        {
            return Ok(tex.clone());
        }
        let tex = create_nv12_texture(&self.gpu, w, h)?;
        self.scratch_nv12 = Some((w, h, tex.clone()));
        Ok(tex)
    }

    fn ensure_upload_nv12(&mut self, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        if let Some((sw, sh, tex)) = &self.upload_nv12
            && *sw == w
            && *sh == h
        {
            return Ok(tex.clone());
        }
        let tex = create_nv12_texture(&self.gpu, w, h)?;
        self.upload_nv12 = Some((w, h, tex.clone()));
        Ok(tex)
    }
}

impl Drop for HardwareDecoder {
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

fn create_nv12_texture(gpu: &Gpu, width: u32, height: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: 0,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.context("create scratch NV12 texture")?;
    tex.context("missing scratch NV12 texture")
}

#[derive(Clone, Copy)]
struct Nv12Layout {
    width: u32,
    height: u32,
    stride: u32,
}

fn pack_nv12(data: &[u8], layout: Nv12Layout) -> Result<Vec<u8>> {
    let (w, h, pitch) = (layout.width as usize, layout.height as usize, layout.stride as usize);
    anyhow::ensure!(
        w > 0 && h > 0 && w.is_multiple_of(2) && h.is_multiple_of(2) && pitch >= w,
        "invalid NV12 layout"
    );
    let rows = h + h / 2;
    let expected = pitch
        .checked_mul(rows - 1)
        .and_then(|n| n.checked_add(w))
        .context("NV12 layout overflow")?;
    anyhow::ensure!(data.len() >= expected, "truncated NV12 sample");
    let mut packed = Vec::with_capacity(w * rows);
    for row in data.chunks(pitch).take(rows) {
        packed.extend_from_slice(&row[..w]);
    }
    Ok(packed)
}

fn copy_nv12(sample: &IMFSample, layout: Nv12Layout) -> Result<Vec<u8>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        if let Ok(surface) = buffer.cast::<IMF2DBuffer>() {
            // IMF2DBuffer performs the pitch-aware plane copy, including
            // surface padding that differs from MF_MT_DEFAULT_STRIDE.
            let size = surface.GetContiguousLength()? as usize;
            anyhow::ensure!(
                size == layout.width as usize * layout.height as usize * 3 / 2,
                "invalid 2D NV12 length"
            );
            let mut packed = vec![0; size];
            surface.ContiguousCopyTo(&mut packed)?;
            return Ok(packed);
        }
        let mut ptr = std::ptr::null_mut();
        let mut len = 0;
        buffer.Lock(&mut ptr, None, Some(&mut len))?;
        let result = if ptr.is_null() {
            Err(anyhow::anyhow!("null NV12 buffer"))
        } else {
            pack_nv12(std::slice::from_raw_parts(ptr, len as usize), layout)
        };
        buffer.Unlock()?;
        result
    }
}

unsafe fn select_nv12_output_type(
    transform: &IMFTransform,
    fallback_w: u32,
    fallback_h: u32,
) -> Result<(u32, u32, Nv12Layout)> {
    let mut idx = 0u32;
    loop {
        let t = match unsafe { transform.GetOutputAvailableType(0, idx) } {
            Ok(t) => t,
            Err(e) if e.code() == MF_E_NO_MORE_TYPES => {
                bail!("decoder exposes no NV12 output type");
            }
            Err(e) => return Err(e).context("GetOutputAvailableType"),
        };
        idx += 1;
        if let Ok(sub) = unsafe { t.GetGUID(&MF_MT_SUBTYPE) }
            && sub == MFVideoFormat_NV12
        {
            unsafe {
                transform
                    .SetOutputType(0, &t, 0)
                    .context("decoder SetOutputType(NV12)")?
            };
            // Prefer the visible display aperture (e.g. 1920x1080 or 640x360) over
            // macroblock-aligned MF_MT_FRAME_SIZE (1920x1088 or 640x368).
            let visible = unsafe {
                display_aperture(&t)
                    .or_else(|| t.GetUINT64(&MF_MT_FRAME_SIZE).ok().map(unpack))
                    .unwrap_or((fallback_w, fallback_h))
            };
            let (width, height) = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE) }.map(unpack).unwrap_or(visible);
            let stride = unsafe { t.GetUINT32(&MF_MT_DEFAULT_STRIDE) }.unwrap_or(width);
            anyhow::ensure!(
                width > 0 && height > 0 && width <= 16384 && height <= 16384,
                "invalid NV12 coded dimensions"
            );
            return Ok((visible.0.max(2), visible.1.max(2), Nv12Layout { width, height, stride }));
        }
    }
}

unsafe fn display_aperture(t: &IMFMediaType) -> Option<(u32, u32)> {
    for key in [&MF_MT_MINIMUM_DISPLAY_APERTURE, &MF_MT_GEOMETRIC_APERTURE] {
        let mut area = MFVideoArea::default();
        let bytes = unsafe {
            std::slice::from_raw_parts_mut((&mut area as *mut MFVideoArea).cast::<u8>(), size_of::<MFVideoArea>())
        };
        if unsafe { t.GetBlob(key, bytes, None) }.is_ok() && area.Area.cx > 0 && area.Area.cy > 0 {
            return Some((area.Area.cx as u32, area.Area.cy as u32));
        }
    }
    None
}

fn round_up_64(v: u32) -> u32 {
    v.saturating_add(63) & !63
}

/// One encoded access unit fed from the QUIC receiver into [`HardwareVideoPlayer`].
pub struct EncodedVideoPacket {
    pub gop_id: u64,
    pub color_flags: u8,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub timestamp_us: i64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// Bounded local hardware-decoder packet queue (~200 ms burst absorption at
/// 60 fps so 1–2 RTT QUIC retransmit bursts decode smoothly without false PLIs).
const MAX_QUEUE: usize = 12;
const MAX_AGE: Duration = Duration::from_millis(140);
const OUTPUT_POLL: Duration = Duration::from_millis(5);

/// Map the sender's audio tail to local device time. The u32 millisecond
/// clock wraps after ~49 days. Only nearby samples are useful for sync.
struct AudioClock {
    timestamp_ms: u32,
    playout_at: Instant,
}

impl AudioClock {
    fn video_wait(&self, video_us: i64, now: Instant) -> Duration {
        let delta_ms = (video_us.div_euclid(1000) as u32).wrapping_sub(self.timestamp_ms) as i32;
        if delta_ms.unsigned_abs() > 150 {
            return Duration::ZERO;
        }
        let delta_us = i64::from(delta_ms) * 1000 + video_us.rem_euclid(1000);
        let remaining_us = self.playout_at.saturating_duration_since(now).as_micros() as i64
            - now.saturating_duration_since(self.playout_at).as_micros() as i64;
        // Leave one output poll for MFT submission. Never delay late video.
        Duration::from_micros((remaining_us + delta_us - OUTPUT_POLL.as_micros() as i64).max(0) as u64)
    }
}

#[derive(Default)]
struct PacketQueue {
    audio: Option<AudioClock>,
    gop_id: Option<u64>,
    packets: VecDeque<(Instant, EncodedVideoPacket)>,
    epoch: u64,
    waiting_since: Option<Instant>,
}

impl PacketQueue {
    fn invalidate(&mut self, now: Instant) {
        self.packets.clear();
        self.epoch = self.epoch.wrapping_add(1);
        self.waiting_since = Some(now);
    }

    fn stale(&self, now: Instant) -> bool {
        self.packets
            .front()
            .is_some_and(|(when, _)| now.duration_since(*when) >= MAX_AGE)
    }

    fn push(&mut self, now: Instant, pkt: EncodedVideoPacket) -> bool {
        if pkt.keyframe {
            if self.gop_id.is_some_and(|current| pkt.gop_id < current) {
                return false;
            }
            self.gop_id = Some(pkt.gop_id);
            self.invalidate(now);
            self.waiting_since = None;
        } else if self.waiting_since.is_some() || self.gop_id != Some(pkt.gop_id) {
            return false;
        } else if self.packets.len() >= MAX_QUEUE || self.stale(now) {
            self.invalidate(now);
            return false;
        }
        self.packets.push_back((now, pkt));
        true
    }
}

struct PlayerShared {
    queue: Mutex<PacketQueue>,
    ready: Condvar,
    on_need_keyframe: Arc<dyn Fn() + Send + Sync>,
    stopping: AtomicBool,
    ended: AtomicBool,
    decoded: AtomicU64,
    shown: AtomicU64,
    size: AtomicU64,
    max_size: AtomicU64,
    rate: Mutex<(Instant, u64, u64, f64, f64)>,
}

/// Dedicated-thread Media Foundation hardware video player feeding a [`FrameMailbox`].
/// Automatically recreates the hardware decoder if the stream's codec changes mid-call.
pub struct HardwareVideoPlayer {
    pub mailbox: FrameMailbox,
    shared: Arc<PlayerShared>,
    thread: Option<JoinHandle<()>>,
}

impl HardwareVideoPlayer {
    pub fn start(name: impl Into<String>) -> Result<Self> {
        Self::start_with_pli_and_gpu(name, Arc::new(|| {}), None)
    }

    pub fn start_with_pli(name: impl Into<String>, on_need_keyframe: Arc<dyn Fn() + Send + Sync>) -> Result<Self> {
        Self::start_with_pli_and_gpu(name, on_need_keyframe, None)
    }

    pub fn start_with_pli_and_gpu(
        name: impl Into<String>,
        on_need_keyframe: Arc<dyn Fn() + Send + Sync>,
        preferred_gpu: Option<u64>,
    ) -> Result<Self> {
        let mailbox = FrameMailbox::new_gpu_capable();
        let mta = MtaUsage::acquire()?;
        let shared = Arc::new(PlayerShared {
            queue: Mutex::new(PacketQueue::default()),
            ready: Condvar::new(),
            on_need_keyframe,
            stopping: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            decoded: AtomicU64::new(0),
            shown: AtomicU64::new(0),
            size: AtomicU64::new(0),
            max_size: AtomicU64::new(0),
            rate: Mutex::new((Instant::now(), 0, 0, 0.0, 0.0)),
        });
        let mb = mailbox.clone();
        let sh = shared.clone();
        let label = name.into();
        let thread = std::thread::Builder::new()
            .name(format!("loopcast-hwdec-{label}"))
            .spawn(move || {
                let _mta = mta;
                player_loop(mb, &sh, preferred_gpu);
                sh.ended.store(true, Ordering::Release);
            })?;
        Ok(Self {
            mailbox,
            shared,
            thread: Some(thread),
        })
    }

    pub(crate) fn sync_screen_audio(&self, timestamp_ms: u32, buffered_us: i64) {
        self.shared.queue.lock().unwrap().audio = (buffered_us > 0).then(|| AudioClock {
            timestamp_ms,
            playout_at: Instant::now() + Duration::from_micros(buffered_us as u64),
        });
        self.shared.ready.notify_one();
    }

    pub fn push(&self, packet: EncodedVideoPacket) -> bool {
        let s = &self.shared;
        let mut q = s.queue.lock().unwrap();
        if s.stopping.load(Ordering::Acquire) || self.is_ended() {
            return false;
        }
        let waiting = q.waiting_since.is_some();
        let accepted = q.push(Instant::now(), packet);
        drop(q);
        s.ready.notify_one();
        if !accepted && !waiting {
            (s.on_need_keyframe)()
        }
        accepted
    }

    pub fn set_max_size(&self, max: Option<(u32, u32)>) {
        let v = max.map_or(0, |(w, h)| pack(w.max(2), h.max(2)));
        self.shared.max_size.store(v, Ordering::Relaxed);
    }

    pub fn is_ended(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> RemoteVideoStats {
        let s = &self.shared;
        let mut r = s.rate.lock().unwrap();
        let now = Instant::now();
        let dt = now.duration_since(r.0);
        if dt >= Duration::from_millis(500) {
            let decoded = s.decoded.load(Ordering::Relaxed);
            let shown = s.shown.load(Ordering::Relaxed);
            let secs = dt.as_secs_f64();
            r.3 = (shown - r.2) as f64 / secs;
            r.4 = (decoded - r.1) as f64 / secs;
            (r.0, r.1, r.2) = (now, decoded, shown);
        }
        let (width, height) = unpack(s.size.load(Ordering::Relaxed));
        RemoteVideoStats {
            width,
            height,
            fps: r.3,
            decoded_fps: r.4,
        }
    }

    pub fn end(&self) {
        let _guard = self.shared.queue.lock().unwrap();
        self.shared.stopping.store(true, Ordering::Release);
        self.shared.ready.notify_all();
    }
}

impl Drop for HardwareVideoPlayer {
    fn drop(&mut self) {
        self.end();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

trait PlayerDecoder {
    fn codec(&self) -> VideoCodec;
    fn pending_in_flight(&self) -> usize;
    fn progress(&self) -> Instant;
    fn completed(&self) -> u64;
    fn dimensions(&self) -> (u32, u32);
    fn set_hidden(&mut self, hidden: bool);
    fn flush(&mut self) -> Result<()>;
    fn wait_for_input(
        &mut self,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
        out: &mut Vec<DecodedOutput>,
    ) -> Result<()>;
    fn submit(
        &mut self,
        data: &[u8],
        timestamp_us: i64,
        keyframe: bool,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
        out: &mut Vec<DecodedOutput>,
    ) -> Result<()>;
    fn poll_events(
        &mut self,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
        out: &mut Vec<DecodedOutput>,
    ) -> Result<()>;
}

impl PlayerDecoder for HardwareDecoder {
    fn codec(&self) -> VideoCodec {
        self.codec
    }
    fn pending_in_flight(&self) -> usize {
        self.pending_in_flight
    }
    fn progress(&self) -> Instant {
        self.progress
    }
    fn completed(&self) -> u64 {
        self.completed
    }
    fn dimensions(&self) -> (u32, u32) {
        HardwareDecoder::dimensions(self)
    }
    fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
    }
    fn flush(&mut self) -> Result<()> {
        HardwareDecoder::flush(self)
    }
    fn wait_for_input(
        &mut self,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
        out: &mut Vec<DecodedOutput>,
    ) -> Result<()> {
        HardwareDecoder::wait_for_input(self, max_size, direct, out)
    }
    fn submit(
        &mut self,
        data: &[u8],
        timestamp_us: i64,
        keyframe: bool,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
        out: &mut Vec<DecodedOutput>,
    ) -> Result<()> {
        HardwareDecoder::submit(self, data, timestamp_us, keyframe, max_size, direct, out)
    }
    fn poll_events(
        &mut self,
        max_size: Option<(u32, u32)>,
        direct: Option<&DirectSurface>,
        out: &mut Vec<DecodedOutput>,
    ) -> Result<()> {
        HardwareDecoder::poll_events(self, max_size, direct, out)
    }
}

fn player_loop(mailbox: FrameMailbox, shared: &PlayerShared, preferred_gpu: Option<u64>) {
    let mut gpu = None;
    run_player_loop(
        mailbox,
        shared,
        &mut gpu,
        |gpu_slot, codec, w, h, fps| build_decoder_on(gpu_slot, preferred_gpu, codec, w, h, fps),
        |gpu, err| {
            if device_lost(err)
                || gpu
                    .as_ref()
                    .is_some_and(|g| unsafe { g.device.GetDeviceRemovedReason() }.is_err())
            {
                *gpu = None;
                true
            } else {
                false
            }
        },
    );
}

fn run_player_loop<S, D: PlayerDecoder>(
    mailbox: FrameMailbox,
    shared: &PlayerShared,
    state: &mut S,
    mut build: impl FnMut(&mut S, VideoCodec, u32, u32, u32) -> Result<D>,
    mut check_device_lost: impl FnMut(&mut S, &anyhow::Error) -> bool,
) {
    let mut decoder: Option<D> = None;
    let mut flushed_epoch: Option<u64> = None;
    let mut frames = Vec::new();
    let mut last_input = Instant::now();
    loop {
        let mut q = shared.queue.lock().unwrap();
        if shared.stopping.load(Ordering::Acquire) {
            break;
        }
        if q.packets.is_empty() {
            let wait = if decoder.as_ref().is_some_and(|d| d.pending_in_flight() > 0) {
                OUTPUT_POLL
            } else {
                Duration::from_millis(100)
            };
            q = shared.ready.wait_timeout(q, wait).unwrap().0;
            if shared.stopping.load(Ordering::Acquire) {
                break;
            }
        }
        let now = Instant::now();
        // A lost final GOP can leave an idle MFT with no output in flight.
        // The sender normally refreshes static images every 1.2 seconds.
        if q.packets.is_empty() && q.waiting_since.is_none() && now.duration_since(last_input) >= Duration::from_secs(2)
        {
            last_input = now;
            drop(q);
            (shared.on_need_keyframe)();
            continue;
        }
        if q.stale(now)
            || q.waiting_since
                .is_some_and(|t| now.duration_since(t) >= Duration::from_millis(1500))
        {
            q.invalidate(now);
            let ep = q.epoch;
            drop(q);
            (shared.on_need_keyframe)();
            if flushed_epoch != Some(ep) {
                flushed_epoch = Some(ep);
                if let Some(dec) = decoder.as_mut()
                    && let Err(e) = dec.flush()
                {
                    warn!("hardware decoder flush failed: {e:#}");
                    decoder = None;
                }
            }
            continue;
        }
        if q.waiting_since.is_some() {
            let ep = q.epoch;
            drop(q);
            // Keep an already-initialized decoder warm across ordinary queue
            // invalidation (such as cold-start overflow) instead of tearing it
            // down and re-triggering the same initialization stall.
            if flushed_epoch != Some(ep) {
                flushed_epoch = Some(ep);
                if let Some(dec) = decoder.as_mut()
                    && let Err(e) = dec.flush()
                {
                    warn!("hardware decoder flush failed: {e:#}");
                    decoder = None;
                }
            }
            continue;
        }
        let packet = q.packets.pop_front();
        if packet.is_some() {
            last_input = now;
        }
        let epoch = q.epoch;
        drop(q);
        let max_raw = unpack(shared.max_size.load(Ordering::Relaxed));
        let max_size = (max_raw.0 > 0).then_some(max_raw);
        let direct = mailbox.active_direct_surface();
        frames.clear();
        let result = (|| -> Result<()> {
            if let Some((_, pkt)) = &packet
                && decoder.as_ref().is_none_or(|d| d.codec() != pkt.codec)
            {
                anyhow::ensure!(pkt.keyframe, "new decoder needs a keyframe");
                decoder = None;
                decoder = Some(build(state, pkt.codec, pkt.width, pkt.height, pkt.fps)?);
                flushed_epoch = None;
            }
            let Some(dec) = decoder.as_mut() else { return Ok(()) };
            dec.set_hidden(mailbox.is_direct_hidden());
            let before = dec.completed();
            if let Some((arrival, pkt)) = packet {
                dec.wait_for_input(max_size, direct.as_ref(), &mut frames)?;
                // Initialization or an async input wait can outlast this GOP.
                // Drop the popped packet too if a newer keyframe won the race.
                let mut queue = shared.queue.lock().unwrap();
                // Bound sync latency independently of queue age, leaving room
                // for new packets at high frame rates. Wake on stop or a new GOP.
                let budget = Duration::from_micros((4_000_000 / u64::from(pkt.fps.max(1))).min(40_000));
                loop {
                    if queue.epoch != epoch || shared.stopping.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    let Some(clock) = &queue.audio else { break };
                    let now = Instant::now();
                    let wait = clock
                        .video_wait(pkt.timestamp_us, now)
                        .min(budget.saturating_sub(now.duration_since(arrival)));
                    if wait.is_zero() || queue.packets.len() >= MAX_QUEUE - 1 {
                        break;
                    }
                    queue = shared.ready.wait_timeout(queue, wait).unwrap().0;
                }
                drop(queue);
                // A cold MFT may take longer than the queue budget to open.
                // Keep the first keyframe unless superseded or the queued tail
                // has overflowed. Repeated cold starts could otherwise starve it.
                anyhow::ensure!(
                    pkt.keyframe || arrival.elapsed() < MAX_AGE,
                    "decoder packet expired before submission"
                );
                dec.submit(
                    &pkt.data,
                    pkt.timestamp_us,
                    pkt.keyframe,
                    max_size,
                    direct.as_ref(),
                    &mut frames,
                )?;
            } else if dec.pending_in_flight() > 0 {
                dec.poll_events(max_size, direct.as_ref(), &mut frames)?;
            }
            anyhow::ensure!(
                dec.pending_in_flight() == 0 || dec.progress().elapsed() < Duration::from_millis(500),
                "decoder output timed out"
            );
            shared.decoded.fetch_add(dec.completed() - before, Ordering::Relaxed);
            let (w, h) = dec.dimensions();
            shared.size.store(pack(w, h), Ordering::Relaxed);
            Ok(())
        })();
        if let Err(e) = result {
            warn!("hardware decode failed: {e:#}");
            decoder = None;
            flushed_epoch = None;
            if check_device_lost(state, &e) {
                mailbox.clear();
            }
            let mut q = shared.queue.lock().unwrap();
            if q.epoch == epoch {
                q.invalidate(Instant::now());
                drop(q);
                (shared.on_need_keyframe)();
            }
            continue;
        }
        if shared.queue.lock().unwrap().epoch != epoch || mailbox.is_direct_hidden() {
            continue;
        }
        for item in frames.drain(..) {
            match item {
                DecodedOutput::Cpu(frame) => mailbox.push(frame),
                DecodedOutput::GpuPresented(meta) => mailbox.push_gpu_frame(meta.width, meta.height, meta.timestamp_us),
            }
            shared.shown.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Match priority for pairing a decoder MFT with an explicitly selected DXGI adapter.
/// `0` = exact LUID, `1` = matching vendor name, `2` = generic/inbox DXVA MFT, `None` = other GPU/vendor.
fn decoder_priority_for_adapter(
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

fn build_decoder_strict(
    gpu_slot: &mut Option<Gpu>,
    target_luid: u64,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<HardwareDecoder> {
    let decoders = preferred_decoders(codec)?;
    if decoders.is_empty() {
        bail!("no Media Foundation decoder available for {}", codec.name());
    }
    let gpu = if let Some(existing) = gpu_slot.as_ref()
        && existing.luid == target_luid
    {
        existing.clone()
    } else {
        Gpu::new(Some(target_luid))?
    };
    anyhow::ensure!(
        supports_dxva(&gpu, codec).unwrap_or(false),
        "GPU '{}' does not support {} DXVA decode",
        gpu.name,
        codec.name()
    );
    let mut matching: Vec<_> = decoders
        .into_iter()
        .filter_map(|info| {
            let prio = decoder_priority_for_adapter(info.adapter_luid, &info.name, gpu.luid, gpu.vendor_id)?;
            Some((prio, info))
        })
        .collect();
    matching.sort_by_key(|(prio, _)| *prio);
    let mut last_err = None;
    for (_, info) in matching {
        match HardwareDecoder::new(&info, &gpu, width, height, fps) {
            Ok(dec) => {
                *gpu_slot = Some(gpu);
                return Ok(dec);
            }
            Err(e) => {
                warn!(
                    "decoder '{}' failed on selected GPU '{}' (luid={:#x}): {e:#}",
                    info.name, gpu.name, gpu.luid
                );
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        anyhow::anyhow!(
            "no compatible {} decoder found on selected GPU '{}'",
            codec.name(),
            gpu.name
        )
    }))
}

fn build_decoder_on(
    gpu_slot: &mut Option<Gpu>,
    preferred_gpu: Option<u64>,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<HardwareDecoder> {
    if let Some(target_luid) = preferred_gpu {
        match build_decoder_strict(gpu_slot, target_luid, codec, width, height, fps) {
            Ok(dec) => return Ok(dec),
            Err(e) => {
                warn!(
                    "decoder: selected GPU (luid={target_luid:#x}) could not decode {} ({e:#}); falling back to automatic selection",
                    codec.name()
                );
            }
        }
    }
    build_decoder(gpu_slot, codec, width, height, fps)
}

fn build_decoder(
    gpu_slot: &mut Option<Gpu>,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<HardwareDecoder> {
    let decoders = preferred_decoders(codec)?;
    if decoders.is_empty() {
        bail!("no Media Foundation decoder available for {}", codec.name());
    }
    let mut last_err = None;
    for info in decoders {
        let candidates = crate::gpu::candidate_adapter_luids(info.adapter_luid, &info.name);
        for luid in candidates {
            let gpu = if let Some(existing) = gpu_slot.as_ref()
                && luid.is_none_or(|l| l == existing.luid)
            {
                existing.clone()
            } else {
                match Gpu::new(luid) {
                    Ok(g) => g,
                    Err(e) => {
                        last_err = Some(e);
                        continue;
                    }
                }
            };
            if !supports_dxva(&gpu, codec).unwrap_or(false) {
                continue;
            }
            match HardwareDecoder::new(&info, &gpu, width, height, fps) {
                Ok(dec) => {
                    *gpu_slot = Some(gpu);
                    return Ok(dec);
                }
                Err(e) => {
                    warn!(
                        "decoder '{}' failed on GPU '{}' (luid={:#x}): {e:#}",
                        info.name, gpu.name, gpu.luid
                    );
                    last_err = Some(e);
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no compatible {} decoder/GPU pair found", codec.name())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::Converter;
    use crate::encoder::{EncoderConfig, HardwareEncoder, encoder_candidates, hardware_encoders};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    #[test]
    fn audio_clock_tracks_device_playout_across_wrap_and_silence() {
        let now = Instant::now();
        let clock = AudioClock {
            timestamp_ms: u32::MAX - 4,
            playout_at: now + Duration::from_millis(30),
        };
        let video_us = (i64::from(u32::MAX) + 1) * 1000 + 5000;
        assert_eq!(clock.video_wait(video_us, now), Duration::from_millis(35));
        assert_eq!(
            clock.video_wait(video_us, now + Duration::from_millis(40)),
            Duration::ZERO
        );
        assert_eq!(clock.video_wait(video_us - 50_000, now), Duration::ZERO);
        assert_eq!(clock.video_wait(video_us + 200_000, now), Duration::ZERO);
    }

    #[test]
    fn queue_replaces_old_gop_and_bounds_age_and_depth() {
        let packet = |keyframe| EncodedVideoPacket {
            gop_id: 1,
            color_flags: loopcast_proto::COLOR_BT709,
            codec: VideoCodec::Av1,
            width: 640,
            height: 360,
            fps: 30,
            timestamp_us: 0,
            keyframe,
            data: vec![],
        };
        let mut q = PacketQueue::default();
        let now = Instant::now();
        assert!(q.push(now, packet(true)));
        for keyframe in [true, false] {
            let mut old = packet(keyframe);
            old.gop_id = 0;
            assert!(!q.push(now, old));
        }
        assert_eq!(q.packets.len(), 1);
        let popped_epoch = q.epoch;
        q.packets.pop_front();
        assert!(q.push(now, packet(false)));
        assert!(q.push(now, packet(true)));
        assert_ne!(popped_epoch, q.epoch);
        assert_eq!(q.packets.len(), 1);
        assert!(!q.push(now + MAX_AGE, packet(false)));
        assert!(q.packets.is_empty() && q.waiting_since.is_some());
        assert!(!q.push(now, packet(false)));
        assert!(q.push(now, packet(true)));
        for _ in 1..MAX_QUEUE {
            assert!(q.push(now, packet(false)))
        }
        assert!(!q.push(now, packet(false)));
        assert!(q.packets.is_empty());
    }

    #[test]
    fn decoder_priority_prefers_selected_gpu_and_allows_inbox_dxva_mft() {
        assert_eq!(
            decoder_priority_for_adapter(Some(200), "NVIDIA H.264 Decoder", 200, 0x10DE),
            Some(0)
        );
        assert_eq!(
            decoder_priority_for_adapter(Some(100), "Intel H.264 Decoder", 200, 0x10DE),
            None
        );
        assert_eq!(
            decoder_priority_for_adapter(None, "NVIDIA HEVC Decoder", 200, 0x10DE),
            Some(1)
        );
        assert_eq!(
            decoder_priority_for_adapter(None, "AMD Video Decoder", 200, 0x10DE),
            None
        );
        // Microsoft inbox DXVA decoders have no adapter LUID or vendor string and run on the chosen D3D11 device.
        assert_eq!(
            decoder_priority_for_adapter(None, "Microsoft H264 Video Decoder MFT", 200, 0x10DE),
            Some(2)
        );
    }

    #[test]
    fn nv12_packs_both_planes_and_rejects_short_samples() {
        let layout = Nv12Layout {
            width: 2,
            height: 2,
            stride: 4,
        };
        let data = [1, 2, 0, 0, 3, 4, 0, 0, 5, 6];
        assert_eq!(pack_nv12(&data, layout).unwrap(), [1, 2, 3, 4, 5, 6]);
        assert!(pack_nv12(&data[..9], layout).is_err());
    }

    fn test_player(codec: VideoCodec, samples: &[crate::encoder::EncodedFrame]) {
        let requests = Arc::new(AtomicU64::new(0));
        let on_pli = requests.clone();
        let player = HardwareVideoPlayer::start_with_pli(
            "synthetic",
            Arc::new(move || {
                on_pli.fetch_add(1, Ordering::Relaxed);
            }),
        )
        .unwrap();
        let send = |i: usize, expected: bool| {
            let sample = &samples[i];
            assert_eq!(
                player.push(EncodedVideoPacket {
                    gop_id: 1,
                    color_flags: loopcast_proto::COLOR_BT709,
                    codec,
                    width: 640,
                    height: 360,
                    fps: 30,
                    timestamp_us: sample.time_100ns / 10,
                    keyframe: sample.keyframe,
                    data: sample.data.clone(),
                }),
                expected
            );
        };
        let wait = |done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() && start.elapsed() < Duration::from_secs(1) {
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(done(), "player timeout, PLIs: {}", requests.load(Ordering::Relaxed));
        };
        // Missing initial IDR is rejected immediately and fires a PLI; then
        // hidden IDR decode followed by a visible delta populates the mailbox.
        send(1, false);
        wait(&|| requests.load(Ordering::Relaxed) > 0);
        player.mailbox.set_direct_hidden(true);
        send(0, true);
        wait(&|| player.shared.decoded.load(Ordering::Relaxed) > 0);
        assert_eq!(player.mailbox.generation(), 0);
        player.mailbox.set_direct_hidden(false);
        send(1, true);
        wait(&|| player.mailbox.latest().is_some());
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        println!("HardwareVideoPlayer PLI, hidden IDR, visible delta OK");
    }

    fn test_visual(gpu: &Gpu, bgra: &ID3D11Texture2D, nv12: &ID3D11Texture2D, size: (u32, u32)) {
        use windows::Win32::Graphics::DirectComposition::{DCompositionCreateDevice, IDCompositionDevice};
        use windows::Win32::Graphics::Dxgi::IDXGIDevice;
        let device: IDXGIDevice = gpu.device.cast().unwrap();
        let composition: IDCompositionDevice = unsafe { DCompositionCreateDevice(&device) }.unwrap();
        let visual = unsafe { composition.CreateVisual() }.unwrap();
        let mailbox = FrameMailbox::new_gpu_capable();
        let commits = Arc::new(AtomicU64::new(0));
        let counter = commits.clone();
        mailbox.set_display_size(320, 180);
        mailbox.attach_direct_surface(visual, move || {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        let surface = mailbox.active_direct_surface().unwrap();
        let mut presenter = DirectSwapChain::new(gpu, size, size).unwrap();
        presenter.present_slice(bgra, size, size, 0, &surface).unwrap();
        unsafe { composition.Commit() }.unwrap();
        let count = commits.load(Ordering::Relaxed);
        assert!(count > 0);
        mailbox.set_display_size(320, 180);
        assert_eq!(commits.load(Ordering::Relaxed), count);
        mailbox.set_display_size(960, 540);
        assert_eq!(commits.load(Ordering::Relaxed), count + 1);
        unsafe { composition.Commit() }.unwrap();
        presenter.present_nv12(nv12, size, size, &surface).unwrap();
        println!("DirectComposition BGRA preview, resize callback and NV12 present OK");
    }

    /// `cargo test -p loopcast-core -- --ignored --nocapture hardware_codec_roundtrip`
    #[test]
    #[ignore = "requires GPU hardware codec"]
    fn hardware_codec_roundtrip() {
        let enc_codecs = crate::encoder::detect_hardware_encode_codecs();
        let dec_codecs = detect_hardware_decode_codecs();
        println!("encode codecs: {enc_codecs:?}");
        println!("decode codecs: {dec_codecs:?}");
        assert!(!enc_codecs.is_empty());
        assert!(!dec_codecs.is_empty());

        for codec in VideoCodec::PREFERRED_ORDER {
            if !enc_codecs.contains(&codec) || !dec_codecs.contains(&codec) {
                continue;
            }
            for mf_only in [false, true] {
                let mut list = if mf_only {
                    hardware_encoders(codec)
                } else {
                    encoder_candidates(codec)
                }
                .unwrap();
                if list.is_empty() {
                    println!("{}: MF encoder unavailable", codec.name());
                    continue;
                }
                let enc_info = list.remove(0);
                let luid = crate::gpu::candidate_adapter_luids(enc_info.adapter_luid, &enc_info.name)[0];
                let gpu = Gpu::new(luid).unwrap();
                let (w, h, fps) = (640u32, 360u32, 30u32);

                // Create a synthetic BGRA test pattern texture (solid blue-green gradient).
                let mut pixels = vec![0u8; (w * h * 4) as usize];
                for y in 0..h {
                    for x in 0..w {
                        let i = ((y * w + x) * 4) as usize;
                        pixels[i] = 200; // B
                        pixels[i + 1] = ((x * 255) / w) as u8; // G
                        pixels[i + 2] = ((y * 255) / h) as u8; // R
                        pixels[i + 3] = 255; // A
                    }
                }
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32 | D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let init = D3D11_SUBRESOURCE_DATA {
                    pSysMem: pixels.as_ptr().cast(),
                    SysMemPitch: w * 4,
                    SysMemSlicePitch: 0,
                };
                let mut bgra_tex = None;
                unsafe { gpu.device.CreateTexture2D(&desc, Some(&init), Some(&mut bgra_tex)) }.unwrap();
                let bgra_tex = bgra_tex.unwrap();
                let mut conv = Converter::new(&gpu, (w, h), (w, h), 2).unwrap();
                let nv12 = conv.convert(&bgra_tex, (w, h)).unwrap();

                let create = if mf_only {
                    HardwareEncoder::new_mf
                } else {
                    HardwareEncoder::new
                };
                let mut encoder = create(
                    &enc_info,
                    &gpu,
                    EncoderConfig {
                        width: w,
                        height: h,
                        fps,
                        bitrate_bps: 3_000_000,
                    },
                )
                .unwrap();
                println!("{} on {} via {}", codec.name(), gpu.name, encoder.name);
                if !mf_only && gpu.vendor_id == 0x10de {
                    assert!(encoder.name.contains("(native)"), "unexpected fallback");
                }
                let mut decoder = build_decoder(&mut Some(gpu.clone()), codec, w, h, fps).unwrap();
                let mut keyframes = 0;
                let mut samples = Vec::new();

                let mut encoded = Vec::new();
                let mut decoded = Vec::new();
                for n in 0..10i64 {
                    let deadline = Instant::now() + Duration::from_millis(200);
                    while !encoder.poll(&mut encoded).unwrap() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    if n == 4 {
                        encoder.set_bitrate(2_000_000);
                        assert_eq!(encoder.bitrate(), 2_000_000);
                    }
                    encoder
                        .encode(&nv12, n * 333_333, n == 0 || n == 5, &mut encoded)
                        .unwrap();
                    let _ = encoder.poll(&mut encoded).unwrap();
                    if n == 9 {
                        let deadline = Instant::now() + Duration::from_millis(500);
                        while !matches!(encoded.last(), Some(f) if f.time_100ns==n*333_333) && Instant::now() < deadline
                        {
                            std::thread::sleep(Duration::from_millis(1));
                            encoder.poll(&mut encoded).unwrap();
                        }
                    }
                    for au in encoded.drain(..) {
                        keyframes += u32::from(au.keyframe);
                        decoder
                            .decode(&au.data, au.time_100ns / 10, au.keyframe, None, &mut decoded)
                            .unwrap();
                        samples.push(au);
                    }
                }
                decoder.drain(None, &mut decoded).unwrap();
                println!(
                    "{} roundtrip: encoder='{}' decoder='{}' -> {} decoded BGRA frames ({}x{})",
                    codec.name(),
                    encoder.name,
                    decoder.name,
                    decoded.len(),
                    decoded.first().map_or(0, |f| f.width),
                    decoded.first().map_or(0, |f| f.height)
                );
                assert_eq!(decoded.len(), 10, "{} lost frames", codec.name());
                if !mf_only && codec == VideoCodec::H264 {
                    test_visual(&gpu, &bgra_tex, &nv12, (w, h));
                    test_player(codec, &samples);
                }
                assert_eq!(decoded[0].width, w);
                assert_eq!(decoded[0].height, h);
                // Verify non-black pixels came through GPU NV12->BGRA conversion.
                assert!(decoded[0].bgra.iter().any(|&b| b > 40));
                if !mf_only && gpu.vendor_id == 0x10de {
                    assert!(keyframes >= 2, "forced IDR missing");
                }
                let pixel = (w as usize * 90 + 480) * 4;
                for channel in pixel..pixel + 3 {
                    assert!(
                        decoded[0].bgra[channel].abs_diff(pixels[channel]) < 14,
                        "BT.709 round trip differs: {:?} -> {:?}",
                        &pixels[pixel..pixel + 3],
                        &decoded[0].bgra[pixel..pixel + 3]
                    );
                }
            }
        }
        // Also verify zero-copy DirectComposition swap-chain creation + NV12 blit + Present.
        let gpu = Gpu::new(None).expect("D3D11 device");
        let nv12 = create_nv12_texture(&gpu, 640, 360).expect("NV12 texture");
        let sc = DirectSwapChain::new(&gpu, (640, 360), (640, 360)).expect("DirectSwapChain::new");
        sc.blit_and_present(&nv12, (640, 360))
            .expect("DirectSwapChain::blit_and_present");
        println!("DirectSwapChain zero-copy NV12 -> waitable Flip-Sequential Present OK");
    }

    #[test]
    fn cold_start_overflow_preserves_initialized_decoder() {
        struct StubDecoder {
            codec: VideoCodec,
            w: u32,
            h: u32,
            completed: u64,
            flushes: Arc<AtomicU64>,
        }
        impl PlayerDecoder for StubDecoder {
            fn codec(&self) -> VideoCodec {
                self.codec
            }
            fn pending_in_flight(&self) -> usize {
                0
            }
            fn progress(&self) -> Instant {
                Instant::now()
            }
            fn completed(&self) -> u64 {
                self.completed
            }
            fn dimensions(&self) -> (u32, u32) {
                (self.w, self.h)
            }
            fn set_hidden(&mut self, _: bool) {}
            fn flush(&mut self) -> Result<()> {
                self.flushes.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            fn wait_for_input(
                &mut self,
                _: Option<(u32, u32)>,
                _: Option<&DirectSurface>,
                _: &mut Vec<DecodedOutput>,
            ) -> Result<()> {
                Ok(())
            }
            fn submit(
                &mut self,
                _: &[u8],
                timestamp_us: i64,
                _: bool,
                _: Option<(u32, u32)>,
                _: Option<&DirectSurface>,
                out: &mut Vec<DecodedOutput>,
            ) -> Result<()> {
                self.completed += 1;
                out.push(DecodedOutput::Cpu(VideoFrame {
                    width: self.w,
                    height: self.h,
                    bgra: vec![0u8; (self.w * self.h * 4) as usize],
                    timestamp_us,
                }));
                Ok(())
            }
            fn poll_events(
                &mut self,
                _: Option<(u32, u32)>,
                _: Option<&DirectSurface>,
                _: &mut Vec<DecodedOutput>,
            ) -> Result<()> {
                Ok(())
            }
        }

        let mailbox = FrameMailbox::new();
        let plis = Arc::new(AtomicU64::new(0));
        let builds = Arc::new(AtomicU64::new(0));
        let flushes = Arc::new(AtomicU64::new(0));
        let on_pli = plis.clone();
        let shared = Arc::new(PlayerShared {
            queue: Mutex::new(PacketQueue::default()),
            ready: Condvar::new(),
            on_need_keyframe: Arc::new(move || {
                on_pli.fetch_add(1, Ordering::Relaxed);
            }),
            stopping: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            decoded: AtomicU64::new(0),
            shown: AtomicU64::new(0),
            size: AtomicU64::new(0),
            max_size: AtomicU64::new(0),
            rate: Mutex::new((Instant::now(), 0, 0, 0.0, 0.0)),
        });

        let mb = mailbox.clone();
        let sh = shared.clone();
        let b = builds.clone();
        let fl = flushes.clone();
        let worker = std::thread::spawn(move || {
            let mut state = ();
            run_player_loop(
                mb,
                &sh,
                &mut state,
                move |_, codec, w, h, _fps| {
                    b.fetch_add(1, Ordering::Relaxed);
                    // Simulate a 200 ms cold MFT initialization while 60 fps deltas overflow the queue.
                    std::thread::sleep(Duration::from_millis(200));
                    Ok(StubDecoder {
                        codec,
                        w,
                        h,
                        completed: 0,
                        flushes: fl.clone(),
                    })
                },
                |_, _| false,
            );
        });

        let push = |gop_id: u64, keyframe: bool, ts: i64| {
            let mut q = shared.queue.lock().unwrap();
            let waiting = q.waiting_since.is_some();
            let accepted = q.push(
                Instant::now(),
                EncodedVideoPacket {
                    gop_id,
                    color_flags: loopcast_proto::COLOR_BT709,
                    codec: VideoCodec::H264,
                    width: 16,
                    height: 16,
                    fps: 60,
                    timestamp_us: ts,
                    keyframe,
                    data: vec![1, 2, 3],
                },
            );
            drop(q);
            shared.ready.notify_one();
            if !accepted && !waiting {
                (shared.on_need_keyframe)();
            }
        };

        // Initial IDR triggers slow 200 ms cold build; continuous 60 fps deltas overflow the 80 ms/6-frame queue.
        push(1, true, 0);
        for i in 1..=12i64 {
            std::thread::sleep(Duration::from_millis(16));
            push(1, false, i * 16_667);
        }
        assert!(plis.load(Ordering::Relaxed) >= 1, "overflow should request a fresh IDR");

        // Wait until the slow build finishes and the loop enters waiting_since.
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(builds.load(Ordering::Relaxed), 1);

        // Fresh IDR arrives: must reuse the already-initialized decoder with no second build.
        push(2, true, 300_000);
        let deadline = Instant::now() + Duration::from_secs(1);
        while shared.shown.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            shared.shown.load(Ordering::Relaxed) >= 1,
            "fresh IDR must decode and show"
        );
        assert_eq!(
            builds.load(Ordering::Relaxed),
            1,
            "decoder must NOT be rebuilt after cold-start overflow"
        );

        shared.stopping.store(true, Ordering::Release);
        shared.ready.notify_all();
        worker.join().unwrap();
    }
}
