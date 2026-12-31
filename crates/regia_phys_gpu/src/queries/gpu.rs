// SPDX-License-Identifier: MPL-2.0
//! wgpu compute pipelines for batched tier-1 GPU queries (ray, shape cast, overlap) with
//! deferred one-frame-late staging readback and GPU timestamp benchmarking
//! (`docs/specs/146-gpu-physics.md` § 6, § 9; ADR-15690, ADR-16922).
//!
//! All six compute shaders stay strictly inside WebGPU baseline limits:
//! - `f32`, `u32`, `i32` only (no 64-bit integers, no 64-bit atomics, no required subgroups).
//! - At most 8 storage buffers per compute stage (`pack_bodies`: 7, `query_rays`: 8,
//!   `query_rays_static`: 5, `query_shape_cast`: 8, `query_shape_cast_static`: 5,
//!   `query_overlap`: 8).
//! - Workgroup size 64 (`<= 256` invocations), fixed 128-entry BVH traversal stack.

use std::sync::mpsc;

use regia_vfx::GpuTimer;

use crate::broadphase::gpu::{GpuBroadphaseBuffers, GpuStaticBvhBuffers};
use crate::error::GpuPhysicsError;
use crate::gpu::{GpuBodyBuffers, GpuPhysicsDevice};
use crate::layout::SoaHostBuffers;
use crate::narrow_solve::SolverTimingSource;
use crate::narrow_solve::gpu::GpuStaticPrimBuffers;
use crate::queries::{
    GpuOverlapQuery, GpuRayHit, GpuRayQuery, GpuShapeCastQuery, OVERLAP_QUERY_STRIDE, OverlapHit,
    QUERY_BODY_STRIDE, QueryHitSource, QueryResults, QueryTimingReport, RAY_HIT_STRIDE, RAY_QUERY_STRIDE,
    RayHit, SHAPE_CAST_QUERY_STRIDE,
};
use crate::uniforms::{PackBodiesParams, QueryParams};

const WORKGROUP_SIZE: u32 = 64;

/// Borrowed GPU scene buffers shared across batched query submissions.
pub(crate) struct QueryGpuContext<'a> {
    pub(crate) device: &'a GpuPhysicsDevice,
    pub(crate) host: &'a SoaHostBuffers,
    pub(crate) bodies: &'a GpuBodyBuffers,
    pub(crate) bp: &'a GpuBroadphaseBuffers,
    pub(crate) static_bvh: Option<&'a GpuStaticBvhBuffers>,
    pub(crate) static_prims: Option<&'a GpuStaticPrimBuffers>,
    pub(crate) active_bodies: u32,
    pub(crate) epoch: u64,
}

/// Submitted GPU query batch whose output has been copied into a staging buffer on the GPU
/// without blocking during the submission frame; read back on frame N+1.
pub(crate) enum PendingGpuQuery {
    Rays {
        staging: wgpu::Buffer,
        count: u32,
    },
    ShapeCasts {
        staging: wgpu::Buffer,
        count: u32,
    },
    Overlaps {
        staging: wgpu::Buffer,
        query_count: u32,
        out_offsets: Vec<(u32, u32)>,
        header_words: u32,
        total_words: u32,
    },
}

/// Persistent GPU buffers for packing `GpuQueryBody` and running steady-state ray benchmarks.
struct QueryBenchBuffers {
    ray_cap: u32,
    rays: wgpu::Buffer,
    hits: wgpu::Buffer,
    hits_staging: wgpu::Buffer,
}

/// Compiled wgpu pipelines and cached per-frame `GpuQueryBody` storage for batched GPU queries.
pub(crate) struct GpuQueryPipeline {
    pack_layout: wgpu::BindGroupLayout,
    ray_dyn_layout: wgpu::BindGroupLayout,
    ray_static_layout: wgpu::BindGroupLayout,
    shape_dyn_layout: wgpu::BindGroupLayout,
    shape_static_layout: wgpu::BindGroupLayout,
    overlap_dyn_layout: wgpu::BindGroupLayout,
    pack_pipe: wgpu::ComputePipeline,
    ray_dyn_pipe: wgpu::ComputePipeline,
    ray_static_pipe: wgpu::ComputePipeline,
    shape_dyn_pipe: wgpu::ComputePipeline,
    shape_static_pipe: wgpu::ComputePipeline,
    overlap_dyn_pipe: wgpu::ComputePipeline,
    pack_params: wgpu::Buffer,
    query_params: wgpu::Buffer,
    query_masks: Option<wgpu::Buffer>,
    query_bodies: Option<wgpu::Buffer>,
    body_capacity: u32,
    pack_bind: Option<wgpu::BindGroup>,
    bound_body_id: u64,
    packed_generation: u64,
    bench_bufs: Option<QueryBenchBuffers>,
    timer: Option<GpuTimer>,
    timing: SolverTimingSource,
}

impl GpuQueryPipeline {
    pub(crate) fn new(device: &GpuPhysicsDevice) -> Result<Self, GpuPhysicsError> {
        let wgpu_dev = &device.render_device().device;
        let scope = wgpu_dev.push_error_scope(wgpu::ErrorFilter::Validation);

        let load_mod = |label: &str, src: &str| {
            wgpu_dev.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            })
        };

        let pack_mod = load_mod("phys_gpu pack_bodies", include_str!("pack_bodies.wgsl"));
        let ray_dyn_mod = load_mod("phys_gpu query_rays", include_str!("query_rays.wgsl"));
        let ray_static_mod = load_mod(
            "phys_gpu query_rays_static",
            include_str!("query_rays_static.wgsl"),
        );
        let shape_dyn_mod = load_mod("phys_gpu query_shape_cast", include_str!("query_shape_cast.wgsl"));
        let shape_static_mod = load_mod(
            "phys_gpu query_shape_cast_static",
            include_str!("query_shape_cast_static.wgsl"),
        );
        let overlap_dyn_mod = load_mod("phys_gpu query_overlap", include_str!("query_overlap.wgsl"));

        // 1 uniform + 7 storage buffers.
        let pack_layout = make_bgl(
            wgpu_dev,
            "phys_gpu pack_bodies bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, true),
                storage_entry(6, true),
                storage_entry(7, false),
            ],
        );
        // 1 uniform + 8 storage buffers.
        let ray_dyn_layout = make_bgl(
            wgpu_dev,
            "phys_gpu query_rays bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, true),
                storage_entry(6, true),
                storage_entry(7, false),
                storage_entry(8, true),
            ],
        );
        // 1 uniform + 5 storage buffers.
        let ray_static_layout = make_bgl(
            wgpu_dev,
            "phys_gpu query_rays_static bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, false),
            ],
        );
        // 1 uniform + 8 storage buffers.
        let shape_dyn_layout = make_bgl(
            wgpu_dev,
            "phys_gpu query_shape_cast bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, true),
                storage_entry(6, true),
                storage_entry(7, false),
                storage_entry(8, true),
            ],
        );
        // 1 uniform + 5 storage buffers.
        let shape_static_layout = make_bgl(
            wgpu_dev,
            "phys_gpu query_shape_cast_static bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, false),
            ],
        );
        // 1 uniform + 8 storage buffers.
        let overlap_dyn_layout = make_bgl(
            wgpu_dev,
            "phys_gpu query_overlap bgl",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, true),
                storage_entry(6, true),
                storage_entry(7, false),
                storage_entry(8, true),
            ],
        );

        let pack_pipe = make_pipe(
            wgpu_dev,
            "phys_gpu pack_bodies",
            &pack_layout,
            &pack_mod,
            "pack_query_bodies",
        );
        let ray_dyn_pipe = make_pipe(
            wgpu_dev,
            "phys_gpu query_rays",
            &ray_dyn_layout,
            &ray_dyn_mod,
            "cast_rays_dynamic",
        );
        let ray_static_pipe = make_pipe(
            wgpu_dev,
            "phys_gpu query_rays_static",
            &ray_static_layout,
            &ray_static_mod,
            "cast_rays_static",
        );
        let shape_dyn_pipe = make_pipe(
            wgpu_dev,
            "phys_gpu query_shape_cast",
            &shape_dyn_layout,
            &shape_dyn_mod,
            "shape_cast_dynamic",
        );
        let shape_static_pipe = make_pipe(
            wgpu_dev,
            "phys_gpu query_shape_cast_static",
            &shape_static_layout,
            &shape_static_mod,
            "shape_cast_static",
        );
        let overlap_dyn_pipe = make_pipe(
            wgpu_dev,
            "phys_gpu query_overlap",
            &overlap_dyn_layout,
            &overlap_dyn_mod,
            "overlap_dynamic",
        );

        GpuPhysicsDevice::validate_scope(scope)?;

        let uniform_usage = wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST;
        let pack_params = device.alloc_buffer(
            "phys_gpu pack_bodies params",
            core::mem::size_of::<PackBodiesParams>() as u64,
            uniform_usage,
        );
        let query_params = device.alloc_buffer(
            "phys_gpu query params",
            core::mem::size_of::<QueryParams>() as u64,
            uniform_usage,
        );

        let timer = if wgpu_dev.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            GpuTimer::new(wgpu_dev, 4)
        } else {
            None
        };
        let timing = if timer.is_some() {
            SolverTimingSource::GpuTimestamp
        } else {
            SolverTimingSource::CpuElapsed
        };

        Ok(Self {
            pack_layout,
            ray_dyn_layout,
            ray_static_layout,
            shape_dyn_layout,
            shape_static_layout,
            overlap_dyn_layout,
            pack_pipe,
            ray_dyn_pipe,
            ray_static_pipe,
            shape_dyn_pipe,
            shape_static_pipe,
            overlap_dyn_pipe,
            pack_params,
            query_params,
            query_masks: None,
            query_bodies: None,
            body_capacity: 0,
            pack_bind: None,
            bound_body_id: 0,
            packed_generation: u64::MAX,
            bench_bufs: None,
            timer,
            timing,
        })
    }

    pub(crate) fn invalidate_packed(&mut self) {
        self.packed_generation = u64::MAX;
    }

    fn ensure_packed_bodies(
        &mut self,
        device: &GpuPhysicsDevice,
        host: &SoaHostBuffers,
        bodies: &GpuBodyBuffers,
        active_bodies: u32,
        epoch: u64,
    ) -> Result<(), GpuPhysicsError> {
        let cap = bodies.body_capacity().max(1);
        let body_bytes = u64::from(cap) * (QUERY_BODY_STRIDE as u64);
        if body_bytes > device.storage_buffer_budget() {
            return Err(GpuPhysicsError::BodyCap);
        }
        let needs_alloc = self.query_bodies.is_none() || self.body_capacity < cap;
        if needs_alloc {
            self.query_masks = Some(device.alloc_buffer(
                "phys_gpu query_masks",
                (u64::from(cap) * 4).max(16),
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            ));
            self.query_bodies = Some(device.alloc_buffer(
                "phys_gpu query_bodies",
                body_bytes.max(QUERY_BODY_STRIDE as u64),
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            ));
            self.body_capacity = cap;
            self.pack_bind = None;
            self.packed_generation = u64::MAX;
        }
        if self.pack_bind.is_none() || self.bound_body_id != bodies.buffer_id() {
            let (Some(masks_buf), Some(qb_buf)) = (self.query_masks.as_ref(), self.query_bodies.as_ref())
            else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            self.pack_bind = Some(device.render_device().device.create_bind_group(
                &wgpu::BindGroupDescriptor {
                    label: Some("phys_gpu pack_bodies bg"),
                    layout: &self.pack_layout,
                    entries: &[
                        bind(0, &self.pack_params),
                        bind(1, bodies.position()),
                        bind(2, bodies.orientation()),
                        bind(3, bodies.flags()),
                        bind(4, bodies.shape()),
                        bind(5, bodies.aabb()),
                        bind(6, masks_buf),
                        bind(7, qb_buf),
                    ],
                },
            ));
            self.bound_body_id = bodies.buffer_id();
            self.packed_generation = u64::MAX;
        }
        if self.packed_generation == epoch {
            return Ok(());
        }
        if active_bodies == 0 {
            self.packed_generation = epoch;
            return Ok(());
        }

        let Some(masks_buf) = self.query_masks.as_ref() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let masks: Vec<u32> = (0..active_bodies).map(|s| host.query_mask(s)).collect();
        let queue = &device.render_device().queue;
        queue.write_buffer(masks_buf, 0, bytemuck::cast_slice(&masks));
        let p = PackBodiesParams {
            body_count: active_bodies,
            _pad0: 0,
            _pad1: 0,
            _pad2: 0,
        };
        queue.write_buffer(&self.pack_params, 0, bytemuck::bytes_of(&p));

        let Some(pack_bg) = self.pack_bind.as_ref() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let mut encoder =
            device
                .render_device()
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("phys_gpu pack_bodies encoder"),
                });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("phys_gpu pack_bodies"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pack_pipe);
            pass.set_bind_group(0, pack_bg, &[]);
            pass.dispatch_workgroups(active_bodies.div_ceil(WORKGROUP_SIZE).max(1), 1, 1);
        }
        queue.submit([encoder.finish()]);
        self.packed_generation = epoch;
        Ok(())
    }

    pub(crate) fn submit_rays(
        &mut self,
        ctx: QueryGpuContext<'_>,
        rays: &[GpuRayQuery],
    ) -> Result<PendingGpuQuery, GpuPhysicsError> {
        let QueryGpuContext {
            device,
            host,
            bodies,
            bp,
            static_bvh,
            static_prims,
            active_bodies,
            epoch,
        } = ctx;
        let (Some(static_bvh), Some(static_prims)) = (static_bvh, static_prims) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let count = u32::try_from(rays.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let ray_bytes = u64::from(count).saturating_mul(RAY_QUERY_STRIDE as u64);
        let hit_bytes = u64::from(count).saturating_mul(RAY_HIT_STRIDE as u64);
        if ray_bytes > device.storage_buffer_budget() || hit_bytes > device.storage_buffer_budget() {
            return Err(GpuPhysicsError::BodyCap);
        }
        self.ensure_packed_bodies(device, host, bodies, active_bodies, epoch)?;
        let Some(qb_buf) = self.query_bodies.as_ref() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };

        let rays_buf = device.alloc_buffer(
            "phys_gpu query rays in",
            ray_bytes.max(RAY_QUERY_STRIDE as u64),
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        let hits_buf = device.alloc_buffer(
            "phys_gpu query rays out",
            hit_bytes.max(RAY_HIT_STRIDE as u64),
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        );
        let staging = device.alloc_buffer(
            "phys_gpu query rays staging",
            hit_bytes.max(RAY_HIT_STRIDE as u64),
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        if count == 0 {
            return Ok(PendingGpuQuery::Rays { staging, count: 0 });
        }

        let wgpu_dev = &device.render_device().device;
        let queue = &device.render_device().queue;
        let q_params = QueryParams {
            query_count: count,
            body_count: active_bodies,
            n_internal: active_bodies.saturating_sub(1),
            static_node_count: static_bvh.active_nodes(),
            out_header_words: 0,
            out_total_words: 0,
            _pad0: 0,
            _pad1: 0,
        };
        queue.write_buffer(&self.query_params, 0, bytemuck::bytes_of(&q_params));
        queue.write_buffer(&rays_buf, 0, bytemuck::cast_slice(rays));

        let dyn_bg = wgpu_dev.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu query_rays bg"),
            layout: &self.ray_dyn_layout,
            entries: &[
                bind(0, &self.query_params),
                bind(1, bp.morton_pairs()),
                bind(2, bp.nodes()),
                bind(3, bp.internal_aabbs()),
                bind(4, qb_buf),
                bind(5, bodies.convex_vertices()),
                bind(6, &rays_buf),
                bind(7, &hits_buf),
                bind(8, bp.refit_ready()),
            ],
        });

        let groups = count.div_ceil(WORKGROUP_SIZE).max(1);
        let mut encoder = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("phys_gpu query_rays submit"),
        });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("phys_gpu cast_rays_dynamic"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.ray_dyn_pipe);
            pass.set_bind_group(0, &dyn_bg, &[]);
            pass.dispatch_workgroups(groups, 1, 1);
        }
        if static_bvh.active_nodes() > 0 {
            let static_bg = wgpu_dev.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("phys_gpu query_rays_static bg"),
                layout: &self.ray_static_layout,
                entries: &[
                    bind(0, &self.query_params),
                    bind(1, static_bvh.nodes()),
                    bind(2, static_bvh.proxies()),
                    bind(3, static_prims.prims()),
                    bind(4, &rays_buf),
                    bind(5, &hits_buf),
                ],
            });
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("phys_gpu cast_rays_static"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.ray_static_pipe);
            pass.set_bind_group(0, &static_bg, &[]);
            pass.dispatch_workgroups(groups, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&hits_buf, 0, &staging, 0, hit_bytes);
        queue.submit([encoder.finish()]);
        Ok(PendingGpuQuery::Rays { staging, count })
    }

    pub(crate) fn submit_shape_casts(
        &mut self,
        ctx: QueryGpuContext<'_>,
        casts: &[GpuShapeCastQuery],
    ) -> Result<PendingGpuQuery, GpuPhysicsError> {
        let QueryGpuContext {
            device,
            host,
            bodies,
            bp,
            static_bvh,
            static_prims,
            active_bodies,
            epoch,
        } = ctx;
        let (Some(static_bvh), Some(static_prims)) = (static_bvh, static_prims) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let count = u32::try_from(casts.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let in_bytes = u64::from(count).saturating_mul(SHAPE_CAST_QUERY_STRIDE as u64);
        let hit_bytes = u64::from(count).saturating_mul(RAY_HIT_STRIDE as u64);
        if in_bytes > device.storage_buffer_budget() || hit_bytes > device.storage_buffer_budget() {
            return Err(GpuPhysicsError::BodyCap);
        }
        self.ensure_packed_bodies(device, host, bodies, active_bodies, epoch)?;
        let Some(qb_buf) = self.query_bodies.as_ref() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };

        let in_buf = device.alloc_buffer(
            "phys_gpu query shape_casts in",
            in_bytes.max(SHAPE_CAST_QUERY_STRIDE as u64),
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        let hits_buf = device.alloc_buffer(
            "phys_gpu query shape_casts out",
            hit_bytes.max(RAY_HIT_STRIDE as u64),
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        );
        let staging = device.alloc_buffer(
            "phys_gpu query shape_casts staging",
            hit_bytes.max(RAY_HIT_STRIDE as u64),
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        if count == 0 {
            return Ok(PendingGpuQuery::ShapeCasts { staging, count: 0 });
        }

        let wgpu_dev = &device.render_device().device;
        let queue = &device.render_device().queue;
        let q_params = QueryParams {
            query_count: count,
            body_count: active_bodies,
            n_internal: active_bodies.saturating_sub(1),
            static_node_count: static_bvh.active_nodes(),
            out_header_words: 0,
            out_total_words: 0,
            _pad0: 0,
            _pad1: 0,
        };
        queue.write_buffer(&self.query_params, 0, bytemuck::bytes_of(&q_params));
        queue.write_buffer(&in_buf, 0, bytemuck::cast_slice(casts));

        let dyn_bg = wgpu_dev.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu query_shape_cast bg"),
            layout: &self.shape_dyn_layout,
            entries: &[
                bind(0, &self.query_params),
                bind(1, bp.morton_pairs()),
                bind(2, bp.nodes()),
                bind(3, bp.internal_aabbs()),
                bind(4, qb_buf),
                bind(5, bodies.convex_vertices()),
                bind(6, &in_buf),
                bind(7, &hits_buf),
                bind(8, bp.refit_ready()),
            ],
        });

        let groups = count.div_ceil(WORKGROUP_SIZE).max(1);
        let mut encoder = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("phys_gpu query_shape_cast submit"),
        });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("phys_gpu shape_cast_dynamic"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.shape_dyn_pipe);
            pass.set_bind_group(0, &dyn_bg, &[]);
            pass.dispatch_workgroups(groups, 1, 1);
        }
        if static_bvh.active_nodes() > 0 {
            let static_bg = wgpu_dev.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("phys_gpu query_shape_cast_static bg"),
                layout: &self.shape_static_layout,
                entries: &[
                    bind(0, &self.query_params),
                    bind(1, static_bvh.nodes()),
                    bind(2, static_bvh.proxies()),
                    bind(3, static_prims.prims()),
                    bind(4, &in_buf),
                    bind(5, &hits_buf),
                ],
            });
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("phys_gpu shape_cast_static"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.shape_static_pipe);
            pass.set_bind_group(0, &static_bg, &[]);
            pass.dispatch_workgroups(groups, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&hits_buf, 0, &staging, 0, hit_bytes);
        queue.submit([encoder.finish()]);
        Ok(PendingGpuQuery::ShapeCasts { staging, count })
    }

    pub(crate) fn submit_overlaps(
        &mut self,
        ctx: QueryGpuContext<'_>,
        overlaps: &[GpuOverlapQuery],
        out_offsets: Vec<(u32, u32)>,
        payload_words: u32,
    ) -> Result<PendingGpuQuery, GpuPhysicsError> {
        let QueryGpuContext {
            device,
            host,
            bodies,
            bp,
            active_bodies,
            epoch,
            ..
        } = ctx;
        let count = u32::try_from(overlaps.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let header_words = count.checked_mul(2).ok_or(GpuPhysicsError::BodyCap)?;
        let total_words = header_words
            .checked_add(payload_words)
            .ok_or(GpuPhysicsError::BodyCap)?;
        let in_bytes = u64::from(count).saturating_mul(OVERLAP_QUERY_STRIDE as u64);
        let out_bytes = u64::from(total_words).saturating_mul(4);
        if in_bytes > device.storage_buffer_budget() || out_bytes > device.storage_buffer_budget() {
            return Err(GpuPhysicsError::BodyCap);
        }
        self.ensure_packed_bodies(device, host, bodies, active_bodies, epoch)?;
        let Some(qb_buf) = self.query_bodies.as_ref() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };

        let in_buf = device.alloc_buffer(
            "phys_gpu query overlaps in",
            in_bytes.max(OVERLAP_QUERY_STRIDE as u64),
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        let out_buf = device.alloc_buffer(
            "phys_gpu query overlaps out",
            out_bytes.max(16),
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        );
        let staging = device.alloc_buffer(
            "phys_gpu query overlaps staging",
            out_bytes.max(16),
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        if count == 0 {
            return Ok(PendingGpuQuery::Overlaps {
                staging,
                query_count: 0,
                out_offsets,
                header_words: 0,
                total_words: 0,
            });
        }

        let wgpu_dev = &device.render_device().device;
        let queue = &device.render_device().queue;
        let q_params = QueryParams {
            query_count: count,
            body_count: active_bodies,
            n_internal: active_bodies.saturating_sub(1),
            static_node_count: 0,
            out_header_words: header_words,
            out_total_words: total_words,
            _pad0: 0,
            _pad1: 0,
        };
        queue.write_buffer(&self.query_params, 0, bytemuck::bytes_of(&q_params));
        queue.write_buffer(&in_buf, 0, bytemuck::cast_slice(overlaps));

        let dyn_bg = wgpu_dev.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu query_overlap bg"),
            layout: &self.overlap_dyn_layout,
            entries: &[
                bind(0, &self.query_params),
                bind(1, bp.morton_pairs()),
                bind(2, bp.nodes()),
                bind(3, bp.internal_aabbs()),
                bind(4, qb_buf),
                bind(5, bodies.convex_vertices()),
                bind(6, &in_buf),
                bind(7, &out_buf),
                bind(8, bp.refit_ready()),
            ],
        });

        let groups = count.div_ceil(WORKGROUP_SIZE).max(1);
        let mut encoder = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("phys_gpu query_overlap submit"),
        });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("phys_gpu overlap_dynamic"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.overlap_dyn_pipe);
            pass.set_bind_group(0, &dyn_bg, &[]);
            pass.dispatch_workgroups(groups, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&out_buf, 0, &staging, 0, out_bytes);
        queue.submit([encoder.finish()]);
        Ok(PendingGpuQuery::Overlaps {
            staging,
            query_count: count,
            out_offsets,
            header_words,
            total_words,
        })
    }

    pub(crate) fn readback_pending(
        device: &GpuPhysicsDevice,
        host: &SoaHostBuffers,
        pending: PendingGpuQuery,
    ) -> Result<QueryResults, GpuPhysicsError> {
        let wgpu_dev = &device.render_device().device;
        match pending {
            PendingGpuQuery::Rays { staging, count } => {
                let raw = map_read_ray_hits(wgpu_dev, &staging, count)?;
                Ok(QueryResults::Rays(decode_ray_hits(host, &raw)))
            }
            PendingGpuQuery::ShapeCasts { staging, count } => {
                let raw = map_read_ray_hits(wgpu_dev, &staging, count)?;
                Ok(QueryResults::ShapeCasts(decode_ray_hits(host, &raw)))
            }
            PendingGpuQuery::Overlaps {
                staging,
                query_count,
                out_offsets,
                header_words,
                total_words,
            } => {
                if query_count == 0 {
                    return Ok(QueryResults::Overlaps(Vec::new()));
                }
                let words = map_read_u32s(wgpu_dev, &staging, total_words)?;
                let mut out = Vec::with_capacity(query_count as usize);
                for (q, &(offset, max_hits)) in out_offsets.iter().enumerate() {
                    let written = words[2 * q].min(max_hits);
                    let truncated = words[2 * q + 1] != 0;
                    let start = (header_words + offset) as usize;
                    let end = (start + written as usize).min(words.len());
                    let mut slots = words[start..end].to_vec();
                    slots.sort_unstable();
                    out.push(OverlapHit { slots, truncated });
                }
                Ok(QueryResults::Overlaps(out))
            }
        }
    }

    /// Runs a steady-state GPU-timestamped ray batch (readback excluded from `gpu_ms`, reported
    /// separately as `readback_ms`) for the 1,000-ray speed bar benchmark.
    pub(crate) fn bench_rays_timed(
        &mut self,
        ctx: QueryGpuContext<'_>,
        rays: &[GpuRayQuery],
    ) -> Result<(QueryTimingReport, Vec<Option<RayHit>>), GpuPhysicsError> {
        let QueryGpuContext {
            device,
            host,
            bodies,
            bp,
            static_bvh,
            static_prims,
            active_bodies,
            epoch,
        } = ctx;
        let (Some(static_bvh), Some(static_prims)) = (static_bvh, static_prims) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let count = u32::try_from(rays.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        if count == 0 {
            return Ok((
                QueryTimingReport {
                    gpu_ms: 0.0,
                    readback_ms: 0.0,
                    query_count: 0,
                    source: self.timing,
                },
                Vec::new(),
            ));
        }
        self.ensure_packed_bodies(device, host, bodies, active_bodies, epoch)?;

        let need_alloc = match self.bench_bufs.as_ref() {
            None => true,
            Some(b) => b.ray_cap < count,
        };
        if need_alloc {
            let cap = count.next_power_of_two().max(64);
            let r_bytes = u64::from(cap) * (RAY_QUERY_STRIDE as u64);
            let h_bytes = u64::from(cap) * (RAY_HIT_STRIDE as u64);
            self.bench_bufs = Some(QueryBenchBuffers {
                ray_cap: cap,
                rays: device.alloc_buffer(
                    "phys_gpu bench rays",
                    r_bytes,
                    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                ),
                hits: device.alloc_buffer(
                    "phys_gpu bench ray hits",
                    h_bytes,
                    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                ),
                hits_staging: device.alloc_buffer(
                    "phys_gpu bench ray staging",
                    h_bytes,
                    wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                ),
            });
        }
        let (Some(qb_buf), Some(bb)) = (self.query_bodies.as_ref(), self.bench_bufs.as_ref()) else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };

        let wgpu_dev = &device.render_device().device;
        let queue = &device.render_device().queue;
        let has_static = static_bvh.active_nodes() > 0;
        let q_params = QueryParams {
            query_count: count,
            body_count: active_bodies,
            n_internal: active_bodies.saturating_sub(1),
            static_node_count: static_bvh.active_nodes(),
            out_header_words: 0,
            out_total_words: 0,
            _pad0: 0,
            _pad1: 0,
        };
        queue.write_buffer(&self.query_params, 0, bytemuck::bytes_of(&q_params));
        queue.write_buffer(&bb.rays, 0, bytemuck::cast_slice(rays));

        let dyn_bg = wgpu_dev.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu bench query_rays bg"),
            layout: &self.ray_dyn_layout,
            entries: &[
                bind(0, &self.query_params),
                bind(1, bp.morton_pairs()),
                bind(2, bp.nodes()),
                bind(3, bp.internal_aabbs()),
                bind(4, qb_buf),
                bind(5, bodies.convex_vertices()),
                bind(6, &bb.rays),
                bind(7, &bb.hits),
                bind(8, bp.refit_ready()),
            ],
        });

        let groups = count.div_ceil(WORKGROUP_SIZE).max(1);
        let t_gpu = std::time::Instant::now();
        let mut encoder = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("phys_gpu bench query_rays"),
        });
        {
            let ts = self.timer.as_ref().map(|t| wgpu::ComputePassTimestampWrites {
                query_set: t.query_set(),
                beginning_of_pass_write_index: Some(0),
                end_of_pass_write_index: Some(1),
            });
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("phys_gpu bench cast_rays_dynamic"),
                timestamp_writes: ts,
            });
            pass.set_pipeline(&self.ray_dyn_pipe);
            pass.set_bind_group(0, &dyn_bg, &[]);
            pass.dispatch_workgroups(groups, 1, 1);
        }
        if has_static {
            let static_bg = wgpu_dev.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("phys_gpu bench query_rays_static bg"),
                layout: &self.ray_static_layout,
                entries: &[
                    bind(0, &self.query_params),
                    bind(1, static_bvh.nodes()),
                    bind(2, static_bvh.proxies()),
                    bind(3, static_prims.prims()),
                    bind(4, &bb.rays),
                    bind(5, &bb.hits),
                ],
            });
            let ts = self.timer.as_ref().map(|t| wgpu::ComputePassTimestampWrites {
                query_set: t.query_set(),
                beginning_of_pass_write_index: Some(2),
                end_of_pass_write_index: Some(3),
            });
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("phys_gpu bench cast_rays_static"),
                timestamp_writes: ts,
            });
            pass.set_pipeline(&self.ray_static_pipe);
            pass.set_bind_group(0, &static_bg, &[]);
            pass.dispatch_workgroups(groups, 1, 1);
        }
        let query_count_ts = if has_static { 4 } else { 2 };
        if let Some(timer) = self.timer.as_ref() {
            timer.resolve(&mut encoder, query_count_ts);
        }
        device.submit_encoder(encoder)?;
        let gpu_wall_ms = t_gpu.elapsed().as_secs_f32() * 1_000.0;

        let gpu_ms = if let Some(timer) = self.timer.as_ref() {
            let ms = timer
                .read_ms(wgpu_dev, queue)
                .ok_or(GpuPhysicsError::ComputeUnavailable)?;
            if has_static && ms.len() >= 2 {
                ms[0] + ms[1]
            } else {
                ms.first().copied().unwrap_or(gpu_wall_ms)
            }
        } else {
            gpu_wall_ms
        };

        // Readback measured separately from the GPU compute timestamp.
        let t_rb = std::time::Instant::now();
        let hit_bytes = u64::from(count) * (RAY_HIT_STRIDE as u64);
        let mut rb_enc = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("phys_gpu bench ray readback"),
        });
        rb_enc.copy_buffer_to_buffer(&bb.hits, 0, &bb.hits_staging, 0, hit_bytes);
        device.submit_encoder(rb_enc)?;
        let raw_hits = map_read_ray_hits(wgpu_dev, &bb.hits_staging, count)?;
        let readback_ms = t_rb.elapsed().as_secs_f32() * 1_000.0;

        Ok((
            QueryTimingReport {
                gpu_ms,
                readback_ms,
                query_count: count,
                source: self.timing,
            },
            decode_ray_hits(host, &raw_hits),
        ))
    }
}

fn decode_ray_hits(host: &SoaHostBuffers, raw: &[GpuRayHit]) -> Vec<Option<RayHit>> {
    raw.iter()
        .map(|h| {
            if h.hit_slot_source[0] == 0 {
                return None;
            }
            let normal = [h.normal_fraction[0], h.normal_fraction[1], h.normal_fraction[2]];
            let fraction = h.normal_fraction[3].clamp(0.0, 1.0);
            if h.hit_slot_source[1] == 0 {
                let slot = h.hit_slot_source[2];
                Some(RayHit {
                    source: QueryHitSource::GpuBody,
                    slot: Some(slot),
                    body: host.side_table.body_at_slot(slot),
                    static_id: None,
                    fraction,
                    normal,
                })
            } else {
                Some(RayHit {
                    source: QueryHitSource::Static,
                    slot: None,
                    body: None,
                    static_id: Some(h.hit_slot_source[2]),
                    fraction,
                    normal,
                })
            }
        })
        .collect()
}

fn map_read_ray_hits(
    wgpu_dev: &wgpu::Device,
    staging: &wgpu::Buffer,
    count: u32,
) -> Result<Vec<GpuRayHit>, GpuPhysicsError> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let byte_len = u64::from(count) * (RAY_HIT_STRIDE as u64);
    let (tx, rx) = mpsc::channel();
    staging
        .slice(..byte_len)
        .map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
    wgpu_dev
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|_| GpuPhysicsError::ComputeUnavailable)?;
    match rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(_)) | Err(_) => return Err(GpuPhysicsError::ComputeUnavailable),
    }
    let out = {
        let mapped = staging
            .slice(..byte_len)
            .get_mapped_range()
            .map_err(|_| GpuPhysicsError::ComputeUnavailable)?;
        let mut hits = vec![GpuRayHit::default(); count as usize];
        bytemuck::cast_slice_mut(&mut hits).copy_from_slice(&mapped);
        hits
    };
    staging.unmap();
    Ok(out)
}

fn map_read_u32s(
    wgpu_dev: &wgpu::Device,
    staging: &wgpu::Buffer,
    count: u32,
) -> Result<Vec<u32>, GpuPhysicsError> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let byte_len = u64::from(count) * 4;
    let (tx, rx) = mpsc::channel();
    staging
        .slice(..byte_len)
        .map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
    wgpu_dev
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|_| GpuPhysicsError::ComputeUnavailable)?;
    match rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(_)) | Err(_) => return Err(GpuPhysicsError::ComputeUnavailable),
    }
    let out = {
        let mapped = staging
            .slice(..byte_len)
            .get_mapped_range()
            .map_err(|_| GpuPhysicsError::ComputeUnavailable)?;
        let mut words = vec![0u32; count as usize];
        bytemuck::cast_slice_mut(&mut words).copy_from_slice(&mapped);
        words
    };
    staging.unmap();
    Ok(out)
}

fn make_bgl(
    wgpu_dev: &wgpu::Device,
    label: &str,
    entries: &[wgpu::BindGroupLayoutEntry],
) -> wgpu::BindGroupLayout {
    wgpu_dev.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries,
    })
}

fn make_pipe(
    wgpu_dev: &wgpu::Device,
    label: &str,
    bgl: &wgpu::BindGroupLayout,
    module: &wgpu::ShaderModule,
    entry: &str,
) -> wgpu::ComputePipeline {
    let layout = wgpu_dev.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(bgl)],
        immediate_size: 0,
    });
    wgpu_dev.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: Some(&layout),
        module,
        entry_point: Some(entry),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: None,
    })
}

fn uniform_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn storage_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn bind(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}
