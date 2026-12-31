// SPDX-License-Identifier: MIT OR Apache-2.0
// Ported from LightCraft (https://github.com/storytold/lightcraft, commit bb23c0d718c786d538b6de440dfb9464b9977c8e, MIT OR Apache-2.0),
// crates/gpu/src/wgsl/map.wgsl and crates/gpu/src/wgsl/finish.wgsl.
// Copyright (c) 2026 ArtCraft Team and the LightCraft contributors.
// Dual-licensed MIT OR Apache-2.0; used here under the MIT licence (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! GPU local tone pass (`shaders/local_tone.wgsl`).
//!
//! One compute pipeline, several dispatches: downsample log luminance to half resolution, a
//! separable guided filter (He, Sun and Tang, TPAMI 2013) for the base and, when clarity is
//! not zero, a second wider filter, then a full-resolution apply. The exposed image is sampled;
//! the result is an `Rgba16Float` texture the bloom pass reads. Amounts of zero skip the pass.
//!
//! The CPU reference is [`crate::apply_local_tone`]. Constants live next to it
//! ([`crate::LOCAL_TONE_BASE_RADIUS`] and the three beside it).

use std::borrow::Cow;
use std::collections::HashMap;
use std::time::Instant;

use crate::RenderError;
use crate::compile_budget::CompileDevice as _;
use crate::frame_work::counted::*;
use crate::grade::PhotographicGrade;

const BASE_RADIUS: u32 = crate::LOCAL_TONE_BASE_RADIUS;
const CLARITY_RADIUS: u32 = crate::LOCAL_TONE_CLARITY_RADIUS;
const BASE_EPS: f32 = crate::LOCAL_TONE_BASE_EPS;
const CLARITY_EPS: f32 = crate::LOCAL_TONE_CLARITY_EPS;

/// Rust/WGSL agreement row for the local tone pass's parameter block.
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "local_tone.wgsl",
        "ToneParams",
        ToneParams {
            full_size,
            half_size,
            radius,
            mode,
            square,
            pad,
            highlights,
            shadows,
            clarity,
            eps,
        }
    )]
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ToneParams {
    full_size: [u32; 2],
    half_size: [u32; 2],
    radius: u32,
    mode: u32,
    square: u32,
    pad: u32,
    highlights: f32,
    shadows: f32,
    clarity: f32,
    eps: f32,
}

struct HalfTargets {
    full: (u32, u32),
    half: (u32, u32),
    luma: wgpu::TextureView,
    tmp: wgpu::TextureView,
    mean: wgpu::TextureView,
    corr: wgpu::TextureView,
    coeff_a: wgpu::TextureView,
    coeff_b: wgpu::TextureView,
    a_blur: wgpu::TextureView,
    b_blur: wgpu::TextureView,
    base: wgpu::TextureView,
    clar: wgpu::TextureView,
    dummy_read: wgpu::TextureView,
    dummy_write: wgpu::TextureView,
    output: wgpu::Texture,
    output_view: wgpu::TextureView,
    _keep: Vec<wgpu::Texture>,
}

/// Pipelines and half-resolution targets for the local tone pass.
#[derive(Default)]
pub(crate) struct LocalTonePass {
    bgl: Option<wgpu::BindGroupLayout>,
    pipeline: Option<wgpu::ComputePipeline>,
    params: Option<wgpu::Buffer>,
    targets: Option<HalfTargets>,
}

impl LocalTonePass {
    /// The output view bloom should sample. Builds the targets when the size changed.
    pub(crate) fn prepare(&mut self, device: &wgpu::Device, width: u32, height: u32) -> wgpu::TextureView {
        let width = width.max(1);
        let height = height.max(1);
        let half = (width.div_ceil(2), height.div_ceil(2));
        let stale = self
            .targets
            .as_ref()
            .is_none_or(|t| t.full != (width, height) || t.half != half);
        if stale {
            self.targets = Some(HalfTargets::new(device, width, height, half));
        }
        if let Some(targets) = self.targets.as_ref() {
            targets.output_view.clone()
        } else {
            let built = HalfTargets::new(device, width, height, half);
            let view = built.output_view.clone();
            self.targets = Some(built);
            view
        }
    }

    /// Records the dispatches. `highlights`, `shadows` and `clarity` are fractions of ±1.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        device: &wgpu::Device,
        belt: &mut crate::staging::StagingBelt,
        encoder: &mut wgpu::CommandEncoder,
        src: &wgpu::TextureView,
        width: u32,
        height: u32,
        highlights: f32,
        shadows: f32,
        clarity: f32,
    ) -> Result<(), RenderError> {
        let _span = tracing::info_span!("local_tone").entered();
        let _crumb = crate::breadcrumbs::frame_pass("local_tone");
        self.prepare(device, width, height);
        self.ensure_pipeline(device)?;
        let Some(params_buf) = self.params.clone() else {
            return Err(RenderError::Shader("local tone params missing".into()));
        };
        let Some(pipeline) = self.pipeline.clone() else {
            return Err(RenderError::Shader("local tone pipeline missing".into()));
        };
        let Some(bgl) = self.bgl.clone() else {
            return Err(RenderError::Shader("local tone layout missing".into()));
        };
        let Some(targets) = self.targets.as_ref() else {
            return Err(RenderError::Shader("local tone targets missing".into()));
        };
        let full = targets.full;
        let half = targets.half;
        let luma = targets.luma.clone();
        let tmp = targets.tmp.clone();
        let mean = targets.mean.clone();
        let corr = targets.corr.clone();
        let coeff_a = targets.coeff_a.clone();
        let coeff_b = targets.coeff_b.clone();
        let a_blur = targets.a_blur.clone();
        let b_blur = targets.b_blur.clone();
        let base = targets.base.clone();
        let clar = targets.clar.clone();
        let dummy_r = targets.dummy_read.clone();
        let dummy_w = targets.dummy_write.clone();
        let output = targets.output_view.clone();

        let mut step = |d: Dispatch<'_>| {
            let params = ToneParams {
                full_size: [full.0, full.1],
                half_size: [half.0, half.1],
                radius: d.radius,
                mode: d.mode,
                square: d.square,
                pad: 0,
                highlights,
                shadows,
                clarity,
                eps: d.eps,
            };
            belt.write(device, encoder, &params_buf, 0, bytemuck::bytes_of(&params));
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("local tone bind"),
                layout: &bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: params_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(src),
                    },
                    view_entry(2, d.inputs[0]),
                    view_entry(3, d.inputs[1]),
                    view_entry(4, d.inputs[2]),
                    view_entry(5, d.outputs[0]),
                    view_entry(6, d.outputs[1]),
                    view_entry(7, &output),
                ],
            });
            let mut pass = encoder.counted_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("local tone"),
                timestamp_writes: None,
            });
            pass.counted_set_pipeline(&pipeline);
            pass.counted_set_bind_group(0, &bind, &[]);
            pass.counted_dispatch(d.groups.0.max(1), d.groups.1.max(1), 1);
        };

        let half_groups = (half.0.div_ceil(8), half.1.div_ceil(8));
        let full_groups = (full.0.div_ceil(8), full.1.div_ceil(8));
        step(Dispatch {
            mode: 0,
            radius: 1,
            square: 0,
            eps: BASE_EPS,
            inputs: [&dummy_r, &dummy_r, &dummy_r],
            outputs: [&luma, &dummy_w],
            groups: half_groups,
        });
        let views = GuidedViews {
            luma: &luma,
            tmp: &tmp,
            mean: &mean,
            corr: &corr,
            coeff_a: &coeff_a,
            coeff_b: &coeff_b,
            a_blur: &a_blur,
            b_blur: &b_blur,
            dummy_r: &dummy_r,
            dummy_w: &dummy_w,
            groups: half_groups,
        };
        guided(&mut step, &views, &base, BASE_RADIUS, BASE_EPS);
        if clarity != 0.0 {
            guided(&mut step, &views, &clar, CLARITY_RADIUS, CLARITY_EPS);
        }
        // Mode 5 writes only `color_out`. The two r32 write slots stay distinct textures so the
        // same storage image is not bound twice.
        step(Dispatch {
            mode: 5,
            radius: 1,
            square: 0,
            eps: BASE_EPS,
            inputs: [&base, &clar, &dummy_r],
            outputs: [&tmp, &dummy_w],
            groups: full_groups,
        });
        Ok(())
    }

    fn ensure_pipeline(&mut self, device: &wgpu::Device) -> Result<(), RenderError> {
        if self.pipeline.is_some() {
            return Ok(());
        }
        let module = crate::compose_source(
            include_str!("../shaders/local_tone.wgsl"),
            "local_tone.wgsl",
            HashMap::new(),
        )?;
        let module = device.compile_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("local tone"),
            source: wgpu::ShaderSource::Naga(Cow::Owned(module)),
        });
        let compute = wgpu::ShaderStages::COMPUTE;
        let ro = |binding: u32| storage_entry(binding, compute, wgpu::StorageTextureAccess::ReadOnly);
        let wo = |binding: u32| storage_entry(binding, compute, wgpu::StorageTextureAccess::WriteOnly);
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("local tone bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: compute,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: compute,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                ro(2),
                ro(3),
                ro(4),
                wo(5),
                wo(6),
                wgpu::BindGroupLayoutEntry {
                    binding: 7,
                    visibility: compute,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba16Float,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
            ],
        });
        let observed = crate::device::TrackedDevice::observe(device);
        let layout = observed.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("local tone layout"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let pipeline = observed.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("local tone"),
            layout: Some(&layout),
            module: &module,
            entry_point: Some("cs_main"),
            compilation_options: Default::default(),
            cache: crate::pipeline_cache::cache_for(&observed).as_deref(),
        });
        self.params = Some(device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("local tone params"),
            size: std::mem::size_of::<ToneParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
        self.pipeline = Some(pipeline);
        self.bgl = Some(bgl);
        Ok(())
    }
}

fn storage_entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
    access: wgpu::StorageTextureAccess,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::StorageTexture {
            access,
            format: wgpu::TextureFormat::R32Float,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    }
}

fn view_entry(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

/// One dispatch of the local tone shader: its mode, filter settings and storage bindings.
struct Dispatch<'a> {
    mode: u32,
    radius: u32,
    square: u32,
    eps: f32,
    /// Bindings 2, 3 and 4 (r32float, read).
    inputs: [&'a wgpu::TextureView; 3],
    /// Bindings 5 and 6 (r32float, write).
    outputs: [&'a wgpu::TextureView; 2],
    groups: (u32, u32),
}

/// The half-resolution scratch images one guided filter uses.
struct GuidedViews<'a> {
    luma: &'a wgpu::TextureView,
    tmp: &'a wgpu::TextureView,
    mean: &'a wgpu::TextureView,
    corr: &'a wgpu::TextureView,
    coeff_a: &'a wgpu::TextureView,
    coeff_b: &'a wgpu::TextureView,
    a_blur: &'a wgpu::TextureView,
    b_blur: &'a wgpu::TextureView,
    dummy_r: &'a wgpu::TextureView,
    dummy_w: &'a wgpu::TextureView,
    groups: (u32, u32),
}

/// Guided filter of log luminance guided by itself (He, Sun and Tang 2013): box means of I and
/// I², the per-pixel linear coefficients, their box means, then `a·I + b` into `dest`.
fn guided(
    step: &mut impl FnMut(Dispatch<'_>),
    v: &GuidedViews<'_>,
    dest: &wgpu::TextureView,
    radius: u32,
    eps: f32,
) {
    let r = v.dummy_r;
    let w = v.dummy_w;
    let pass = |mode, square, inputs, outputs| Dispatch {
        mode,
        radius,
        square,
        eps,
        inputs,
        outputs,
        groups: v.groups,
    };
    step(pass(1, 0, [v.luma, r, r], [v.tmp, w]));
    step(pass(2, 0, [v.tmp, r, r], [v.mean, w]));
    step(pass(1, 1, [v.luma, r, r], [v.tmp, w]));
    step(pass(2, 0, [v.tmp, r, r], [v.corr, w]));
    step(pass(3, 0, [v.mean, v.corr, r], [v.coeff_a, v.coeff_b]));
    step(pass(1, 0, [v.coeff_a, r, r], [v.tmp, w]));
    step(pass(2, 0, [v.tmp, r, r], [v.a_blur, w]));
    step(pass(1, 0, [v.coeff_b, r, r], [v.tmp, w]));
    step(pass(2, 0, [v.tmp, r, r], [v.b_blur, w]));
    step(pass(4, 0, [v.a_blur, v.b_blur, v.luma], [dest, w]));
}

impl HalfTargets {
    fn new(device: &wgpu::Device, width: u32, height: u32, half: (u32, u32)) -> Self {
        let mut keep = Vec::new();
        let view = |keep: &mut Vec<wgpu::Texture>, w, h, format, usage, label: &str| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            keep.push(texture);
            view
        };
        let r32 = wgpu::TextureUsages::STORAGE_BINDING;
        let half_r = |keep: &mut Vec<_>, label: &str| {
            view(keep, half.0, half.1, wgpu::TextureFormat::R32Float, r32, label)
        };
        let output = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("local tone output"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let output_view = output.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            full: (width, height),
            half,
            luma: half_r(&mut keep, "local tone luma"),
            tmp: half_r(&mut keep, "local tone tmp"),
            mean: half_r(&mut keep, "local tone mean"),
            corr: half_r(&mut keep, "local tone corr"),
            coeff_a: half_r(&mut keep, "local tone coeff a"),
            coeff_b: half_r(&mut keep, "local tone coeff b"),
            a_blur: half_r(&mut keep, "local tone a blur"),
            b_blur: half_r(&mut keep, "local tone b blur"),
            base: half_r(&mut keep, "local tone base"),
            clar: half_r(&mut keep, "local tone clarity"),
            dummy_read: view(
                &mut keep,
                1,
                1,
                wgpu::TextureFormat::R32Float,
                r32,
                "local tone dummy read",
            ),
            dummy_write: view(
                &mut keep,
                1,
                1,
                wgpu::TextureFormat::R32Float,
                r32,
                "local tone dummy write",
            ),
            output,
            output_view,
            _keep: keep,
        }
    }
}

/// Pixels and GPU time from one local-tone run. `milliseconds` is the submit-to-idle time;
/// callers print it and do not assert a budget.
#[derive(Clone, Debug)]
pub struct LocalToneGpu {
    /// Wall time from submit until the device is idle, milliseconds.
    pub milliseconds: f32,
    /// Linear RGB read back from the pass, row-major.
    pub pixels: Vec<[f32; 3]>,
}

/// Runs the local tone pass on `pixels` (`width` × `height`, row-major linear RGB) and reads
/// the result back.
///
/// # Errors
///
/// The device rejected the shader, a dispatch, or the readback.
pub fn run_local_tone(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    pixels: &[[f32; 3]],
    width: u32,
    height: u32,
    photo: &PhotographicGrade,
) -> Result<LocalToneGpu, RenderError> {
    if pixels.len() != width as usize * height as usize || width == 0 || height == 0 {
        return Err(RenderError::Shader("local tone image size does not match".into()));
    }
    let photo = photo.sanitized();
    let input = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("local tone input"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let tight = width * 8;
    let aligned = tight.div_ceil(256) * 256;
    let packed = crate::ibl::rgb_to_rgba16f(pixels);
    let mut padded = vec![0u8; aligned as usize * height as usize];
    for y in 0..height as usize {
        let src = y * tight as usize;
        let dst = y * aligned as usize;
        padded[dst..dst + tight as usize].copy_from_slice(&packed[src..src + tight as usize]);
    }
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &input,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &padded,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(aligned),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    let mut pass = LocalTonePass::default();
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("local tone"),
    });
    let mut belt = crate::staging::StagingBelt::default();
    let src = input.create_view(&wgpu::TextureViewDescriptor::default());
    pass.record(
        device,
        &mut belt,
        &mut encoder,
        &src,
        width,
        height,
        photo.local_highlights / 100.0,
        photo.local_shadows / 100.0,
        photo.local_clarity_fraction(),
    )?;
    let Some(targets) = pass.targets.as_ref() else {
        return Err(RenderError::Shader("local tone produced no target".into()));
    };
    let bytes = aligned as u64 * u64::from(height);
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("local tone readback"),
        size: bytes,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &targets.output,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(aligned),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    // The belt's chunks are mapped while written; the copies that read them need them
    // unmapped before the submit.
    belt.flush(&mut encoder);
    belt.upload(&crate::device::TrackedQueue::observe(queue));
    let started = Instant::now();
    queue.submit([encoder.finish()]);
    belt.after_submit();
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(RenderError::Poll)?;
    let milliseconds = started.elapsed().as_secs_f32() * 1000.0;
    let (tx, rx) = std::sync::mpsc::channel();
    readback.slice(..).map_async(wgpu::MapMode::Read, move |result| {
        let _ = tx.send(result);
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(RenderError::Poll)?;
    rx.recv()
        .map_err(|_| RenderError::Shader("local tone readback was dropped".into()))?
        .map_err(|err| RenderError::Shader(err.to_string()))?;
    let mapped = readback
        .slice(..)
        .get_mapped_range()
        .map_err(|err| RenderError::Shader(err.to_string()))?;
    let mut out = Vec::with_capacity(pixels.len());
    for y in 0..height as usize {
        let row = y * aligned as usize;
        for x in 0..width as usize {
            let o = row + x * 8;
            out.push([
                f16_to_f32(u16::from_le_bytes([mapped[o], mapped[o + 1]])),
                f16_to_f32(u16::from_le_bytes([mapped[o + 2], mapped[o + 3]])),
                f16_to_f32(u16::from_le_bytes([mapped[o + 4], mapped[o + 5]])),
            ]);
        }
    }
    drop(mapped);
    readback.unmap();
    Ok(LocalToneGpu {
        milliseconds,
        pixels: out,
    })
}

impl PhotographicGrade {
    fn local_clarity_fraction(self) -> f32 {
        self.clarity / 100.0
    }
}

fn f16_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = i32::from((h >> 10) & 0x1f);
    let mant = f32::from(h & 0x3ff);
    match exp {
        0 => sign * mant * 2f32.powi(-24),
        31 => {
            if mant == 0.0 {
                sign * f32::INFINITY
            } else {
                f32::NAN
            }
        }
        e => sign * (1.0 + mant / 1024.0) * 2f32.powi(e - 15),
    }
}
