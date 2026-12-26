// SPDX-License-Identifier: MPL-2.0
//! Mesh-asset particles (`.vfx.ron` v8 `render.mesh`, ADR-7210, ADR-7261, ADR-7285).
//!
//! A [`crate::format::RenderMode::Mesh`] emitter with a `mesh` draws that registered mesh
//! ([`crate::scene::VfxLibrary::add_mesh`]) instead of the built-in cube. The first use of a
//! mesh uploads it once into its own vertex and index buffers: three vertices per triangle, each
//! `[x, y, z, slot]` plus that corner's normal (the slot is the one the emitter record holds in
//! `events.y`). The normals follow the mesh's [`crate::mesh_shape::MeshNormals`]: its own
//! per-vertex normals, computed area-weighted vertex normals split at creases, or the face
//! normal for a mesh registered as faceted.
//!
//! Each frame, after the simulation, a three-dispatch compute pass buckets the mesh list by
//! render-mesh slot (ADR-7261; slot 0 is the built-in cube, ADR-7285): `mesh_bucket_rank` gives
//! every entry its rank among the entries of its slot inside its 256-entry chunk and counts each
//! slot per chunk, `mesh_bucket_scan` turns the counts into each slot's start and each chunk's
//! offset inside it (and writes each slot's instance count into its indexed indirect argument
//! block), and `mesh_bucket_scatter` copies every entry to `start + chunk offset + rank`. The
//! scatter keeps the mesh list's back-to-front order inside every slot, and the result is the
//! same on every run (no atomics decide a position). An entry of a mesh that draws nothing is in
//! no bucket. The draw then issues one `draw_indexed_indirect` per slot over only that slot's
//! instances: the vertex shader reads the bucketed list (bound in place of the mesh list) at its
//! slot's start. The cube draws first, from its own 36-vertex buffer, with the mesh-asset
//! pipeline (never lit). With no registered mesh nothing of this runs and the cube pass walks
//! the mesh list, skipping other slots in the vertex shader.
//!
//! A mesh whose emitter is `lit` is shaded by the frame's sun and ambient (Lambert on the
//! interpolated normal; under a sky, the sky from above and the ground from below) on both
//! faces. Each instance is submitted back face then front face, and instances stay in the list's
//! back-to-front order, so a nearer instance's visible face lands over a farther instance. The
//! scene depth stays read-only. Opaque fragments (alpha at least 0.999) also write a private
//! depth target during simulation; the colour shader drops a fragment that sits behind a nearer
//! opaque mesh surface, which is what resolves two opaque meshes that cross. An unlit mesh keeps
//! the flat tint on both faces of its front instance.

use std::collections::HashMap;
use std::sync::Arc;

use regia_core::math::Vec3;
use regia_render::TrackedDevice;

use crate::mesh_shape::VfxMesh;

use super::layout::EmitterGpu;

/// Most distinct render meshes the GPU holds at once (slots `1..=MAX_RENDER_MESHES`).
pub const MAX_RENDER_MESHES: u32 = 64;

/// Most triangles one render mesh may have (a particle mesh is a shard, a rock, a leaf).
pub const MAX_RENDER_MESH_TRIANGLES: usize = 65_536;

/// The emitter-record slot (`EmitterGpu::events[1]`) of a mesh particle that draws nothing: its
/// mesh is not registered or was refused.
pub const RENDER_MESH_NONE: u32 = u32::MAX;

/// Bytes of one `draw_indexed_indirect` argument block (block `k` serves slot `k`).
const ARGS_STRIDE: u64 = 20;

/// Entries of one bucketing chunk (the rank and scatter workgroup size).
const BUCKET_CHUNK: u32 = 256;

/// Buckets per chunk: slot 0 (the built-in cube) and slots `1..=MAX_RENDER_MESHES`.
const BUCKETS: u32 = MAX_RENDER_MESHES + 1;

/// Vertices of the built-in cube (36: 12 triangles).
pub const CUBE_VERTICES: u32 = 36;

/// The built-in cube's corners, the shader's `cube_vert` list (`shaders::CUBE_VERT`): the vertex
/// buffer of the bucketed cube draw holds them times `0.5` (edge 1 before the particle size) with
/// slot 0. `vs_mesh_asset` recomputes a slot-0 corner from `cube_vert` and the vertex index with
/// the cube pass's very expression, so the bucketed cube rasterizes exactly what the cube pass
/// does.
const CUBE_CORNERS: [[f32; 3]; CUBE_VERTICES as usize] = [
    [-1.0, -1.0, -1.0],
    [1.0, -1.0, -1.0],
    [-1.0, 1.0, -1.0],
    [-1.0, 1.0, -1.0],
    [1.0, -1.0, -1.0],
    [1.0, 1.0, -1.0],
    [-1.0, -1.0, 1.0],
    [-1.0, 1.0, 1.0],
    [1.0, -1.0, 1.0],
    [-1.0, 1.0, 1.0],
    [1.0, 1.0, 1.0],
    [1.0, -1.0, 1.0],
    [-1.0, -1.0, -1.0],
    [-1.0, 1.0, -1.0],
    [-1.0, -1.0, 1.0],
    [-1.0, 1.0, -1.0],
    [-1.0, 1.0, 1.0],
    [-1.0, -1.0, 1.0],
    [1.0, -1.0, -1.0],
    [1.0, -1.0, 1.0],
    [1.0, 1.0, -1.0],
    [1.0, 1.0, -1.0],
    [1.0, -1.0, 1.0],
    [1.0, 1.0, 1.0],
    [-1.0, -1.0, -1.0],
    [1.0, -1.0, -1.0],
    [1.0, -1.0, 1.0],
    [-1.0, -1.0, -1.0],
    [1.0, -1.0, 1.0],
    [-1.0, -1.0, 1.0],
    [-1.0, 1.0, -1.0],
    [-1.0, 1.0, 1.0],
    [1.0, 1.0, -1.0],
    [-1.0, 1.0, -1.0],
    [1.0, 1.0, -1.0],
    [1.0, 1.0, 1.0],
];

/// Head entries of the bucketed list: `(start, count)` of slot `k` at entry `k`; the bucketed
/// entries follow.
pub(crate) const BUCKET_HEAD: u32 = BUCKETS;

/// `vec4` words of one emitter record, and the word that holds `events`.
const EMITTER_VEC4S: usize = std::mem::size_of::<EmitterGpu>() / 16;
const EMITTER_EVENTS_VEC4: usize = std::mem::offset_of!(EmitterGpu, events) / 16;
const _: () = assert!(std::mem::size_of::<EmitterGpu>().is_multiple_of(16));
const _: () = assert!(std::mem::offset_of!(EmitterGpu, events).is_multiple_of(16));

/// The mesh-list bucketing kernels. `sort_n` (the list region size) is a pipeline override; the
/// mesh list is `lists[2 sort_n ..]`, its length `counters[2]`, capped by `bound.x` (the CPU's
/// upper bound of live mesh particles, which also sizes the dispatch). Bucket 0 is the built-in
/// cube; an entry whose mesh draws nothing (`RENDER_MESH_NONE`) gets the out-of-range bucket
/// `BUCKETS` and is neither counted nor scattered.
pub const MESH_BUCKET: &str = r#"
override sort_n: u32 = 64u;
// `mesh_draw::EMITTER_VEC4S` and `EMITTER_EVENTS_VEC4`: the emitter record as raw words.
override emitter_vec4s: u32 = 18u;
override emitter_events_vec4: u32 = 12u;

const CHUNK: u32 = 256u;
const BUCKETS: u32 = 65u;

@group(0) @binding(0) var<storage, read> counters: array<u32>;
@group(0) @binding(1) var<storage, read> lists: array<vec2<u32>>;
@group(0) @binding(2) var<storage, read> attrib: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> emitters: array<vec4<u32>>;
// Ranks `[0, sort_n)`, then the chunk table `[sort_n, sort_n + chunks × BUCKETS)`.
@group(0) @binding(4) var<storage, read_write> scratch: array<u32>;
// Head `(start, count)` per slot `[0, BUCKETS)`, then the bucketed entries.
@group(0) @binding(5) var<storage, read_write> buckets: array<vec2<u32>>;
// One `draw_indexed_indirect` block (5 words) per slot `0..BUCKETS`.
@group(0) @binding(6) var<storage, read_write> args: array<u32>;
@group(0) @binding(7) var<uniform> bound: vec4<u32>;
// The same blocks for the per-instance face draw: index count copied from `args`, instance
// count twice `args` (back face, then front face, per particle). The test-facing `args`
// instance count stays the particle count.
@group(0) @binding(8) var<storage, read_write> face_args: array<u32>;

var<workgroup> wg_slot: array<u32, 256>;
var<workgroup> wg_count: u32;
var<workgroup> wg_total: array<u32, 65>;

fn live_count() -> u32 {
    return min(min(counters[2u], bound.x), sort_n);
}

// The bucket of mesh-list entry `i`: its render-mesh slot (0: the built-in cube), or `BUCKETS`
// (no bucket) for a mesh that draws nothing (`RENDER_MESH_NONE`).
fn slot_of(i: u32) -> u32 {
    let p = lists[2u * sort_n + i].y;
    let e = u32(attrib[p].w);
    let s = emitters[e * emitter_vec4s + emitter_events_vec4].y;
    return select(BUCKETS, s, s < BUCKETS);
}

@compute @workgroup_size(256)
fn mesh_bucket_rank(
    @builtin(workgroup_id) wg: vec3<u32>,
    @builtin(local_invocation_index) t: u32,
) {
    if (t == 0u) {
        wg_count = live_count();
    }
    let count = workgroupUniformLoad(&wg_count);
    let start = wg.x * CHUNK;
    if (start >= count) {
        return;
    }
    let i = start + t;
    var slot = BUCKETS;
    if (i < count) {
        slot = slot_of(i);
    }
    wg_slot[t] = slot;
    workgroupBarrier();
    // Rank among the earlier entries of the same slot in this chunk (stable).
    var rank = 0u;
    for (var j = 0u; j < t; j = j + 1u) {
        rank = rank + select(0u, 1u, wg_slot[j] == slot);
    }
    if (slot < BUCKETS) {
        scratch[i] = rank;
    }
    // Thread b counts slot b in this chunk (entries past the list have no bucket).
    if (t < BUCKETS) {
        var n = 0u;
        for (var j = 0u; j < CHUNK; j = j + 1u) {
            n = n + select(0u, 1u, wg_slot[j] == t);
        }
        scratch[sort_n + wg.x * BUCKETS + t] = n;
    }
}

// One thread per slot (`BUCKETS`), slot 0 the cube.
@compute @workgroup_size(65)
fn mesh_bucket_scan(@builtin(local_invocation_index) t: u32) {
    if (t == 0u) {
        wg_count = live_count();
    }
    // Uniform, so the loop below ends in uniform control flow before the barrier.
    let count = workgroupUniformLoad(&wg_count);
    let chunks = (count + CHUNK - 1u) / CHUNK;
    let b = t;
    // Each chunk's offset inside slot b, in chunk order.
    var total = 0u;
    for (var c = 0u; c < chunks; c = c + 1u) {
        let k = sort_n + c * BUCKETS + b;
        let n = scratch[k];
        scratch[k] = total;
        total = total + n;
    }
    wg_total[t] = total;
    workgroupBarrier();
    var start = 0u;
    for (var j = 0u; j < t; j = j + 1u) {
        start = start + wg_total[j];
    }
    buckets[b] = vec2<u32>(start, total);
    let base = t * 5u;
    args[base + 1u] = total;
    face_args[base + 0u] = args[base + 0u];
    face_args[base + 1u] = total * 2u;
    face_args[base + 2u] = 0u;
    face_args[base + 3u] = 0u;
    face_args[base + 4u] = 0u;
}

@compute @workgroup_size(256)
fn mesh_bucket_scatter(
    @builtin(workgroup_id) wg: vec3<u32>,
    @builtin(local_invocation_index) t: u32,
) {
    let i = wg.x * CHUNK + t;
    if (i >= live_count()) {
        return;
    }
    let s = slot_of(i);
    if (s >= BUCKETS) {
        return;
    }
    let dst = buckets[s].x + scratch[sort_n + wg.x * BUCKETS + s] + scratch[i];
    buckets[BUCKETS + dst] = lists[2u * sort_n + i];
}
"#;

/// Why the GPU refused a render mesh (the agent reports these as `bad_mesh`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RenderMeshRefusal {
    /// Every slot is taken.
    #[error("render mesh slots full ({MAX_RENDER_MESHES})")]
    SlotsFull,
    /// More triangles than a particle mesh may draw.
    #[error("render mesh has {0} triangles, more than {MAX_RENDER_MESH_TRIANGLES}")]
    TooManyTriangles(usize),
}

/// One registered mesh's draw on the last simulated frame ([`super::VfxGpu::read_render_mesh_draws`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderMeshDraw {
    /// The registered name (`render.mesh`).
    pub mesh: String,
    /// Its render-mesh slot (`1..=`[`MAX_RENDER_MESHES`]).
    pub slot: u32,
    /// The normals a lit particle shades it with.
    pub normals: crate::mesh_shape::MeshNormals,
    /// Indices one instance draws (three per triangle).
    pub indices: u32,
    /// Instances the draw covers: that mesh's live particles, nothing else.
    pub instances: u32,
}

/// The built-in cube's draw on the last simulated frame ([`super::VfxGpu::read_cube_draw`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CubeDraw {
    /// Vertices one cube instance draws (36).
    pub vertices: u32,
    /// Instances the draw covers.
    pub instances: u32,
    /// The cube drew from its bucket of the mesh list (render-mesh slot 0, only while a render
    /// mesh is registered); `false`: the cube pass walked the whole mesh list.
    pub bucketed: bool,
}

/// Reads `size` bytes of `buffer` from `offset` as words (blocks; tests and the agent). `None`
/// when the read fails.
pub(crate) fn read_words(
    device: &TrackedDevice,
    queue: &wgpu::Queue,
    buffer: &wgpu::Buffer,
    offset: u64,
    size: u64,
) -> Option<Vec<u32>> {
    let staging = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("vfx draw args read"),
        size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_buffer_to_buffer(buffer, offset, &staging, 0, size);
    queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    let slice = staging.slice(..);
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    let words: Option<Vec<u32>> = (|| {
        device.poll(wgpu::PollType::wait_indefinitely()).ok()?;
        rx.recv().ok()?.ok()?;
        let data = slice.get_mapped_range().ok()?;
        Some(bytemuck::cast_slice::<u8, u32>(&data[..]).to_vec())
    })();
    staging.unmap();
    words
}

/// One uploaded render mesh.
struct RenderMeshGpu {
    /// The library mesh it was built from (a re-registered name uploads again; `None`: the
    /// built-in cube).
    source: Option<Arc<VfxMesh>>,
    vertices: wgpu::Buffer,
    indices: wgpu::Buffer,
    index_count: u32,
}

/// The bucketing kernels, built with the context (no compile on the frame path).
pub(crate) struct BucketPipes {
    bgl: wgpu::BindGroupLayout,
    rank: wgpu::ComputePipeline,
    scan: wgpu::ComputePipeline,
    scatter: wgpu::ComputePipeline,
}

impl BucketPipes {
    /// Compiles the three kernels for a list region of `sort_n` entries.
    pub(crate) fn new(device: &TrackedDevice, sort_n: u32) -> Self {
        let storage = |binding: u32, read_only: bool| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("vfx mesh bucket bgl"),
            entries: &[
                storage(0, true),
                storage(1, true),
                storage(2, true),
                storage(3, true),
                storage(4, false),
                storage(5, false),
                storage(6, false),
                wgpu::BindGroupLayoutEntry {
                    binding: 7,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                storage(8, false),
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("vfx mesh bucket layout"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("vfx mesh bucket"),
            source: wgpu::ShaderSource::Wgsl(MESH_BUCKET.into()),
        });
        let constants = [
            ("sort_n", f64::from(sort_n)),
            ("emitter_vec4s", EMITTER_VEC4S as f64),
            ("emitter_events_vec4", EMITTER_EVENTS_VEC4 as f64),
        ];
        let pipe = |label: &str, entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(label),
                layout: Some(&layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions {
                    constants: &constants,
                    ..Default::default()
                },
                cache: regia_render::pipeline_cache::cache_for(device).as_deref(),
            })
        };
        Self {
            rank: pipe("vfx mesh bucket rank", "mesh_bucket_rank"),
            scan: pipe("vfx mesh bucket scan", "mesh_bucket_scan"),
            scatter: pipe("vfx mesh bucket scatter", "mesh_bucket_scatter"),
            bgl,
        }
    }
}

/// The simulation buffers the bucketing reads.
pub(crate) struct BucketInputs<'a> {
    pub(crate) counters: &'a wgpu::Buffer,
    pub(crate) lists: &'a wgpu::Buffer,
    pub(crate) attrib: &'a wgpu::Buffer,
    pub(crate) emitters: &'a wgpu::Buffer,
}

/// The per-context buffers of the mesh-asset draw, created with the first registered mesh.
struct BucketGpu {
    /// Head `(start, count)` per slot, then the bucketed list (bound as the mesh-asset
    /// pipeline's `lists`).
    buckets: wgpu::Buffer,
    /// One indexed indirect block per slot (block 0: the cube): index count (written at
    /// upload), instance count (written by the scan every frame), zeros.
    args: wgpu::Buffer,
    /// Per-instance face draw: the same index counts, instance count twice the particle count
    /// (back face then front face). Not what [`RenderMeshDraw::instances`] reports.
    face_args: wgpu::Buffer,
    /// The built-in cube as slot 0's mesh ([`CUBE_CORNERS`], zero normals).
    cube: RenderMeshGpu,
    /// `x`: the live mesh-particle bound of this frame.
    bound: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    /// The bound last written, so an unchanged frame writes nothing.
    last_bound: Option<u32>,
}

/// The render meshes uploaded so far, their indirect arguments and the bucketing state.
pub(crate) struct RenderMeshes {
    by_name: HashMap<String, u32>,
    /// Slot `k` is `meshes[k - 1]`.
    meshes: Vec<RenderMeshGpu>,
    pipes: BucketPipes,
    sort_n: u32,
    gpu: Option<BucketGpu>,
}

impl RenderMeshes {
    pub(crate) fn new(device: &TrackedDevice, sort_n: u32) -> Self {
        Self {
            by_name: HashMap::new(),
            meshes: Vec::new(),
            pipes: BucketPipes::new(device, sort_n),
            sort_n,
            gpu: None,
        }
    }

    /// Registered render meshes.
    pub(crate) fn len(&self) -> u32 {
        self.meshes.len() as u32
    }

    /// No render mesh is registered (the common case: nothing to draw).
    pub(crate) fn is_empty(&self) -> bool {
        self.meshes.is_empty()
    }

    /// The largest vertex distance of every slot's mesh, indexed by slot (`0` and the slots no
    /// mesh holds read the built-in cube's corner): the GPU bounds reduction's table
    /// ([`crate::bounds::mesh_extent`]).
    pub(crate) fn radii(&self) -> [f32; MAX_RENDER_MESHES as usize + 1] {
        let mut out = [crate::bounds::CUBE_CORNER; MAX_RENDER_MESHES as usize + 1];
        for (slot, mesh) in self.meshes.iter().enumerate() {
            // A slot built from the built-in cube (`source: None`) reads the cube's corner.
            out[slot + 1] = mesh
                .source
                .as_ref()
                .map_or(crate::bounds::CUBE_CORNER, |source| source.radius());
        }
        out
    }

    /// Index count of slot `slot` (1-based), if uploaded.
    pub(crate) fn index_count(&self, slot: u32) -> Option<u32> {
        let index = slot.checked_sub(1)? as usize;
        self.meshes.get(index).map(|m| m.index_count)
    }

    /// The bucketed list, once a mesh is registered (the mesh-asset render bind group binds it
    /// in place of the particle lists).
    pub(crate) fn bucket_buffer(&self) -> Option<&wgpu::Buffer> {
        self.gpu.as_ref().map(|g| &g.buckets)
    }

    /// The bucketing runs (a mesh is registered and its buffers exist): the cube then draws
    /// from slot 0's bucket in [`Self::draw`], not in the cube pass.
    pub(crate) fn bucketed(&self) -> bool {
        self.gpu.is_some() && !self.meshes.is_empty()
    }

    /// The slot of `name`, uploading `mesh` on first use (or when the library replaced it).
    pub(crate) fn slot(
        &mut self,
        device: &TrackedDevice,
        queue: &wgpu::Queue,
        name: &str,
        mesh: &Arc<VfxMesh>,
    ) -> Result<u32, RenderMeshRefusal> {
        if let Some(&slot) = self.by_name.get(name) {
            let index = (slot - 1) as usize;
            if self.meshes[index]
                .source
                .as_ref()
                .is_some_and(|source| Arc::ptr_eq(source, mesh))
            {
                return Ok(slot);
            }
            let gpu = upload(device, queue, slot, mesh)?;
            self.write_args(queue, slot, gpu.index_count);
            self.meshes[index] = gpu;
            return Ok(slot);
        }
        if self.meshes.len() as u32 >= MAX_RENDER_MESHES {
            return Err(RenderMeshRefusal::SlotsFull);
        }
        let slot = self.meshes.len() as u32 + 1;
        let gpu = upload(device, queue, slot, mesh)?;
        let index_count = gpu.index_count;
        self.meshes.push(gpu);
        self.by_name.insert(name.to_string(), slot);
        self.write_args(queue, slot, index_count);
        Ok(slot)
    }

    /// Writes slot `slot`'s static argument words (index count; the instance count is written
    /// per frame by the scan, the rest is zero).
    fn write_args(&mut self, queue: &wgpu::Queue, slot: u32, index_count: u32) {
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        queue.write_buffer(
            &gpu.args,
            u64::from(slot) * ARGS_STRIDE,
            bytemuck::bytes_of(&index_count),
        );
    }

    /// Creates the bucketing buffers on the first registered mesh. Returns `true` when it did
    /// (the caller then builds the mesh-asset render bind group).
    pub(crate) fn ensure_buffers(
        &mut self,
        device: &TrackedDevice,
        queue: &wgpu::Queue,
        inputs: &BucketInputs<'_>,
    ) -> bool {
        if self.gpu.is_some() || self.meshes.is_empty() {
            return false;
        }
        let _span = tracing::info_span!("vfx_render_mesh_buffers", sort_n = self.sort_n).entered();
        let chunks = self.sort_n.div_ceil(BUCKET_CHUNK);
        let buffer = |label: &str, size: u64, usage: wgpu::BufferUsages| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let storage = wgpu::BufferUsages::STORAGE;
        let scratch = buffer(
            "vfx render mesh scratch",
            (u64::from(self.sort_n) + u64::from(chunks) * u64::from(BUCKETS)) * 4,
            storage,
        );
        let buckets = buffer(
            "vfx render mesh buckets",
            (u64::from(BUCKET_HEAD) + u64::from(self.sort_n)) * 8,
            storage | wgpu::BufferUsages::COPY_SRC,
        );
        let args = buffer(
            "vfx render mesh args",
            u64::from(BUCKETS) * ARGS_STRIDE,
            storage
                | wgpu::BufferUsages::INDIRECT
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
        );
        let face_args = buffer(
            "vfx render mesh face args",
            u64::from(BUCKETS) * ARGS_STRIDE,
            storage | wgpu::BufferUsages::INDIRECT,
        );
        let bound = buffer(
            "vfx render mesh bound",
            16,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        fn entry(binding: u32, buf: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
            wgpu::BindGroupEntry {
                binding,
                resource: buf.as_entire_binding(),
            }
        }
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vfx mesh bucket bg"),
            layout: &self.pipes.bgl,
            entries: &[
                entry(0, inputs.counters),
                entry(1, inputs.lists),
                entry(2, inputs.attrib),
                entry(3, inputs.emitters),
                entry(4, &scratch),
                entry(5, &buckets),
                entry(6, &args),
                entry(7, &bound),
                entry(8, &face_args),
            ],
        });
        let cube_vertices: Vec<MeshVertex> = CUBE_CORNERS
            .iter()
            .map(|c| {
                let mut v = [0.0; VERTEX_FLOATS];
                v[..3].copy_from_slice(&[c[0] * 0.5, c[1] * 0.5, c[2] * 0.5]);
                v[12..16].copy_from_slice(&[1.0; 4]);
                v
            })
            .collect();
        let cube = upload_vertices(device, queue, None, &cube_vertices);
        self.gpu = Some(BucketGpu {
            buckets,
            args,
            face_args,
            cube,
            bound,
            bind_group,
            last_bound: None,
        });
        self.write_args(queue, 0, CUBE_VERTICES);
        let counts: Vec<u32> = self.meshes.iter().map(|m| m.index_count).collect();
        for (index, count) in counts.into_iter().enumerate() {
            self.write_args(queue, index as u32 + 1, count);
        }
        true
    }

    /// Records the bucketing of this frame's mesh list (after the simulation's
    /// `prepare_indirect`, in the same pass). `bound` is the upper bound of live mesh particles
    /// ([`super::VfxGpu::set_mesh_bound`]; 0 = none).
    pub(crate) fn record_buckets(
        &mut self,
        queue: &wgpu::Queue,
        pass: &mut wgpu::ComputePass<'_>,
        bound: u32,
    ) {
        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };
        let bound = bound.min(self.sort_n);
        if gpu.last_bound != Some(bound) {
            queue.write_buffer(&gpu.bound, 0, bytemuck::cast_slice(&[bound, 0u32, 0, 0]));
            gpu.last_bound = Some(bound);
        }
        let groups = bound.div_ceil(BUCKET_CHUNK);
        pass.set_bind_group(0, Some(&gpu.bind_group), &[]);
        if groups > 0 {
            pass.set_pipeline(&self.pipes.rank);
            pass.dispatch_workgroups(groups, 1, 1);
        }
        // The scan always runs: with no mesh particle it writes zero instances.
        pass.set_pipeline(&self.pipes.scan);
        pass.dispatch_workgroups(1, 1, 1);
        if groups > 0 {
            pass.set_pipeline(&self.pipes.scatter);
            pass.dispatch_workgroups(groups, 1, 1);
        }
    }

    /// Records the bucketed draws (bind groups 0 and 1 already set by the caller to the frame
    /// and the bucketed particle group). The built-in cube is first (slot 0, `front`, the
    /// test-facing instance count). Each registered mesh then draws from `face_args`: back face
    /// then front face of each instance. `occ` is bound as group 3 on that pipeline only.
    pub(crate) fn draw(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        front: &wgpu::RenderPipeline,
        faces: &wgpu::RenderPipeline,
        occ: &wgpu::BindGroup,
    ) {
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        pass.set_pipeline(front);
        bind_mesh(pass, &gpu.cube);
        pass.draw_indexed_indirect(&gpu.args, 0);
        // Group 3 belongs to `faces` only. Bind it after that pipeline is current; the cube
        // pipeline has three groups and rejects a fourth.
        self.draw_face_instances(pass, faces, Some(occ));
    }

    /// The same face instances as [`Self::draw`], without the cube and without group 3.
    /// The occlusion prepass uses this with a depth-only pipeline.
    pub(crate) fn draw_occlusion(&self, pass: &mut wgpu::RenderPass<'_>, pipeline: &wgpu::RenderPipeline) {
        self.draw_face_instances(pass, pipeline, None);
    }

    /// One indexed indirect draw per registered mesh over `face_args` (twice the particle count).
    /// `occ` is the face pipeline's private depth (group 3); the prepass passes `None`.
    fn draw_face_instances(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        pipeline: &wgpu::RenderPipeline,
        occ: Option<&wgpu::BindGroup>,
    ) {
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        pass.set_pipeline(pipeline);
        if let Some(occ) = occ {
            pass.set_bind_group(3, Some(occ), &[]);
        }
        for (index, mesh) in self.meshes.iter().enumerate() {
            let offset = (index as u64 + 1) * ARGS_STRIDE;
            bind_mesh(pass, mesh);
            pass.draw_indexed_indirect(&gpu.face_args, offset);
        }
    }

    /// The cube's bucketed draw of the last submitted frame (`None`: not bucketing, or the
    /// read failed).
    pub(crate) fn read_cube(&self, device: &TrackedDevice, queue: &wgpu::Queue) -> Option<CubeDraw> {
        if !self.bucketed() {
            return None;
        }
        let gpu = self.gpu.as_ref()?;
        let words = read_words(device, queue, &gpu.args, 0, ARGS_STRIDE)?;
        Some(CubeDraw {
            vertices: *words.first()?,
            instances: *words.get(1)?,
            bucketed: true,
        })
    }

    /// Reads every registered mesh's draw of the last submitted frame (blocks; tests and the
    /// agent). Empty with no registered mesh or when the read fails.
    pub(crate) fn read_draws(&self, device: &TrackedDevice, queue: &wgpu::Queue) -> Vec<RenderMeshDraw> {
        let Some(gpu) = self.gpu.as_ref() else {
            return Vec::new();
        };
        if self.meshes.is_empty() {
            return Vec::new();
        }
        // Block 0 is the cube; the meshes' blocks follow.
        let size = (u64::from(self.len()) + 1) * ARGS_STRIDE;
        let Some(words) = read_words(device, queue, &gpu.args, 0, size) else {
            return Vec::new();
        };
        let mut names: Vec<(&String, u32)> = self.by_name.iter().map(|(n, &s)| (n, s)).collect();
        names.sort_by_key(|(_, slot)| *slot);
        names
            .into_iter()
            .filter_map(|(name, slot)| {
                let block = words.get(slot as usize * 5..slot as usize * 5 + 2)?;
                let normals = self.meshes.get(slot as usize - 1)?.source.as_ref()?.normal_mode();
                Some(RenderMeshDraw {
                    mesh: name.clone(),
                    slot,
                    normals,
                    indices: block[0],
                    instances: block[1],
                })
            })
            .collect()
    }
}

/// Floats in one mesh-asset vertex ([`VERTEX_STRIDE`]).
pub(crate) const VERTEX_FLOATS: usize = 18;

/// One mesh-asset vertex: position and slot, the corner's normal (`w` unused), its tangent
/// (bitangent sign in `w`), its colour (RGBA, 1 when the mesh has none) and its texture
/// coordinate (v down the image, 0 when the mesh has none).
pub(crate) const VERTEX_STRIDE: u64 = (VERTEX_FLOATS * 4) as u64;

/// One vertex of the mesh-asset vertex buffer (see [`VERTEX_STRIDE`]).
type MeshVertex = [f32; VERTEX_FLOATS];

/// Each triangle's three vertices on their own: `[x, y, z, slot]`, `[nx, ny, nz, 0]`, the normal
/// by the mesh's [`crate::mesh_shape::MeshNormals`] ([`VfxMesh::corner_normals`]), then
/// `[tx, ty, tz, sign]`, `[r, g, b, a]` and `[u, v]`. A mesh with texture coordinates but no
/// tangents gets each triangle's tangent from its UVs ([`uv_tangent`]); a mesh without either
/// gets a zero tangent, which the shader reads as "no normal map".
fn mesh_vertices(mesh: &VfxMesh, slot: u32) -> Vec<MeshVertex> {
    let positions = mesh.positions();
    let normals = mesh.corner_normals();
    let uvs = mesh.uvs();
    let colors = mesh.colors();
    let tangents = mesh.tangents();
    let mut out = Vec::with_capacity(mesh.triangles().len() * 3);
    for (tri, corner) in mesh.triangles().iter().zip(&normals) {
        let corner_uv = |i: u32| uvs.and_then(|u| u.get(i as usize).copied()).unwrap_or([0.0; 2]);
        let face = if tangents.is_none() && uvs.is_some() {
            let p = |i: u32| positions.get(i as usize).copied().unwrap_or_default();
            uv_tangent(
                [p(tri[0]), p(tri[1]), p(tri[2])],
                [corner_uv(tri[0]), corner_uv(tri[1]), corner_uv(tri[2])],
            )
        } else {
            None
        };
        for (i, n) in tri.iter().zip(corner) {
            let p = positions.get(*i as usize).copied().unwrap_or_default();
            let tangent = match (tangents, face) {
                (Some(t), _) => t.get(*i as usize).copied().unwrap_or([0.0; 4]),
                (None, Some((t, b))) => orthonormal_tangent(*n, t, b),
                (None, None) => [0.0; 4],
            };
            let color = colors
                .and_then(|c| c.get(*i as usize).copied())
                .unwrap_or([1.0; 4]);
            let uv = corner_uv(*i);
            out.push([
                p.x,
                p.y,
                p.z,
                slot as f32,
                n.x,
                n.y,
                n.z,
                0.0,
                tangent[0],
                tangent[1],
                tangent[2],
                tangent[3],
                color[0],
                color[1],
                color[2],
                color[3],
                uv[0],
                uv[1],
            ]);
        }
    }
    out
}

/// A triangle's tangent (direction of +u) and image-up bitangent (direction of −v, texture rows
/// grow down) from its positions and UVs, by solving the edge equations
/// `e1 = Δu1 T + Δv1 B`, `e2 = Δu2 T + Δv2 B` (Lengyel, "Computing Tangent Space Basis Vectors
/// for an Arbitrary Mesh", 2001). `None` for a triangle whose UVs are degenerate.
fn uv_tangent(p: [Vec3; 3], uv: [[f32; 2]; 3]) -> Option<(Vec3, Vec3)> {
    let e1 = p[1] - p[0];
    let e2 = p[2] - p[0];
    let (du1, dv1) = (uv[1][0] - uv[0][0], uv[1][1] - uv[0][1]);
    let (du2, dv2) = (uv[2][0] - uv[0][0], uv[2][1] - uv[0][1]);
    let det = du1 * dv2 - du2 * dv1;
    if !det.is_finite() || det.abs() < 1e-12 {
        return None;
    }
    let r = 1.0 / det;
    let t = (e1 * dv2 - e2 * dv1) * r;
    let b_down = (e2 * du1 - e1 * du2) * r;
    (t.is_finite() && b_down.is_finite()).then_some((t, -b_down))
}

/// The tangent `t` made orthogonal to the corner normal `n` (Gram–Schmidt) and unit length, with
/// the sign that turns `cross(n, t)` into the image-up bitangent `b` in `w` (the glTF
/// convention). Zero when `t` is parallel to `n`.
fn orthonormal_tangent(n: Vec3, t: Vec3, b: Vec3) -> [f32; 4] {
    let ortho = t - n * n.dot(t);
    let len = ortho.length();
    if len.is_nan() || len <= 1e-8 {
        return [0.0; 4];
    }
    let t = ortho / len;
    let sign = if n.cross(t).dot(b) < 0.0 { -1.0 } else { 1.0 };
    [t.x, t.y, t.z, sign]
}

/// Uploads `mesh` as slot `slot`: three vertices per triangle (position, slot, corner normal)
/// and the sequential index list.
fn upload(
    device: &TrackedDevice,
    queue: &wgpu::Queue,
    slot: u32,
    mesh: &Arc<VfxMesh>,
) -> Result<RenderMeshGpu, RenderMeshRefusal> {
    let triangles = mesh.triangles();
    if triangles.len() > MAX_RENDER_MESH_TRIANGLES {
        return Err(RenderMeshRefusal::TooManyTriangles(triangles.len()));
    }
    let _span = tracing::info_span!("vfx_render_mesh_upload", triangles = triangles.len()).entered();
    let vertices = mesh_vertices(mesh, slot);
    Ok(upload_vertices(device, queue, Some(mesh), &vertices))
}

/// Creates the vertex buffer of `vertices` and its sequential index buffer. `source` is the
/// library mesh (`None`: the built-in cube).
fn upload_vertices(
    device: &TrackedDevice,
    queue: &wgpu::Queue,
    source: Option<&Arc<VfxMesh>>,
    vertices: &[MeshVertex],
) -> RenderMeshGpu {
    let indices: Vec<u32> = (0..vertices.len() as u32).collect();
    let buffer = |label: &str, bytes: &[u8], usage: wgpu::BufferUsages| {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: (bytes.len() as u64).max(4),
            usage: usage | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&buffer, 0, bytes);
        buffer
    };
    RenderMeshGpu {
        source: source.cloned(),
        vertices: buffer(
            "vfx render mesh vertices",
            bytemuck::cast_slice(vertices),
            wgpu::BufferUsages::VERTEX,
        ),
        indices: buffer(
            "vfx render mesh indices",
            bytemuck::cast_slice(&indices),
            wgpu::BufferUsages::INDEX,
        ),
        index_count: indices.len() as u32,
    }
}

fn bind_mesh(pass: &mut wgpu::RenderPass<'_>, mesh: &RenderMeshGpu) {
    pass.set_vertex_buffer(0, mesh.vertices.slice(..));
    pass.set_index_buffer(mesh.indices.slice(..), wgpu::IndexFormat::Uint32);
}

/// Which mesh-asset colour pipeline to build.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MeshAssetPipe {
    /// Bucketed cube (`vs_mesh_asset` / `fs_mesh`). Registered meshes do not use this draw.
    Front,
    /// Registered meshes: back face then front face of each instance (`vs_mesh_asset_faces` /
    /// `fs_mesh_faces`). The layout includes the private occlusion depth.
    Faces,
}

/// A mesh-asset colour pipeline of `format` (premultiplied alpha, scene depth tested and not
/// written). Built with the format's other effect pipelines ([`super::PipeSource::build`]).
pub(crate) fn build_pipeline(
    device: &TrackedDevice,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    which: MeshAssetPipe,
) -> wgpu::RenderPipeline {
    let premult_alpha = premult_alpha();
    let faces = which == MeshAssetPipe::Faces;
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(if faces {
            "vfx mesh-asset particles faces"
        } else {
            "vfx mesh-asset particles"
        }),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some(if faces {
                "vs_mesh_asset_faces"
            } else {
                "vs_mesh_asset"
            }),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: VERTEX_STRIDE,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &wgpu::vertex_attr_array![
                    0 => Float32x4,
                    1 => Float32x4,
                    2 => Float32x4,
                    3 => Float32x4,
                    4 => Float32x2
                ],
            })],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(if faces { "fs_mesh_faces" } else { "fs_mesh" }),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(premult_alpha),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: Some(depth_state(false)),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: regia_render::pipeline_cache::cache_for(&device).as_deref(),
    })
}

/// Depth-only pipeline for the opaque mesh prepass (`vs_mesh_asset_faces` / `fs_mesh_occ`).
/// Writes its own depth target. The scene depth is sampled, not written.
pub(crate) fn build_occlusion_pipeline(
    device: &TrackedDevice,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("vfx mesh-asset occlusion"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_mesh_asset_faces"),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: VERTEX_STRIDE,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &wgpu::vertex_attr_array![
                    0 => Float32x4,
                    1 => Float32x4,
                    2 => Float32x4,
                    3 => Float32x4,
                    4 => Float32x2
                ],
            })],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some("fs_mesh_occ"),
            targets: &[],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: Some(depth_state(true)),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: regia_render::pipeline_cache::cache_for(&device).as_deref(),
    })
}

fn premult_alpha() -> wgpu::BlendState {
    wgpu::BlendState {
        color: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        },
        alpha: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        },
    }
}

fn depth_state(write: bool) -> wgpu::DepthStencilState {
    wgpu::DepthStencilState {
        format: wgpu::TextureFormat::Depth32Float,
        depth_write_enabled: Some(write),
        depth_compare: Some(wgpu::CompareFunction::LessEqual),
        stencil: wgpu::StencilState::default(),
        bias: wgpu::DepthBiasState::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bucket_kernel_reads_the_emitter_record_where_the_layout_puts_it() {
        assert_eq!(EMITTER_VEC4S, 18);
        assert_eq!(EMITTER_EVENTS_VEC4, 12);
        assert!(MESH_BUCKET.contains("override emitter_vec4s: u32 = 18u;"));
        assert!(MESH_BUCKET.contains("override emitter_events_vec4: u32 = 12u;"));
        assert!(MESH_BUCKET.contains(&format!("const BUCKETS: u32 = {BUCKETS}u;")));
        assert!(MESH_BUCKET.contains(&format!("const CHUNK: u32 = {BUCKET_CHUNK}u;")));
        // The scan's 65 threads serve slots 0 (the cube) ..=64.
        assert_eq!(MAX_RENDER_MESHES, 64);
        assert!(MESH_BUCKET.contains(&format!("@workgroup_size({BUCKETS})")));
        assert!(MESH_BUCKET.contains(&format!("array<u32, {BUCKETS}>")));
    }

    /// The bucketed cube's vertex buffer is the cube pass's `cube_vert` list, vertex for vertex.
    #[test]
    fn the_cube_corners_match_the_shader_cube() {
        let wgsl = super::super::shaders::CUBE_VERT;
        let corners: Vec<[f32; 3]> = wgsl
            .lines()
            .filter_map(|line| {
                let inner = line.split("vec3<f32>(").nth(1)?.split(')').next()?;
                let v: Vec<f32> = inner.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                Some([*v.first()?, *v.get(1)?, *v.get(2)?])
            })
            .collect();
        assert_eq!(corners.len(), CUBE_VERTICES as usize);
        assert_eq!(corners, CUBE_CORNERS.to_vec());
    }

    #[test]
    fn mesh_vertices_carry_smooth_or_faceted_corner_normals() {
        use crate::mesh_shape::MeshNormals;
        // Two triangles folded 30° along the x axis: smooth blends the shared edge, faceted
        // keeps the face normals.
        let (s, c) = 30f32.to_radians().sin_cos();
        let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, -c, s]];
        let indices = [0, 1, 2, 0, 3, 1];
        let smooth = VfxMesh::from_triangles(&positions, &indices).expect("fold");
        assert_eq!(smooth.normal_mode(), MeshNormals::Smooth);
        let v = mesh_vertices(&smooth, 1);
        // Vertex 0 of the first triangle sits on the fold: its normal is between the faces.
        let n = regia_core::math::Vec3::new(v[0][4], v[0][5], v[0][6]);
        assert!((n.length() - 1.0).abs() < 1e-5);
        assert!(n.z < 0.999 && n.z > 0.9, "blended across the fold: {n}");
        let faceted = mesh_vertices(&smooth.clone().faceted(), 1);
        assert_eq!(faceted[0][4..7], [0.0, 0.0, 1.0], "faceted keeps the face normal");
    }

    #[test]
    fn flat_vertices_carry_the_slot_and_the_outward_face_normal() {
        let mesh = VfxMesh::from_triangles(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], &[0, 1, 2])
            .expect("triangle");
        let v = mesh_vertices(&mesh, 3);
        assert_eq!(v.len(), 3);
        for (i, p) in [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]
            .iter()
            .enumerate()
        {
            assert_eq!(v[i][..3], p[..]);
            assert_eq!(v[i][3], 3.0, "slot in w");
            assert_eq!(
                v[i][4..8],
                [0.0, 0.0, 1.0, 0.0],
                "counter-clockwise from +z faces +z"
            );
            assert_eq!(v[i][8..12], [0.0; 4], "no UVs: no tangent");
            assert_eq!(v[i][12..16], [1.0; 4], "no colours: white");
            assert_eq!(v[i][16..], [0.0; 2], "no UVs: zero");
        }
    }

    #[test]
    fn mesh_vertices_carry_uvs_colours_and_derived_tangents() {
        // A quad in the xy plane facing +z, u along +x and v down the image (along −y).
        let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]];
        let mesh = VfxMesh::from_triangles(&positions, &[0, 1, 2, 0, 2, 3])
            .expect("quad")
            .with_uvs(&[[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]])
            .expect("uvs")
            .with_colors(&[
                [1.0, 0.0, 0.0, 1.0],
                [0.0, 1.0, 0.0, 1.0],
                [0.0, 0.0, 1.0, 1.0],
                [1.0; 4],
            ])
            .expect("colours");
        let v = mesh_vertices(&mesh, 2);
        assert_eq!(v.len(), 6);
        assert_eq!(v[1][16..], [1.0, 1.0], "corner 1's uv");
        assert_eq!(v[1][12..16], [0.0, 1.0, 0.0, 1.0], "corner 1's colour");
        for vertex in &v {
            // Tangent +x (u grows along x); cross(+z, +x) = +y is up the image: sign +1.
            let t = &vertex[8..12];
            assert!(
                (t[0] - 1.0).abs() < 1e-5 && t[1].abs() < 1e-5 && t[2].abs() < 1e-5,
                "{t:?}"
            );
            assert_eq!(t[3], 1.0);
        }
        // Mirrored UVs (u along −x) flip the tangent and keep the bitangent: sign −1.
        let mirrored = VfxMesh::from_triangles(&positions, &[0, 1, 2])
            .expect("tri")
            .with_uvs(&[[1.0, 1.0], [0.0, 1.0], [0.0, 0.0], [1.0, 0.0]])
            .expect("uvs");
        let m = mesh_vertices(&mirrored, 1);
        assert!((m[0][8] + 1.0).abs() < 1e-5, "{:?}", &m[0][8..12]);
        assert_eq!(m[0][11], -1.0);
    }

    #[test]
    fn explicit_tangents_pass_through_and_degenerate_uvs_give_none() {
        let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let mesh = VfxMesh::from_triangles(&positions, &[0, 1, 2])
            .expect("tri")
            .with_uvs(&[[0.0; 2]; 3])
            .expect("uvs");
        assert!(mesh_vertices(&mesh, 1).iter().all(|v| v[8..12] == [0.0; 4]));
        let tangent = [0.0, 1.0, 0.0, -1.0];
        let explicit = mesh.with_tangents(&[tangent; 3]).expect("tangents");
        assert!(mesh_vertices(&explicit, 1).iter().all(|v| v[8..12] == tangent));
    }
}
