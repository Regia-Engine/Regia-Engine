// SPDX-License-Identifier: MPL-2.0
//! GPU storage, dispatch and premultiplied HDR composition for the forward kernels.
use super::SplatView;
use crate::frame_work::counted::{CountedCompute, CountedEncoder, CountedRender};
use crate::{TrackedDevice, device::TrackedQueue};
use regia_asset::gaussian_splats::{SplatAsset, SplatError};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    vp: [[f32; 4]; 4],
    eye: [f32; 4],
    size: [u32; 4],
    exposure: [f32; 4],
}
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Raw {
    position_opacity: [f32; 4],
    scale_degree: [f32; 4],
    rotation: [f32; 4],
    sh: [[f32; 4]; 16],
}

fn buffer(d: &TrackedDevice, label: &str, size: u64, usage: wgpu::BufferUsages) -> wgpu::Buffer {
    d.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: size.max(16),
        usage,
        mapped_at_creation: false,
    })
}
fn module(d: &TrackedDevice, label: &str, source: &'static str) -> wgpu::ShaderModule {
    d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}
fn compute(
    d: &TrackedDevice,
    shader: &wgpu::ShaderModule,
    entry: &str,
    layout: Option<&wgpu::PipelineLayout>,
) -> wgpu::ComputePipeline {
    d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(entry),
        layout,
        module: shader,
        entry_point: Some(entry),
        compilation_options: Default::default(),
        cache: crate::pipeline_cache::cache_for(d).as_deref(),
    })
}
fn bind(
    d: &TrackedDevice,
    layout: &wgpu::BindGroupLayout,
    resources: &[wgpu::BindingResource<'_>],
) -> wgpu::BindGroup {
    let entries: Vec<_> = resources
        .iter()
        .enumerate()
        .map(|(i, r)| wgpu::BindGroupEntry {
            binding: i as u32,
            resource: r.clone(),
        })
        .collect();
    d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("splat bindings"),
        layout,
        entries: &entries,
    })
}

struct Pipelines {
    project: wgpu::ComputePipeline,
    count: wgpu::ComputePipeline,
    scan: wgpu::ComputePipeline,
    scatter: wgpu::ComputePipeline,
    raster: wgpu::ComputePipeline,
}
impl Pipelines {
    fn new(d: &TrackedDevice) -> Self {
        let project = compute(
            d,
            &module(
                d,
                "Gaussian projection",
                include_str!("../../shaders/gaussian-project.wgsl"),
            ),
            "project",
            None,
        );
        let shader = module(
            d,
            "Gaussian radix sort",
            include_str!("../../shaders/gaussian-sort.wgsl"),
        );
        let entries: Vec<_> = (0..4)
            .map(|binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                count: None,
                ty: wgpu::BindingType::Buffer {
                    ty: if binding == 0 {
                        wgpu::BufferBindingType::Uniform
                    } else {
                        wgpu::BufferBindingType::Storage {
                            read_only: binding == 1,
                        }
                    },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
            })
            .collect();
        let group = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("splat radix"),
            entries: &entries,
        });
        let layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("splat radix"),
            bind_group_layouts: &[Some(&group)],
            immediate_size: 0,
        });
        Self {
            project,
            count: compute(d, &shader, "count", Some(&layout)),
            scan: compute(d, &shader, "scan", Some(&layout)),
            scatter: compute(d, &shader, "scatter", Some(&layout)),
            raster: compute(
                d,
                &module(
                    d,
                    "Gaussian raster",
                    include_str!("../../shaders/gaussian-raster.wgsl"),
                ),
                "raster",
                None,
            ),
        }
    }
}
struct Storage {
    params: wgpu::Buffer,
    projected: wgpu::Buffer,
    keys: wgpu::Buffer,
    project: wgpu::BindGroup,
    sort: Vec<wgpu::BindGroup>,
    count: u32,
}
impl Storage {
    fn new(d: &TrackedDevice, q: &TrackedQueue, pipes: &Pipelines, asset: &SplatAsset, count: u32) -> Self {
        let data: Vec<_> = asset
            .splats()
            .iter()
            .take(count as usize)
            .map(|s| Raw {
                position_opacity: [s.position[0], s.position[1], s.position[2], s.opacity],
                scale_degree: [s.scale[0], s.scale[1], s.scale[2], asset.degree() as f32],
                rotation: s.rotation,
                sh: s.sh.map(|v| [v[0], v[1], v[2], 0.0]),
            })
            .collect();
        let raw = buffer(
            d,
            "splat records",
            std::mem::size_of_val(data.as_slice()) as u64,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        q.write_buffer(&raw, 0, bytemuck::cast_slice(&data));
        let params = buffer(
            d,
            "splat view",
            112,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        let projected = buffer(
            d,
            "projected splats",
            u64::from(count) * 64,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        );
        let keys = buffer(
            d,
            "splat sort keys",
            u64::from(count) * 8,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        );
        let scratch = buffer(
            d,
            "splat sort scratch",
            u64::from(count) * 8,
            wgpu::BufferUsages::STORAGE,
        );
        let groups = count.div_ceil(128);
        let counts = buffer(
            d,
            "splat radix counts",
            u64::from(groups) * 16 * 4,
            wgpu::BufferUsages::STORAGE,
        );
        let project = bind(
            d,
            &pipes.project.get_bind_group_layout(0),
            &[
                params.as_entire_binding(),
                raw.as_entire_binding(),
                projected.as_entire_binding(),
                keys.as_entire_binding(),
            ],
        );
        let sort = (0..8)
            .map(|pass| {
                let uniform = buffer(
                    d,
                    "splat radix shift",
                    16,
                    wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                );
                q.write_buffer(&uniform, 0, bytemuck::cast_slice(&[count, groups, pass * 4, 0]));
                let (src, dst) = if pass.is_multiple_of(2) {
                    (&keys, &scratch)
                } else {
                    (&scratch, &keys)
                };
                bind(
                    d,
                    &pipes.count.get_bind_group_layout(0),
                    &[
                        uniform.as_entire_binding(),
                        src.as_entire_binding(),
                        dst.as_entire_binding(),
                        counts.as_entire_binding(),
                    ],
                )
            })
            .collect();
        Self {
            params,
            projected,
            keys,
            project,
            sort,
            count,
        }
    }
}
struct Layer {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    depth: wgpu::TextureView,
    size: [u32; 2],
    bind: wgpu::BindGroup,
}
impl Layer {
    fn new(
        d: &TrackedDevice,
        pipes: &Pipelines,
        s: &Storage,
        size: [u32; 2],
        depth: &wgpu::TextureView,
    ) -> Self {
        let texture = d.create_texture(&wgpu::TextureDescriptor {
            label: Some("Gaussian HDR layer"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba32Float,
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let bind = bind(
            d,
            &pipes.raster.get_bind_group_layout(0),
            &[
                s.params.as_entire_binding(),
                s.projected.as_entire_binding(),
                s.keys.as_entire_binding(),
                wgpu::BindingResource::TextureView(depth),
                wgpu::BindingResource::TextureView(&view),
            ],
        );
        Self {
            texture,
            view,
            depth: depth.clone(),
            size,
            bind,
        }
    }
}
struct Composite {
    pipeline: wgpu::RenderPipeline,
    bind: wgpu::BindGroup,
    format: wgpu::TextureFormat,
    offset: wgpu::Buffer,
}
impl Composite {
    fn new(d: &TrackedDevice, layer: &Layer, format: wgpu::TextureFormat) -> Self {
        let shader = module(
            d,
            "Gaussian HDR composite",
            include_str!("../../shaders/gaussian-composite.wgsl"),
        );
        // An explicit unfilterable layout also accepts RGBA32F on devices without FLOAT32_FILTERABLE.
        let group = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("splat composite"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("splat composite"),
            bind_group_layouts: &[Some(&group)],
            immediate_size: 0,
        });
        let pipeline = d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Gaussian HDR composite"),
            layout: Some(&layout),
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
            cache: crate::pipeline_cache::cache_for(d).as_deref(),
        });
        let offset = buffer(
            d,
            "splat viewport",
            16,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        let bind = bind(
            d,
            &group,
            &[
                wgpu::BindingResource::TextureView(&layer.view),
                offset.as_entire_binding(),
            ],
        );
        Self {
            pipeline,
            bind,
            format,
            offset,
        }
    }
}

/// Last completed GPU timestamps; absent until measured or when unsupported.
#[derive(Debug, Default, Clone, Copy)]
pub struct SplatGpuStats {
    /// Records admitted by the budget (including subsequently culled records).
    pub count: u32,
    /// Eight-pass GPU radix sort time in milliseconds.
    pub sort_ms: Option<f32>,
    /// Tile raster time in milliseconds, excluding projection and composite.
    pub raster_ms: Option<f32>,
}
struct Timer {
    queries: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    read: wgpu::Buffer,
    state: Arc<AtomicU8>,
    last: [Option<f32>; 2],
}
impl Timer {
    fn new(d: &TrackedDevice) -> Self {
        Self {
            queries: d.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("Gaussian timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: 4,
            }),
            resolve: buffer(
                d,
                "splat timestamp resolve",
                32,
                wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            ),
            read: buffer(
                d,
                "splat timestamp readback",
                32,
                wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            ),
            state: Arc::new(AtomicU8::new(0)),
            last: [None; 2],
        }
    }
    fn poll(&mut self, period: f32) {
        if self.state.load(Ordering::Acquire) == 4 {
            self.state.store(1, Ordering::Release);
            let state = self.state.clone();
            self.read.slice(..).map_async(wgpu::MapMode::Read, move |r| {
                state.store(if r.is_ok() { 2 } else { 3 }, Ordering::Release)
            });
        }
        match self.state.load(Ordering::Acquire) {
            2 => {
                if let Ok(mapped) = self.read.slice(..).get_mapped_range() {
                    let stamps = bytemuck::cast_slice::<u8, u64>(&mapped);
                    for (out, pair) in self.last.iter_mut().zip(stamps.as_chunks::<2>().0) {
                        *out =
                            Some((pair[1].saturating_sub(pair[0]) as f64 * f64::from(period) * 1e-6) as f32);
                    }
                }
                self.read.unmap();
                self.state.store(0, Ordering::Release);
            }
            3 => {
                self.state.store(0, Ordering::Release);
            }
            _ => {}
        }
    }
}

/// Retained projection, radix-sort and tile-raster resources on one device.
/// Replace the renderer when its device is replaced.
#[derive(Default)]
pub struct GpuSplatRenderer {
    asset: Option<Arc<SplatAsset>>,
    budget: u32,
    pipelines: Option<Pipelines>,
    storage: Option<Storage>,
    layer: Option<Layer>,
    composite: Option<Composite>,
    timer: Option<Timer>,
}
impl GpuSplatRenderer {
    /// Records the forward kernels using an existing engine device and opaque depth texture.
    /// Submit this encoder before calling again. Depth is single-sample, near 0 and far 1.
    ///
    /// # Errors
    /// `splat_bad_view` or `splat_gpu_limit` for invalid camera or excessive device storage.
    pub fn record(
        &mut self,
        device: &crate::RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &SplatView,
        depth: &wgpu::TextureView,
        depth_offset: [u32; 2],
    ) -> Result<(), SplatError> {
        self.record_tracked(
            &device.tracked(),
            &device.tracked_queue(),
            encoder,
            view,
            depth,
            depth_offset,
        )
    }
    /// Composites the current layer onto a linear HDR attachment before tonemapping.
    pub fn composite(
        &mut self,
        device: &crate::RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        color: &wgpu::TextureView,
        format: wgpu::TextureFormat,
        offset: [u32; 2],
    ) {
        self.composite_tracked(
            &device.tracked(),
            &device.tracked_queue(),
            encoder,
            color,
            format,
            offset,
        );
    }
    /// Installs immutable records; unchanged Arc identity and budget keep all GPU storage.
    pub fn set(&mut self, asset: Option<Arc<SplatAsset>>, budget: u32) {
        let unchanged = match (&self.asset, &asset) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if unchanged && self.budget == budget {
            return;
        }
        self.asset = asset;
        self.budget = budget;
        self.storage = None;
        self.layer = None;
        self.composite = None;
        self.timer = None;
    }
    /// Whether any records are admitted by the current count budget.
    #[must_use]
    pub fn active(&self) -> bool {
        self.budget > 0 && self.asset.as_ref().is_some_and(|a| !a.splats().is_empty())
    }
    /// Last available GPU times and the admitted record count.
    #[must_use]
    pub fn stats(&self) -> SplatGpuStats {
        SplatGpuStats {
            count: self.storage.as_ref().map_or(0, |s| s.count),
            sort_ms: self.timer.as_ref().and_then(|t| t.last[0]),
            raster_ms: self.timer.as_ref().and_then(|t| t.last[1]),
        }
    }
    /// Current premultiplied HDR layer, suitable for diagnostic readback after submission.
    #[must_use]
    pub fn layer(&self) -> Option<&wgpu::Texture> {
        self.layer.as_ref().map(|l| &l.texture)
    }
    /// Projected records (four vec4s each), suitable for diagnostic readback.
    #[must_use]
    pub fn projected_buffer(&self) -> Option<&wgpu::Buffer> {
        self.storage.as_ref().map(|s| &s.projected)
    }
    /// Sorted `(depth_bits, source_index)` pairs, suitable for diagnostic readback.
    #[must_use]
    pub fn sorted_buffer(&self) -> Option<&wgpu::Buffer> {
        self.storage.as_ref().map(|s| &s.keys)
    }

    /// Records projection, stable GPU sort and tile raster into a retained HDR layer.
    /// `depth_offset` selects the opaque-depth viewport origin; depth must be single-sample.
    /// The caller submits the encoder before the next call.
    ///
    /// # Errors
    /// `splat_bad_view` or `splat_gpu_limit`; nothing is dispatched after a refusal.
    #[tracing::instrument(skip_all)]
    pub(crate) fn record_tracked(
        &mut self,
        d: &TrackedDevice,
        q: &TrackedQueue,
        encoder: &mut wgpu::CommandEncoder,
        view: &SplatView,
        depth: &wgpu::TextureView,
        depth_offset: [u32; 2],
    ) -> Result<(), SplatError> {
        if !view.valid() {
            return Err(SplatError("splat_bad_view"));
        }
        if !self.active() {
            return Ok(());
        }
        let depth_size = depth.texture().size();
        if depth.texture().sample_count() != 1
            || depth_offset[0]
                .checked_add(view.size[0])
                .is_none_or(|end| end > depth_size.width)
            || depth_offset[1]
                .checked_add(view.size[1])
                .is_none_or(|end| end > depth_size.height)
        {
            return Err(SplatError("splat_bad_view"));
        }
        let Some(asset) = self.asset.as_ref() else {
            return Ok(());
        };
        let count = (asset.splats().len().min(self.budget as usize)) as u32;
        if u64::from(count) * std::mem::size_of::<Raw>() as u64 > d.limits().max_storage_buffer_binding_size
            || view.size.iter().any(|&s| s > d.limits().max_texture_dimension_2d)
        {
            return Err(SplatError("splat_gpu_limit"));
        }
        let pipes = self.pipelines.get_or_insert_with(|| Pipelines::new(d));
        let s = self
            .storage
            .get_or_insert_with(|| Storage::new(d, q, pipes, asset, count));
        if self
            .layer
            .as_ref()
            .is_none_or(|l| l.size != view.size || l.depth != *depth)
        {
            self.layer = Some(Layer::new(d, pipes, s, view.size, depth));
            self.composite = None;
        }
        let Some(layer) = self.layer.as_ref() else {
            return Ok(());
        };
        let params = Params {
            vp: view.view_projection.to_cols_array_2d(),
            eye: view.eye.extend(0.0).to_array(),
            size: [view.size[0], view.size[1], count, 0],
            exposure: [
                view.pre_exposure,
                depth_offset[0] as f32,
                depth_offset[1] as f32,
                0.0,
            ],
        };
        q.write_buffer(&s.params, 0, bytemuck::bytes_of(&params));
        if d.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            self.timer
                .get_or_insert_with(|| Timer::new(d))
                .poll(q.get_timestamp_period());
        }
        let timer = self
            .timer
            .as_ref()
            .filter(|t| t.state.load(Ordering::Acquire) == 0);
        dispatch(encoder, &pipes.project, &s.project, count.div_ceil(128), 1, None);
        for (i, bind) in s.sort.iter().enumerate() {
            let begin = if i == 0 {
                timer.map(|t| wgpu::ComputePassTimestampWrites {
                    query_set: &t.queries,
                    beginning_of_pass_write_index: Some(0),
                    end_of_pass_write_index: None,
                })
            } else {
                None
            };
            dispatch(encoder, &pipes.count, bind, count.div_ceil(128), 1, begin);
            dispatch(encoder, &pipes.scan, bind, 1, 1, None);
            let end = if i == 7 {
                timer.map(|t| wgpu::ComputePassTimestampWrites {
                    query_set: &t.queries,
                    beginning_of_pass_write_index: None,
                    end_of_pass_write_index: Some(1),
                })
            } else {
                None
            };
            dispatch(encoder, &pipes.scatter, bind, count.div_ceil(128), 1, end);
        }
        dispatch(
            encoder,
            &pipes.raster,
            &layer.bind,
            view.size[0].div_ceil(8),
            view.size[1].div_ceil(8),
            timer.map(|t| wgpu::ComputePassTimestampWrites {
                query_set: &t.queries,
                beginning_of_pass_write_index: Some(2),
                end_of_pass_write_index: Some(3),
            }),
        );
        if let Some(t) = timer {
            encoder.resolve_query_set(&t.queries, 0..4, &t.resolve, 0);
            encoder.copy_buffer_to_buffer(&t.resolve, 0, &t.read, 0, 32);
            t.state.store(4, Ordering::Release);
        }
        Ok(())
    }
    /// Composites the recorded layer into a single-sample linear HDR color attachment.
    /// Call after [`Self::record`] in the same encoder, before tonemapping.
    #[tracing::instrument(skip_all)]
    pub(crate) fn composite_tracked(
        &mut self,
        d: &TrackedDevice,
        q: &TrackedQueue,
        encoder: &mut wgpu::CommandEncoder,
        color: &wgpu::TextureView,
        format: wgpu::TextureFormat,
        offset: [u32; 2],
    ) {
        if !self.active() {
            return;
        }
        let Some(layer) = self.layer.as_ref() else {
            return;
        };
        if self.composite.as_ref().is_none_or(|c| c.format != format) {
            self.composite = Some(Composite::new(d, layer, format));
        }
        let Some(c) = self.composite.as_ref() else {
            return;
        };
        q.write_buffer(
            &c.offset,
            0,
            bytemuck::cast_slice(&[offset[0] as f32, offset[1] as f32, 0.0, 0.0]),
        );
        let mut pass = encoder.counted_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Gaussian HDR composite"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: color,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.counted_set_pipeline(&c.pipeline);
        pass.counted_set_bind_group(0, &c.bind, &[]);
        pass.set_viewport(
            offset[0] as f32,
            offset[1] as f32,
            layer.size[0] as f32,
            layer.size[1] as f32,
            0.0,
            1.0,
        );
        pass.set_scissor_rect(offset[0], offset[1], layer.size[0], layer.size[1]);
        pass.counted_draw(0..3, 0..1);
    }
}
fn dispatch(
    encoder: &mut wgpu::CommandEncoder,
    pipeline: &wgpu::ComputePipeline,
    bind: &wgpu::BindGroup,
    x: u32,
    y: u32,
    timestamps: Option<wgpu::ComputePassTimestampWrites<'_>>,
) {
    let mut pass = encoder.counted_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some("Gaussian splats"),
        timestamp_writes: timestamps,
    });
    pass.counted_set_pipeline(pipeline);
    pass.counted_set_bind_group(0, bind, &[]);
    pass.counted_dispatch(x, y, 1);
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ProjectedRecord {
    center_depth: [f32; 4],
    conic: [f32; 4],
    color: [f32; 4],
    extent: [f32; 4],
}
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct SortParams {
    count: u32,
    groups: u32,
    shift: u32,
    pad: u32,
}
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct CompositeParams {
    offset: [f32; 4],
}
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![
        crate::contract_row!(
            "gaussian-project.wgsl",
            "Params",
            Params {
                vp,
                eye,
                size,
                exposure
            }
        ),
        crate::contract_row!(
            "gaussian-project.wgsl",
            "Raw",
            Raw {
                position_opacity,
                scale_degree,
                rotation,
                sh
            }
        ),
        crate::contract_row!(
            "gaussian-project.wgsl",
            "Projected",
            ProjectedRecord {
                center_depth,
                conic,
                color,
                extent
            }
        ),
        crate::contract_row!(
            "gaussian-raster.wgsl",
            "Params",
            Params {
                vp,
                eye,
                size,
                exposure
            }
        ),
        crate::contract_row!(
            "gaussian-raster.wgsl",
            "Projected",
            ProjectedRecord {
                center_depth,
                conic,
                color,
                extent
            }
        ),
        crate::contract_row!(
            "gaussian-sort.wgsl",
            "Params",
            SortParams {
                count,
                groups,
                shift,
                pad
            }
        ),
        crate::contract_row!("gaussian-composite.wgsl", "Params", CompositeParams { offset }),
    ]
}
