// SPDX-License-Identifier: MPL-2.0
//! GPU atlas, cached coarse sun transmittance, double-buffered ambient and HDR composition
//! (ADR-11222).
use super::*;
use crate::device::TrackedQueue;
use crate::{DirectionalLightUniform, TrackedDevice};
use regia_core::math::Mat4;

fn canonical_f32_bits(value: f32) -> u32 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AmbientKey {
    Flat([u32; 3]),
    Gi(crate::gi::GiAmbientKey),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShadowKey {
    sun_dir: [u32; 3],
    sun_illuminance: u32,
}

type ShadowBindKey = (wgpu::Buffer, wgpu::Buffer, wgpu::TextureView, wgpu::TextureView);
type MarchBindKey = (
    wgpu::Buffer,
    wgpu::Buffer,
    wgpu::TextureView,
    wgpu::TextureView,
    wgpu::TextureView,
    wgpu::TextureView,
);

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    world_from_clip: [[f32; 4]; 4],
    eye: [f32; 4],
    origin: [f32; 4],
    dims: [u32; 4],
    bricks: [u32; 4],
    sun_dir: [f32; 4],
    sun_rgb: [f32; 4],
    ambient: [f32; 4],
    albedo: [f32; 4],
    viewport: [f32; 4],
    limits: [f32; 4],
    validation_ray: [f32; 4],
}
struct Atlas {
    field: Arc<SparseVolume>,
    atlas: wgpu::TextureView,
    table: wgpu::Buffer,
    shadow: wgpu::TextureView,
    shadow_uniform: wgpu::Buffer,
    shadow_key: Option<ShadowKey>,
    ambient: [wgpu::Texture; 2],
    ambient_views: [wgpu::TextureView; 2],
    ambient_slot: usize,
    ambient_key: Option<AmbientKey>,
    ambient_voxels: Vec<[f32; 4]>,
    side: u32,
    shadow_res: u32,
}
struct Pipelines {
    format: wgpu::TextureFormat,
    render: wgpu::RenderPipeline,
    shadow: wgpu::ComputePipeline,
    noise: wgpu::Buffer,
    shadow_binds: crate::bind_cache::BindCache<ShadowBindKey>,
    march_binds: crate::bind_cache::BindCache<MarchBindKey>,
}
/// The copy is mapped on a later recording frame, after the previous frame submitted it.
/// No blocking poll; callbacks run with the frame's ordinary device polls.
struct VolumeTimer {
    queries: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    staging: wgpu::Buffer,
    state: Arc<std::sync::atomic::AtomicU8>,
    count: usize,
    capacity: usize,
    last_ms: Option<f32>,
}
impl VolumeTimer {
    fn new(d: &TrackedDevice, capacity: usize) -> Self {
        let bytes = (capacity as u64) * 16;
        Self {
            queries: d.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("sparse volume timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: capacity as u32 * 2,
            }),
            resolve: d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("sparse volume timestamp resolve"),
                size: bytes,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            }),
            staging: d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("sparse volume timestamp readback"),
                size: bytes,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            }),
            state: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            count: 0,
            capacity,
            last_ms: None,
        }
    }
    fn ready_to_record(&self) -> bool {
        self.state.load(std::sync::atomic::Ordering::Acquire) == 0
    }
    fn poll(&mut self, period: f32) {
        use std::sync::atomic::Ordering;
        // 4 means the previous encoder holds a copy; it is submitted before this next call.
        if self.state.load(Ordering::Acquire) == 4 {
            self.state.store(1, Ordering::Release);
            let state = self.state.clone();
            self.staging
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |result| {
                    state.store(if result.is_ok() { 2 } else { 3 }, Ordering::Release);
                });
        }
        match self.state.load(Ordering::Acquire) {
            2 => {
                if let Ok(mapped) = self.staging.slice(..).get_mapped_range() {
                    let stamps = bytemuck::cast_slice::<u8, u64>(&mapped);
                    let ns = stamps[..self.count * 2]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|pair| pair[1].saturating_sub(pair[0]) as f64)
                        .sum::<f64>()
                        * f64::from(period);
                    self.last_ms = Some((ns * 1e-6) as f32);
                    drop(mapped);
                }
                self.staging.unmap();
                self.state.store(0, Ordering::Release);
            }
            3 => {
                self.state.store(0, Ordering::Release);
            }
            _ => {}
        }
    }
    fn finish(&mut self, encoder: &mut wgpu::CommandEncoder, count: usize) {
        if !self.ready_to_record() || count == 0 {
            return;
        }
        encoder.resolve_query_set(&self.queries, 0..count as u32 * 2, &self.resolve, 0);
        encoder.copy_buffer_to_buffer(&self.resolve, 0, &self.staging, 0, count as u64 * 16);
        self.count = count;
        self.state.store(4, std::sync::atomic::Ordering::Release);
    }
}
#[derive(Default)]
pub(crate) struct VolumeRenderer {
    instances: Vec<SparseVolumeInstance>,
    quality: VolumeQuality,
    atlases: Vec<Atlas>,
    pipes: Option<Pipelines>,
    uniforms: Vec<wgpu::Buffer>,
    timer: Option<VolumeTimer>,
    order: Vec<usize>,
    #[cfg(test)]
    ambient_rebuilds: u64,
    #[cfg(test)]
    shadow_dispatches: u64,
}
fn buffer(
    d: &TrackedDevice,
    q: &TrackedQueue,
    label: &str,
    bytes: &[u8],
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    let b = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: bytes.len().max(4) as u64,
        usage: usage | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    q.write_buffer(&b, 0, bytes);
    b
}
fn texture(d: &TrackedDevice, label: &str, edge: u32, usage: wgpu::TextureUsages) -> wgpu::Texture {
    d.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: edge,
            height: edge,
            depth_or_array_layers: edge,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D3,
        format: wgpu::TextureFormat::Rgba32Float,
        usage,
        view_formats: &[],
    })
}
fn atlas(d: &TrackedDevice, q: &TrackedQueue, field: Arc<SparseVolume>, shadow_res: u32) -> Atlas {
    let mut side = 1u32;
    while (side * side * side) < field.brick_count() as u32 {
        side += 1;
    }
    let edge = (side * 10) as usize;
    let mut voxels = vec![[0.0f32; 4]; edge * edge * edge];
    let nx = field.brick_dims[0] as usize;
    let ny = field.brick_dims[1] as usize;
    for (grid, &id) in field.index.iter().enumerate() {
        if id == 0 {
            continue;
        }
        let i = id as usize - 1;
        let side = side as usize;
        let origin = [i % side * 10, i / side % side * 10, i / (side * side) * 10];
        let start = IVec3::new(
            (grid % nx) as i32,
            (grid / nx % ny) as i32,
            (grid / (nx * ny)) as i32,
        ) * 8;
        for z in 0..10 {
            for y in 0..10 {
                for x in 0..10 {
                    let offset = origin[0] + x + edge * (origin[1] + y + edge * (origin[2] + z));
                    voxels[offset] =
                        field.voxel(start + IVec3::new(x as i32 - 1, y as i32 - 1, z as i32 - 1));
                }
            }
        }
    }
    let tex = texture(
        d,
        "sparse volume atlas",
        edge as u32,
        wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
    );
    q.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        bytemuck::cast_slice(&voxels),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(edge as u32 * 16),
            rows_per_image: Some(edge as u32),
        },
        tex.size(),
    );
    let table = buffer(
        d,
        q,
        "sparse brick index",
        bytemuck::cast_slice(&field.index),
        wgpu::BufferUsages::STORAGE,
    );
    let shadow = texture(
        d,
        "sparse volume sun transmittance",
        shadow_res,
        wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
    )
    .create_view(&Default::default());
    let shadow_uniform = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("sparse volume shadow params"),
        size: size_of::<Params>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let ambient = [
        texture(
            d,
            "sparse volume ambient probes a",
            8,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        ),
        texture(
            d,
            "sparse volume ambient probes b",
            8,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        ),
    ];
    let ambient_views = [
        ambient[0].create_view(&Default::default()),
        ambient[1].create_view(&Default::default()),
    ];
    Atlas {
        field,
        atlas: tex.create_view(&Default::default()),
        table,
        shadow,
        shadow_uniform,
        shadow_key: None,
        ambient,
        ambient_views,
        ambient_slot: 0,
        ambient_key: None,
        ambient_voxels: vec![[0.0; 4]; 512],
        side,
        shadow_res,
    }
}
fn layout(d: &TrackedDevice, compute: bool, validate: bool) -> wgpu::PipelineLayout {
    let visibility = if compute || validate {
        wgpu::ShaderStages::COMPUTE
    } else {
        wgpu::ShaderStages::FRAGMENT
    };
    let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty,
        count: None,
    };
    let texture = wgpu::BindingType::Texture {
        sample_type: wgpu::TextureSampleType::Float { filterable: false },
        view_dimension: wgpu::TextureViewDimension::D3,
        multisampled: false,
    };
    let mut entries = vec![
        entry(
            0,
            wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
        ),
        entry(
            1,
            wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
        ),
        entry(2, texture),
    ];
    if compute {
        entries.push(entry(
            3,
            wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: wgpu::TextureFormat::Rgba32Float,
                view_dimension: wgpu::TextureViewDimension::D3,
            },
        ));
    } else {
        entries.push(entry(4, texture));
        if !validate {
            entries.push(entry(
                5,
                wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Depth,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
            ));
        }
        if validate {
            entries.push(entry(
                8,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
            ));
        }
        entries.push(entry(7, texture));
        entries.push(entry(
            6,
            wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
        ));
    }
    let group = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("sparse volume layout"),
        entries: &entries,
    });
    d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("sparse volume pipeline layout"),
        bind_group_layouts: &[Some(&group)],
        immediate_size: 0,
    })
}
fn pipelines(d: &TrackedDevice, q: &TrackedQueue, format: wgpu::TextureFormat) -> Pipelines {
    let shader = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("sparse volumes"),
        source: wgpu::ShaderSource::Wgsl(include_str!("../../shaders/sparse_volumes.wgsl").into()),
    });
    let shadow_layout = layout(d, true, false);
    let render_layout = layout(d, false, false);
    let shadow = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("sparse volume shadow"),
        layout: Some(&shadow_layout),
        module: &shader,
        entry_point: Some("shadow"),
        compilation_options: Default::default(),
        cache: None,
    });
    let render = d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("sparse volume march"),
        layout: Some(&render_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    });
    let noise: Vec<u32> = crate::blue_noise::table()[..4096]
        .iter()
        .map(|v| u32::from(*v))
        .collect();
    Pipelines {
        format,
        render,
        shadow,
        noise: buffer(
            d,
            q,
            "volume blue noise",
            bytemuck::cast_slice(&noise),
            wgpu::BufferUsages::STORAGE,
        ),
        shadow_binds: crate::bind_cache::BindCache::default(),
        march_binds: crate::bind_cache::BindCache::default(),
    }
}

pub(crate) struct View<'a> {
    pub color: &'a wgpu::TextureView,
    pub depth: &'a wgpu::TextureView,
    pub format: wgpu::TextureFormat,
    pub view_proj: Mat4,
    pub eye: [f32; 3],
    pub viewport: [f32; 4],
    pub pre_exposure: f32,
    pub far: f32,
    pub sun: DirectionalLightUniform,
    pub ambient: [f32; 3],
    pub gi: Option<&'a crate::gi::GiField>,
}
impl VolumeRenderer {
    pub(crate) fn march_ms(&self) -> Option<f32> {
        self.timer.as_ref().and_then(|timer| timer.last_ms)
    }
    pub(crate) fn active(&self) -> bool {
        self.instances.iter().any(|i| i.field.brick_count() > 0)
    }
    pub(crate) fn set(&mut self, instances: &[SparseVolumeInstance], quality: VolumeQuality) -> bool {
        let quality = VolumeQuality {
            steps: quality.steps.clamp(1, 8192),
            shadow_res: quality.shadow_res.clamp(1, 64),
        };
        let changed = self.quality != quality
            || self.instances.len() != instances.len()
            || self.instances.iter().zip(instances).any(|(a, b)| {
                !Arc::ptr_eq(&a.field, &b.field)
                    || a.albedo
                        != b.albedo
                            .map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 })
                    || a.asymmetry
                        != if b.asymmetry.is_finite() {
                            b.asymmetry.clamp(-0.99, 0.99)
                        } else {
                            0.0
                        }
            });
        if !changed {
            return false;
        }
        let visible_change =
            self.active() || instances.iter().any(|instance| instance.field.brick_count() > 0);
        self.timer = None;
        self.instances.clear();
        self.instances.extend_from_slice(instances);
        for instance in &mut self.instances {
            instance.albedo = instance
                .albedo
                .map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 });
            instance.asymmetry = if instance.asymmetry.is_finite() {
                instance.asymmetry.clamp(-0.99, 0.99)
            } else {
                0.0
            };
        }
        self.quality = VolumeQuality {
            steps: quality.steps.clamp(1, 8192),
            shadow_res: quality.shadow_res.clamp(1, 64),
        };
        let atlases_before = self.atlases.len();
        self.atlases.retain(|a| {
            instances.iter().any(|i| Arc::ptr_eq(&a.field, &i.field))
                && a.shadow_res == self.quality.shadow_res
        });
        let uniforms_before = self.uniforms.len();
        self.uniforms.truncate(instances.len());
        if (self.atlases.len() != atlases_before || self.uniforms.len() != uniforms_before)
            && let Some(pipes) = &mut self.pipes
        {
            pipes.shadow_binds.clear();
            pipes.march_binds.clear();
        }
        visible_change
    }
    pub(crate) fn copy_settings_to(&self, other: &mut Self) {
        other.set(&self.instances, self.quality);
    }
    pub(crate) fn record(
        &mut self,
        d: &TrackedDevice,
        q: &TrackedQueue,
        encoder: &mut wgpu::CommandEncoder,
        v: View<'_>,
    ) {
        if self.instances.is_empty() {
            return;
        }
        if d.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            if self
                .timer
                .as_ref()
                .is_none_or(|timer| timer.capacity < self.instances.len())
            {
                self.timer = Some(VolumeTimer::new(d, self.instances.len()));
            }
            if let Some(timer) = &mut self.timer {
                timer.poll(q.get_timestamp_period());
            }
        }
        if self.pipes.as_ref().is_none_or(|p| p.format != v.format) {
            self.pipes = Some(pipelines(d, q, v.format));
        }
        let Some(pipes) = &mut self.pipes else {
            return;
        };
        while self.uniforms.len() < self.instances.len() {
            self.uniforms.push(d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("sparse volume params"),
                size: size_of::<Params>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        self.order.clear();
        self.order.extend(0..self.instances.len());
        let instances = &self.instances;
        let eye = Vec3::from_array(v.eye);
        let distance = |index: usize| {
            let f = &instances[index].field;
            let center = f.origin + Vec3::from_array(f.dims.map(|d| d as f32 - 1.0)) * f.voxel_size * 0.5;
            center.distance_squared(eye)
        };
        self.order
            .sort_by(|a, b| distance(*b).total_cmp(&distance(*a)).then_with(|| a.cmp(b)));
        let mut drawn = 0usize;
        for &index in &self.order {
            let instance = &self.instances[index];
            let params_buffer = &self.uniforms[index];
            if instance.field.brick_count() == 0 {
                continue;
            }
            let mut atlas_side = 1u32;
            while atlas_side.pow(3) < instance.field.brick_count() as u32 {
                atlas_side += 1;
            }
            if atlas_side * 10 > d.limits().max_texture_dimension_3d {
                tracing::warn!("sparse volume atlas exceeds device 3D texture limit; volume skipped");
                continue;
            }
            if !self
                .atlases
                .iter()
                .any(|a| Arc::ptr_eq(&a.field, &instance.field))
            {
                self.atlases
                    .push(atlas(d, q, instance.field.clone(), self.quality.shadow_res));
            }
            let Some(a) = self
                .atlases
                .iter_mut()
                .find(|a| Arc::ptr_eq(&a.field, &instance.field))
            else {
                continue;
            };
            let f = &a.field;
            let ambient = v.ambient;
            let desired_ambient = match v.gi {
                Some(field) => AmbientKey::Gi(field.ambient_key()),
                None => AmbientKey::Flat(ambient.map(canonical_f32_bits)),
            };
            if a.ambient_key != Some(desired_ambient) {
                if a.ambient_key.is_some() {
                    a.ambient_slot = 1 - a.ambient_slot;
                }
                for (i, voxel) in a.ambient_voxels.iter_mut().enumerate() {
                    let local = Vec3::new(
                        (i % 8) as f32 + 0.5,
                        (i / 8 % 8) as f32 + 0.5,
                        (i / 64) as f32 + 0.5,
                    ) / 8.0;
                    let world = f.origin + local * Vec3::from_array(f.dims.map(|d| d as f32)) * f.voxel_size;
                    let mut mean = ambient;
                    if let Some(field) = v.gi {
                        mean = [0.0; 3];
                        for normal in [Vec3::X, -Vec3::X, Vec3::Y, -Vec3::Y, Vec3::Z, -Vec3::Z] {
                            let sample =
                                crate::gi::sample_irradiance(field, world.to_array(), normal.to_array());
                            for (sum, value) in mean.iter_mut().zip(sample) {
                                *sum += value / 6.0;
                            }
                        }
                    }
                    *voxel = [mean[0], mean[1], mean[2], 0.0];
                }
                let ambient_tex = &a.ambient[a.ambient_slot];
                q.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: ambient_tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    bytemuck::cast_slice(&a.ambient_voxels),
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(8 * 16),
                        rows_per_image: Some(8),
                    },
                    ambient_tex.size(),
                );
                a.ambient_key = Some(desired_ambient);
                #[cfg(test)]
                {
                    self.ambient_rebuilds += 1;
                }
            }
            let origin = f.origin.to_array();
            let uniform = Params {
                world_from_clip: v.view_proj.inverse().to_cols_array_2d(),
                eye: [v.eye[0], v.eye[1], v.eye[2], v.pre_exposure],
                origin: [origin[0], origin[1], origin[2], f.voxel_size],
                dims: [f.dims[0], f.dims[1], f.dims[2], a.side],
                bricks: [
                    f.brick_dims[0],
                    f.brick_dims[1],
                    f.brick_dims[2],
                    self.quality.steps,
                ],
                sun_dir: [
                    -v.sun.direction[0],
                    -v.sun.direction[1],
                    -v.sun.direction[2],
                    instance.asymmetry,
                ],
                sun_rgb: [
                    v.sun.color[0] * v.sun.illuminance,
                    v.sun.color[1] * v.sun.illuminance,
                    v.sun.color[2] * v.sun.illuminance,
                    0.0,
                ],
                ambient: [ambient[0], ambient[1], ambient[2], 0.0],
                albedo: [
                    instance.albedo[0],
                    instance.albedo[1],
                    instance.albedo[2],
                    self.quality.shadow_res as f32,
                ],
                viewport: v.viewport,
                limits: [
                    v.far,
                    0.0,
                    Vec3::from_array(f.dims.map(|d| d as f32)).length() * f.voxel_size * 2.0,
                    0.0,
                ],
                validation_ray: [0.0; 4],
            };
            q.write_buffer(params_buffer, 0, bytemuck::bytes_of(&uniform));
            let desired_shadow = ShadowKey {
                sun_dir: [
                    canonical_f32_bits(uniform.sun_dir[0]),
                    canonical_f32_bits(uniform.sun_dir[1]),
                    canonical_f32_bits(uniform.sun_dir[2]),
                ],
                sun_illuminance: canonical_f32_bits(v.sun.illuminance),
            };
            if a.shadow_key != Some(desired_shadow) {
                q.write_buffer(&a.shadow_uniform, 0, bytemuck::bytes_of(&uniform));
                let shadow_key = (
                    a.shadow_uniform.clone(),
                    a.table.clone(),
                    a.atlas.clone(),
                    a.shadow.clone(),
                );
                let shadow_bg = pipes.shadow_binds.get_or_insert_with(shadow_key, || {
                    d.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("sparse volume shadow group"),
                        layout: &pipes.shadow.get_bind_group_layout(0),
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: a.shadow_uniform.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: a.table.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: wgpu::BindingResource::TextureView(&a.atlas),
                            },
                            wgpu::BindGroupEntry {
                                binding: 3,
                                resource: wgpu::BindingResource::TextureView(&a.shadow),
                            },
                        ],
                    })
                });
                {
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("sparse volume coarse shadow"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&pipes.shadow);
                    pass.set_bind_group(0, &shadow_bg, &[]);
                    let n = self.quality.shadow_res.div_ceil(4);
                    pass.dispatch_workgroups(n, n, n);
                }
                a.shadow_key = Some(desired_shadow);
                #[cfg(test)]
                {
                    self.shadow_dispatches += 1;
                }
            }
            let ambient_view = &a.ambient_views[a.ambient_slot];
            let march_key = (
                params_buffer.clone(),
                a.table.clone(),
                a.atlas.clone(),
                a.shadow.clone(),
                v.depth.clone(),
                ambient_view.clone(),
            );
            let group = pipes.march_binds.get_or_insert_with(march_key, || {
                d.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("sparse volume march group"),
                    layout: &pipes.render.get_bind_group_layout(0),
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: params_buffer.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: a.table.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::TextureView(&a.atlas),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: wgpu::BindingResource::TextureView(&a.shadow),
                        },
                        wgpu::BindGroupEntry {
                            binding: 5,
                            resource: wgpu::BindingResource::TextureView(v.depth),
                        },
                        wgpu::BindGroupEntry {
                            binding: 6,
                            resource: pipes.noise.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 7,
                            resource: wgpu::BindingResource::TextureView(ambient_view),
                        },
                    ],
                })
            });
            let mut pass =
                encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("sparse volume march"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: v.color,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: self.timer.as_ref().filter(|timer| timer.ready_to_record()).map(
                        |timer| wgpu::RenderPassTimestampWrites {
                            query_set: &timer.queries,
                            beginning_of_pass_write_index: Some(drawn as u32 * 2),
                            end_of_pass_write_index: Some(drawn as u32 * 2 + 1),
                        },
                    ),
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
            pass.set_pipeline(&pipes.render);
            pass.set_bind_group(0, &group, &[]);
            pass.set_viewport(
                v.viewport[0],
                v.viewport[1],
                v.viewport[2],
                v.viewport[3],
                0.0,
                1.0,
            );
            pass.draw(0..3, 0..1);
            drawn += 1;
        }
        if let Some(timer) = &mut self.timer {
            timer.finish(encoder, drawn);
        }
    }
}

pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "sparse_volumes.wgsl",
        "Params",
        Params {
            world_from_clip,
            eye,
            origin,
            dims,
            bricks,
            sun_dir,
            sun_rgb,
            ambient,
            albedo,
            viewport,
            limits,
            validation_ray
        }
    )]
}

/// One-ray AOV of the exact frame shader integrator, for tool-side numerical validation.
#[tracing::instrument(skip_all)]
pub(crate) fn trace_ray_aov(
    device: &crate::RenderDevice,
    instance: &SparseVolumeInstance,
    ray: VolumeRay,
    quality: VolumeQuality,
    light: VolumeLighting,
) -> Result<VolumeAov, crate::RenderError> {
    let dir = ray.direction.normalize_or_zero();
    let sun = light.toward_sun.normalize_or_zero();
    if !ray.origin.is_finite()
        || !dir.is_finite()
        || dir == Vec3::ZERO
        || !ray.limit.is_finite()
        || ray.limit <= 0.0
        || !sun.is_finite()
        || sun == Vec3::ZERO
        || !light.asymmetry.is_finite()
        || light
            .sun_rgb
            .iter()
            .chain(&light.albedo)
            .any(|v| !v.is_finite() || *v < 0.0)
    {
        return Err(crate::RenderError::Readback(
            "invalid sparse AOV ray/light".into(),
        ));
    }
    if instance.field.brick_count() == 0 {
        return Ok(VolumeAov {
            transmittance: 1.0,
            radiance: [0.0; 3],
        });
    }
    let d = crate::TrackedDevice::observe(&device.device);
    let q = device.tracked_queue();
    let mut side = 1u32;
    while side.pow(3) < instance.field.brick_count() as u32 {
        side += 1;
    }
    if side * 10 > d.limits().max_texture_dimension_3d {
        return Err(crate::RenderError::Readback(
            "sparse atlas exceeds device limit".into(),
        ));
    }
    let quality = VolumeQuality {
        steps: quality.steps.clamp(1, 8192),
        shadow_res: quality.shadow_res.clamp(1, 64),
    };
    let a = atlas(&d, &q, instance.field.clone(), quality.shadow_res);
    let f = &a.field;
    let o = f.origin.to_array();
    let params = Params {
        world_from_clip: Mat4::IDENTITY.to_cols_array_2d(),
        eye: [ray.origin.x, ray.origin.y, ray.origin.z, 1.0],
        origin: [o[0], o[1], o[2], f.voxel_size],
        dims: [f.dims[0], f.dims[1], f.dims[2], a.side],
        bricks: [f.brick_dims[0], f.brick_dims[1], f.brick_dims[2], quality.steps],
        sun_dir: [sun.x, sun.y, sun.z, light.asymmetry.clamp(-0.99, 0.99)],
        sun_rgb: [light.sun_rgb[0], light.sun_rgb[1], light.sun_rgb[2], 0.0],
        ambient: [0.0; 4],
        albedo: [
            light.albedo[0],
            light.albedo[1],
            light.albedo[2],
            quality.shadow_res as f32,
        ],
        viewport: [0.0, 0.0, 1.0, 1.0],
        limits: [
            ray.limit,
            0.0,
            Vec3::from_array(f.dims.map(|d| d as f32)).length() * f.voxel_size * 2.0,
            0.0,
        ],
        validation_ray: [dir.x, dir.y, dir.z, ray.limit],
    };
    let uniform = buffer(
        &d,
        &q,
        "sparse AOV params",
        bytemuck::bytes_of(&params),
        wgpu::BufferUsages::UNIFORM,
    );
    let pipes = pipelines(&d, &q, wgpu::TextureFormat::Rgba16Float);
    let shader = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("sparse AOV"),
        source: wgpu::ShaderSource::Wgsl(include_str!("../../shaders/sparse_volumes.wgsl").into()),
    });
    let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("sparse AOV"),
        layout: Some(&layout(&d, false, true)),
        module: &shader,
        entry_point: Some("validate_ray"),
        compilation_options: Default::default(),
        cache: None,
    });
    let output = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("sparse AOV result"),
        size: 16,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let staging = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("sparse AOV readback"),
        size: 16,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let common = [
        wgpu::BindGroupEntry {
            binding: 0,
            resource: uniform.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 1,
            resource: a.table.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 2,
            resource: wgpu::BindingResource::TextureView(&a.atlas),
        },
    ];
    let shadow = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("sparse AOV shadow"),
        layout: &pipes.shadow.get_bind_group_layout(0),
        entries: &[
            common[0].clone(),
            common[1].clone(),
            common[2].clone(),
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(&a.shadow),
            },
        ],
    });
    // The AOV is sun-only, but the shared integrator always adds `ambient_sample`: bind an
    // explicitly written zero grid, never a texture whose contents the device decides.
    let ambient_tex = &a.ambient[a.ambient_slot];
    q.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: ambient_tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        bytemuck::cast_slice(&a.ambient_voxels),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(8 * 16),
            rows_per_image: Some(8),
        },
        ambient_tex.size(),
    );
    let ambient = &a.ambient_views[a.ambient_slot];
    let group = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("sparse AOV"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            common[0].clone(),
            common[1].clone(),
            common[2].clone(),
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::TextureView(&a.shadow),
            },
            wgpu::BindGroupEntry {
                binding: 6,
                resource: pipes.noise.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 7,
                resource: wgpu::BindingResource::TextureView(ambient),
            },
            wgpu::BindGroupEntry {
                binding: 8,
                resource: output.as_entire_binding(),
            },
        ],
    });
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("sparse volume AOV"),
    });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("sparse AOV shadow"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&pipes.shadow);
        pass.set_bind_group(0, &shadow, &[]);
        let n = quality.shadow_res.div_ceil(4);
        pass.dispatch_workgroups(n, n, n);
    }
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("sparse AOV"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(1, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&output, 0, &staging, 0, 16);
    q.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    staging.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    d.poll(wgpu::PollType::wait_indefinitely())
        .map_err(crate::RenderError::Poll)?;
    rx.recv()
        .map_err(|e| crate::RenderError::Readback(e.to_string()))?
        .map_err(|e| crate::RenderError::Readback(e.to_string()))?;
    let mapped = staging
        .slice(..)
        .get_mapped_range()
        .map_err(|e| crate::RenderError::Readback(e.to_string()))?;
    let values = bytemuck::cast_slice::<u8, f32>(&mapped);
    let result = VolumeAov {
        radiance: [values[0], values[1], values[2]],
        transmittance: values[3],
    };
    drop(mapped);
    staging.unmap();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_volume_empty_quality_change_does_not_request_a_cut() {
        let mut state = VolumeRenderer::default();
        assert!(!state.set(
            &[],
            VolumeQuality {
                steps: 1,
                shadow_res: 1
            }
        ));
        assert!(!state.active());
    }

    #[test]
    fn sparse_volume_window_sync_installs_and_clears_fields() -> Result<(), VolumeError> {
        let field = Arc::new(SparseVolume::from_dense(
            [1; 3],
            Vec3::ZERO,
            1.0,
            &[[1.0, 0.0, 0.0, 0.0]],
        )?);
        let mut frame = crate::ExtractedFrame::default();
        frame.sparse_volumes.push(SparseVolumeInstance {
            field,
            albedo: [0.9; 3],
            asymmetry: 0.2,
        });
        let mut renderer = crate::FrameRenderer::new();
        crate::surface::sync_window_frame(&mut renderer, &frame);
        assert!(renderer.sparse_volumes.active());
        frame.sparse_volumes.clear();
        crate::surface::sync_window_frame(&mut renderer, &frame);
        assert!(!renderer.sparse_volumes.active());
        Ok(())
    }

    #[test]
    fn sparse_volume_record_caches_ambient_double_buffer_and_shadow_dispatch()
    -> Result<(), Box<dyn std::error::Error>> {
        let device = crate::RenderDevice::shared_headless()?;
        let d = crate::TrackedDevice::observe(&device.device);
        let q = device.tracked_queue();
        let format = wgpu::TextureFormat::Rgba16Float;
        let color = d
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("sparse cache test color"),
                size: wgpu::Extent3d {
                    width: 8,
                    height: 8,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
            .create_view(&Default::default());
        let depth = d
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("sparse cache test depth"),
                size: wgpu::Extent3d {
                    width: 8,
                    height: 8,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Depth32Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
            .create_view(&Default::default());

        let field = Arc::new(SparseVolume::from_dense(
            [8; 3],
            Vec3::splat(-0.5),
            0.125,
            &[[0.5, 0.0, 0.0, 0.0]; 512],
        )?);
        let mut renderer = VolumeRenderer::default();
        renderer.set(
            &[SparseVolumeInstance {
                field,
                albedo: [0.9; 3],
                asymmetry: 0.0,
            }],
            VolumeQuality {
                steps: 32,
                shadow_res: 8,
            },
        );

        let sdf = crate::SdfScene::default();
        let mut gi = crate::GiField::new([-2.0; 3], [2.0; 3], [2, 2, 2])?;
        crate::gi::update_irradiance(
            &mut gi,
            &sdf,
            crate::ProbeSun {
                direction: [0.0, -1.0, 0.0],
                color: [1.0; 3],
                illuminance: 2.0,
            },
            8,
            0.0,
        );

        let record_once = |renderer: &mut VolumeRenderer,
                           eye: [f32; 3],
                           sun: DirectionalLightUniform,
                           gi_opt: Option<&crate::gi::GiField>| {
            let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("sparse cache test"),
            });
            renderer.record(
                &d,
                &q,
                &mut encoder,
                View {
                    color: &color,
                    depth: &depth,
                    format,
                    view_proj: Mat4::IDENTITY,
                    eye,
                    viewport: [0.0, 0.0, 8.0, 8.0],
                    pre_exposure: 1.0,
                    far: 20.0,
                    sun,
                    ambient: [0.1; 3],
                    gi: gi_opt,
                },
            );
            q.submit([encoder.finish()]);
        };

        let sun_a = DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 10.0);
        // Frame 1: initial ambient build (slot 0) and shadow dispatch.
        record_once(&mut renderer, [0.0, 0.0, 3.0], sun_a, Some(&gi));
        assert_eq!(renderer.ambient_rebuilds, 1);
        assert_eq!(renderer.shadow_dispatches, 1);
        assert_eq!(renderer.atlases[0].ambient_slot, 0);

        // Frame 2: camera moves only; neither ambient nor shadow rebuilds.
        record_once(&mut renderer, [0.2, 0.1, 3.2], sun_a, Some(&gi));
        assert_eq!(renderer.ambient_rebuilds, 1);
        assert_eq!(renderer.shadow_dispatches, 1);
        assert_eq!(renderer.atlases[0].ambient_slot, 0);

        // Frame 3: GI probe update invalidates ambient and flips to double-buffer slot 1; shadow stays cached.
        crate::gi::update_irradiance(
            &mut gi,
            &sdf,
            crate::ProbeSun {
                direction: [0.0, -1.0, 0.0],
                color: [1.0; 3],
                illuminance: 4.0,
            },
            8,
            0.0,
        );
        record_once(&mut renderer, [0.2, 0.1, 3.2], sun_a, Some(&gi));
        assert_eq!(renderer.ambient_rebuilds, 2);
        assert_eq!(renderer.shadow_dispatches, 1);
        assert_eq!(renderer.atlases[0].ambient_slot, 1);

        // Frame 4: GI intensity change flips back to slot 0; shadow still cached.
        gi.intensity = 2.0;
        record_once(&mut renderer, [0.2, 0.1, 3.2], sun_a, Some(&gi));
        assert_eq!(renderer.ambient_rebuilds, 3);
        assert_eq!(renderer.shadow_dispatches, 1);
        assert_eq!(renderer.atlases[0].ambient_slot, 0);

        // Frame 5: sun direction changes; shadow dispatches once, ambient stays cached.
        let sun_b = DirectionalLightUniform::new([0.5, -0.8, 0.0], [1.0; 3], 10.0);
        record_once(&mut renderer, [0.2, 0.1, 3.2], sun_b, Some(&gi));
        assert_eq!(renderer.ambient_rebuilds, 3);
        assert_eq!(renderer.shadow_dispatches, 2);

        // Frame 6: sun illuminance changes; shadow dispatches once, ambient stays cached.
        let sun_c = DirectionalLightUniform::new([0.5, -0.8, 0.0], [1.0; 3], 25.0);
        record_once(&mut renderer, [0.2, 0.1, 3.2], sun_c, Some(&gi));
        assert_eq!(renderer.ambient_rebuilds, 3);
        assert_eq!(renderer.shadow_dispatches, 3);

        // Frame 7: camera moves again; both caches hit.
        record_once(&mut renderer, [0.4, 0.0, 3.4], sun_c, Some(&gi));
        assert_eq!(renderer.ambient_rebuilds, 3);
        assert_eq!(renderer.shadow_dispatches, 3);
        Ok(())
    }

    /// The AOV is sun-only (no ambient), but its integrator always adds `ambient_sample`: the AOV
    /// must write an explicit zero 8³ grid instead of binding a never-written texture.
    #[test]
    fn sparse_volume_aov_binds_an_explicit_zero_ambient_grid() -> Result<(), Box<dyn std::error::Error>> {
        let device = crate::RenderDevice::shared_headless()?;
        let field = Arc::new(SparseVolume::from_dense(
            [8; 3],
            Vec3::ZERO,
            1.0,
            &[[0.5, 0.0, 0.0, 0.0]; 512],
        )?);
        let instance = SparseVolumeInstance {
            field: field.clone(),
            albedo: [0.9; 3],
            asymmetry: 0.0,
        };
        let ray = VolumeRay {
            origin: Vec3::new(-1.0, 4.0, 4.0),
            direction: Vec3::X,
            limit: 10.0,
        };
        let quality = VolumeQuality {
            steps: 64,
            shadow_res: 8,
        };
        let light = VolumeLighting {
            toward_sun: Vec3::Y,
            sun_rgb: [0.0; 3],
            albedo: [0.9; 3],
            asymmetry: 0.0,
        };
        let before = crate::frame_stats::counters();
        let aov = trace_ray_aov(&device, &instance, ray, quality, light)?;
        let uploaded = crate::frame_stats::counters().since(before).upload_bytes;
        // The Rgba32Float brick atlas (10³ per brick with its apron), the brick index, the AOV
        // params and the 4096-entry blue-noise table; then the 8³ Rgba32Float zero ambient grid.
        let mut side = 1u64;
        while side.pow(3) < field.brick_count() as u64 {
            side += 1;
        }
        let others =
            (side * 10).pow(3) * 16 + field.index.len() as u64 * 4 + size_of::<Params>() as u64 + 4096 * 4;
        assert_eq!(
            uploaded,
            others + 512 * 16,
            "AOV uploads {uploaded} bytes; without the zero ambient grid it would be {others}"
        );
        // No sun, no emission and an explicit zero ambient: nothing scatters toward the eye.
        assert_eq!(aov.radiance, [0.0; 3], "sun-only AOV with no sun must be dark");
        assert!(aov.transmittance > 0.0 && aov.transmittance < 1.0);
        Ok(())
    }
}
