//! GPU BGRA -> NV12 conversion and scaling with the D3D11 video processor.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, HANDLE, RECT, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_COLOR_SPACE_TYPE, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_NV12, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, IDXGISwapChain2,
};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::Interface;

use crate::gpu::Gpu;

/// Largest `w x h` (both even) that fits `src` into `max` without upscaling.
pub fn fit_size(src: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let (sw, sh) = (src.0.max(2) as f64, src.1.max(2) as f64);
    let scale = (max.0 as f64 / sw).min(max.1 as f64 / sh).min(1.0);
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (even(sw * scale), even(sh * scale))
}

#[derive(Debug)]
pub(crate) struct InputViewRejected;
impl std::fmt::Display for InputViewRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("video processor rejected texture input view")
    }
}

pub(crate) fn device_lost(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<windows::core::Error>()
        .is_some_and(|e| matches!(e.code(), DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET))
}

fn color_space(format: DXGI_FORMAT) -> DXGI_COLOR_SPACE_TYPE {
    match format {
        DXGI_FORMAT_NV12 => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
        DXGI_FORMAT_R16G16B16A16_FLOAT => DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
        _ => DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    }
}

// Some D3D11 video processors (including RTX 40-series drivers) reject
// scRGB input views. Use a GPU-only shoulder curve before the SDR processor
// on those devices, downscaling directly into the target size so 4K HDR ->
// 1080p/720p/preview avoids running millions of unnecessary shader threads.
const TONEMAP: &str = r#"
Texture2D<float4> source : register(t0);
SamplerState linear_sampler : register(s0);
RWTexture2D<float4> target : register(u0);
cbuffer Params : register(b0) {
    float2 uv_scale;
    float2 _pad;
};
[numthreads(8,8,1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint width, height;
    target.GetDimensions(width, height);
    if (id.x >= width || id.y >= height) return;
    float2 uv = (float2(id.xy) + 0.5) / float2(width, height) * uv_scale;
    float3 rgb = max(source.SampleLevel(linear_sampler, uv, 0).rgb, 0.0);
    float peak = max(rgb.r, max(rgb.g, rgb.b));
    // Preserve shadows and midtones. Compress highlights above 40 nits
    // smoothly into the remaining half of the linear SDR range.
    float excess = max(peak - 0.5, 0.0);
    if (peak > 0.5) rgb *= (0.5 + 0.5 * excess / (0.5 + excess)) / peak;
    target[id.xy] = float4(pow(saturate(rgb), 1.0 / 2.2), 1.0);
}
"#;

struct ToneMapper {
    shader: ID3D11ComputeShader,
    sampler: ID3D11SamplerState,
    params: ID3D11Buffer,
    context: ID3D11DeviceContext,
    output: ID3D11Texture2D,
    output_size: (u32, u32),
    view: ID3D11UnorderedAccessView,
    scratch: Option<ID3D11Texture2D>,
}

impl ToneMapper {
    fn new(gpu: &Gpu, size: (u32, u32)) -> Result<Self> {
        use std::ffi::c_void;
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;
        #[link(name = "d3dcompiler_47", kind = "raw-dylib")]
        unsafe extern "system" {
            fn D3DCompile(
                src: *const u8,
                len: usize,
                name: *const i8,
                defines: *const c_void,
                include: *mut c_void,
                entry: *const i8,
                target: *const i8,
                flags: u32,
                flags2: u32,
                code: *mut *mut c_void,
                errors: *mut *mut c_void,
            ) -> windows::core::HRESULT;
        }
        let size = (size.0.max(2), size.1.max(2));
        unsafe {
            let mut raw = std::ptr::null_mut();
            D3DCompile(
                TONEMAP.as_ptr(),
                TONEMAP.len(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                c"main".as_ptr(),
                c"cs_5_0".as_ptr(),
                0,
                0,
                &mut raw,
                std::ptr::null_mut(),
            )
            .ok()
            .context("compile scRGB tone mapper")?;
            let code = ID3DBlob::from_raw(raw);
            let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
            let mut shader = None;
            gpu.device.CreateComputeShader(bytes, None, Some(&mut shader))?;
            let sampler_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            gpu.device.CreateSamplerState(&sampler_desc, Some(&mut sampler))?;
            let params_desc = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut params = None;
            gpu.device.CreateBuffer(&params_desc, None, Some(&mut params))?;
            let mut context = None;
            gpu.device.CreateDeferredContext(0, Some(&mut context))?;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: size.0,
                Height: size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BindFlags: (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                ..Default::default()
            };
            let mut texture = None;
            gpu.device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let output = texture.context("tone mapping output")?;
            let mut view = None;
            gpu.device.CreateUnorderedAccessView(&output, None, Some(&mut view))?;
            Ok(Self {
                shader: shader.unwrap(),
                sampler: sampler.unwrap(),
                params: params.unwrap(),
                context: context.unwrap(),
                output,
                output_size: size,
                view: view.unwrap(),
                scratch: None,
            })
        }
    }

    fn map(
        &mut self,
        gpu: &Gpu,
        input: &ID3D11Texture2D,
        desc: D3D11_TEXTURE2D_DESC,
        content: (u32, u32),
    ) -> Result<ID3D11Texture2D> {
        unsafe {
            let source = if desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 == 0 {
                if self.scratch.is_none() {
                    let scratch = D3D11_TEXTURE2D_DESC {
                        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                        MiscFlags: 0,
                        ..desc
                    };
                    gpu.device.CreateTexture2D(&scratch, None, Some(&mut self.scratch))?;
                }
                let copy = self.scratch.as_ref().unwrap();
                self.context.CopyResource(copy, input);
                copy
            } else {
                input
            };
            let uv_scale = [
                (content.0.min(desc.Width) as f32) / (desc.Width.max(1) as f32),
                (content.1.min(desc.Height) as f32) / (desc.Height.max(1) as f32),
                0.0f32,
                0.0f32,
            ];
            self.context
                .UpdateSubresource(&self.params, 0, None, uv_scale.as_ptr().cast(), 0, 0);
            let mut srv = None;
            gpu.device.CreateShaderResourceView(source, None, Some(&mut srv))?;
            self.context.CSSetShader(&self.shader, None);
            self.context.CSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.context.CSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            self.context.CSSetShaderResources(0, Some(&[srv]));
            self.context
                .CSSetUnorderedAccessViews(0, 1, Some(&Some(self.view.clone())), None);
            self.context
                .Dispatch(self.output_size.0.div_ceil(8), self.output_size.1.div_ceil(8), 1);
            let mut commands = None;
            self.context.FinishCommandList(false, Some(&mut commands))?;
            gpu.context.ExecuteCommandList(commands.as_ref().unwrap(), true);
            Ok(self.output.clone())
        }
    }
}

fn supports_scrgb(enumerator: &ID3D11VideoProcessorEnumerator, format: DXGI_FORMAT) -> bool {
    enumerator
        .cast::<ID3D11VideoProcessorEnumerator1>()
        .and_then(|e| unsafe {
            e.CheckVideoProcessorFormatConversion(
                DXGI_FORMAT_R16G16B16A16_FLOAT,
                DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
                format,
                color_space(format),
            )
        })
        .is_ok_and(|supported| supported.as_bool())
}

pub struct Converter {
    gpu: Gpu,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    tone_mapper: Option<ToneMapper>,
    input_size: (u32, u32),
    pub out_width: u32,
    pub out_height: u32,
    outputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
    input_format: DXGI_FORMAT,
    format: DXGI_FORMAT,
}

impl Converter {
    pub fn new(gpu: &Gpu, input: (u32, u32), output: (u32, u32), ring: usize) -> Result<Self> {
        Self::with_formats(gpu, input, output, ring, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12)
    }

    fn with_formats(
        gpu: &Gpu,
        input: (u32, u32),
        output: (u32, u32),
        ring: usize,
        input_format: DXGI_FORMAT,
        format: DXGI_FORMAT,
    ) -> Result<Self> {
        let vdev: ID3D11VideoDevice = gpu.device.cast().context("no ID3D11VideoDevice")?;
        let vctx: ID3D11VideoContext = gpu.context.cast()?;
        let (enumerator, processor) = Self::make_processor(&vdev, input, output)?;
        let mut outputs = Vec::with_capacity(ring);
        for _ in 0..ring {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: output.0,
                Height: output.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32 | D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
                .context("video processor output texture")?;
            let tex = tex.unwrap();
            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut ov = None;
            unsafe { vdev.CreateVideoProcessorOutputView(&tex, &enumerator, &ov_desc, Some(&mut ov)) }?;
            outputs.push((tex, ov.unwrap()));
        }
        let tone_mapper = if input_format == DXGI_FORMAT_R16G16B16A16_FLOAT && !supports_scrgb(&enumerator, format) {
            let tm_size = fit_bgra(input, output);
            Some(ToneMapper::new(gpu, tm_size)?)
        } else {
            None
        };
        let mut c = Self {
            tone_mapper,
            gpu: gpu.clone(),
            vdev,
            vctx,
            enumerator,
            processor,
            input_size: input,
            out_width: output.0,
            out_height: output.1,
            outputs,
            next: 0,
            input_format,
            format,
        };
        c.configure();
        Ok(c)
    }

    fn make_processor(
        vdev: &ID3D11VideoDevice,
        input: (u32, u32),
        output: (u32, u32),
    ) -> Result<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)> {
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: rate,
            OutputWidth: output.0,
            OutputHeight: output.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        unsafe {
            let enumerator = vdev
                .CreateVideoProcessorEnumerator(&desc)
                .context("video processor enumerator")?;
            let processor = vdev.CreateVideoProcessor(&enumerator, 0).context("video processor")?;
            Ok((enumerator, processor))
        }
    }

    fn configure(&mut self) {
        unsafe {
            let vp = &self.processor;
            if let Ok(vctx1) = self.vctx.cast::<ID3D11VideoContext1>() {
                vctx1.VideoProcessorSetStreamColorSpace1(
                    vp,
                    0,
                    if self.tone_mapper.is_some() {
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
                    } else {
                        color_space(self.input_format)
                    },
                );
                vctx1.VideoProcessorSetOutputColorSpace1(vp, color_space(self.format));
            }
            self.vctx
                .VideoProcessorSetStreamFrameFormat(vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            self.vctx.VideoProcessorSetStreamAutoProcessingMode(vp, 0, false);
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 0.0,
                        G: 0.0,
                        B: 0.0,
                        A: 1.0,
                    },
                },
            };
            self.vctx.VideoProcessorSetOutputBackgroundColor(vp, false, &black);
        }
    }

    /// Converts the `content` region of `input` into the next NV12 ring texture,
    /// letterboxed to keep the aspect ratio.
    pub fn convert(&mut self, input: &ID3D11Texture2D, content: (u32, u32)) -> Result<ID3D11Texture2D> {
        self.convert_slice(input, content, 0)
    }

    pub(crate) fn select_free_output(&mut self, encoder: &crate::encoder::HardwareEncoder) -> bool {
        for _ in 0..self.outputs.len() {
            if !encoder.in_use(&self.outputs[self.next].0) {
                return true;
            }
            self.next = (self.next + 1) % self.outputs.len();
        }
        false
    }

    fn convert_slice(&mut self, input: &ID3D11Texture2D, content: (u32, u32), slice: u32) -> Result<ID3D11Texture2D> {
        let mut in_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { input.GetDesc(&mut in_desc) };
        let tex_size = (in_desc.Width, in_desc.Height);
        if tex_size != self.input_size || in_desc.Format != self.input_format {
            // The source was resized. Output views are tied to the enumerator,
            // so rebuild everything; the output size (encoder size) stays fixed.
            let ring = self.outputs.len();
            *self = Self::with_formats(
                &self.gpu,
                tex_size,
                (self.out_width, self.out_height),
                ring,
                in_desc.Format,
                self.format,
            )?;
        }
        let cw = content.0.min(tex_size.0);
        let ch = content.1.min(tex_size.1);
        let mapped = self
            .tone_mapper
            .as_mut()
            .map(|m| {
                m.map(&self.gpu, input, in_desc, (cw, ch))
                    .map(|tex| (tex, m.output_size))
            })
            .transpose()?;
        let (input, src_w, src_h) = match &mapped {
            Some((tex, (w, h))) => (tex, *w, *h),
            None => (input, cw, ch),
        };
        let bounds = (self.out_width, self.out_height);
        let (dw, dh) = if self.format == DXGI_FORMAT_NV12 {
            fit_size((cw, ch), bounds)
        } else {
            fit_bgra((cw, ch), bounds)
        };
        let dx = (self.out_width - dw) / 2;
        let dy = (self.out_height - dh) / 2;

        let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: slice,
                },
            },
        };
        let (out_tex, out_view) = self.outputs[self.next].clone();
        self.next = (self.next + 1) % self.outputs.len();
        unsafe {
            let mut iv = None;
            self.vdev
                .CreateVideoProcessorInputView(input, &self.enumerator, &iv_desc, Some(&mut iv))
                .with_context(|| {
                    format!(
                        "input view ({}x{} fmt={:?} bind={:#x} usage={:?} array={} on {})",
                        in_desc.Width,
                        in_desc.Height,
                        in_desc.Format,
                        in_desc.BindFlags,
                        in_desc.Usage,
                        in_desc.ArraySize,
                        self.gpu.name
                    )
                })
                .context(InputViewRejected)?;
            let vp = &self.processor;
            let src = RECT {
                left: 0,
                top: 0,
                right: src_w as i32,
                bottom: src_h as i32,
            };
            let dst = RECT {
                left: dx as i32,
                top: dy as i32,
                right: (dx + dw) as i32,
                bottom: (dy + dh) as i32,
            };
            self.vctx.VideoProcessorSetStreamSourceRect(vp, 0, true, Some(&src));
            self.vctx.VideoProcessorSetStreamDestRect(vp, 0, true, Some(&dst));
            let full = RECT {
                left: 0,
                top: 0,
                right: self.out_width as i32,
                bottom: self.out_height as i32,
            };
            self.vctx.VideoProcessorSetOutputTargetRect(vp, true, Some(&full));
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(iv),
                ..Default::default()
            };
            let mut streams = [stream];
            let r = self.vctx.VideoProcessorBlt(vp, &out_view, 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            r.context("VideoProcessorBlt")?;
        }
        Ok(out_tex)
    }
}

/// RGB textures have no chroma-alignment constraint, including one-pixel thumbnails.
pub(crate) fn fit_bgra(src: (u32, u32), bounds: (u32, u32)) -> (u32, u32) {
    let scale = (bounds.0 as f64 / src.0 as f64)
        .min(bounds.1 as f64 / src.1 as f64)
        .min(1.0);
    (
        ((src.0 as f64 * scale).round() as u32).max(1),
        ((src.1 as f64 * scale).round() as u32).max(1),
    )
}

pub(crate) struct BgraReadback {
    converter: Converter,
    staging: ID3D11Texture2D,
    pending_time: Option<i64>,
}

impl BgraReadback {
    pub fn new(gpu: &Gpu, input: (u32, u32), output: (u32, u32)) -> Result<Self> {
        Self::with_input_format(gpu, input, output, DXGI_FORMAT_B8G8R8A8_UNORM)
    }

    pub fn new_nv12(gpu: &Gpu, input: (u32, u32), output: (u32, u32)) -> Result<Self> {
        Self::with_input_format(gpu, input, output, DXGI_FORMAT_NV12)
    }

    fn with_input_format(gpu: &Gpu, input: (u32, u32), output: (u32, u32), input_format: DXGI_FORMAT) -> Result<Self> {
        let converter = Converter::with_formats(gpu, input, output, 1, input_format, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: output.0,
            Height: output.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut staging = None;
        unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut staging)) }?;
        Ok(Self {
            converter,
            staging: staging.context("BGRA staging texture")?,
            pending_time: None,
        })
    }

    pub fn output_size(&self) -> (u32, u32) {
        (self.converter.out_width, self.converter.out_height)
    }

    pub fn submit(&mut self, frame: &crate::capture::Frame, timestamp_us: i64) -> Result<()> {
        self.submit_texture(
            &frame.texture,
            (frame.content_width, frame.content_height),
            timestamp_us,
        )
    }

    pub fn submit_texture(&mut self, texture: &ID3D11Texture2D, content: (u32, u32), timestamp_us: i64) -> Result<()> {
        self.submit_slice(texture, content, timestamp_us, 0)
    }

    pub(crate) fn submit_slice(
        &mut self,
        texture: &ID3D11Texture2D,
        content: (u32, u32),
        timestamp_us: i64,
        slice: u32,
    ) -> Result<()> {
        if self.pending_time.is_none() {
            let tex = self.converter.convert_slice(texture, content, slice)?;
            unsafe { self.converter.gpu.context.CopyResource(&self.staging, &tex) };
            self.pending_time = Some(timestamp_us);
        }
        Ok(())
    }

    /// Thumbnails wait for their single frame. Live preview polls between
    /// encoder ticks so waiting for the GPU cannot delay a video sample.
    pub fn finish(&mut self, wait: bool) -> Result<Option<crate::view::VideoFrame>> {
        let Some(timestamp_us) = self.pending_time else {
            return Ok(None);
        };
        let ctx = &self.converter.gpu.context;
        let (width, height) = (self.converter.out_width, self.converter.out_height);
        let row = width as usize * 4;
        let flags = if wait { 0 } else { D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32 };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        match unsafe { ctx.Map(&self.staging, 0, D3D11_MAP_READ, flags, Some(&mut mapped)) } {
            Err(e) if !wait && e.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING => {
                return Ok(None);
            }
            result => result?,
        }
        let mut bgra = Vec::with_capacity(row * height as usize);
        unsafe {
            for y in 0..height as usize {
                let ptr = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
                bgra.extend_from_slice(std::slice::from_raw_parts(ptr, row));
            }
            ctx.Unmap(&self.staging, 0);
        }
        self.pending_time = None;
        Ok(Some(crate::view::VideoFrame {
            width,
            height,
            bgra,
            timestamp_us,
        }))
    }
}

/// Zero-copy D3D11 DirectComposition presenter: converts decoded NV12 directly
/// into an `IDXGISwapChain1` backbuffer via `ID3D11VideoProcessor` and calls
/// `Present(0, 0)` with zero CPU readback or texture upload.
pub struct DirectSwapChain {
    gpu: Gpu,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    tone_mapper: Option<ToneMapper>,
    swap_chain: IDXGISwapChain1,
    latency: HANDLE,
    input_size: (u32, u32),
    out_size: (u32, u32),
    bound_surface_id: u64,
    bound_visual_epoch: u64,
}

impl DirectSwapChain {
    pub fn new(gpu: &Gpu, input_size: (u32, u32), out_size: (u32, u32)) -> Result<Self> {
        let vdev: ID3D11VideoDevice = gpu.device.cast().context("no ID3D11VideoDevice")?;
        let vctx: ID3D11VideoContext = gpu.context.cast()?;
        let (enumerator, processor) = Converter::make_processor(&vdev, input_size, out_size)?;
        let swap_chain = create_composition_swap_chain(gpu, out_size.0, out_size.1)?;
        let chain2: IDXGISwapChain2 = swap_chain.cast()?;
        unsafe { chain2.SetMaximumFrameLatency(1)? };
        let latency = unsafe { chain2.GetFrameLatencyWaitableObject() };
        anyhow::ensure!(!latency.is_invalid(), "invalid frame latency handle");
        let presenter = Self {
            tone_mapper: None,
            latency,
            gpu: gpu.clone(),
            vdev,
            vctx,
            enumerator,
            processor,
            swap_chain,
            input_size,
            out_size,
            bound_surface_id: 0,
            bound_visual_epoch: 0,
        };
        presenter.configure_colors(DXGI_FORMAT_NV12);
        Ok(presenter)
    }

    fn configure_colors(&self, format: DXGI_FORMAT) {
        unsafe {
            let vp = &self.processor;
            if let Ok(vctx1) = self.vctx.cast::<ID3D11VideoContext1>() {
                vctx1.VideoProcessorSetStreamColorSpace1(vp, 0, color_space(format));
                vctx1.VideoProcessorSetOutputColorSpace1(vp, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            }
            self.vctx
                .VideoProcessorSetStreamFrameFormat(vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            self.vctx.VideoProcessorSetStreamAutoProcessingMode(vp, 0, false);
        }
    }

    /// Blits `nv12` (`content` visible region inside `tex_size`) directly into
    /// the DirectComposition swap chain and presents immediately.
    pub fn present_nv12(
        &mut self,
        nv12: &ID3D11Texture2D,
        tex_size: (u32, u32),
        content: (u32, u32),
        surface: &crate::view::DirectSurface,
    ) -> Result<()> {
        self.present_slice(nv12, tex_size, content, 0, surface)
    }

    pub(crate) fn present_slice(
        &mut self,
        texture: &ID3D11Texture2D,
        tex_size: (u32, u32),
        content: (u32, u32),
        slice: u32,
        surface: &crate::view::DirectSurface,
    ) -> Result<()> {
        let _ = self.present_with_options(
            texture,
            surface,
            PresentOptions {
                tex_size,
                content,
                target_size: content,
                slice,
                non_blocking: false,
            },
        )?;
        Ok(())
    }

    /// Presents `texture` scaled to `opts.target_size` (e.g. a downscaled
    /// preview tile). When `opts.non_blocking` is true and the swap chain's
    /// waitable latency handle is not immediately signaled, skips the frame and
    /// returns `Ok(false)` instead of blocking the video encoding thread.
    pub(crate) fn present_with_options(
        &mut self,
        texture: &ID3D11Texture2D,
        surface: &crate::view::DirectSurface,
        opts: PresentOptions,
    ) -> Result<bool> {
        let PresentOptions {
            tex_size,
            content,
            target_size,
            slice,
            non_blocking,
        } = opts;
        let out_size = (target_size.0.max(2), target_size.1.max(2));
        if tex_size != self.input_size || out_size != self.out_size {
            let (enumerator, processor) = Converter::make_processor(&self.vdev, tex_size, out_size)?;
            if out_size != self.out_size {
                unsafe {
                    self.swap_chain.ResizeBuffers(
                        2,
                        out_size.0,
                        out_size.1,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                    )
                }
                .context("resize composition swap chain")?;
                self.out_size = out_size;
            }
            self.enumerator = enumerator;
            self.processor = processor;
            self.input_size = tex_size;
            self.tone_mapper = None;
        }

        let sid = surface.id();
        let epoch = surface.visual_epoch();
        if sid != self.bound_surface_id || epoch != self.bound_visual_epoch {
            surface.bind_swap_chain(&self.swap_chain)?;
            self.bound_surface_id = sid;
            self.bound_visual_epoch = epoch;
        }

        surface.set_source_size(self.out_size)?;
        let mut desc = Default::default();
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT
            && !supports_scrgb(&self.enumerator, DXGI_FORMAT_B8G8R8A8_UNORM)
        {
            if self.tone_mapper.is_none() {
                self.tone_mapper = Some(ToneMapper::new(&self.gpu, out_size)?)
            }
            let mapped = self
                .tone_mapper
                .as_mut()
                .unwrap()
                .map(&self.gpu, texture, desc, content)?;
            self.blit_slice(&mapped, out_size, 0, non_blocking)
        } else {
            self.blit_slice(texture, content, slice, non_blocking)
        }
    }

    /// Blits `nv12` directly into the swap chain and calls `Present(0, 0)`
    /// (also usable standalone in GPU round-trip tests without a window visual).
    pub fn blit_and_present(&self, nv12: &ID3D11Texture2D, content: (u32, u32)) -> Result<()> {
        let _ = self.blit_slice(nv12, content, 0, false)?;
        Ok(())
    }

    fn blit_slice(
        &self,
        texture: &ID3D11Texture2D,
        content: (u32, u32),
        slice: u32,
        non_blocking: bool,
    ) -> Result<bool> {
        // Keep the wait bounded even while the window is occluded or detached.
        // Non-blocking callers (local preview on the encode thread) skip a busy
        // swap chain rather than stalling encoding or piling up DWM presents.
        let wait_ms = if non_blocking { 0 } else { 8 };
        match unsafe { WaitForSingleObject(self.latency, wait_ms) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => {
                unsafe { self.gpu.device.GetDeviceRemovedReason()? };
                if non_blocking {
                    return Ok(false);
                }
            }
            _ => return Err(windows::core::Error::from_thread().into()),
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        self.configure_colors(desc.Format);
        let backbuffer: ID3D11Texture2D = unsafe { self.swap_chain.GetBuffer(0) }.context("swap chain GetBuffer(0)")?;
        let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: slice,
                },
            },
        };
        let mut iv = None;
        unsafe {
            self.vdev
                .CreateVideoProcessorInputView(texture, &self.enumerator, &iv_desc, Some(&mut iv))
        }
        .context(InputViewRejected)?;
        let iv = iv.unwrap();

        let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut ov = None;
        unsafe {
            self.vdev
                .CreateVideoProcessorOutputView(&backbuffer, &self.enumerator, &ov_desc, Some(&mut ov))
        }
        .context("direct swap chain output view")?;
        let ov = ov.unwrap();

        let src = RECT {
            left: 0,
            top: 0,
            right: content.0.min(desc.Width) as i32,
            bottom: content.1.min(desc.Height) as i32,
        };
        let dst = RECT {
            left: 0,
            top: 0,
            right: self.out_size.0 as i32,
            bottom: self.out_size.1 as i32,
        };
        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(iv)),
            ..Default::default()
        }];
        unsafe {
            self.vctx
                .VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&src));
            self.vctx
                .VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&dst));
            self.vctx
                .VideoProcessorSetOutputTargetRect(&self.processor, true, Some(&dst));
            let blt = self.vctx.VideoProcessorBlt(&self.processor, &ov, 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            blt.context("direct swap chain VideoProcessorBlt")?;
        }
        // Release all references to backbuffer before Present.
        drop(ov);
        drop(backbuffer);
        unsafe { self.swap_chain.Present(0, DXGI_PRESENT(0)) }
            .ok()
            .context("direct swap chain Present")?;
        Ok(true)
    }

    pub fn gpu(&self) -> &Gpu {
        &self.gpu
    }
}

pub(crate) struct PresentOptions {
    pub tex_size: (u32, u32),
    pub content: (u32, u32),
    pub target_size: (u32, u32),
    pub slice: u32,
    pub non_blocking: bool,
}

impl Drop for DirectSwapChain {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.latency) };
    }
}

fn create_composition_swap_chain(gpu: &Gpu, width: u32, height: u32) -> Result<IDXGISwapChain1> {
    let dxgi_dev: IDXGIDevice = gpu.device.cast().context("IDXGIDevice")?;
    let adapter = unsafe { dxgi_dev.GetAdapter() }.context("IDXGIDevice::GetAdapter")?;
    let factory: IDXGIFactory2 = unsafe { adapter.GetParent() }.context("IDXGIFactory2")?;
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width.max(2),
        Height: height.max(2),
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
    };
    unsafe { factory.CreateSwapChainForComposition(&gpu.device, &desc, None) }.context("CreateSwapChainForComposition")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_size_rounds_to_even_without_upscaling() {
        assert_eq!(fit_size((3440, 1440), (2560, 1440)), (2560, 1072));
        assert_eq!(fit_size((2560, 1600), (1920, 1080)), (1728, 1080));
        assert_eq!(fit_size((1080, 1920), (1280, 720)), (404, 720));
        assert_eq!(fit_size((1280, 720), (1920, 1080)), (1280, 720));
    }

    #[test]
    #[ignore = "requires GPU video processor"]
    fn synthetic_scrgb_conversion() {
        let gpu = Gpu::new(None).unwrap();
        let (w, h) = (640, 360);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        // FP16 neutral gray patches at linear 0.25, 1.0, 2.0 and 4.0.
        let mut pixels = Vec::new();
        for _ in 0..h {
            for value in [0x3400u16, 0x3c00, 0x4000, 0x4400] {
                for _ in 0..w / 4 {
                    pixels.extend_from_slice(&[value, value, value, 0x3c00]);
                }
            }
        }
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: w * 8,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        unsafe { gpu.device.CreateTexture2D(&desc, Some(&init), Some(&mut tex)) }.unwrap();
        let mut converter = Converter::new(&gpu, (w, h), (w, h), 1).unwrap();
        let nv12 = converter.convert(&tex.unwrap(), (w, h)).unwrap();
        let mut readback = BgraReadback::new_nv12(&gpu, (w, h), (w, h)).unwrap();
        readback.submit_texture(&nv12, (w, h), 0).unwrap();
        let frame = readback.finish(true).unwrap().unwrap();
        let values = [80, 240, 400, 560].map(|x| frame.bgra[x * 4]);
        println!("{} scRGB -> NV12 -> BGRA: {values:?}", gpu.name);
        assert!(values[0] > 0 && values.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
