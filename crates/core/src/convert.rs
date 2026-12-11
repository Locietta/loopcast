//! GPU BGRA -> NV12 conversion and scaling with the D3D11 video processor.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601, DXGI_FORMAT_NV12,
    DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

use crate::gpu::Gpu;

/// Largest `w x h` (both even) that fits `src` into `max` without upscaling.
pub fn fit_size(src: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let (sw, sh) = (src.0.max(2) as f64, src.1.max(2) as f64);
    let scale = (max.0 as f64 / sw).min(max.1 as f64 / sh).min(1.0);
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (even(sw * scale), even(sh * scale))
}

pub struct Converter {
    gpu: Gpu,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input_size: (u32, u32),
    pub out_width: u32,
    pub out_height: u32,
    outputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
}

impl Converter {
    pub fn new(gpu: &Gpu, input: (u32, u32), output: (u32, u32), ring: usize) -> Result<Self> {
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
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32 | D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.context("NV12 texture")?;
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
        let mut c = Self {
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
            // WebRTC's own capture path produces BT.601 limited range and encoders
            // do not always write VUI, so match what browsers assume.
            if let Ok(vctx1) = self.vctx.cast::<ID3D11VideoContext1>() {
                vctx1.VideoProcessorSetStreamColorSpace1(vp, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                vctx1.VideoProcessorSetOutputColorSpace1(vp, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601);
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
        let mut in_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { input.GetDesc(&mut in_desc) };
        let tex_size = (in_desc.Width, in_desc.Height);
        if tex_size != self.input_size {
            // The source was resized. Output views are tied to the enumerator,
            // so rebuild everything; the output size (encoder size) stays fixed.
            let ring = self.outputs.len();
            *self = Self::new(&self.gpu, tex_size, (self.out_width, self.out_height), ring)?;
        }
        let cw = content.0.min(tex_size.0);
        let ch = content.1.min(tex_size.1);
        let (dw, dh) = fit_size((cw, ch), (self.out_width, self.out_height));
        let dx = (self.out_width - dw) / 2;
        let dy = (self.out_height - dh) / 2;

        let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let (out_tex, out_view) = self.outputs[self.next].clone();
        self.next = (self.next + 1) % self.outputs.len();
        unsafe {
            let mut iv = None;
            self.vdev
                .CreateVideoProcessorInputView(input, &self.enumerator, &iv_desc, Some(&mut iv))
                .context("input view")?;
            let vp = &self.processor;
            let src = RECT {
                left: 0,
                top: 0,
                right: cw as i32,
                bottom: ch as i32,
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
