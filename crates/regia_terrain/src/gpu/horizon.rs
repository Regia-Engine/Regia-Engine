// SPDX-License-Identifier: MPL-2.0
//! GPU bake and draw of the far-field horizon strip (ADR-16492).
//!
//! The frame draws the CPU strip, so the picture matches [`crate::shade_texel`].
//! [`horizon::HorizonBakeGpu`] traces the same rays on the device for a compare and for
//! the cost sample. The two paths do not share buffers.

use std::sync::{Arc, Mutex, PoisonError};

use regia_core::glam::Mat4;
use regia_render::{FogSettings, SharedFrameInfo, SharedUpload};

use crate::horizon::{
    HorizonGround, HorizonImpostor, HorizonLight, HorizonProxy, HorizonPublished, HorizonScene,
    HorizonSettings, HorizonStrip, HorizonTexel, dispatch_groups,
};

/// Bytes in [`HorizonUniform`]. The draw and bake shaders use this layout.
pub const HORIZON_UNIFORM_BYTES: usize = 304;

/// Proxies one GPU bake reads. Extra proxies are refused, not dropped.
pub const BAKE_MAX_PROXIES: u32 = 64;

/// Impostor cards one GPU bake reads.
pub const BAKE_MAX_CARDS: u32 = 256;

/// Grid samples along one side of a GPU bake. The CPU march has the same step cap.
pub const BAKE_MAX_GRID: u32 = 256;

/// `HorizonUniform` in `horizon_draw.wgsl` and `horizon_bake.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct HorizonUniform {
    /// Bake center (xyz) and radius (w), meters.
    pub center_radius: [f32; 4],
    /// Elevation min, span, unused, and the plane height.
    pub elev: [f32; 4],
    /// Ground albedo (xyz). `w < 0.5` is a plane; otherwise a grid.
    pub ground: [f32; 4],
    /// Grid origin x, origin z, spacing, unused.
    pub grid: [f32; 4],
    /// Columns, rows, first ray, ray count.
    pub counts: [u32; 4],
    /// Proxy count, card count, grid width, grid depth.
    pub counts2: [u32; 4],
    /// Light travel direction.
    pub sun_dir: [f32; 4],
    /// Linear sun colour.
    pub sun_color: [f32; 4],
    /// Sky hemisphere radiance.
    pub sky: [f32; 4],
    /// Ground hemisphere radiance.
    pub ground_ambient: [f32; 4],
    /// Flat fog colour.
    pub fog_color: [f32; 4],
    /// Density, height falloff, base height, enabled (1 or 0).
    pub fog_params: [f32; 4],
    /// Linear flag, start, end, unused.
    pub fog_linear: [f32; 4],
    /// Camera eye, world meters.
    pub eye: [f32; 4],
    /// Target width, height, unused, seam band.
    pub target: [f32; 4],
    /// Inverse view-projection, column-major.
    pub inv: [[f32; 4]; 4],
}

const _: () = assert!(std::mem::size_of::<HorizonUniform>() == HORIZON_UNIFORM_BYTES);

/// What one cost run measured. `None` when the device has no timestamp queries.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HorizonCostSample {
    /// Full-strip compute bake, milliseconds.
    pub bake_ms: Option<f64>,
    /// Fullscreen draw into the sample target, milliseconds.
    pub draw_ms: Option<f64>,
}

/// Draw resources. The host attaches a [`HorizonPublished`] share.
pub struct HorizonGpu {
    device: wgpu::Device,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    module: wgpu::ShaderModule,
    pipeline: Option<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
    uniform: wgpu::Buffer,
    albedo: wgpu::Buffer,
    normal: wgpu::Buffer,
    height: wgpu::Buffer,
    bind: wgpu::BindGroup,
    share: Option<Arc<Mutex<HorizonPublished>>>,
    uploaded_generation: u64,
    visible: bool,
}

impl HorizonGpu {
    /// Layouts, the draw shader and one-texel buffers. The pipeline waits for a colour format.
    #[must_use]
    pub fn new(device: &wgpu::Device) -> Self {
        let tracked = &regia_render::TrackedDevice::observe(device);
        let layout = draw_layout(tracked);
        let module = tracked.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("horizon_draw.wgsl"),
            source: regia_render::wgsl_source(include_str!("horizon_draw.wgsl")),
        });
        let pipeline_layout = tracked.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("horizon draw"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let uniform = buffer(
            tracked,
            "horizon uniform",
            HORIZON_UNIFORM_BYTES as u64,
            wgpu::BufferUsages::UNIFORM,
        );
        let albedo = buffer(tracked, "horizon albedo", 16, wgpu::BufferUsages::STORAGE);
        let normal = buffer(tracked, "horizon normal", 16, wgpu::BufferUsages::STORAGE);
        let height = buffer(tracked, "horizon height", 16, wgpu::BufferUsages::STORAGE);
        let bind = draw_bind(tracked, &layout, &uniform, &albedo, &normal, &height);
        Self {
            device: device.clone(),
            layout,
            pipeline_layout,
            module,
            pipeline: None,
            uniform,
            albedo,
            normal,
            height,
            bind,
            share: None,
            uploaded_generation: 0,
            visible: false,
        }
    }

    /// A second draw for a screenshot worker. New buffers, the same published strip.
    #[must_use]
    pub fn cloned_for(&self, device: &wgpu::Device) -> Self {
        let mut gpu = Self::new(device);
        if let Some(share) = &self.share {
            gpu.attach(Arc::clone(share));
        }
        gpu
    }

    /// The strip this draw samples. Replaces any earlier share.
    pub fn attach(&mut self, share: Arc<Mutex<HorizonPublished>>) {
        self.share = Some(share);
        self.uploaded_generation = u64::MAX;
        self.visible = false;
    }

    /// Uploads the uniform, and the strip when its generation changed.
    pub fn prepare(&mut self, info: &SharedFrameInfo, upload: &mut SharedUpload<'_>) {
        let _span = tracing::info_span!("horizon_prepare").entered();
        self.visible = false;
        let Some(share) = &self.share else {
            return;
        };
        let published = share.lock().unwrap_or_else(PoisonError::into_inner);
        if !published.enabled {
            return;
        }
        let Some(strip) = published.strip.as_ref() else {
            return;
        };
        if strip.columns == 0 || strip.rows == 0 || strip.texels.is_empty() {
            return;
        }
        let inv = Mat4::from_cols_array_2d(&info.view_proj).inverse();
        if !inv.to_cols_array().iter().all(|v| v.is_finite()) {
            return;
        }
        let light = frame_light(&published.light, info);
        let uniform = pack_draw_uniform(strip, &light, published.elev_min, published.elev_max, info, inv);
        let generation = published.generation;
        let refresh = generation != self.uploaded_generation;
        let packed = refresh.then(|| pack_strip(strip));
        drop(published);
        upload.write(&self.uniform, 0, bytemuck::bytes_of(&uniform));
        if let Some((albedo, normal, height)) = packed {
            self.ensure_strip(albedo.len(), normal.len(), height.len());
            upload.write(&self.albedo, 0, &albedo);
            upload.write(&self.normal, 0, &normal);
            upload.write(&self.height, 0, &height);
            self.uploaded_generation = generation;
        }
        self.ensure_pipeline(info.color_format);
        self.visible = self.pipeline.is_some();
    }

    /// Draws the strip when [`Self::prepare`] left it visible.
    pub fn draw<'a>(&'a self, pass: &mut wgpu::RenderPass<'a>) {
        if !self.visible {
            return;
        }
        let Some((_, pipeline)) = &self.pipeline else {
            return;
        };
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &self.bind, &[]);
        pass.draw(0..3, 0..1);
    }

    fn ensure_strip(&mut self, albedo: usize, normal: usize, height: usize) {
        let tracked = &regia_render::TrackedDevice::observe(&self.device);
        let grow = |buf: &mut wgpu::Buffer, need: usize, label: &str| {
            if buf.size() < need as u64 {
                *buf = buffer(tracked, label, need as u64, wgpu::BufferUsages::STORAGE);
                true
            } else {
                false
            }
        };
        let mut grew = false;
        if grow(&mut self.albedo, albedo, "horizon albedo") {
            grew = true;
        }
        if grow(&mut self.normal, normal, "horizon normal") {
            grew = true;
        }
        if grow(&mut self.height, height, "horizon height") {
            grew = true;
        }
        if grew {
            self.bind = draw_bind(
                tracked,
                &self.layout,
                &self.uniform,
                &self.albedo,
                &self.normal,
                &self.height,
            );
        }
    }

    fn ensure_pipeline(&mut self, format: wgpu::TextureFormat) {
        if self.pipeline.as_ref().is_some_and(|(have, _)| *have == format) {
            return;
        }
        let tracked = &regia_render::TrackedDevice::observe(&self.device);
        let pipeline = tracked.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("horizon draw"),
            layout: Some(&self.pipeline_layout),
            vertex: wgpu::VertexState {
                module: &self.module,
                entry_point: Some("vs_horizon"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &self.module,
                entry_point: Some("fs_horizon"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: Default::default(),
            multiview_mask: None,
            cache: regia_render::pipeline_cache::cache_for(tracked).as_deref(),
        });
        self.pipeline = Some((format, pipeline));
    }
}

/// One GPU bake. Separate from [`HorizonGpu`], so a compare does not write the frame's buffers.
pub struct HorizonBakeGpu {
    device: wgpu::Device,
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
}

impl HorizonBakeGpu {
    /// Compiles `horizon_bake.wgsl`.
    #[must_use]
    pub fn new(device: &wgpu::Device) -> Self {
        let tracked = &regia_render::TrackedDevice::observe(device);
        let layout = bake_layout(tracked);
        let module = tracked.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("horizon_bake.wgsl"),
            source: regia_render::wgsl_source(include_str!("horizon_bake.wgsl")),
        });
        let pipeline_layout = tracked.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("horizon bake"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = tracked.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("horizon bake"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some("cs_bake"),
            compilation_options: Default::default(),
            cache: regia_render::pipeline_cache::cache_for(tracked).as_deref(),
        });
        Self {
            device: device.clone(),
            layout,
            pipeline,
        }
    }

    /// Traces `ray_count` rays from `ray_begin` and reads the whole strip back.
    ///
    /// `sentinel`, when set, is written into every texel before the dispatch, so a
    /// partial bake leaves the untraced texels at that value. A real miss is coverage 0,
    /// which is why the sentinel coverage must not be 0 or 1.
    ///
    /// # Errors
    ///
    /// The scene is over the GPU caps, or the device readback fails.
    pub fn bake_readback(
        &self,
        device: &regia_render::RenderDevice,
        request: &HorizonBakeRequest<'_>,
    ) -> Result<Vec<HorizonTexel>, String> {
        let packed = pack_bake(request)?;
        let tracked = &regia_render::TrackedDevice::observe(&self.device);
        let usage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC;
        let uniform = buffer(
            tracked,
            "horizon bake uniform",
            HORIZON_UNIFORM_BYTES as u64,
            wgpu::BufferUsages::UNIFORM,
        );
        let grid = buffer(tracked, "horizon bake grid", packed.grid.len() as u64, usage);
        let proxies = buffer(
            tracked,
            "horizon bake proxies",
            packed.proxies.len() as u64,
            usage,
        );
        let cards = buffer(tracked, "horizon bake cards", packed.cards.len() as u64, usage);
        let albedo = buffer(tracked, "horizon bake albedo", packed.albedo_bytes, usage);
        let normal = buffer(tracked, "horizon bake normal", packed.albedo_bytes, usage);
        let height = buffer(tracked, "horizon bake height", packed.height_bytes, usage);
        let bind = bake_bind(
            tracked,
            &self.layout,
            &BakeViews {
                uniform: &uniform,
                grid: &grid,
                proxies: &proxies,
                cards: &cards,
                albedo: &albedo,
                normal: &normal,
                height: &height,
            },
        );
        device
            .queue
            .write_buffer(&uniform, 0, bytemuck::bytes_of(&packed.uniform));
        device.queue.write_buffer(&grid, 0, &packed.grid);
        device.queue.write_buffer(&proxies, 0, &packed.proxies);
        device.queue.write_buffer(&cards, 0, &packed.cards);
        if let Some(fill) = &packed.sentinel {
            device.queue.write_buffer(&albedo, 0, &fill.albedo);
            device.queue.write_buffer(&normal, 0, &fill.normal);
            device.queue.write_buffer(&height, 0, &fill.height);
        }
        let read = buffer(
            tracked,
            "horizon bake read",
            packed.read_bytes,
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("horizon bake"),
            });
        if packed.uniform.counts[3] > 0 {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("horizon bake"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.dispatch_workgroups(dispatch_groups(packed.uniform.counts[3]), 1, 1);
        }
        drop_then_copy(
            &mut encoder,
            &[
                (&albedo, 0, packed.albedo_bytes),
                (&normal, packed.albedo_bytes, packed.albedo_bytes),
                (&height, packed.albedo_bytes * 2, packed.height_bytes),
            ],
            &read,
        );
        device.queue.submit([encoder.finish()]);
        let bytes = map_read(device, &read)?;
        unpack_texels(&bytes, packed.texels, packed.albedo_bytes)
    }
}

/// Arguments of [`HorizonBakeGpu::bake_readback`].
pub struct HorizonBakeRequest<'a> {
    /// Ground, proxies and cards.
    pub scene: &'a HorizonScene,
    /// Strip size, radius and elevation. Counts are sanitized.
    pub settings: &'a HorizonSettings,
    /// Bake center, meters.
    pub center: [f32; 3],
    /// First texel index this dispatch writes.
    pub ray_begin: u32,
    /// Texels this dispatch traces. Zero reads the buffer as it was filled.
    pub ray_count: u32,
    /// Value written before the dispatch. `None` leaves the buffers untouched.
    pub sentinel: Option<HorizonTexel>,
}

struct PackedBake {
    uniform: HorizonUniform,
    grid: Vec<u8>,
    proxies: Vec<u8>,
    cards: Vec<u8>,
    albedo_bytes: u64,
    height_bytes: u64,
    read_bytes: u64,
    texels: usize,
    sentinel: Option<SentinelFill>,
}

struct SentinelFill {
    albedo: Vec<u8>,
    normal: Vec<u8>,
    height: Vec<u8>,
}

/// Times `runs` full bakes and draws. Pipelines are created once.
///
/// The bake is the default 256 by 64 strip. The draw is a fullscreen triangle into a
/// 1280 by 720 target, sampling that strip. Milliseconds stay `None` when the device
/// cannot write timestamps inside a pass.
///
/// # Errors
///
/// The device rejects a buffer, a pass, or the timestamp readback.
pub fn sample_cost(device: &regia_render::RenderDevice, runs: u32) -> Result<Vec<HorizonCostSample>, String> {
    let runs = runs.clamp(1, 8);
    let stamps = device
        .device
        .features()
        .contains(wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES);
    let bake = HorizonBakeGpu::new(&device.device);
    let mut draw = HorizonGpu::new(&device.device);
    let settings = HorizonSettings::default();
    let scene = HorizonScene::default();
    let center = [0.0, 8.0, 0.0];
    let strip = cost_strip(&scene, &settings, center);
    draw.upload_strip(&device.queue, &strip, &HorizonLight::default());
    let request = HorizonBakeRequest {
        scene: &scene,
        settings: &settings,
        center,
        ray_begin: 0,
        ray_count: settings.texel_count(),
        sentinel: None,
    };
    let mut out = Vec::with_capacity(runs as usize);
    for _ in 0..runs {
        out.push(one_cost(device, &bake, &draw, &request, stamps)?);
    }
    Ok(out)
}

fn one_cost(
    device: &regia_render::RenderDevice,
    bake: &HorizonBakeGpu,
    draw: &HorizonGpu,
    request: &HorizonBakeRequest<'_>,
    stamps: bool,
) -> Result<HorizonCostSample, String> {
    let bake_ms = time_bake(device, bake, request, stamps)?;
    let draw_ms = time_draw(device, draw, stamps)?;
    Ok(HorizonCostSample { bake_ms, draw_ms })
}

fn cost_strip(scene: &HorizonScene, settings: &HorizonSettings, center: [f32; 3]) -> HorizonStrip {
    let count = settings.texel_count();
    let mut texels = Vec::with_capacity(count as usize);
    for index in 0..count {
        texels.push(crate::trace_index(scene, settings, center, index));
    }
    HorizonStrip {
        columns: settings.columns,
        rows: settings.rows,
        center,
        texels,
    }
}

impl HorizonGpu {
    fn upload_strip(&mut self, queue: &wgpu::Queue, strip: &HorizonStrip, light: &HorizonLight) {
        let (albedo, normal, height) = pack_strip(strip);
        self.ensure_strip(albedo.len(), normal.len(), height.len());
        let uniform = cost_uniform(strip, light);
        queue.write_buffer(&self.uniform, 0, bytemuck::bytes_of(&uniform));
        queue.write_buffer(&self.albedo, 0, &albedo);
        queue.write_buffer(&self.normal, 0, &normal);
        queue.write_buffer(&self.height, 0, &height);
        self.ensure_pipeline(wgpu::TextureFormat::Rgba16Float);
        self.visible = self.pipeline.is_some();
    }
}

fn buffer(device: &wgpu::Device, label: &str, size: u64, usage: wgpu::BufferUsages) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: size.max(16),
        usage: usage | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn layout_entry(
    binding: u32,
    stages: wgpu::ShaderStages,
    ty: wgpu::BufferBindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: stages,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn draw_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    let fs = wgpu::ShaderStages::FRAGMENT | wgpu::ShaderStages::VERTEX;
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("horizon draw layout"),
        entries: &[
            layout_entry(0, fs, wgpu::BufferBindingType::Uniform),
            layout_entry(1, fs, wgpu::BufferBindingType::Storage { read_only: true }),
            layout_entry(2, fs, wgpu::BufferBindingType::Storage { read_only: true }),
            layout_entry(3, fs, wgpu::BufferBindingType::Storage { read_only: true }),
        ],
    })
}

fn draw_bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    uniform: &wgpu::Buffer,
    albedo: &wgpu::Buffer,
    normal: &wgpu::Buffer,
    height: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("horizon draw"),
        layout,
        entries: &[
            bind_entry(0, uniform),
            bind_entry(1, albedo),
            bind_entry(2, normal),
            bind_entry(3, height),
        ],
    })
}

fn bind_entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn bake_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    let cs = wgpu::ShaderStages::COMPUTE;
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("horizon bake layout"),
        entries: &[
            layout_entry(0, cs, wgpu::BufferBindingType::Uniform),
            layout_entry(1, cs, wgpu::BufferBindingType::Storage { read_only: true }),
            layout_entry(2, cs, wgpu::BufferBindingType::Storage { read_only: true }),
            layout_entry(3, cs, wgpu::BufferBindingType::Storage { read_only: true }),
            layout_entry(4, cs, wgpu::BufferBindingType::Storage { read_only: false }),
            layout_entry(5, cs, wgpu::BufferBindingType::Storage { read_only: false }),
            layout_entry(6, cs, wgpu::BufferBindingType::Storage { read_only: false }),
        ],
    })
}

struct BakeViews<'a> {
    uniform: &'a wgpu::Buffer,
    grid: &'a wgpu::Buffer,
    proxies: &'a wgpu::Buffer,
    cards: &'a wgpu::Buffer,
    albedo: &'a wgpu::Buffer,
    normal: &'a wgpu::Buffer,
    height: &'a wgpu::Buffer,
}

fn bake_bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    views: &BakeViews<'_>,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("horizon bake"),
        layout,
        entries: &[
            bind_entry(0, views.uniform),
            bind_entry(1, views.grid),
            bind_entry(2, views.proxies),
            bind_entry(3, views.cards),
            bind_entry(4, views.albedo),
            bind_entry(5, views.normal),
            bind_entry(6, views.height),
        ],
    })
}

fn frame_light(published: &HorizonLight, info: &SharedFrameInfo) -> HorizonLight {
    let (sky, ground) = info
        .sky_ambient
        .map_or((published.sky, published.ground), |pair| (pair[0], pair[1]));
    HorizonLight {
        sun_dir: info.sun_dir,
        sun_color: info.sun_color,
        sky,
        ground,
        fog: info.fog,
        radius_m: published.radius_m,
        seam_band_m: published.seam_band_m,
    }
}

fn pack_draw_uniform(
    strip: &HorizonStrip,
    light: &HorizonLight,
    elev_min: f32,
    elev_max: f32,
    info: &SharedFrameInfo,
    inv: Mat4,
) -> HorizonUniform {
    pack_uniform(
        strip,
        light,
        elev_min,
        elev_max,
        info.eye,
        [info.width as f32, info.height as f32],
        inv,
    )
}

fn cost_uniform(strip: &HorizonStrip, light: &HorizonLight) -> HorizonUniform {
    let eye = regia_core::glam::Vec3::from_array(strip.center);
    let view = regia_core::glam::camera::rh::view::look_at_mat4(
        eye,
        eye + regia_core::glam::Vec3::new(0.0, -0.05, 1.0),
        regia_core::glam::Vec3::Y,
    );
    let proj = regia_core::glam::camera::rh::proj::directx::perspective(
        60.0_f32.to_radians(),
        1280.0 / 720.0,
        0.1,
        20_000.0,
    );
    let vp = proj * view;
    pack_uniform(
        strip,
        light,
        crate::horizon::DEFAULT_ELEV_MIN,
        crate::horizon::DEFAULT_ELEV_MAX,
        strip.center,
        [1280.0, 720.0],
        vp.inverse(),
    )
}

fn pack_uniform(
    strip: &HorizonStrip,
    light: &HorizonLight,
    elev_min: f32,
    elev_max: f32,
    eye: [f32; 3],
    target: [f32; 2],
    inv: Mat4,
) -> HorizonUniform {
    let (fog_params, fog_linear) = fog_words(&light.fog);
    HorizonUniform {
        center_radius: [strip.center[0], strip.center[1], strip.center[2], light.radius_m],
        elev: [elev_min, elev_max - elev_min, 0.0, 0.0],
        ground: [0.0; 4],
        grid: [0.0; 4],
        counts: [strip.columns, strip.rows, 0, 0],
        counts2: [0; 4],
        sun_dir: safe_sun(light.sun_dir),
        sun_color: [light.sun_color[0], light.sun_color[1], light.sun_color[2], 0.0],
        sky: [light.sky[0], light.sky[1], light.sky[2], 0.0],
        ground_ambient: [light.ground[0], light.ground[1], light.ground[2], 0.0],
        fog_color: [light.fog.color[0], light.fog.color[1], light.fog.color[2], 0.0],
        fog_params,
        fog_linear,
        eye: [eye[0], eye[1], eye[2], 1.0],
        target: [target[0], target[1], 0.0, light.seam_band_m],
        inv: inv.to_cols_array_2d(),
    }
}

fn fog_words(fog: &FogSettings) -> ([f32; 4], [f32; 4]) {
    let enabled = if fog.enabled { 1.0 } else { 0.0 };
    let params = [fog.density, fog.height_falloff, fog.base_height, enabled];
    let linear = match fog.mode.linear_band() {
        Some((start, end)) => [1.0, start, end, 0.0],
        None => [0.0, 0.0, 1.0, 0.0],
    };
    (params, linear)
}

fn safe_sun(dir: [f32; 3]) -> [f32; 4] {
    let len2 = dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2];
    if len2 <= 1.0e-16 {
        [0.0, -1.0, 0.0, 0.0]
    } else {
        [dir[0], dir[1], dir[2], 0.0]
    }
}

fn pack_strip(strip: &HorizonStrip) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let count = strip.texels.len().max(1);
    let mut albedo = vec![0u8; count * 16];
    let mut normal = vec![0u8; count * 16];
    let mut height = vec![0u8; (count * 4).max(16)];
    for (index, texel) in strip.texels.iter().enumerate() {
        write_f32x4(
            &mut albedo[index * 16..index * 16 + 16],
            [texel.albedo[0], texel.albedo[1], texel.albedo[2], texel.coverage],
        );
        write_f32x4(
            &mut normal[index * 16..index * 16 + 16],
            [texel.normal[0], texel.normal[1], texel.normal[2], texel.depth],
        );
        height[index * 4..index * 4 + 4].copy_from_slice(&texel.height.to_le_bytes());
    }
    (albedo, normal, height)
}

fn write_f32x4(dst: &mut [u8], value: [f32; 4]) {
    dst.copy_from_slice(bytemuck::bytes_of(&value));
}

fn pack_bake(request: &HorizonBakeRequest<'_>) -> Result<PackedBake, String> {
    let settings = request.settings.sanitized();
    if request.scene.proxies.len() > BAKE_MAX_PROXIES as usize {
        return Err(format!("horizon bake accepts at most {BAKE_MAX_PROXIES} proxies"));
    }
    if request.scene.impostors.len() > BAKE_MAX_CARDS as usize {
        return Err(format!("horizon bake accepts at most {BAKE_MAX_CARDS} cards"));
    }
    let ground = pack_ground(&request.scene.ground)?;
    let texels = settings.texel_count() as usize;
    let albedo_bytes = (texels * 16).max(16) as u64;
    let height_bytes = (texels * 4).max(16) as u64;
    let (fog_params, fog_linear) = fog_words(&FogSettings::default());
    let uniform = HorizonUniform {
        center_radius: [
            request.center[0],
            request.center[1],
            request.center[2],
            settings.radius_m,
        ],
        elev: [
            settings.elev_min,
            settings.elev_max - settings.elev_min,
            0.0,
            ground.height,
        ],
        ground: [ground.albedo[0], ground.albedo[1], ground.albedo[2], ground.mode],
        grid: [
            ground.origin[0],
            ground.origin[1],
            ground.spacing.max(1.0e-4),
            0.0,
        ],
        counts: [
            settings.columns,
            settings.rows,
            request.ray_begin,
            request.ray_count,
        ],
        counts2: [
            u32::try_from(request.scene.proxies.len()).unwrap_or(0),
            u32::try_from(request.scene.impostors.len()).unwrap_or(0),
            ground.width,
            ground.depth,
        ],
        sun_dir: [0.0, -1.0, 0.0, 0.0],
        sun_color: [0.0; 4],
        sky: [0.0; 4],
        ground_ambient: [0.0; 4],
        fog_color: [0.0; 4],
        fog_params,
        fog_linear,
        eye: [request.center[0], request.center[1], request.center[2], 1.0],
        target: [0.0, 0.0, 0.0, settings.seam_band_m],
        inv: Mat4::IDENTITY.to_cols_array_2d(),
    };
    Ok(PackedBake {
        uniform,
        grid: ground.samples,
        proxies: pack_proxies(&request.scene.proxies),
        cards: pack_cards(&request.scene.impostors),
        albedo_bytes,
        height_bytes,
        read_bytes: albedo_bytes * 2 + height_bytes,
        texels,
        sentinel: request
            .sentinel
            .map(|texel| fill_sentinel(texel, texels, albedo_bytes, height_bytes)),
    })
}

struct GroundWords {
    mode: f32,
    height: f32,
    albedo: [f32; 3],
    samples: Vec<u8>,
    width: u32,
    depth: u32,
    origin: [f32; 2],
    spacing: f32,
}

fn pack_ground(ground: &HorizonGround) -> Result<GroundWords, String> {
    match ground {
        HorizonGround::Plane { height, albedo } => Ok(GroundWords {
            mode: 0.0,
            height: *height,
            albedo: *albedo,
            samples: vec![0u8; 16],
            width: 0,
            depth: 0,
            origin: [0.0; 2],
            spacing: 1.0,
        }),
        HorizonGround::Grid {
            origin,
            spacing,
            width,
            depth,
            samples,
            albedo,
        } => {
            if *width < 2 || *depth < 2 || *width > BAKE_MAX_GRID || *depth > BAKE_MAX_GRID || *spacing <= 0.0
            {
                return Err(format!(
                    "horizon bake grid is 2..={BAKE_MAX_GRID} on each side with a positive spacing"
                ));
            }
            if samples.len() != (*width as usize).saturating_mul(*depth as usize) {
                return Err("horizon grid sample count does not match width * depth".into());
            }
            let mut bytes = Vec::with_capacity(samples.len() * 4);
            for sample in samples {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
            if bytes.len() < 16 {
                bytes.resize(16, 0);
            }
            Ok(GroundWords {
                mode: 1.0,
                height: 0.0,
                albedo: *albedo,
                samples: bytes,
                width: *width,
                depth: *depth,
                origin: *origin,
                spacing: *spacing,
            })
        }
    }
}

fn pack_proxies(proxies: &[HorizonProxy]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(proxies.len().max(1) * 32);
    for proxy in proxies {
        write_vec4(
            &mut bytes,
            [proxy.center[0], proxy.center[1], proxy.center[2], proxy.radius],
        );
        write_vec4(
            &mut bytes,
            [proxy.albedo[0], proxy.albedo[1], proxy.albedo[2], 0.0],
        );
    }
    if bytes.len() < 32 {
        bytes.resize(32, 0);
    }
    bytes
}

fn pack_cards(cards: &[HorizonImpostor]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(cards.len().max(1) * 32);
    for card in cards {
        write_vec4(
            &mut bytes,
            [card.position[0], card.position[1], card.position[2], card.half_w],
        );
        write_vec4(
            &mut bytes,
            [card.half_h, card.albedo[0], card.albedo[1], card.albedo[2]],
        );
    }
    if bytes.len() < 32 {
        bytes.resize(32, 0);
    }
    bytes
}

fn write_vec4(dst: &mut Vec<u8>, value: [f32; 4]) {
    dst.extend_from_slice(bytemuck::bytes_of(&value));
}

fn fill_sentinel(texel: HorizonTexel, texels: usize, albedo_bytes: u64, height_bytes: u64) -> SentinelFill {
    let mut albedo = vec![0u8; albedo_bytes as usize];
    let mut normal = vec![0u8; albedo_bytes as usize];
    let mut height = vec![0u8; height_bytes as usize];
    for index in 0..texels {
        write_f32x4(
            &mut albedo[index * 16..index * 16 + 16],
            [texel.albedo[0], texel.albedo[1], texel.albedo[2], texel.coverage],
        );
        write_f32x4(
            &mut normal[index * 16..index * 16 + 16],
            [texel.normal[0], texel.normal[1], texel.normal[2], texel.depth],
        );
        height[index * 4..index * 4 + 4].copy_from_slice(&texel.height.to_le_bytes());
    }
    SentinelFill {
        albedo,
        normal,
        height,
    }
}

fn drop_then_copy(
    encoder: &mut wgpu::CommandEncoder,
    copies: &[(&wgpu::Buffer, u64, u64)],
    dst: &wgpu::Buffer,
) {
    for (src, offset, size) in copies {
        encoder.copy_buffer_to_buffer(src, 0, dst, *offset, *size);
    }
}

fn map_read(device: &regia_render::RenderDevice, buffer: &wgpu::Buffer) -> Result<Vec<u8>, String> {
    let slice = buffer.slice(..);
    let (sender, receiver) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = sender.send(result);
    });
    device
        .device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|err| err.to_string())?;
    receiver
        .recv()
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())?;
    let bytes = slice.get_mapped_range().map_err(|err| err.to_string())?.to_vec();
    buffer.unmap();
    Ok(bytes)
}

fn unpack_texels(bytes: &[u8], texels: usize, albedo_bytes: u64) -> Result<Vec<HorizonTexel>, String> {
    let normal_at = albedo_bytes as usize;
    let height_at = albedo_bytes as usize * 2;
    let mut out = Vec::with_capacity(texels);
    for index in 0..texels {
        let albedo = read_f32x4(bytes, index * 16)?;
        let normal = read_f32x4(bytes, normal_at + index * 16)?;
        let height = read_f32(bytes, height_at + index * 4)?;
        out.push(HorizonTexel {
            albedo: [albedo[0], albedo[1], albedo[2]],
            normal: [normal[0], normal[1], normal[2]],
            depth: normal[3],
            height,
            coverage: albedo[3],
        });
    }
    Ok(out)
}

fn read_f32x4(bytes: &[u8], offset: usize) -> Result<[f32; 4], String> {
    let end = offset + 16;
    let slice = bytes.get(offset..end).ok_or("horizon readback is short")?;
    let (chunks, _) = slice.as_chunks::<4>();
    let mut out = [0.0; 4];
    for (slot, chunk) in out.iter_mut().zip(chunks) {
        *slot = f32::from_le_bytes(*chunk);
    }
    Ok(out)
}

fn read_f32(bytes: &[u8], offset: usize) -> Result<f32, String> {
    let slice = bytes.get(offset..offset + 4).ok_or("horizon readback is short")?;
    let mut word = [0u8; 4];
    word.copy_from_slice(slice);
    Ok(f32::from_le_bytes(word))
}

fn time_bake(
    device: &regia_render::RenderDevice,
    bake: &HorizonBakeGpu,
    request: &HorizonBakeRequest<'_>,
    stamps: bool,
) -> Result<Option<f64>, String> {
    let packed = pack_bake(request)?;
    let tracked = &regia_render::TrackedDevice::observe(&device.device);
    let usage = wgpu::BufferUsages::STORAGE;
    let uniform = buffer(
        tracked,
        "horizon cost uniform",
        HORIZON_UNIFORM_BYTES as u64,
        wgpu::BufferUsages::UNIFORM,
    );
    let grid = buffer(tracked, "horizon cost grid", packed.grid.len() as u64, usage);
    let proxies = buffer(
        tracked,
        "horizon cost proxies",
        packed.proxies.len() as u64,
        usage,
    );
    let cards = buffer(tracked, "horizon cost cards", packed.cards.len() as u64, usage);
    let albedo = buffer(tracked, "horizon cost albedo", packed.albedo_bytes, usage);
    let normal = buffer(tracked, "horizon cost normal", packed.albedo_bytes, usage);
    let height = buffer(tracked, "horizon cost height", packed.height_bytes, usage);
    let bind = bake_bind(
        tracked,
        &bake.layout,
        &BakeViews {
            uniform: &uniform,
            grid: &grid,
            proxies: &proxies,
            cards: &cards,
            albedo: &albedo,
            normal: &normal,
            height: &height,
        },
    );
    device
        .queue
        .write_buffer(&uniform, 0, bytemuck::bytes_of(&packed.uniform));
    device.queue.write_buffer(&grid, 0, &packed.grid);
    device.queue.write_buffer(&proxies, 0, &packed.proxies);
    device.queue.write_buffer(&cards, 0, &packed.cards);
    let query = stamps.then(|| {
        device.device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("horizon bake cost"),
            ty: wgpu::QueryType::Timestamp,
            count: 2,
        })
    });
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("horizon cost bake"),
        });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("horizon cost bake"),
            timestamp_writes: query.as_ref().map(|query| wgpu::ComputePassTimestampWrites {
                query_set: query,
                beginning_of_pass_write_index: Some(0),
                end_of_pass_write_index: Some(1),
            }),
        });
        pass.set_pipeline(&bake.pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.dispatch_workgroups(dispatch_groups(packed.uniform.counts[3].max(1)), 1, 1);
    }
    if let Some(query) = &query {
        let resolve = buffer(
            &device.device,
            "horizon bake resolve",
            16,
            wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
        );
        let read = buffer(
            &device.device,
            "horizon bake read",
            16,
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        encoder.resolve_query_set(query, 0..2, &resolve, 0);
        encoder.copy_buffer_to_buffer(&resolve, 0, &read, 0, 16);
        device.queue.submit([encoder.finish()]);
        return Ok(Some(ticks_ms(device, &read)?));
    }
    device.queue.submit([encoder.finish()]);
    device
        .device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|err| err.to_string())?;
    Ok(None)
}

fn time_draw(
    device: &regia_render::RenderDevice,
    draw: &HorizonGpu,
    stamps: bool,
) -> Result<Option<f64>, String> {
    let color = device.device.create_texture(&cost_target(
        "horizon cost color",
        wgpu::TextureFormat::Rgba16Float,
    ));
    let depth = device.device.create_texture(&cost_target(
        "horizon cost depth",
        wgpu::TextureFormat::Depth32Float,
    ));
    let color_view = color.create_view(&Default::default());
    let depth_view = depth.create_view(&Default::default());
    let query = stamps.then(|| {
        device.device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("horizon draw cost"),
            ty: wgpu::QueryType::Timestamp,
            count: 2,
        })
    });
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("horizon cost draw"),
        });
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("horizon cost draw"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &color_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Discard,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: query.as_ref().map(|query| wgpu::RenderPassTimestampWrites {
                query_set: query,
                beginning_of_pass_write_index: Some(0),
                end_of_pass_write_index: Some(1),
            }),
            occlusion_query_set: None,
            multiview_mask: None,
        });
        draw.draw(&mut pass);
    }
    if let Some(query) = &query {
        let resolve = buffer(
            &device.device,
            "horizon draw resolve",
            16,
            wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
        );
        let read = buffer(
            &device.device,
            "horizon draw read",
            16,
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        encoder.resolve_query_set(query, 0..2, &resolve, 0);
        encoder.copy_buffer_to_buffer(&resolve, 0, &read, 0, 16);
        device.queue.submit([encoder.finish()]);
        return Ok(Some(ticks_ms(device, &read)?));
    }
    device.queue.submit([encoder.finish()]);
    device
        .device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|err| err.to_string())?;
    Ok(None)
}

fn cost_target(label: &str, format: wgpu::TextureFormat) -> wgpu::TextureDescriptor<'_> {
    wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: 1280,
            height: 720,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    }
}

fn ticks_ms(device: &regia_render::RenderDevice, read: &wgpu::Buffer) -> Result<f64, String> {
    let bytes = map_read(device, read)?;
    let begin = read_u64(&bytes, 0)?;
    let end = read_u64(&bytes, 8)?;
    let period = f64::from(device.queue.get_timestamp_period());
    Ok(end.saturating_sub(begin) as f64 * period / 1.0e6)
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, String> {
    let slice = bytes
        .get(offset..offset + 8)
        .ok_or("horizon timestamp read is short")?;
    let mut word = [0u8; 8];
    word.copy_from_slice(slice);
    Ok(u64::from_le_bytes(word))
}
