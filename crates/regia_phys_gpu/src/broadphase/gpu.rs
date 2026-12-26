// SPDX-License-Identifier: MPL-2.0
//! wgpu LBVH broadphase (5 timestamped passes with direct-dispatched 4-bit LSD radix sort)
//! and on-edit static BVH GPU buffers (spec 146 § 3, § 4 item 2, § 10; ADR-15690, ADR-15829).
//!
//! All pipelines stay inside WebGPU baseline limits:
//! - `f32`, `u32`, `i32` only (no 64-bit integers, no 64-bit atomics, no required subgroups).
//! - At most 8 storage buffers per compute stage (`morton` uses 8, `tree`/`refit` uses 6,
//!   `traverse_dynamic` uses 7, `traverse_static` uses 5).
//! - Workgroup size 64 (`<= 256` invocations).
//! - Refit dispatches one tree level per dispatch with monotonic 1-based round numbers
//!   (`0 < ready_round < current_round`) so a parent never reads a child AABB written in the same
//!   dispatch before the compute barrier publishes it.

use std::sync::atomic::{AtomicU64, Ordering};

use regia_vfx::GpuTimer;
use wgpu::util::DeviceExt;

use crate::broadphase::static_bvh::{StaticBvhHostData, StaticUploadReport};
use crate::broadphase::{
    BroadphaseConfig, BroadphaseFlags, BroadphaseResult, BroadphaseStageTimes, BroadphaseStepOutput,
    BroadphaseTimingSource, MAX_LBVH_BODIES, STATIC_NODE_STRIDE, STATIC_PROXY_STRIDE, STATIC_TRIANGLE_STRIDE,
    StaticPair,
};
use crate::error::GpuPhysicsError;
use crate::gpu::{GpuBodyBuffers, GpuPhysicsDevice};

const WORKGROUP_SIZE: u32 = 64;
const SORT_BLOCK_ITEMS: u32 = 512;
const SORT_MAX_TG: u32 = 256;
const SORT_SMALL_CAP: u32 = 256;
const SORT_PASSES: u32 = 8;
const SORT_SUMS_BYTES: u64 = 16 * (SORT_MAX_TG as u64) * 4;
/// Dynamic-offset stride for per-round refit and radix-sort uniform blocks (WebGPU `minUniformBufferOffsetAlignment`).
const REFIT_PASS_STRIDE: u64 = 256;
/// Maximum supported level-by-level refit rounds in the pre-populated uniform table.
const MAX_REFIT_ROUNDS: u32 = 256;

static NEXT_STATIC_BUFFER_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_BROADPHASE_BUFFER_ID: AtomicU64 = AtomicU64::new(1);

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct BroadphaseUniform {
    n: u32,
    max_pairs: u32,
    count_index: u32,
    n_internal: u32,
    max_static_pairs: u32,
    static_node_count: u32,
    refit_par_rounds: u32,
    refit_end_round: u32,
    scene_min: [f32; 4],
    scene_max: [f32; 4],
}

const _: () = assert!(core::mem::size_of::<BroadphaseUniform>() == 64);

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct SortUniform {
    n: u32,
    num_tg: u32,
    blocks_per_tg: u32,
    extra_tg: u32,
}

const _: () = assert!(core::mem::size_of::<SortUniform>() == 16);

/// The Rust side of each struct the broadphase shaders bind.
#[cfg(test)]
pub(crate) fn contract_rows() -> Vec<regia_render::ContractRow> {
    use crate::broadphase::static_bvh::{GpuStaticBvhNode, GpuStaticProxy};
    use crate::layout::GpuAabb;
    use core::mem::{offset_of, size_of};
    use regia_render::{ContractRow, contract_row};

    // The per-pass tables are written as `[value, 0, 0, 0]` words.
    let pass_words = size_of::<[u32; 4]>();
    let node_min = offset_of!(GpuStaticBvhNode, min);
    let node_max = offset_of!(GpuStaticBvhNode, max);
    let proxy_min = offset_of!(GpuStaticProxy, min);
    let proxy_max = offset_of!(GpuStaticProxy, max);
    vec![
        contract_row!(
            "broadphase_tree.wgsl",
            "BroadphaseParams",
            BroadphaseUniform {
                n,
                max_pairs,
                count_index,
                n_internal,
                max_static_pairs,
                static_node_count,
                refit_par_rounds,
                refit_end_round,
                scene_min,
                scene_max
            }
        ),
        contract_row!(
            "broadphase_morton.wgsl,broadphase_static.wgsl,broadphase_traverse.wgsl",
            "BroadphaseParams",
            BroadphaseUniform {
                n,
                max_pairs,
                count_index,
                n_internal,
                max_static_pairs,
                static_node_count,
                _pad0 => refit_par_rounds,
                _pad1 => refit_end_round,
                scene_min,
                scene_max
            }
        ),
        contract_row!("", "AabbGpu", GpuAabb { lo => min, hi => max }),
        contract_row!(
            "broadphase_sort.wgsl",
            "SortUniform",
            SortUniform {
                n,
                num_tg,
                blocks_per_tg,
                extra_tg
            }
        ),
        ContractRow::new(
            "broadphase_sort.wgsl",
            "PassShiftUniform",
            pass_words,
            vec![("shift", 0), ("_pad0", 4), ("_pad1", 8), ("_pad2", 12)],
        ),
        ContractRow::new(
            "broadphase_tree.wgsl",
            "RefitPassParams",
            pass_words,
            vec![("round", 0), ("_pad0", 4), ("_pad1", 8), ("_pad2", 12)],
        ),
        ContractRow::new(
            "broadphase_static.wgsl",
            "StaticBvhNode",
            size_of::<GpuStaticBvhNode>(),
            vec![
                ("min_x", node_min),
                ("min_y", node_min + 4),
                ("min_z", node_min + 8),
                ("packed", offset_of!(GpuStaticBvhNode, packed)),
                ("max_x", node_max),
                ("max_y", node_max + 4),
                ("max_z", node_max + 8),
                ("proxy_offset", offset_of!(GpuStaticBvhNode, proxy_offset)),
            ],
        ),
        ContractRow::new(
            "broadphase_static.wgsl",
            "StaticProxy",
            size_of::<GpuStaticProxy>(),
            vec![
                ("min_x", proxy_min),
                ("min_y", proxy_min + 4),
                ("min_z", proxy_min + 8),
                ("body_id", offset_of!(GpuStaticProxy, body_id)),
                ("max_x", proxy_max),
                ("max_y", proxy_max + 4),
                ("max_z", proxy_max + 8),
                ("primitive_id", offset_of!(GpuStaticProxy, primitive_id)),
                ("body_generation", offset_of!(GpuStaticProxy, body_generation)),
                ("proxy_kind", offset_of!(GpuStaticProxy, proxy_kind)),
                ("material_index", offset_of!(GpuStaticProxy, material_index)),
                ("edge_flags", offset_of!(GpuStaticProxy, edge_flags)),
            ],
        ),
    ]
}

/// GPU buffers holding the uploaded static BVH (updated on edit, never rewritten on clean frames).
pub struct GpuStaticBvhBuffers {
    buffer_id: u64,
    nodes: wgpu::Buffer,
    proxies: wgpu::Buffer,
    triangles: wgpu::Buffer,
    node_capacity: u32,
    proxy_capacity: u32,
    triangle_capacity: u32,
    active_nodes: u32,
    active_proxies: u32,
    active_triangles: u32,
    upload_count: u64,
    bytes_copied: u64,
}

impl GpuStaticBvhBuffers {
    /// Monotonic identifier unique to the underlying buffer allocations (changes on reallocation).
    #[must_use]
    pub const fn buffer_id(&self) -> u64 {
        self.buffer_id
    }

    /// World-space static BVH node storage buffer (32-byte stride).
    #[must_use]
    pub const fn nodes(&self) -> &wgpu::Buffer {
        &self.nodes
    }

    /// World-space static proxy storage buffer (48-byte stride).
    #[must_use]
    pub const fn proxies(&self) -> &wgpu::Buffer {
        &self.proxies
    }

    /// World-space static triangle vertex storage buffer (48-byte stride) for narrowphase.
    #[must_use]
    pub const fn triangles(&self) -> &wgpu::Buffer {
        &self.triangles
    }

    /// Number of active uploaded static BVH nodes (`0` when empty).
    #[must_use]
    pub const fn active_nodes(&self) -> u32 {
        self.active_nodes
    }

    /// Number of active uploaded static proxies (`0` when empty).
    #[must_use]
    pub const fn active_proxies(&self) -> u32 {
        self.active_proxies
    }

    /// Number of active uploaded static triangles (`0` when empty).
    #[must_use]
    pub const fn active_triangles(&self) -> u32 {
        self.active_triangles
    }

    /// Cumulative number of static buffer uploads performed.
    #[must_use]
    pub const fn upload_count(&self) -> u64 {
        self.upload_count
    }

    /// Cumulative bytes copied into static GPU buffers.
    #[must_use]
    pub const fn bytes_copied(&self) -> u64 {
        self.bytes_copied
    }
}

/// GPU scratch and output buffers for one tier-1 LBVH broadphase.
pub struct GpuBroadphaseBuffers {
    buffer_id: u64,
    body_capacity: u32,
    max_pairs_capacity: u32,
    max_static_pairs_capacity: u32,
    bound_body_id: u64,
    bound_static_id: u64,
    last_max_pairs: u32,
    last_max_static_pairs: u32,
    params: wgpu::Buffer,
    sort_params: wgpu::Buffer,
    morton_pairs: wgpu::Buffer,
    _sort_scratch: wgpu::Buffer,
    _sort_sums: wgpu::Buffer,
    counters: wgpu::Buffer,
    nodes: wgpu::Buffer,
    internal_aabbs: wgpu::Buffer,
    refit_ready: wgpu::Buffer,
    unfitted_nodes: wgpu::Buffer,
    pair_out: wgpu::Buffer,
    static_pair_out: wgpu::Buffer,
    pair_meta: wgpu::Buffer,
    sort_even_bind: wgpu::BindGroup,
    sort_odd_bind: wgpu::BindGroup,
    morton_bind: wgpu::BindGroup,
    tree_bind: wgpu::BindGroup,
    traverse_bind: wgpu::BindGroup,
    static_bind: wgpu::BindGroup,
}

impl GpuBroadphaseBuffers {
    /// Monotonic identifier unique to this broadphase buffer allocation (changes on reallocation).
    #[must_use]
    pub const fn buffer_id(&self) -> u64 {
        self.buffer_id
    }

    /// Body slot capacity this broadphase buffer set was allocated for.
    #[must_use]
    pub const fn body_capacity(&self) -> u32 {
        self.body_capacity
    }

    /// Dynamic pair output buffer capacity in pairs.
    #[must_use]
    pub const fn max_pairs_capacity(&self) -> u32 {
        self.max_pairs_capacity
    }

    /// Static pair output buffer capacity in pairs.
    #[must_use]
    pub const fn max_static_pairs_capacity(&self) -> u32 {
        self.max_static_pairs_capacity
    }

    /// Sorted `(morton_code, body_slot)` buffer (`vec2<u32>`).
    #[must_use]
    pub const fn morton_pairs(&self) -> &wgpu::Buffer {
        &self.morton_pairs
    }

    /// Karras 2012 LBVH node array (`array<i32>`).
    #[must_use]
    pub const fn nodes(&self) -> &wgpu::Buffer {
        &self.nodes
    }

    /// Internal node world AABB buffer (`array<AabbGpu>`, 32-byte stride).
    #[must_use]
    pub const fn internal_aabbs(&self) -> &wgpu::Buffer {
        &self.internal_aabbs
    }

    /// Per-internal-node refit readiness buffer (`array<u32>`).
    #[must_use]
    pub const fn refit_ready(&self) -> &wgpu::Buffer {
        &self.refit_ready
    }

    /// Dynamic-dynamic / dynamic-kinematic pair output buffer (`array<vec2<u32>>`).
    #[must_use]
    pub const fn pair_out(&self) -> &wgpu::Buffer {
        &self.pair_out
    }

    /// Dynamic-static proxy pair output buffer (`array<vec2<u32>>`).
    #[must_use]
    pub const fn static_pair_out(&self) -> &wgpu::Buffer {
        &self.static_pair_out
    }

    /// 16-byte atomic metadata buffer: `[dyn_pair_count, flags, static_pair_count, root_ready]`.
    ///
    /// Downstream narrowphase passes must verify `pair_meta[1] == 0` before consuming pairs.
    #[must_use]
    pub const fn pair_meta(&self) -> &wgpu::Buffer {
        &self.pair_meta
    }
}

/// Per-dispatch parameters passed to [`GpuBroadphasePipeline::dispatch_timed`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BroadphaseDispatchParams {
    /// Active GPU body slot count in `0..=bodies.body_capacity()`.
    pub active_bodies: u32,
    /// CPU-computed scene domain `(min, max)` used for 30-bit Morton quantization.
    pub scene_bounds: ([f32; 3], [f32; 3]),
    /// Refit round budget and optional pair capacity overrides.
    pub config: BroadphaseConfig,
}

/// Compiled wgpu pipelines and GPU timestamp timer for the five LBVH broadphase passes.
pub struct GpuBroadphasePipeline {
    morton_layout: wgpu::BindGroupLayout,
    sort_layout: wgpu::BindGroupLayout,
    tree_layout: wgpu::BindGroupLayout,
    traverse_layout: wgpu::BindGroupLayout,
    static_layout: wgpu::BindGroupLayout,
    refit_pass_bind: wgpu::BindGroup,
    sort_pass_bind: wgpu::BindGroup,
    morton_pipe: wgpu::ComputePipeline,
    sort_small_pipe: wgpu::ComputePipeline,
    sort_count_pipe: wgpu::ComputePipeline,
    sort_scan_pipe: wgpu::ComputePipeline,
    sort_scatter_pipe: wgpu::ComputePipeline,
    clear_nodes_pipe: wgpu::ComputePipeline,
    build_tree_pipe: wgpu::ComputePipeline,
    find_root_pipe: wgpu::ComputePipeline,
    clear_refit_pipe: wgpu::ComputePipeline,
    refit_level_pipe: wgpu::ComputePipeline,
    refit_collect_pipe: wgpu::ComputePipeline,
    refit_tail_pipe: wgpu::ComputePipeline,
    clear_pairs_pipe: wgpu::ComputePipeline,
    traverse_dynamic_pipe: wgpu::ComputePipeline,
    traverse_static_pipe: wgpu::ComputePipeline,
    timer: Option<GpuTimer>,
    timing: BroadphaseTimingSource,
}

impl GpuBroadphasePipeline {
    /// Compile all broadphase compute pipelines on `device`.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if shader compilation or pipeline validation fails.
    pub fn new(device: &GpuPhysicsDevice) -> Result<Self, GpuPhysicsError> {
        let wgpu_dev = &device.render_device().device;
        let scope = wgpu_dev.push_error_scope(wgpu::ErrorFilter::Validation);

        let morton_mod = wgpu_dev.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("phys_gpu broadphase morton"),
            source: wgpu::ShaderSource::Wgsl(include_str!("broadphase_morton.wgsl").into()),
        });
        let sort_mod = wgpu_dev.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("phys_gpu broadphase sort"),
            source: wgpu::ShaderSource::Wgsl(include_str!("broadphase_sort.wgsl").into()),
        });
        let tree_mod = wgpu_dev.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("phys_gpu broadphase tree"),
            source: wgpu::ShaderSource::Wgsl(include_str!("broadphase_tree.wgsl").into()),
        });
        let traverse_mod = wgpu_dev.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("phys_gpu broadphase traverse"),
            source: wgpu::ShaderSource::Wgsl(include_str!("broadphase_traverse.wgsl").into()),
        });
        let static_mod = wgpu_dev.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("phys_gpu broadphase static"),
            source: wgpu::ShaderSource::Wgsl(include_str!("broadphase_static.wgsl").into()),
        });

        // 1 uniform + 8 storage buffers (WebGPU baseline limit).
        let morton_layout = wgpu_dev.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("phys_gpu broadphase morton bgl"),
            entries: &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, true),
                storage_entry(6, false),
                storage_entry(7, false),
                storage_entry(8, false),
            ],
        });
        // 1 uniform + 3 storage buffers.
        let sort_layout = wgpu_dev.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("phys_gpu broadphase sort bgl"),
            entries: &[
                uniform_entry(0),
                storage_entry(1, false),
                storage_entry(2, false),
                storage_entry(3, false),
            ],
        });
        // 1 uniform + 6 storage buffers.
        let tree_layout = wgpu_dev.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("phys_gpu broadphase tree bgl"),
            entries: &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, false),
                storage_entry(3, true),
                storage_entry(4, false),
                storage_entry(5, false),
                storage_entry(6, false),
            ],
        });
        // 1 uniform + 7 storage buffers.
        let traverse_layout = wgpu_dev.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("phys_gpu broadphase traverse bgl"),
            entries: &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, true),
                storage_entry(6, false),
                storage_entry(7, false),
            ],
        });
        // 1 uniform + 5 storage buffers.
        let static_layout = wgpu_dev.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("phys_gpu broadphase static bgl"),
            entries: &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, false),
                storage_entry(5, false),
            ],
        });

        // Dynamic-offset uniform table storing 1-based level round numbers (1..=MAX_REFIT_ROUNDS).
        let refit_pass_layout = wgpu_dev.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("phys_gpu broadphase refit pass bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(16),
                },
                count: None,
            }],
        });
        let mut refit_pass_bytes = vec![0u8; (REFIT_PASS_STRIDE * u64::from(MAX_REFIT_ROUNDS)) as usize];
        for round in 0..MAX_REFIT_ROUNDS {
            let at = (u64::from(round) * REFIT_PASS_STRIDE) as usize;
            let words = [round + 1, 0u32, 0u32, 0u32];
            refit_pass_bytes[at..at + 16].copy_from_slice(bytemuck::cast_slice(&words));
        }
        let refit_pass_buf = wgpu_dev.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("phys_gpu bp refit rounds"),
            contents: &refit_pass_bytes,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        device.record_external_buffers(1);
        let refit_pass_bind = wgpu_dev.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu bp refit rounds bg"),
            layout: &refit_pass_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &refit_pass_buf,
                    offset: 0,
                    size: wgpu::BufferSize::new(16),
                }),
            }],
        });

        let mut sort_pass_bytes = vec![0u8; (REFIT_PASS_STRIDE * u64::from(SORT_PASSES)) as usize];
        for pass_idx in 0..SORT_PASSES {
            let at = (u64::from(pass_idx) * REFIT_PASS_STRIDE) as usize;
            let words = [pass_idx * 4, 0u32, 0u32, 0u32];
            sort_pass_bytes[at..at + 16].copy_from_slice(bytemuck::cast_slice(&words));
        }
        let sort_pass_buf = wgpu_dev.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("phys_gpu bp sort shifts"),
            contents: &sort_pass_bytes,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        device.record_external_buffers(1);
        let sort_pass_bind = wgpu_dev.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu bp sort shifts bg"),
            layout: &refit_pass_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &sort_pass_buf,
                    offset: 0,
                    size: wgpu::BufferSize::new(16),
                }),
            }],
        });

        let make_pipe = |label: &str,
                         bgls: &[&wgpu::BindGroupLayout],
                         module: &wgpu::ShaderModule,
                         entry: &str|
         -> wgpu::ComputePipeline {
            let refs: Vec<Option<&wgpu::BindGroupLayout>> = bgls.iter().map(|b| Some(*b)).collect();
            let layout = wgpu_dev.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: &refs,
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
        };

        let morton_pipe = make_pipe("phys_gpu bp morton", &[&morton_layout], &morton_mod, "morton");
        let sort_small_pipe = make_pipe("phys_gpu bp sort_small", &[&sort_layout], &sort_mod, "sort_small");
        let sort_count_pipe = make_pipe(
            "phys_gpu bp sort_count",
            &[&sort_layout, &refit_pass_layout],
            &sort_mod,
            "sort_count",
        );
        let sort_scan_pipe = make_pipe(
            "phys_gpu bp sort_scan",
            &[&sort_layout, &refit_pass_layout],
            &sort_mod,
            "sort_scan",
        );
        let sort_scatter_pipe = make_pipe(
            "phys_gpu bp sort_scatter",
            &[&sort_layout, &refit_pass_layout],
            &sort_mod,
            "sort_scatter",
        );
        let clear_nodes_pipe = make_pipe(
            "phys_gpu bp clear_nodes",
            &[&tree_layout],
            &tree_mod,
            "clear_nodes",
        );
        let build_tree_pipe = make_pipe("phys_gpu bp build_tree", &[&tree_layout], &tree_mod, "build_tree");
        let find_root_pipe = make_pipe("phys_gpu bp find_root", &[&tree_layout], &tree_mod, "find_root");
        let clear_refit_pipe = make_pipe(
            "phys_gpu bp clear_refit",
            &[&tree_layout],
            &tree_mod,
            "clear_refit",
        );
        let refit_level_pipe = make_pipe(
            "phys_gpu bp refit_level",
            &[&tree_layout, &refit_pass_layout],
            &tree_mod,
            "refit_level",
        );
        let refit_collect_pipe = make_pipe(
            "phys_gpu bp refit_collect",
            &[&tree_layout],
            &tree_mod,
            "refit_collect_unfitted",
        );
        let refit_tail_pipe = make_pipe(
            "phys_gpu bp refit_tail",
            &[&tree_layout],
            &tree_mod,
            "refit_tail_levels",
        );
        let clear_pairs_pipe = make_pipe(
            "phys_gpu bp clear_pairs",
            &[&traverse_layout],
            &traverse_mod,
            "clear_pairs",
        );
        let traverse_dynamic_pipe = make_pipe(
            "phys_gpu bp traverse_dynamic",
            &[&traverse_layout],
            &traverse_mod,
            "traverse_dynamic",
        );
        let traverse_static_pipe = make_pipe(
            "phys_gpu bp traverse_static",
            &[&static_layout],
            &static_mod,
            "traverse_static",
        );

        GpuPhysicsDevice::validate_scope(scope)?;

        let timer = if wgpu_dev.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            let t = GpuTimer::new(wgpu_dev, 10);
            if t.is_some() {
                device.record_external_buffers(2);
            }
            t
        } else {
            None
        };
        let timing = if timer.is_some() {
            BroadphaseTimingSource::GpuTimestamp
        } else {
            BroadphaseTimingSource::CpuElapsed
        };

        Ok(Self {
            morton_layout,
            sort_layout,
            tree_layout,
            traverse_layout,
            static_layout,
            refit_pass_bind,
            sort_pass_bind,
            morton_pipe,
            sort_small_pipe,
            sort_count_pipe,
            sort_scan_pipe,
            sort_scatter_pipe,
            clear_nodes_pipe,
            build_tree_pipe,
            find_root_pipe,
            clear_refit_pipe,
            refit_level_pipe,
            refit_collect_pipe,
            refit_tail_pipe,
            clear_pairs_pipe,
            traverse_dynamic_pipe,
            traverse_static_pipe,
            timer,
            timing,
        })
    }

    /// Timing source available for broadphase dispatches on this device.
    #[must_use]
    pub const fn timing_source(&self) -> BroadphaseTimingSource {
        self.timing
    }

    /// Allocate empty static BVH GPU buffers sized to at least one shader struct each so empty
    /// bindings always satisfy wgpu validation.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] on OOM or validation error.
    pub fn allocate_empty_static(
        &self,
        device: &GpuPhysicsDevice,
    ) -> Result<GpuStaticBvhBuffers, GpuPhysicsError> {
        self.allocate_static_capacity(device, 0, 0, 0, 0, 0)
    }

    /// Upload `host` static BVH data to `gpu` (growing GPU buffers when needed), incrementing its
    /// copy counters.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] if the static buffers exceed the device storage budget.
    pub fn upload_static(
        &self,
        device: &GpuPhysicsDevice,
        host: &StaticBvhHostData,
        gpu: &mut GpuStaticBvhBuffers,
    ) -> Result<StaticUploadReport, GpuPhysicsError> {
        let _span = tracing::trace_span!(
            "phys_gpu.static_bvh_upload",
            nodes = host.nodes.len(),
            proxies = host.proxies.len(),
            triangles = host.triangles.len()
        )
        .entered();

        let node_count = u32::try_from(host.nodes.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let proxy_count = u32::try_from(host.proxies.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let tri_count = u32::try_from(host.triangles.len()).map_err(|_| GpuPhysicsError::BodyCap)?;

        let budget = device.storage_buffer_budget();
        let node_bytes = u64::from(node_count.max(1)) * (STATIC_NODE_STRIDE as u64);
        let proxy_bytes = u64::from(proxy_count.max(1)) * (STATIC_PROXY_STRIDE as u64);
        let tri_bytes = u64::from(tri_count.max(1)) * (STATIC_TRIANGLE_STRIDE as u64);
        if node_bytes > budget || proxy_bytes > budget || tri_bytes > budget {
            return Err(GpuPhysicsError::BodyCap);
        }

        if node_count > gpu.node_capacity
            || proxy_count > gpu.proxy_capacity
            || tri_count > gpu.triangle_capacity
        {
            *gpu = self.allocate_static_capacity(
                device,
                node_count.max(gpu.node_capacity),
                proxy_count.max(gpu.proxy_capacity),
                tri_count.max(gpu.triangle_capacity),
                gpu.upload_count,
                gpu.bytes_copied,
            )?;
        }

        let queue = &device.render_device().queue;
        let mut copied = 0u64;
        if !host.nodes.is_empty() {
            let bytes = bytemuck::cast_slice(&host.nodes);
            queue.write_buffer(&gpu.nodes, 0, bytes);
            copied += bytes.len() as u64;
        }
        if !host.proxies.is_empty() {
            let bytes = bytemuck::cast_slice(&host.proxies);
            queue.write_buffer(&gpu.proxies, 0, bytes);
            copied += bytes.len() as u64;
        }
        if !host.triangles.is_empty() {
            let bytes = bytemuck::cast_slice(&host.triangles);
            queue.write_buffer(&gpu.triangles, 0, bytes);
            copied += bytes.len() as u64;
        }

        gpu.active_nodes = node_count;
        gpu.active_proxies = proxy_count;
        gpu.active_triangles = tri_count;
        gpu.upload_count += 1;
        gpu.bytes_copied += copied;

        Ok(StaticUploadReport {
            node_count,
            proxy_count,
            triangle_count: tri_count,
            bytes_copied: copied,
            upload_count: gpu.upload_count,
        })
    }

    fn allocate_static_capacity(
        &self,
        device: &GpuPhysicsDevice,
        node_cap: u32,
        proxy_cap: u32,
        tri_cap: u32,
        upload_count: u64,
        bytes_copied: u64,
    ) -> Result<GpuStaticBvhBuffers, GpuPhysicsError> {
        let wgpu_dev = &device.render_device().device;
        let oom_scope = wgpu_dev.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let val_scope = wgpu_dev.push_error_scope(wgpu::ErrorFilter::Validation);
        let usage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC;

        let nodes = device.alloc_buffer(
            "phys_gpu static_nodes",
            u64::from(node_cap.max(1)) * (STATIC_NODE_STRIDE as u64),
            usage,
        );
        let proxies = device.alloc_buffer(
            "phys_gpu static_proxies",
            u64::from(proxy_cap.max(1)) * (STATIC_PROXY_STRIDE as u64),
            usage,
        );
        let triangles = device.alloc_buffer(
            "phys_gpu static_triangles",
            u64::from(tri_cap.max(1)) * (STATIC_TRIANGLE_STRIDE as u64),
            usage,
        );

        let val_err = regia_core::tasks::block_on(val_scope.pop());
        let oom_err = regia_core::tasks::block_on(oom_scope.pop());
        if oom_err.is_some() || val_err.is_some() {
            return Err(GpuPhysicsError::BodyCap);
        }

        Ok(GpuStaticBvhBuffers {
            buffer_id: NEXT_STATIC_BUFFER_ID.fetch_add(1, Ordering::Relaxed),
            nodes,
            proxies,
            triangles,
            node_capacity: node_cap,
            proxy_capacity: proxy_cap,
            triangle_capacity: tri_cap,
            active_nodes: 0,
            active_proxies: 0,
            active_triangles: 0,
            upload_count,
            bytes_copied,
        })
    }

    /// Allocate broadphase scratch and output buffers sized for `bodies.body_capacity()`.
    ///
    /// All storage bindings are allocated to at least one full WGSL struct size so `n = 0` and
    /// `n = 1` validate cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] if any buffer or dispatch dimension exceeds device limits.
    pub fn allocate_buffers(
        &self,
        device: &GpuPhysicsDevice,
        bodies: &GpuBodyBuffers,
        static_bvh: &GpuStaticBvhBuffers,
        max_pairs_cap: u32,
        max_static_pairs_cap: u32,
    ) -> Result<GpuBroadphaseBuffers, GpuPhysicsError> {
        let cap = bodies.body_capacity();
        if cap > MAX_LBVH_BODIES {
            return Err(GpuPhysicsError::BodyCap);
        }
        let n_internal = if cap >= 2 { cap - 1 } else { 0 };
        let node_words = if cap < 2 {
            4u32
        } else {
            cap.saturating_mul(5).saturating_sub(3)
        };
        let max_pairs = max_pairs_cap.max(64);
        let max_static = if static_bvh.active_nodes() == 0 {
            64
        } else {
            max_static_pairs_cap.max(64)
        };

        let budget = device.storage_buffer_budget();
        let morton_bytes = u64::from(cap.max(1)) * 8;
        let node_bytes = u64::from(node_words.max(4)) * 4;
        let internal_aabb_bytes = u64::from(n_internal.max(1)) * 32;
        let refit_bytes = u64::from(n_internal.max(1)) * 4;
        let unfitted_bytes = u64::from(n_internal.saturating_add(1).max(4)) * 4;
        let pair_bytes = u64::from(max_pairs) * 8;
        let static_pair_bytes = u64::from(max_static) * 8;
        for size in [
            morton_bytes,
            node_bytes,
            internal_aabb_bytes,
            refit_bytes,
            unfitted_bytes,
            pair_bytes,
            static_pair_bytes,
        ] {
            if size > budget {
                return Err(GpuPhysicsError::BodyCap);
            }
        }
        let widest = workgroups(node_words).max(workgroups(cap.max(1)));
        if widest > device.max_workgroups_x() {
            return Err(GpuPhysicsError::BodyCap);
        }

        let wgpu_dev = &device.render_device().device;
        let oom_scope = wgpu_dev.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let val_scope = wgpu_dev.push_error_scope(wgpu::ErrorFilter::Validation);

        let params = device.alloc_buffer(
            "phys_gpu bp params",
            core::mem::size_of::<BroadphaseUniform>() as u64,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        let sort_params = device.alloc_buffer(
            "phys_gpu bp sort_params",
            core::mem::size_of::<SortUniform>() as u64,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        let rw = wgpu::BufferUsages::STORAGE;
        let rw_src = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC;

        let morton_pairs = device.alloc_buffer("phys_gpu bp morton_pairs", morton_bytes.max(16), rw);
        let sort_scratch = device.alloc_buffer("phys_gpu bp sort_scratch", morton_bytes.max(16), rw);
        let sort_sums = device.alloc_buffer("phys_gpu bp sort_sums", SORT_SUMS_BYTES, rw);
        let counters = device.alloc_buffer("phys_gpu bp counters", 256, rw);
        let nodes = device.alloc_buffer("phys_gpu bp nodes", node_bytes.max(16), rw);
        let internal_aabbs =
            device.alloc_buffer("phys_gpu bp internal_aabbs", internal_aabb_bytes.max(32), rw);
        let refit_ready = device.alloc_buffer("phys_gpu bp refit_ready", refit_bytes.max(16), rw);
        let unfitted_nodes = device.alloc_buffer("phys_gpu bp unfitted_nodes", unfitted_bytes.max(16), rw);
        let pair_out = device.alloc_buffer("phys_gpu bp pair_out", pair_bytes.max(512), rw_src);
        let static_pair_out =
            device.alloc_buffer("phys_gpu bp static_pair_out", static_pair_bytes.max(512), rw_src);
        let pair_meta =
            device.alloc_buffer("phys_gpu bp pair_meta", 16, rw_src | wgpu::BufferUsages::COPY_DST);

        let sort_even_bind = wgpu_dev.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu bp sort even bg"),
            layout: &self.sort_layout,
            entries: &[
                bind(0, &sort_params),
                bind(1, &morton_pairs),
                bind(2, &sort_scratch),
                bind(3, &sort_sums),
            ],
        });
        let sort_odd_bind = wgpu_dev.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu bp sort odd bg"),
            layout: &self.sort_layout,
            entries: &[
                bind(0, &sort_params),
                bind(1, &sort_scratch),
                bind(2, &morton_pairs),
                bind(3, &sort_sums),
            ],
        });

        let sources = BindSources {
            params: &params,
            bodies,
            static_bvh,
            morton_pairs: &morton_pairs,
            counters: &counters,
            nodes: &nodes,
            internal_aabbs: &internal_aabbs,
            refit_ready: &refit_ready,
            unfitted_nodes: &unfitted_nodes,
            pair_out: &pair_out,
            static_pair_out: &static_pair_out,
            pair_meta: &pair_meta,
        };
        let morton_bind = self.build_morton_bind(wgpu_dev, &sources);
        let tree_bind = self.build_tree_bind(wgpu_dev, &sources);
        let traverse_bind = self.build_traverse_bind(wgpu_dev, &sources);
        let static_bind = self.build_static_bind(wgpu_dev, &sources);

        let val_err = regia_core::tasks::block_on(val_scope.pop());
        let oom_err = regia_core::tasks::block_on(oom_scope.pop());
        if oom_err.is_some() || val_err.is_some() {
            return Err(GpuPhysicsError::BodyCap);
        }

        Ok(GpuBroadphaseBuffers {
            buffer_id: NEXT_BROADPHASE_BUFFER_ID.fetch_add(1, Ordering::Relaxed),
            body_capacity: cap,
            max_pairs_capacity: max_pairs,
            max_static_pairs_capacity: max_static,
            bound_body_id: bodies.buffer_id(),
            bound_static_id: static_bvh.buffer_id(),
            last_max_pairs: max_pairs,
            last_max_static_pairs: max_static,
            params,
            sort_params,
            morton_pairs,
            _sort_scratch: sort_scratch,
            _sort_sums: sort_sums,
            counters,
            nodes,
            internal_aabbs,
            refit_ready,
            unfitted_nodes,
            pair_out,
            static_pair_out,
            pair_meta,
            sort_even_bind,
            sort_odd_bind,
            morton_bind,
            tree_bind,
            traverse_bind,
            static_bind,
        })
    }

    /// Dispatch the five broadphase passes on `device` with GPU timestamps (readback excluded).
    ///
    /// Automatically rebinds if `bodies` or `static_bvh` were reallocated since the last dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] if `params.active_bodies` or requested pair caps exceed
    /// the allocated buffer capacities, or [`GpuPhysicsError::ComputeUnavailable`] if submission fails.
    pub fn dispatch_timed(
        &self,
        device: &GpuPhysicsDevice,
        bodies: &GpuBodyBuffers,
        static_bvh: &GpuStaticBvhBuffers,
        bp: &mut GpuBroadphaseBuffers,
        params: BroadphaseDispatchParams,
    ) -> Result<BroadphaseStepOutput, GpuPhysicsError> {
        let active_bodies = params.active_bodies;
        let scene_bounds = params.scene_bounds;
        let config = params.config;
        let _span = tracing::trace_span!(
            "phys_gpu.broadphase",
            bodies = active_bodies,
            static_nodes = static_bvh.active_nodes(),
            refit_rounds = config.refit_rounds
        )
        .entered();

        if config.refit_rounds > MAX_REFIT_ROUNDS {
            return Err(GpuPhysicsError::BadParams);
        }
        if active_bodies > bp.body_capacity || active_bodies > bodies.body_capacity() {
            return Err(GpuPhysicsError::BodyCap);
        }
        let max_pairs = config.effective_max_pairs(active_bodies);
        let max_static_pairs = config.effective_max_static_pairs(active_bodies);
        if max_pairs > bp.max_pairs_capacity {
            return Err(GpuPhysicsError::BodyCap);
        }
        if static_bvh.active_nodes() > 0 && max_static_pairs > bp.max_static_pairs_capacity {
            return Err(GpuPhysicsError::BodyCap);
        }

        self.ensure_bindings(device, bodies, static_bvh, bp);

        let n_internal = if active_bodies >= 2 { active_bodies - 1 } else { 0 };
        let static_nodes = static_bvh.active_nodes();
        let effective_static_cap = max_static_pairs.min(bp.max_static_pairs_capacity);
        bp.last_max_pairs = max_pairs;
        bp.last_max_static_pairs = effective_static_cap;

        let (refit_par_rounds, refit_end_round) = refit_split(n_internal, config.refit_rounds);
        let (lo, hi) = scene_bounds;
        let uniform = BroadphaseUniform {
            n: active_bodies,
            max_pairs,
            count_index: 0,
            n_internal,
            max_static_pairs: effective_static_cap,
            static_node_count: static_nodes,
            refit_par_rounds,
            refit_end_round,
            scene_min: [lo[0], lo[1], lo[2], 0.0],
            scene_max: [hi[0], hi[1], hi[2], 0.0],
        };
        let sort_uniform = sort_plan(active_bodies);
        let queue = &device.render_device().queue;
        queue.write_buffer(&bp.params, 0, bytemuck::bytes_of(&uniform));
        queue.write_buffer(&bp.sort_params, 0, bytemuck::bytes_of(&sort_uniform));

        let stages = match self.timing {
            BroadphaseTimingSource::GpuTimestamp => {
                self.execute_gpu_timed(device, bp, active_bodies, n_internal, static_nodes, config)?
            }
            BroadphaseTimingSource::CpuElapsed => {
                self.execute_cpu_timed(device, bp, active_bodies, n_internal, static_nodes, config)?
            }
        };

        Ok(BroadphaseStepOutput {
            stages,
            active_bodies,
            static_nodes,
            refit_rounds: config.refit_rounds,
        })
    }

    /// Read back flags, raw pair counts, root readiness, and trusted pair lists from the last
    /// broadphase dispatch.
    ///
    /// When any flag bit is set (`stack_overflow`, `pair_overflow`, or `refit_incomplete`), the
    /// returned `pairs` and `static_pairs` vectors are empty so untrusted pairs are never consumed.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if staging copy or mapping fails.
    pub fn readback(
        &self,
        device: &GpuPhysicsDevice,
        bp: &GpuBroadphaseBuffers,
        _active_bodies: u32,
        stages: BroadphaseStageTimes,
    ) -> Result<BroadphaseResult, GpuPhysicsError> {
        let meta_bytes = device.readback_bytes(&bp.pair_meta, 16)?;
        let meta = bytes_to_u32_vec(&meta_bytes)?;
        let [raw_pair_count, flags_bits, raw_static_pair_count, root_ready_u32] = meta.as_slice() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let raw_pair_count = *raw_pair_count;
        let flags = BroadphaseFlags(*flags_bits);
        let raw_static_pair_count = *raw_static_pair_count;
        let root_ready = *root_ready_u32 != 0;

        if flags.any_set() {
            return Ok(BroadphaseResult {
                pairs: Vec::new(),
                static_pairs: Vec::new(),
                flags,
                raw_pair_count,
                raw_static_pair_count,
                root_ready,
                stages,
            });
        }

        let stored_dyn = raw_pair_count.min(bp.last_max_pairs);
        let mut pairs = if stored_dyn == 0 {
            Vec::new()
        } else {
            let bytes = device.readback_bytes(&bp.pair_out, u64::from(stored_dyn) * 8)?;
            let words = bytes_to_u32_vec(&bytes)?;
            let (rows, _) = words.as_chunks::<2>();
            rows.iter().map(|r| (r[0], r[1])).collect()
        };
        pairs.sort_unstable();

        let stored_static = raw_static_pair_count.min(bp.last_max_static_pairs);
        let mut static_pairs = if stored_static == 0 {
            Vec::new()
        } else {
            let bytes = device.readback_bytes(&bp.static_pair_out, u64::from(stored_static) * 8)?;
            let words = bytes_to_u32_vec(&bytes)?;
            let (rows, _) = words.as_chunks::<2>();
            rows.iter()
                .map(|r| StaticPair {
                    body_slot: r[0],
                    static_proxy: r[1],
                })
                .collect()
        };
        static_pairs.sort_unstable();

        Ok(BroadphaseResult {
            pairs,
            static_pairs,
            flags,
            raw_pair_count,
            raw_static_pair_count,
            root_ready,
            stages,
        })
    }

    /// Overwrite `pair_meta[1]` (the broadphase error flag word) directly on the GPU for testing
    /// downstream solver flag guards (for example injecting `FLAG_STACK_OVERFLOW`).
    pub fn set_pair_meta_flags_for_test(
        &self,
        device: &GpuPhysicsDevice,
        bp: &GpuBroadphaseBuffers,
        flags_bits: u32,
    ) {
        device
            .render_device()
            .queue
            .write_buffer(&bp.pair_meta, 4, bytemuck::bytes_of(&flags_bits));
    }

    pub(crate) fn prepare_for_encoder(
        &self,
        device: &GpuPhysicsDevice,
        bodies: &GpuBodyBuffers,
        static_bvh: &GpuStaticBvhBuffers,
        bp: &mut GpuBroadphaseBuffers,
        params: BroadphaseDispatchParams,
    ) -> Result<BroadphasePrepared, GpuPhysicsError> {
        let active_bodies = params.active_bodies;
        let config = params.config;
        if config.refit_rounds > MAX_REFIT_ROUNDS {
            return Err(GpuPhysicsError::BadParams);
        }
        if active_bodies > bp.body_capacity || active_bodies > bodies.body_capacity() {
            return Err(GpuPhysicsError::BodyCap);
        }
        let max_pairs = config.effective_max_pairs(active_bodies);
        let max_static_pairs = config.effective_max_static_pairs(active_bodies);
        if max_pairs > bp.max_pairs_capacity {
            return Err(GpuPhysicsError::BodyCap);
        }
        if static_bvh.active_nodes() > 0 && max_static_pairs > bp.max_static_pairs_capacity {
            return Err(GpuPhysicsError::BodyCap);
        }
        self.ensure_bindings(device, bodies, static_bvh, bp);
        let n_internal = if active_bodies >= 2 { active_bodies - 1 } else { 0 };
        let static_nodes = static_bvh.active_nodes();
        let effective_static_cap = max_static_pairs.min(bp.max_static_pairs_capacity);
        bp.last_max_pairs = max_pairs;
        bp.last_max_static_pairs = effective_static_cap;
        let (refit_par_rounds, refit_end_round) = refit_split(n_internal, config.refit_rounds);
        let (lo, hi) = params.scene_bounds;
        let uniform = BroadphaseUniform {
            n: active_bodies,
            max_pairs,
            count_index: 0,
            n_internal,
            max_static_pairs: effective_static_cap,
            static_node_count: static_nodes,
            refit_par_rounds,
            refit_end_round,
            scene_min: [lo[0], lo[1], lo[2], 0.0],
            scene_max: [hi[0], hi[1], hi[2], 0.0],
        };
        let sort_uniform = sort_plan(active_bodies);
        let queue = &device.render_device().queue;
        queue.write_buffer(&bp.params, 0, bytemuck::bytes_of(&uniform));
        queue.write_buffer(&bp.sort_params, 0, bytemuck::bytes_of(&sort_uniform));
        Ok(BroadphasePrepared {
            active_bodies,
            n_internal,
            static_nodes,
            refit_rounds: config.refit_rounds,
        })
    }

    pub(crate) fn record_all_stages(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        bp: &GpuBroadphaseBuffers,
        prep: BroadphasePrepared,
        stamp: Option<(&GpuTimer, u32)>,
    ) {
        let active_bodies = prep.active_bodies;
        let n_internal = prep.n_internal;
        let static_nodes = prep.static_nodes;
        let refit_rounds = prep.refit_rounds;
        let has_tree = active_bodies >= 2;

        // Record all broadphase stages in one compute pass to avoid redundant encoder pass
        // boundaries while preserving exact stage timestamps at pass start and end.
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("phys_gpu bp all"),
            timestamp_writes: ts_both(stamp),
        });
        pass.set_pipeline(&self.morton_pipe);
        pass.set_bind_group(0, &bp.morton_bind, &[]);
        pass.dispatch_workgroups(workgroups(active_bodies.max(1)), 1, 1);

        if has_tree {
            self.record_sort_ops(&mut pass, bp, active_bodies);

            let node_words = active_bodies.saturating_mul(5).saturating_sub(3).max(1);
            pass.set_bind_group(0, &bp.tree_bind, &[]);
            pass.set_pipeline(&self.clear_nodes_pipe);
            pass.dispatch_workgroups(workgroups(node_words), 1, 1);
            pass.set_pipeline(&self.build_tree_pipe);
            pass.dispatch_workgroups(workgroups(n_internal.max(1)), 1, 1);
            pass.set_pipeline(&self.find_root_pipe);
            pass.dispatch_workgroups(workgroups(n_internal.max(1)), 1, 1);

            self.record_refit_ops(&mut pass, bp, n_internal, refit_rounds);
        }

        pass.set_bind_group(0, &bp.traverse_bind, &[]);
        pass.set_pipeline(&self.clear_pairs_pipe);
        pass.dispatch_workgroups(1, 1, 1);
        if has_tree {
            pass.set_pipeline(&self.traverse_dynamic_pipe);
            pass.dispatch_workgroups(workgroups(active_bodies), 1, 1);
        }
        if active_bodies >= 1 && static_nodes > 0 {
            pass.set_pipeline(&self.traverse_static_pipe);
            pass.set_bind_group(0, &bp.static_bind, &[]);
            pass.dispatch_workgroups(workgroups(active_bodies), 1, 1);
        }
    }

    fn ensure_bindings(
        &self,
        device: &GpuPhysicsDevice,
        bodies: &GpuBodyBuffers,
        static_bvh: &GpuStaticBvhBuffers,
        bp: &mut GpuBroadphaseBuffers,
    ) {
        let body_changed = bp.bound_body_id != bodies.buffer_id();
        let static_changed = bp.bound_static_id != static_bvh.buffer_id();
        if !body_changed && !static_changed {
            return;
        }
        let wgpu_dev = &device.render_device().device;
        let sources = BindSources {
            params: &bp.params,
            bodies,
            static_bvh,
            morton_pairs: &bp.morton_pairs,
            counters: &bp.counters,
            nodes: &bp.nodes,
            internal_aabbs: &bp.internal_aabbs,
            refit_ready: &bp.refit_ready,
            unfitted_nodes: &bp.unfitted_nodes,
            pair_out: &bp.pair_out,
            static_pair_out: &bp.static_pair_out,
            pair_meta: &bp.pair_meta,
        };
        if body_changed {
            bp.morton_bind = self.build_morton_bind(wgpu_dev, &sources);
            bp.tree_bind = self.build_tree_bind(wgpu_dev, &sources);
            bp.traverse_bind = self.build_traverse_bind(wgpu_dev, &sources);
            bp.static_bind = self.build_static_bind(wgpu_dev, &sources);
            bp.bound_body_id = bodies.buffer_id();
            bp.bound_static_id = static_bvh.buffer_id();
        } else if static_changed {
            bp.static_bind = self.build_static_bind(wgpu_dev, &sources);
            bp.bound_static_id = static_bvh.buffer_id();
        }
    }

    fn execute_gpu_timed(
        &self,
        device: &GpuPhysicsDevice,
        bp: &GpuBroadphaseBuffers,
        active_bodies: u32,
        n_internal: u32,
        static_nodes: u32,
        config: BroadphaseConfig,
    ) -> Result<BroadphaseStageTimes, GpuPhysicsError> {
        let Some(timer) = self.timer.as_ref() else {
            return Err(GpuPhysicsError::ComputeUnavailable);
        };
        let wgpu_dev = &device.render_device().device;
        let mut encoder = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("phys_gpu broadphase timed"),
        });

        let has_tree = active_bodies >= 2;
        if has_tree {
            self.record_stage_0(&mut encoder, bp, active_bodies, Some((timer, 0)));
            self.record_stage_1(&mut encoder, bp, active_bodies, Some((timer, 2)));
            self.record_stage_2(&mut encoder, bp, active_bodies, n_internal, Some((timer, 4)));
            self.record_stage_3(
                &mut encoder,
                bp,
                n_internal,
                config.refit_rounds,
                Some((timer, 6)),
            );
            self.record_stage_4(&mut encoder, bp, active_bodies, static_nodes, Some((timer, 8)));
            timer.resolve(&mut encoder, 10);
        } else {
            self.record_stage_0(&mut encoder, bp, active_bodies, Some((timer, 0)));
            self.record_stage_4(&mut encoder, bp, active_bodies, static_nodes, Some((timer, 2)));
            timer.resolve(&mut encoder, 4);
        }

        device.submit_encoder(encoder)?;
        let raw_ms = timer
            .read_ms(wgpu_dev, &device.render_device().queue)
            .ok_or(GpuPhysicsError::ComputeUnavailable)?;
        let ms = if has_tree {
            if raw_ms.len() < 5 {
                return Err(GpuPhysicsError::ComputeUnavailable);
            }
            [raw_ms[0], raw_ms[1], raw_ms[2], raw_ms[3], raw_ms[4]]
        } else {
            if raw_ms.len() < 2 {
                return Err(GpuPhysicsError::ComputeUnavailable);
            }
            [raw_ms[0], 0.0, 0.0, 0.0, raw_ms[1]]
        };

        Ok(BroadphaseStageTimes {
            ms,
            source: BroadphaseTimingSource::GpuTimestamp,
        })
    }

    fn execute_cpu_timed(
        &self,
        device: &GpuPhysicsDevice,
        bp: &GpuBroadphaseBuffers,
        active_bodies: u32,
        n_internal: u32,
        static_nodes: u32,
        config: BroadphaseConfig,
    ) -> Result<BroadphaseStageTimes, GpuPhysicsError> {
        let wgpu_dev = &device.render_device().device;
        let mut ms = [0.0f32; 5];
        let has_tree = active_bodies >= 2;
        for (stage, slot_ms) in ms.iter_mut().enumerate() {
            if !has_tree && matches!(stage, 1..=3) {
                continue;
            }
            let mut encoder = wgpu_dev.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("phys_gpu broadphase cpu timed"),
            });
            match stage {
                0 => self.record_stage_0(&mut encoder, bp, active_bodies, None),
                1 => self.record_stage_1(&mut encoder, bp, active_bodies, None),
                2 => self.record_stage_2(&mut encoder, bp, active_bodies, n_internal, None),
                3 => self.record_stage_3(&mut encoder, bp, n_internal, config.refit_rounds, None),
                _ => self.record_stage_4(&mut encoder, bp, active_bodies, static_nodes, None),
            }
            let start = std::time::Instant::now();
            device.submit_encoder(encoder)?;
            *slot_ms = start.elapsed().as_secs_f32() * 1_000.0;
        }
        Ok(BroadphaseStageTimes {
            ms,
            source: BroadphaseTimingSource::CpuElapsed,
        })
    }

    fn record_stage_0(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        bp: &GpuBroadphaseBuffers,
        active_bodies: u32,
        stamp: Option<(&GpuTimer, u32)>,
    ) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("phys_gpu bp morton"),
            timestamp_writes: ts_both(stamp),
        });
        pass.set_pipeline(&self.morton_pipe);
        pass.set_bind_group(0, &bp.morton_bind, &[]);
        pass.dispatch_workgroups(workgroups(active_bodies.max(1)), 1, 1);
    }

    fn record_sort_ops(
        &self,
        pass: &mut wgpu::ComputePass<'_>,
        bp: &GpuBroadphaseBuffers,
        active_bodies: u32,
    ) {
        if active_bodies <= SORT_SMALL_CAP {
            pass.set_pipeline(&self.sort_small_pipe);
            pass.set_bind_group(0, &bp.sort_even_bind, &[]);
            pass.dispatch_workgroups(1, 1, 1);
            return;
        }
        let num_tg = sort_plan(active_bodies).num_tg;
        for p in 0..SORT_PASSES {
            let bg = if (p & 1) == 0 {
                &bp.sort_even_bind
            } else {
                &bp.sort_odd_bind
            };
            let shift_off = (u64::from(p) * REFIT_PASS_STRIDE) as u32;
            pass.set_bind_group(0, bg, &[]);
            pass.set_bind_group(1, &self.sort_pass_bind, &[shift_off]);
            pass.set_pipeline(&self.sort_count_pipe);
            pass.dispatch_workgroups(num_tg, 1, 1);
            pass.set_pipeline(&self.sort_scan_pipe);
            pass.dispatch_workgroups(1, 1, 1);
            pass.set_pipeline(&self.sort_scatter_pipe);
            pass.dispatch_workgroups(num_tg, 1, 1);
        }
    }

    fn record_stage_1(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        bp: &GpuBroadphaseBuffers,
        active_bodies: u32,
        stamp: Option<(&GpuTimer, u32)>,
    ) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("phys_gpu bp sort"),
            timestamp_writes: ts_both(stamp),
        });
        self.record_sort_ops(&mut pass, bp, active_bodies);
    }

    fn record_stage_2(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        bp: &GpuBroadphaseBuffers,
        active_bodies: u32,
        n_internal: u32,
        stamp: Option<(&GpuTimer, u32)>,
    ) {
        let node_words = active_bodies.saturating_mul(5).saturating_sub(3).max(1);
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("phys_gpu bp build"),
            timestamp_writes: ts_both(stamp),
        });
        pass.set_pipeline(&self.clear_nodes_pipe);
        pass.set_bind_group(0, &bp.tree_bind, &[]);
        pass.dispatch_workgroups(workgroups(node_words), 1, 1);

        pass.set_pipeline(&self.build_tree_pipe);
        pass.set_bind_group(0, &bp.tree_bind, &[]);
        pass.dispatch_workgroups(workgroups(n_internal.max(1)), 1, 1);

        pass.set_pipeline(&self.find_root_pipe);
        pass.set_bind_group(0, &bp.tree_bind, &[]);
        pass.dispatch_workgroups(workgroups(n_internal.max(1)), 1, 1);
    }

    fn record_refit_ops(
        &self,
        pass: &mut wgpu::ComputePass<'_>,
        bp: &GpuBroadphaseBuffers,
        n_internal: u32,
        refit_rounds: u32,
    ) {
        let groups = workgroups(n_internal.max(1));
        let (par_rounds, end_round) = refit_split(n_internal, refit_rounds);
        pass.set_bind_group(0, &bp.tree_bind, &[]);
        pass.set_pipeline(&self.clear_refit_pipe);
        pass.dispatch_workgroups(groups, 1, 1);

        // Wide lower levels run one level per dispatch with monotonic 1-based round numbers; upper
        // levels compact into a single-workgroup tail kernel using `storageBarrier()` per level.
        if par_rounds > 0 {
            pass.set_pipeline(&self.refit_level_pipe);
            for round in 0..par_rounds {
                let offset = (u64::from(round) * REFIT_PASS_STRIDE) as u32;
                pass.set_bind_group(1, &self.refit_pass_bind, &[offset]);
                pass.dispatch_workgroups(groups, 1, 1);
            }
        }
        if par_rounds < end_round {
            if par_rounds > 0 {
                pass.set_pipeline(&self.refit_collect_pipe);
                pass.dispatch_workgroups(groups, 1, 1);
            }
            pass.set_pipeline(&self.refit_tail_pipe);
            pass.dispatch_workgroups(1, 1, 1);
        }
    }

    fn record_stage_3(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        bp: &GpuBroadphaseBuffers,
        n_internal: u32,
        refit_rounds: u32,
        stamp: Option<(&GpuTimer, u32)>,
    ) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("phys_gpu bp refit"),
            timestamp_writes: ts_both(stamp),
        });
        self.record_refit_ops(&mut pass, bp, n_internal, refit_rounds);
    }

    fn record_stage_4(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        bp: &GpuBroadphaseBuffers,
        active_bodies: u32,
        static_nodes: u32,
        stamp: Option<(&GpuTimer, u32)>,
    ) {
        let run_dyn = active_bodies >= 2;
        let run_static = active_bodies >= 1 && static_nodes > 0;
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("phys_gpu bp pairs"),
            timestamp_writes: ts_both(stamp),
        });
        pass.set_pipeline(&self.clear_pairs_pipe);
        pass.set_bind_group(0, &bp.traverse_bind, &[]);
        pass.dispatch_workgroups(1, 1, 1);

        if run_dyn {
            pass.set_pipeline(&self.traverse_dynamic_pipe);
            pass.set_bind_group(0, &bp.traverse_bind, &[]);
            pass.dispatch_workgroups(workgroups(active_bodies), 1, 1);
        }
        if run_static {
            pass.set_pipeline(&self.traverse_static_pipe);
            pass.set_bind_group(0, &bp.static_bind, &[]);
            pass.dispatch_workgroups(workgroups(active_bodies), 1, 1);
        }
    }

    fn build_morton_bind(&self, device: &wgpu::Device, src: &BindSources<'_>) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu bp morton bg"),
            layout: &self.morton_layout,
            entries: &[
                bind(0, src.params),
                bind(1, src.bodies.position()),
                bind(2, src.bodies.orientation()),
                bind(3, src.bodies.flags()),
                bind(4, src.bodies.shape()),
                bind(5, src.bodies.convex_vertices()),
                bind(6, src.bodies.aabb()),
                bind(7, src.morton_pairs),
                bind(8, src.counters),
            ],
        })
    }

    fn build_tree_bind(&self, device: &wgpu::Device, src: &BindSources<'_>) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu bp tree bg"),
            layout: &self.tree_layout,
            entries: &[
                bind(0, src.params),
                bind(1, src.morton_pairs),
                bind(2, src.nodes),
                bind(3, src.bodies.aabb()),
                bind(4, src.internal_aabbs),
                bind(5, src.refit_ready),
                bind(6, src.unfitted_nodes),
            ],
        })
    }

    fn build_traverse_bind(&self, device: &wgpu::Device, src: &BindSources<'_>) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu bp traverse bg"),
            layout: &self.traverse_layout,
            entries: &[
                bind(0, src.params),
                bind(1, src.morton_pairs),
                bind(2, src.nodes),
                bind(3, src.bodies.aabb()),
                bind(4, src.internal_aabbs),
                bind(5, src.refit_ready),
                bind(6, src.pair_out),
                bind(7, src.pair_meta),
            ],
        })
    }

    fn build_static_bind(&self, device: &wgpu::Device, src: &BindSources<'_>) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu bp static bg"),
            layout: &self.static_layout,
            entries: &[
                bind(0, src.params),
                bind(1, src.bodies.aabb()),
                bind(2, src.static_bvh.nodes()),
                bind(3, src.static_bvh.proxies()),
                bind(4, src.static_pair_out),
                bind(5, src.pair_meta),
            ],
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct BroadphasePrepared {
    pub(crate) active_bodies: u32,
    pub(crate) n_internal: u32,
    pub(crate) static_nodes: u32,
    pub(crate) refit_rounds: u32,
}

struct BindSources<'a> {
    params: &'a wgpu::Buffer,
    bodies: &'a GpuBodyBuffers,
    static_bvh: &'a GpuStaticBvhBuffers,
    morton_pairs: &'a wgpu::Buffer,
    counters: &'a wgpu::Buffer,
    nodes: &'a wgpu::Buffer,
    internal_aabbs: &'a wgpu::Buffer,
    refit_ready: &'a wgpu::Buffer,
    unfitted_nodes: &'a wgpu::Buffer,
    pair_out: &'a wgpu::Buffer,
    static_pair_out: &'a wgpu::Buffer,
    pair_meta: &'a wgpu::Buffer,
}

fn sort_plan(active_bodies: u32) -> SortUniform {
    let total_blocks = active_bodies.div_ceil(SORT_BLOCK_ITEMS).max(1);
    let num_tg = total_blocks.min(SORT_MAX_TG);
    let blocks_per_tg = total_blocks / num_tg;
    let extra_tg = total_blocks % num_tg;
    SortUniform {
        n: active_bodies,
        num_tg,
        blocks_per_tg,
        extra_tg,
    }
}

fn refit_split(n_internal: u32, refit_rounds: u32) -> (u32, u32) {
    let end_round = refit_rounds.min(n_internal);
    let par_cap = if n_internal <= 256 {
        0
    } else if n_internal <= 4096 {
        8
    } else {
        12
    };
    (end_round.min(par_cap), end_round)
}

fn workgroups(threads: u32) -> u32 {
    threads.div_ceil(WORKGROUP_SIZE).max(1)
}

fn ts_both(stamp: Option<(&GpuTimer, u32)>) -> Option<wgpu::ComputePassTimestampWrites<'_>> {
    stamp.map(|(timer, slot)| wgpu::ComputePassTimestampWrites {
        query_set: timer.query_set(),
        beginning_of_pass_write_index: Some(slot),
        end_of_pass_write_index: Some(slot + 1),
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

fn bytes_to_u32_vec(bytes: &[u8]) -> Result<Vec<u32>, GpuPhysicsError> {
    let (chunks, rest) = bytes.as_chunks::<4>();
    if !rest.is_empty() {
        return Err(GpuPhysicsError::ComputeUnavailable);
    }
    Ok(chunks.iter().copied().map(u32::from_le_bytes).collect())
}
