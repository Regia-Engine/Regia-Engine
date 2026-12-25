// SPDX-License-Identifier: MIT
// Portions ported from Swash (https://github.com/Zicore/swash, commit 339d120),
// Copyright (c) 2026 Zicore, MIT license.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Split-screen waterline meniscus and in-water medium pass (Swash D3, ADR-16507).
//!
//! Probes the camera's near plane against the water surface on a 64x36 grid (`cs_line`), measures
//! submersion bounds (`cs_measure`), and composites either:
//! - nothing when the camera is dry above the surface (zero cost);
//! - a clean split image with a refracting capillary meniscus and bright rim when the lens
//!   straddles the surface; or
//! - full-frame Beer–Lambert absorption and Henyey–Greenstein in-scatter when submerged.

use bytemuck::{Pod, Zeroable};
use regia_app::prelude::*;
use serde::{Deserialize, Serialize};

use crate::underwater_optics::WaterOptics;

/// Coarse near-plane grid dimensions for waterline evaluation (with 1-node border).
pub const LINE_GRID: [u32; 2] = [64, 36];
/// Default meniscus height in pixels at 1080 lines (Swash `lineWidth`).
pub const DEFAULT_LINE_WIDTH_PX: f32 = 12.0;
/// Default mean seabed reflectance (Swash sand reflectance).
pub const DEFAULT_BED_REFLECTANCE: [f32; 3] = [0.34, 0.27, 0.185];
/// Pale coral sand reflectance for warm tropical reef scenes.
pub const TROPICAL_CORAL_SAND_BED: [f32; 3] = [0.72, 0.68, 0.56];

/// Camera relation to the water surface for the current frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, Reflect)]
#[serde(rename_all = "snake_case")]
pub enum WaterlineMode {
    /// Entire near plane is above the water surface (medium pass skipped).
    #[default]
    Above,
    /// Near plane cuts across the water surface (split image with meniscus).
    Crossing,
    /// Entire near plane is below the water surface (full-screen in-water medium).
    Submerged,
}

impl WaterlineMode {
    /// Wire name on the agent protocol.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Above => "above",
            Self::Crossing => "crossing",
            Self::Submerged => "submerged",
        }
    }
}

/// Settings for the D3 waterline and in-water medium pass.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Reflect)]
#[serde(default)]
pub struct UnderwaterMediumSettings {
    /// Enable the waterline & medium pass. `false` by default so existing frames stay unchanged.
    pub enabled: bool,
    /// Meniscus height in pixels at 1080p (`12.0` default).
    pub line_width_px: f32,
    /// Mean seabed reflectance lighting the water column from below.
    pub bed_reflectance: [f32; 3],
    /// Gentle surface wave amplitude evaluated on the near plane (metres; `0.0` = flat plane).
    pub wave_amplitude: f32,
    /// Surface wave spatial frequency on the near plane (rad/m).
    pub wave_frequency: f32,
    /// Optional explicit absorption/scattering override (otherwise uses `UnderwaterOptics::preset`).
    pub custom_optics: Option<WaterOptics>,
}

impl Default for UnderwaterMediumSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            line_width_px: DEFAULT_LINE_WIDTH_PX,
            bed_reflectance: DEFAULT_BED_REFLECTANCE,
            wave_amplitude: 0.012,
            wave_frequency: 3.5,
            custom_optics: None,
        }
    }
}

/// Live runtime state of the waterline & medium pass.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Default, Serialize)]
pub struct UnderwaterMediumState {
    /// Above / Crossing / Submerged classification for the last frame.
    pub mode: WaterlineMode,
    /// World Y of the water surface at the camera XZ.
    pub surface_height: f32,
    /// Signed depth of the camera eye below the surface (negative in air).
    pub eye_depth_m: f32,
    /// Fraction of the near plane below water (`0.0..=1.0`).
    pub submerged_share: f32,
    /// Lowest near-plane point height above water (metres).
    pub lowest_m: f32,
    /// Highest near-plane point height above water (metres).
    pub highest_m: f32,
    /// Total frames where `cs_compose` ran.
    pub frames_composed: u64,
}

/// Camera, lighting and water surface inputs for [`UnderwaterMediumGpu`].
#[derive(Debug, Clone, Copy)]
pub struct UnderwaterMediumInputs {
    /// Camera eye world position.
    pub eye: [f32; 3],
    /// Near plane distance, metres.
    pub near: f32,
    /// Far plane distance, metres.
    pub far: f32,
    /// Camera right basis vector (unit).
    pub right: [f32; 3],
    /// Camera up basis vector (unit).
    pub up: [f32; 3],
    /// Camera forward basis vector (unit).
    pub forward: [f32; 3],
    /// Vertical field of view, radians.
    pub fov_y: f32,
    /// Viewport aspect ratio.
    pub aspect: f32,
    /// Unit vector toward the sun in air.
    pub sun_dir: [f32; 3],
    /// Pre-exposed sunlight illuminance across rays.
    pub sunlight: [f32; 3],
    /// Pre-exposed skylight illuminance on a horizontal plane.
    pub skylight: [f32; 3],
    /// Water surface height at camera XZ (metres).
    pub surface_height: f32,
    /// Surface slope `(dh/dx, dh/dz)` at camera XZ.
    pub surface_slope: [f32; 2],
    /// Depth of the water column at camera XZ (metres; `<= 0.002` = dry land).
    pub water_depth_m: f32,
    /// Spectral absorption & scattering in effect.
    pub optics: WaterOptics,
    /// Elapsed animation time, seconds.
    pub time: f32,
}

/// CPU near-plane waterline probe result, matching `cs_line` + `cs_measure`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NearPlaneProbe {
    /// Classification of the near plane relative to the water surface.
    pub mode: WaterlineMode,
    /// Fraction of near-plane points below water (`0.0..=1.0`).
    pub submerged_share: f32,
    /// Lowest height above water across the near plane (metres).
    pub lowest_m: f32,
    /// Highest height above water across the near plane (metres).
    pub highest_m: f32,
    /// Eye depth below the surface at the eye XZ (negative in air).
    pub eye_depth_m: f32,
}

/// Evaluates the surface height at world `(x, z)` matching `surface_height_at` in
/// `underwater_medium.wgsl`.
#[must_use]
pub fn surface_height_at_cpu(
    inputs: &UnderwaterMediumInputs,
    settings: &UnderwaterMediumSettings,
    x: f32,
    z: f32,
) -> f32 {
    let rel_x = x - inputs.eye[0];
    let rel_z = z - inputs.eye[2];
    let base = inputs.surface_height + inputs.surface_slope[0] * rel_x + inputs.surface_slope[1] * rel_z;
    if settings.wave_amplitude <= 0.0 {
        return base;
    }
    let freq = settings.wave_frequency;
    let t = inputs.time.rem_euclid(3600.0);
    let w1 = (x * freq + z * freq * 0.45 + t * 2.1).sin();
    let w2 = (x * freq * -0.63 + z * freq * 1.17 - t * 1.6 + 1.4).sin();
    base + settings.wave_amplitude * (0.6 * w1 + 0.4 * w2)
}

/// Height of the near-plane point at normalized screen `(u, v)` (`y` down) above the water
/// surface in metres (CPU mirror of `cs_line`, also passed to [`crate::DropField::step`]).
#[must_use]
pub fn near_plane_height_above_water(
    inputs: &UnderwaterMediumInputs,
    settings: &UnderwaterMediumSettings,
    u: f32,
    v: f32,
) -> f32 {
    let tan = (inputs.fov_y * 0.5).tan();
    let near = inputs.near.max(1e-3);
    let a = (u * 2.0 - 1.0) * tan * inputs.aspect * near;
    let b = (1.0 - v * 2.0) * tan * near;
    let px = inputs.eye[0] + inputs.right[0] * a + inputs.up[0] * b + inputs.forward[0] * near;
    let py = inputs.eye[1] + inputs.right[1] * a + inputs.up[1] * b + inputs.forward[1] * near;
    let pz = inputs.eye[2] + inputs.right[2] * a + inputs.up[2] * b + inputs.forward[2] * near;
    let surf = surface_height_at_cpu(inputs, settings, px, pz);
    let dry_t = ((inputs.water_depth_m - 0.002) / (0.02 - 0.002)).clamp(0.0, 1.0);
    let dry_smooth = dry_t * dry_t * (3.0 - 2.0 * dry_t);
    py - surf + 0.05 * (1.0 - dry_smooth)
}

/// Probes the near plane on the CPU (matching `cs_measure`) so the host can skip GPU composition
/// completely when dry without a GPU readback stall.
#[must_use]
pub fn probe_near_plane(
    inputs: &UnderwaterMediumInputs,
    settings: &UnderwaterMediumSettings,
) -> NearPlaneProbe {
    let nx = 16usize;
    let ny = 9usize;
    let mut lo = f32::INFINITY;
    let mut hi = f32::NEG_INFINITY;
    let mut under = 0.0f32;
    for j in 0..ny {
        let v = (j as f32 + 0.5) / ny as f32;
        for i in 0..nx {
            let u = (i as f32 + 0.5) / nx as f32;
            let h = near_plane_height_above_water(inputs, settings, u, v);
            lo = lo.min(h);
            hi = hi.max(h);
            under += (0.5 - h / 0.002).clamp(0.0, 1.0);
        }
    }
    let share = under / (nx * ny) as f32;
    let mode = if hi < -0.004 {
        WaterlineMode::Submerged
    } else if lo > 0.008 {
        WaterlineMode::Above
    } else {
        WaterlineMode::Crossing
    };
    let level = surface_height_at_cpu(inputs, settings, inputs.eye[0], inputs.eye[2]);
    let eye_depth_m = if inputs.water_depth_m > 0.003 {
        level - inputs.eye[1]
    } else {
        -1.0
    };
    NearPlaneProbe {
        mode,
        submerged_share: share,
        lowest_m: lo,
        highest_m: hi,
        eye_depth_m,
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct MediumFrameUniform {
    eye: [f32; 4],
    ray_corner: [f32; 4],
    ray_right: [f32; 4],
    ray_down: [f32; 4],
    sun: [f32; 4],
    sunlight: [f32; 4],
    skylight: [f32; 4],
    absorb: [f32; 4],
    scatter: [f32; 4],
    bed: [f32; 4],
    size_slope: [f32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct MediumStateGpu {
    submersion: [f32; 4],
    bounds: [f32; 4],
}

/// Shader contract rows for `shaders/underwater_medium.wgsl`.
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![
        crate::contract_row!(
            "underwater_medium.wgsl",
            "MediumFrame",
            MediumFrameUniform {
                eye,
                ray_corner,
                ray_right,
                ray_down,
                sun,
                sunlight,
                skylight,
                absorb,
                scatter,
                bed,
                size_slope
            }
        ),
        crate::contract_row!(
            "underwater_medium.wgsl",
            "MediumStateGpu",
            MediumStateGpu { submersion, bounds }
        ),
    ]
}

struct MediumOutTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    size: [u32; 2],
}

/// GPU waterline and underwater medium pass (ported from Swash `Medium.ts`, `waterline.wgsl`,
/// `optics.wgsl` and `medium.wgsl`, without the duplicate shaft march).
pub struct UnderwaterMediumGpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    frame_buf: wgpu::Buffer,
    state_buf: wgpu::Buffer,
    smp: wgpu::Sampler,
    line_view: wgpu::TextureView,
    line_layout: wgpu::BindGroupLayout,
    measure_layout: wgpu::BindGroupLayout,
    compose_layout: wgpu::BindGroupLayout,
    p_line: wgpu::ComputePipeline,
    p_measure: wgpu::ComputePipeline,
    p_compose: wgpu::ComputePipeline,
    out: Option<MediumOutTarget>,
    frames_composed: u64,
}

impl UnderwaterMediumGpu {
    /// Builds pipelines and the 64x36 waterline probe texture on `device`.
    #[must_use]
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("underwater_medium"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/underwater_medium.wgsl").into()),
        });
        let frame_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("underwater_medium_frame"),
            size: std::mem::size_of::<MediumFrameUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let state_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("underwater_medium_state"),
            size: std::mem::size_of::<MediumStateGpu>() as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let smp = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("underwater_medium_linear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let line_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("underwater_medium_line"),
            size: wgpu::Extent3d {
                width: LINE_GRID[0],
                height: LINE_GRID[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
            view_formats: &[],
        });
        let line_view = line_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let u_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let storage_tex = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: wgpu::TextureFormat::Rgba16Float,
                view_dimension: wgpu::TextureViewDimension::D2,
            },
            count: None,
        };
        let tex_2d = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };

        let line_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("underwater_medium_line_bgl"),
            entries: &[u_entry(0), storage_tex(6)],
        });
        let measure_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("underwater_medium_measure_bgl"),
            entries: &[
                u_entry(0),
                tex_2d(4),
                wgpu::BindGroupLayoutEntry {
                    binding: 7,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let compose_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("underwater_medium_compose_bgl"),
            entries: &[
                u_entry(0),
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                tex_2d(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                tex_2d(4),
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                storage_tex(8),
            ],
        });

        let make_cp = |label: &str, layout: &wgpu::BindGroupLayout, entry: &str| {
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: &[Some(layout)],
                immediate_size: 0,
            });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(label),
                layout: Some(&pl),
                module: &module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };

        let p_line = make_cp("underwater_medium_line", &line_layout, "cs_line");
        let p_measure = make_cp("underwater_medium_measure", &measure_layout, "cs_measure");
        let p_compose = make_cp("underwater_medium_compose", &compose_layout, "cs_compose");

        Self {
            device: device.clone(),
            queue: queue.clone(),
            frame_buf,
            state_buf,
            smp,
            line_view,
            line_layout,
            measure_layout,
            compose_layout,
            p_line,
            p_measure,
            p_compose,
            out: None,
            frames_composed: 0,
        }
    }

    /// View of the 64x36 near-plane waterline texture (shared with [`crate::WaterLensGpu`] so the
    /// wet film masks cleanly above the meniscus).
    #[must_use]
    pub fn line_view(&self) -> &wgpu::TextureView {
        &self.line_view
    }

    /// Total frames where `cs_compose` ran.
    #[must_use]
    pub fn frames_composed(&self) -> u64 {
        self.frames_composed
    }

    fn upload_uniform(
        &self,
        settings: &UnderwaterMediumSettings,
        inputs: &UnderwaterMediumInputs,
        width: u32,
        height: u32,
    ) {
        let tan = (inputs.fov_y * 0.5).tan();
        let right = [
            inputs.right[0] * tan * inputs.aspect,
            inputs.right[1] * tan * inputs.aspect,
            inputs.right[2] * tan * inputs.aspect,
        ];
        let up = [inputs.up[0] * tan, inputs.up[1] * tan, inputs.up[2] * tan];
        let corner = [
            inputs.forward[0] - right[0] + up[0],
            inputs.forward[1] - right[1] + up[1],
            inputs.forward[2] - right[2] + up[2],
        ];
        let optics = settings.custom_optics.unwrap_or(inputs.optics);
        let u = MediumFrameUniform {
            eye: [inputs.eye[0], inputs.eye[1], inputs.eye[2], inputs.near.max(1e-3)],
            ray_corner: [corner[0], corner[1], corner[2], inputs.far.max(inputs.near * 2.0)],
            ray_right: [right[0] * 2.0, right[1] * 2.0, right[2] * 2.0, inputs.aspect],
            ray_down: [
                -up[0] * 2.0,
                -up[1] * 2.0,
                -up[2] * 2.0,
                inputs.time.rem_euclid(3600.0),
            ],
            sun: [
                inputs.sun_dir[0],
                inputs.sun_dir[1],
                inputs.sun_dir[2],
                settings.line_width_px,
            ],
            sunlight: [
                inputs.sunlight[0],
                inputs.sunlight[1],
                inputs.sunlight[2],
                inputs.surface_height,
            ],
            skylight: [
                inputs.skylight[0],
                inputs.skylight[1],
                inputs.skylight[2],
                inputs.water_depth_m,
            ],
            absorb: [
                optics.absorption[0],
                optics.absorption[1],
                optics.absorption[2],
                settings.wave_amplitude,
            ],
            scatter: [
                optics.scattering[0],
                optics.scattering[1],
                optics.scattering[2],
                settings.wave_frequency,
            ],
            bed: [
                settings.bed_reflectance[0],
                settings.bed_reflectance[1],
                settings.bed_reflectance[2],
                0.0,
            ],
            size_slope: [
                width as f32,
                height as f32,
                inputs.surface_slope[0],
                inputs.surface_slope[1],
            ],
        };
        self.queue
            .write_buffer(&self.frame_buf, 0, bytemuck::bytes_of(&u));
    }

    /// Probes the near plane (`cs_line` + `cs_measure`) when the camera is near or below the
    /// surface. Returns the CPU mirror probe so callers know whether to compose or skip.
    pub fn probe(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        settings: &UnderwaterMediumSettings,
        inputs: &UnderwaterMediumInputs,
        width: u32,
        height: u32,
    ) -> NearPlaneProbe {
        let _span = tracing::info_span!("underwater_medium_probe").entered();
        let probe = probe_near_plane(inputs, settings);
        if !settings.enabled {
            return probe;
        }
        // Only run GPU line/measure when near or below the surface.
        if probe.lowest_m > 0.9 {
            return probe;
        }
        self.upload_uniform(settings, inputs, width, height);
        let line_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("underwater_medium_line_bg"),
            layout: &self.line_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.frame_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::TextureView(&self.line_view),
                },
            ],
        });
        let measure_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("underwater_medium_measure_bg"),
            layout: &self.measure_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.frame_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&self.line_view),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: self.state_buf.as_entire_binding(),
                },
            ],
        });
        let mut cp = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("underwater_medium_probe"),
            timestamp_writes: None,
        });
        cp.set_pipeline(&self.p_line);
        cp.set_bind_group(0, &line_bg, &[]);
        cp.dispatch_workgroups(LINE_GRID[0].div_ceil(8), LINE_GRID[1].div_ceil(8), 1);
        cp.set_pipeline(&self.p_measure);
        cp.set_bind_group(0, &measure_bg, &[]);
        cp.dispatch_workgroups(1, 1, 1);
        probe
    }

    fn ensure_out(&mut self, width: u32, height: u32) {
        if self.out.as_ref().is_some_and(|o| o.size == [width, height]) {
            return;
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("underwater_medium_out"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.out = Some(MediumOutTarget {
            texture,
            view,
            size: [width, height],
        });
    }

    /// Composes the split waterline meniscus and in-water medium over `color` + `depth`.
    ///
    /// Returns `None` when disabled or when the near plane is completely above water (zero
    /// composition cost).
    pub fn compose(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        settings: &UnderwaterMediumSettings,
        probe: NearPlaneProbe,
        color: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        size: [u32; 2],
    ) -> Option<(&wgpu::Texture, &wgpu::TextureView)> {
        let [width, height] = size;
        if !settings.enabled || probe.mode == WaterlineMode::Above {
            return None;
        }
        let _span = tracing::info_span!("underwater_medium_compose").entered();
        self.ensure_out(width, height);
        let out = self.out.as_ref()?;
        let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("underwater_medium_compose_bg"),
            layout: &self.compose_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.frame_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.smp),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(color),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(depth),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&self.line_view),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: self.state_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 8,
                    resource: wgpu::BindingResource::TextureView(&out.view),
                },
            ],
        });
        let mut cp = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("underwater_medium_compose"),
            timestamp_writes: None,
        });
        cp.set_pipeline(&self.p_compose);
        cp.set_bind_group(0, &bg, &[]);
        cp.dispatch_workgroups(width.div_ceil(8), height.div_ceil(8), 1);
        drop(cp);

        self.frames_composed += 1;
        let out = self.out.as_ref()?;
        Some((&out.texture, &out.view))
    }
}

/// Name of the BeforePost render-graph pass (`render.graph`, ADR-16507).
pub const UNDERWATER_POST_PASS_NAME: &str = "underwater_medium_lens";

/// Per-frame ECS snapshot handed to [`UnderwaterPostPass`].
#[derive(Debug, Clone, Copy)]
pub struct UnderwaterPostFrame {
    /// Medium pass settings.
    pub medium: UnderwaterMediumSettings,
    /// Lens pass settings.
    pub lens: crate::underwater_lens::WaterLensSettings,
    /// Active spectral optics.
    pub optics: WaterOptics,
    /// Water surface height at camera XZ (metres).
    pub surface_height: f32,
    /// Surface slope `(dh/dx, dh/dz)` at camera XZ.
    pub surface_slope: [f32; 2],
    /// Water column depth at camera XZ (metres).
    pub water_depth_m: f32,
    /// Unit direction toward the sun.
    pub sun_dir: [f32; 3],
    /// Sunlight illuminance (scene linear, before pre-exposure).
    pub sunlight: [f32; 3],
    /// Skylight illuminance (scene linear, before pre-exposure).
    pub skylight: [f32; 3],
    /// Frame step delta time, seconds.
    pub dt: f32,
    /// Elapsed animation time, seconds.
    pub time: f32,
    /// One-shot spray amount to inject into the lens.
    pub spray: f32,
    /// One-shot clear request (camera cut or agent clear).
    pub clear_lens: bool,
}

impl Default for UnderwaterPostFrame {
    fn default() -> Self {
        Self {
            medium: UnderwaterMediumSettings::default(),
            lens: crate::underwater_lens::WaterLensSettings::default(),
            optics: WaterOptics::default(),
            surface_height: 0.0,
            surface_slope: [0.0, 0.0],
            water_depth_m: 10.0,
            sun_dir: [0.3, 0.9, 0.2],
            sunlight: [3.0, 2.9, 2.7],
            skylight: [0.5, 0.7, 1.0],
            dt: 1.0 / 60.0,
            time: 0.0,
            spray: 0.0,
            clear_lens: false,
        }
    }
}

struct UnderwaterPostShared {
    frame: UnderwaterPostFrame,
    medium_state: UnderwaterMediumState,
    lens_state: crate::underwater_lens::WaterLensState,
    will_write: bool,
}

/// Shared handle connecting ECS systems to the [`UnderwaterPostPass`] registered on
/// `FrameRenderer` (`GraphSlot::BeforePost`).
#[derive(Clone)]
pub struct UnderwaterPostHandle {
    shared: std::sync::Arc<std::sync::Mutex<UnderwaterPostShared>>,
}

impl std::fmt::Debug for UnderwaterPostHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnderwaterPostHandle").finish_non_exhaustive()
    }
}

impl UnderwaterPostHandle {
    /// Creates a new handle and its matching [`UnderwaterPostPass`].
    #[must_use]
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> (Self, UnderwaterPostPass) {
        let shared = std::sync::Arc::new(std::sync::Mutex::new(UnderwaterPostShared {
            frame: UnderwaterPostFrame::default(),
            medium_state: UnderwaterMediumState::default(),
            lens_state: crate::underwater_lens::WaterLensState::default(),
            will_write: false,
        }));
        let pass = UnderwaterPostPass {
            shared: std::sync::Arc::clone(&shared),
            medium: UnderwaterMediumGpu::new(device, queue),
            lens: crate::underwater_lens::WaterLensGpu::new(device, queue),
        };
        (Self { shared }, pass)
    }

    /// Updates the frame inputs for the next render and returns the latest states published by
    /// the pass.
    pub fn update(
        &self,
        frame: UnderwaterPostFrame,
        may_affect_frame: bool,
    ) -> (UnderwaterMediumState, crate::underwater_lens::WaterLensState) {
        let mut guard = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.frame = frame;
        guard.will_write =
            may_affect_frame || guard.lens_state.wet || frame.lens.rain_rate > 0.0 || frame.spray > 0.0;
        (guard.medium_state, guard.lens_state)
    }
}

/// `GraphSlot::BeforePost` pass running D3 waterline/medium composition and D1 wet lens over the
/// scene-referred HDR image (ADR-16507). Reports `writes_color = false` while dry and above
/// water so dry frames skip both the HDR copy and all GPU work.
pub struct UnderwaterPostPass {
    shared: std::sync::Arc<std::sync::Mutex<UnderwaterPostShared>>,
    medium: UnderwaterMediumGpu,
    lens: crate::underwater_lens::WaterLensGpu,
}

fn camera_basis_from_matrices(
    clip_from_world: regia_core::glam::Mat4,
    clip_from_view: regia_core::glam::Mat4,
) -> ([f32; 3], [f32; 3], [f32; 3], f32, f32, f32, f32) {
    let view = clip_from_view.inverse() * clip_from_world;
    let right = [view.col(0).x, view.col(1).x, view.col(2).x];
    let up = [view.col(0).y, view.col(1).y, view.col(2).y];
    let forward = [-view.col(0).z, -view.col(1).z, -view.col(2).z];
    let py = clip_from_view.col(1).y.abs().max(1e-4);
    let px = clip_from_view.col(0).x.abs().max(1e-4);
    let fov_y = 2.0 * (1.0 / py).atan();
    let aspect = py / px;
    let c22 = clip_from_view.col(2).z;
    let c32 = clip_from_view.col(3).z;
    let near = (c32 / c22.min(-1e-4)).clamp(1e-3, 100.0);
    let far = (c32 / (c22 + 1.0).min(-1e-6)).clamp(near * 2.0, 100_000.0);
    (right, up, forward, fov_y, aspect, near, far)
}

impl crate::FramePass for UnderwaterPostPass {
    fn name(&self) -> &str {
        UNDERWATER_POST_PASS_NAME
    }

    fn slot(&self) -> crate::GraphSlot {
        crate::GraphSlot::BeforePost
    }

    fn reads(&self) -> &[&'static str] {
        &["color", "depth"]
    }

    fn writes(&self) -> &[&'static str] {
        &["color"]
    }

    fn writes_color(&self, _post: Option<&crate::PostSettings>) -> bool {
        self.shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .will_write
    }

    fn record(&mut self, ctx: &mut crate::FramePassContext<'_>) -> Result<(), String> {
        if ctx.depth_multisampled || ctx.color_format != wgpu::TextureFormat::Rgba16Float {
            return Ok(());
        }
        if !ctx
            .color
            .texture()
            .usage()
            .contains(wgpu::TextureUsages::COPY_DST)
        {
            return Ok(());
        }
        let frame = {
            let mut guard = self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let f = guard.frame;
            guard.frame.spray = 0.0;
            guard.frame.clear_lens = false;
            f
        };

        let (width, height) = ctx.color_size;
        let (right, up, forward, fov_y, aspect, near, far) =
            camera_basis_from_matrices(ctx.clip_from_world, ctx.clip_from_view);
        let pre = ctx.pre_exposure.max(1e-8);
        let sunlight = frame.sunlight.map(|c| c * pre);
        let skylight = frame.skylight.map(|c| c * pre);

        let med_inputs = UnderwaterMediumInputs {
            eye: ctx.eye,
            near,
            far,
            right,
            up,
            forward,
            fov_y,
            aspect,
            sun_dir: frame.sun_dir,
            sunlight,
            skylight,
            surface_height: frame.surface_height,
            surface_slope: frame.surface_slope,
            water_depth_m: frame.water_depth_m,
            optics: frame.optics,
            time: frame.time,
        };

        let probe = self
            .medium
            .probe(ctx.encoder, &frame.medium, &med_inputs, width, height);
        let probed_gpu = frame.medium.enabled && probe.lowest_m <= 0.9;

        if frame.clear_lens {
            self.lens.clear();
        }
        if frame.spray > 0.0 {
            self.lens.add_spray(frame.spray, aspect);
        }

        let lens_inputs = crate::underwater_lens::WaterLensInputs {
            eye: ctx.eye,
            near,
            far,
            right,
            up,
            forward,
            fov_y,
            aspect,
            sun_dir: frame.sun_dir,
            sunlight,
            sun_seen: if frame.sun_dir[1] > 0.0 { 1.0 } else { 0.0 },
            dt: frame.dt,
            time: frame.time,
            line_width_px: frame.medium.line_width_px,
            submerged_share: if frame.medium.enabled {
                probe.submerged_share
            } else {
                0.0
            },
            crossing: frame.medium.enabled && probe.mode == WaterlineMode::Crossing,
            probed: probed_gpu,
        };
        let line_cb = |u: f32, v: f32| near_plane_height_above_water(&med_inputs, &frame.medium, u, v);
        let line_opt: Option<&dyn Fn(f32, f32) -> f32> = probed_gpu.then_some(&line_cb);
        let line_view_owned = self.medium.line_view().clone();
        let line_view_opt = probed_gpu.then_some(&line_view_owned);
        self.lens
            .simulate(ctx.encoder, &frame.lens, &lens_inputs, line_opt, line_view_opt);

        let medium_composed = self.medium.compose(
            ctx.encoder,
            &frame.medium,
            probe,
            ctx.color,
            ctx.depth,
            [width, height],
        );
        let medium_ran = medium_composed.is_some();
        let after_medium_view = medium_composed.map_or(ctx.color, |(_, v)| v);
        let lens_composed = self.lens.encode(
            ctx.encoder,
            &frame.lens,
            &lens_inputs,
            after_medium_view,
            [width, height],
            line_view_opt,
        );

        let final_tex = if let Some((lt, _)) = lens_composed {
            Some(lt)
        } else if let Some((mt, _)) = medium_composed {
            Some(mt)
        } else {
            None
        };
        if let Some(src_tex) = final_tex {
            ctx.encoder.copy_texture_to_texture(
                src_tex.as_image_copy(),
                ctx.color.texture().as_image_copy(),
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
        }

        let mut guard = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.medium_state = UnderwaterMediumState {
            mode: if frame.medium.enabled {
                probe.mode
            } else {
                WaterlineMode::Above
            },
            surface_height: frame.surface_height,
            eye_depth_m: probe.eye_depth_m,
            submerged_share: if frame.medium.enabled {
                probe.submerged_share
            } else {
                0.0
            },
            lowest_m: probe.lowest_m,
            highest_m: probe.highest_m,
            frames_composed: self.medium.frames_composed(),
        };
        guard.lens_state = self
            .lens
            .state(&frame.lens, lens_inputs.submerged_share, lens_inputs.crossing);
        guard.will_write = medium_ran || guard.lens_state.wet || frame.lens.rain_rate > 0.0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::underwater_optics::WaterOpticsPreset;

    fn sample_inputs(eye_y: f32) -> UnderwaterMediumInputs {
        UnderwaterMediumInputs {
            eye: [0.0, eye_y, 0.0],
            near: 0.1,
            far: 500.0,
            right: [1.0, 0.0, 0.0],
            up: [0.0, 1.0, 0.0],
            forward: [0.0, 0.0, -1.0],
            fov_y: 60.0_f32.to_radians(),
            aspect: 16.0 / 9.0,
            sun_dir: [0.3, 0.9, 0.2],
            sunlight: [3.0, 2.9, 2.7],
            skylight: [0.5, 0.7, 1.0],
            surface_height: 0.0,
            surface_slope: [0.0, 0.0],
            water_depth_m: 10.0,
            optics: WaterOpticsPreset::Tropical.optics(),
            time: 1.0,
        }
    }

    #[test]
    fn near_plane_probe_classifies_above_crossing_and_submerged() {
        let settings = UnderwaterMediumSettings {
            enabled: true,
            wave_amplitude: 0.0,
            ..UnderwaterMediumSettings::default()
        };
        let above = probe_near_plane(&sample_inputs(1.5), &settings);
        assert_eq!(above.mode, WaterlineMode::Above);
        assert_eq!(above.submerged_share, 0.0);

        let crossing = probe_near_plane(&sample_inputs(0.0), &settings);
        assert_eq!(crossing.mode, WaterlineMode::Crossing);
        assert!(
            (crossing.submerged_share - 0.5).abs() < 0.08,
            "level camera at y=0 should be ~50% submerged, got {}",
            crossing.submerged_share
        );

        let submerged = probe_near_plane(&sample_inputs(-1.5), &settings);
        assert_eq!(submerged.mode, WaterlineMode::Submerged);
        assert_eq!(submerged.submerged_share, 1.0);
    }
}
