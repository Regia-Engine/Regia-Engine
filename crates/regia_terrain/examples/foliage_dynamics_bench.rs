// SPDX-License-Identifier: MPL-2.0
//! The per-tier acceptance bench of foliage dynamics (spec 141 § 15.1, work item
//! v09-foliage-acceptance): fills one tier's capacity row with the **production** passes and
//! prints each pass's GPU time from timestamps, the tier's total and its bar.
//!
//! Passes, in frame order (spec 141 § 2), each between timestamped marker passes:
//!
//! 1. **Wind** (`WindFieldGpu::update`): the tier's near volume (refreshed once) and the coarse
//!    level (128 × 8 × 128 × 16 m, refreshed every 15 ticks, so its time counts 1/15 per tick). A
//!    tier that refreshes every second tick (Deck, iOS, Android) counts half a refresh per tick.
//! 2. **Modal step** and 3. **bone rebuild** (`FoliageModalGpu`, its own stamps): the tier's T1
//!    plants × modes and bones, 8 species sorted by species, one simulation tick per frame, the
//!    tier's pushers as point forces on the modal step.
//! 4. **Bounds** (`FoliageBoundsGpu`): 8 cluster groups per T1 plant reading the bone buffer.
//! 5. **Trample** (the production `grass_trample.wgsl`, `cs_prepare` + `cs_stamp`): the tier's
//!    window and texel, one stamp per pusher per tick (one of them a vehicle's 4 m × 1 m capsule),
//!    the window scrolling one texel per frame so the prepare pass runs every frame (worst case).
//!
//! Not in the GPU total, printed as context: T2 contact runs on the CPU in this build
//! (`foliage_dynamics::contact`), grass blades are a vertex-stage cost (`grass_cost` with
//! `GRASS_COST_TRAMPLE=1`), and the CPU wind mirror is timed for 16 gameplay samples per tick.
//!
//! ```text
//! cargo run --release -p regia_terrain --example foliage_dynamics_bench -- [tier|all] [--verify]
//! ```
//!
//! Tiers: `desktop-high`, `desktop-low`, `macos`, `deck`, `ios`, `android`, `all` (default: `all`).
//! Knobs (environment): `FOLIAGE_BATCH` (dispatches per timed pass, divided out; default 16, 1 on
//! a CPU adapter: some drivers stamp a small pass as nearly free), `FOLIAGE_REPS` (timed frames,
//! median printed, 99th percentile in the row line; default 32), `FOLIAGE_TOPOLOGY` (`tree`, the default: a binary branching
//! skeleton, depth 4 at 16 bones; `chain`: one stem, depth `B − 1`, the bone pass's worst case,
//! since it composes each bone's chain to the root). Adapter: `REGIA_GPU_INDEX` / `REGIA_GPU_NAME`. One
//! `FOLIAGE_BENCH_ROW` line per tier is the machine-readable result. A missing or invalid
//! interval makes the total `UNMEASURED`, never a zero-cost success. `--verify` also reports whether
//! the bounds pass produced finite output (a diagnostic, not a numerical assertion).
//!
//! Measurement only: a batched frame's state is not a simulation result. Original code (spec 141
//! § 17).

use std::time::Instant;

use regia_core::math::Vec3;
use regia_render::RenderDevice;
use regia_render::foliage_dynamics::gpu::{FoliageModalGpu, timestamp_interval_ms};
use regia_render::foliage_dynamics::runtime::{ModalBank, PlantInput, PointForce, SpeciesTable};
use regia_render::foliage_dynamics::{
    BoundsSlot, ClusterGroupBounds, ClusterMotionTable, FoliageBoundsGpu, NO_PARENT, PlantBone,
    PlantCylinder, PlantDynamics, PlantMode, PlantRuntimeParams, VertexBinding, WindFieldGpu,
    WindVolumeConfig, pack_cluster_tables, perpendicular_axes,
};
use regia_scene::wind_field::{GustFront, WindField, WindSource, WindSourceInstance, WindSourceKind};

/// Cluster groups per T1 plant the bounds pass writes (spec 141 § 8.1: at most 8).
const GROUPS: usize = 8;
/// Species in the bank (the dispatch is sorted by species, § 15.3).
const SPECIES: usize = 8;
/// Vertices per bone of the synthetic plant (only the bounds tables read them).
const VERTS_PER_BONE: usize = 6;

/// One row of spec 141 § 15.1.
#[derive(Clone, Copy, Debug)]
struct Tier {
    name: &'static str,
    plants: usize,
    modes: usize,
    bones_per_plant: usize,
    t2: usize,
    pushers: usize,
    blades: usize,
    trample_side: u32,
    trample_texel_m: f32,
    volume: WindVolumeConfig,
    budget_ms: f64,
}

const TIERS: [Tier; 6] = [
    Tier {
        name: "desktop-high",
        plants: 65_536,
        modes: 16,
        bones_per_plant: 16,
        t2: 1024,
        pushers: 64,
        blades: 4 << 20,
        trample_side: 512,
        trample_texel_m: 0.125,
        volume: WindVolumeConfig::DESKTOP_HIGH,
        budget_ms: 0.35,
    },
    Tier {
        name: "desktop-low",
        plants: 16_384,
        modes: 8,
        bones_per_plant: 16,
        t2: 256,
        pushers: 32,
        blades: 1 << 20,
        trample_side: 256,
        trample_texel_m: 0.25,
        volume: WindVolumeConfig::DESKTOP_LOW,
        budget_ms: 0.40,
    },
    Tier {
        name: "macos",
        plants: 16_384,
        modes: 8,
        bones_per_plant: 16,
        t2: 256,
        pushers: 32,
        blades: 1 << 20,
        trample_side: 256,
        trample_texel_m: 0.25,
        volume: WindVolumeConfig::DESKTOP_LOW,
        budget_ms: 0.40,
    },
    Tier {
        name: "deck",
        plants: 8_192,
        modes: 8,
        bones_per_plant: 8,
        t2: 128,
        pushers: 16,
        blades: 512 << 10,
        trample_side: 256,
        trample_texel_m: 0.25,
        volume: WindVolumeConfig::DECK,
        budget_ms: 0.50,
    },
    Tier {
        name: "ios",
        plants: 4_096,
        modes: 4,
        bones_per_plant: 8,
        t2: 64,
        pushers: 8,
        blades: 256 << 10,
        trample_side: 128,
        trample_texel_m: 0.25,
        volume: WindVolumeConfig::MOBILE,
        budget_ms: 0.50,
    },
    Tier {
        name: "android",
        plants: 2_048,
        modes: 4,
        bones_per_plant: 8,
        t2: 32,
        pushers: 8,
        blades: 128 << 10,
        trample_side: 128,
        trample_texel_m: 0.25,
        volume: WindVolumeConfig::MOBILE,
        budget_ms: 0.60,
    },
];

fn env_or<T: std::str::FromStr>(name: &str, default: T) -> T {
    regia_core::brand::env_var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// How the synthetic plant's bones connect. The bone pass composes each bone's chain up to the
/// root, so its cost grows with the depth: `Tree` (a binary branching skeleton, bone `b`'s
/// parent `(b − 1) / 2`, depth `⌊log2(B)⌋`: 3 at 8 bones, 4 at 16) is the default; `Chain` (one
/// stem of `B` bones, depth `B − 1`) is the worst case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Topology {
    Tree,
    Chain,
}

impl Topology {
    fn parent(self, b: usize) -> Option<usize> {
        match (self, b) {
            (_, 0) => None,
            (Self::Tree, b) => Some((b - 1) / 2),
            (Self::Chain, b) => Some(b - 1),
        }
    }

    fn depth(self, b: usize) -> usize {
        match self {
            Self::Tree => (usize::BITS - (b + 1).leading_zeros() - 1) as usize,
            Self::Chain => b,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::Chain => "chain",
        }
    }
}

/// A plant of `nb` bones connected by `topology` (2 m from root to the deepest tip), `nk`
/// synthetic modes, four wind samples and `VERTS_PER_BONE` bound vertices per bone (the bounds
/// tables need a binding per vertex).
fn bench_plant(nb: usize, nk: usize, f0: f32, topology: Topology) -> (PlantDynamics, Vec<[f32; 3]>) {
    let max_depth = (0..nb).map(|b| topology.depth(b)).max().unwrap_or(0);
    let len = 2.0 / (max_depth + 1) as f32;
    let mut bones: Vec<PlantBone> = Vec::with_capacity(nb);
    for b in 0..nb {
        let depth = topology.depth(b);
        let parent = topology.parent(b);
        let pivot = parent
            .and_then(|p| bones.get(p))
            .map_or([0.0, 0.0, 0.0], |pb: &PlantBone| pb.tip);
        // Children lean ±0.5 rad, alternating the plane by depth.
        let side = if b % 2 == 0 { 0.5f32 } else { -0.5 };
        let dir = match (parent.is_some(), depth % 2) {
            (false, _) => [0.0, 1.0, 0.0],
            (true, 0) => [side.sin(), side.cos(), 0.0],
            (true, _) => [0.0, side.cos(), side.sin()],
        };
        let (a0, _) = perpendicular_axes(dir.map(f64::from));
        let tip = [0, 1, 2].map(|k| pivot[k] + len * dir[k]);
        bones.push(PlantBone {
            parent: parent.map_or(NO_PARENT, |p| p as u16),
            pivot,
            tip,
            axis0: a0.map(|c| c as f32),
            radius_m: 0.03,
            capsule_radius_m: 0.08,
            mass_kg: 1.0,
            stiffness: 400.0,
            drag_area_m2: 0.1,
            center_of_pressure: [0, 1, 2].map(|k| 0.5 * (pivot[k] + tip[k])),
            section_modulus_m3: 2e-5,
            sample: (depth * 4 / (max_depth + 1)) as u8,
            depth: depth.min(255) as u8,
        });
    }
    let mut angle_shapes = Vec::new();
    let mut displacement_shapes = Vec::new();
    for k in 0..nk {
        for (b, bone) in bones.iter().enumerate() {
            let x = ((k + 1) * (b + 1)) as f32 * 0.4;
            let phi = [0.3 * x.sin() / (k + 1) as f32, 0.1 * x.cos() / (k + 1) as f32];
            angle_shapes.push(phi);
            let h = bone.tip[1];
            displacement_shapes.push([h * phi[0], 0.0, h * phi[1]]);
        }
    }
    let (_, a1) = perpendicular_axes([0.0, 1.0, 0.0]);
    let wind_projections = (0..nk)
        .flat_map(|k| (0..4).map(move |s| (k, s)))
        .map(|(k, s)| displacement_shapes[k * nb + (s * nb / 4)])
        .collect();
    let mut positions = Vec::with_capacity(nb * VERTS_PER_BONE);
    let mut binding = Vec::with_capacity(nb * VERTS_PER_BONE);
    for (b, bone) in bones.iter().enumerate() {
        for v in 0..VERTS_PER_BONE {
            let t = (v as f32 + 0.5) / VERTS_PER_BONE as f32;
            let side = if v % 2 == 0 { 0.25 } else { -0.25 };
            let on = [0, 1, 2].map(|k| bone.pivot[k] + t * (bone.tip[k] - bone.pivot[k]));
            positions.push([on[0] + a1[0] as f32 * side, on[1], on[2] + a1[2] as f32 * side]);
            binding.push(VertexBinding {
                bone: b as u16,
                parent_weight: if b > 0 && v == 0 { 96 } else { 0 },
            });
        }
    }
    let model = PlantDynamics {
        preset: "shrub".into(),
        params: PlantRuntimeParams {
            drag_coefficient: 0.8,
            reconfiguration_exponent: -0.6,
            leaf_width_m: 0.04,
            alpha_max_rad: 1.2,
            modulus_of_rupture_pa: 4.0e7,
            breakable: false,
        },
        bones,
        total_mass_kg: nb as f32,
        cylinder: PlantCylinder {
            base: [0.0; 3],
            radius: 0.5,
            height: 2.0,
        },
        sample_points: (0..4).map(|s| [0.0, 0.5 * s as f32 + 0.25, 0.0]).collect(),
        modes: (0..nk)
            .map(|k| PlantMode {
                omega: std::f32::consts::TAU * f0 * (1.0 + 1.7 * k as f32),
                zeta: 0.06 + 0.01 * k as f32,
                participation: [0.3 / (k + 1) as f32, 0.0, 0.2 / (k + 1) as f32],
            })
            .collect(),
        angle_shapes,
        displacement_shapes,
        wind_projections,
        residual: vec![[[1e-4, 0.0, 0.0], [0.0, 0.0, 1e-4]]; nb * 4],
        cluster_groups: ClusterGroupBounds::default(),
        binding,
    };
    (model, positions)
}

/// A storm-like field: mean wind, gusts, roughness default, four gust fronts and eight sources
/// (every source kind; a rotor stands in for the helicopter).
fn storm_field() -> WindField {
    let mut field = WindField::with_mean([9.0, 3.0]);
    field.seed = 0x5eed_f011_a6e0;
    field.gustiness = 0.45;
    field.canopy_height_m = 8.0;
    let gust = |spawn_tick, origin: [f32; 2], direction: [f32; 2]| GustFront {
        spawn_tick,
        origin_m: origin,
        direction,
        speed_m_per_s: 11.0,
        strength_m_per_s: 6.0,
        lateral_extent_m: 80.0,
        rise_m: 15.0,
        decay_m: 60.0,
    };
    field.gusts = vec![
        gust(0, [-180.0, 0.0], [1.0, 0.0]),
        gust(30, [-60.0, -160.0], [0.6, 0.8]),
        gust(60, [150.0, 40.0], [-0.96, -0.28]),
        gust(90, [0.0, 170.0], [0.0, -1.0]),
    ];
    let instance = |id: u64, position: [f32; 3], kind: WindSourceKind| WindSourceInstance {
        id,
        position,
        source: WindSource {
            kind,
            gameplay: false,
        },
    };
    field.set_sources(vec![
        instance(
            1,
            [10.0, 2.0, 5.0],
            WindSourceKind::Blast {
                charge_kg: 20.0,
                front_speed_m_per_s: 60.0,
                start_tick: 0,
            },
        ),
        instance(
            2,
            [-30.0, 18.0, 12.0],
            WindSourceKind::Rotor {
                thrust_n: 60_000.0,
                radius_m: 7.0,
            },
        ),
        instance(
            3,
            [40.0, 1.0, -20.0],
            WindSourceKind::Vehicle {
                velocity_m_per_s: Vec3::new(15.0, 0.0, 4.0),
                frontal_area_m2: 4.0,
            },
        ),
        instance(
            4,
            [0.0, 3.0, 40.0],
            WindSourceKind::Directional {
                velocity_m_per_s: Vec3::new(0.0, 0.0, -9.0),
                length_m: 30.0,
                radius_m: 6.0,
                soft_edge_m: 2.0,
            },
        ),
        instance(
            5,
            [-20.0, 0.0, -30.0],
            WindSourceKind::Swirl {
                axis: Vec3::Y,
                core_radius_m: 3.0,
                max_speed_m_per_s: 12.0,
                radius_m: 20.0,
                half_height_m: 15.0,
            },
        ),
        instance(
            6,
            [25.0, 4.0, 25.0],
            WindSourceKind::Radial {
                strength_m_per_s: -6.0,
                radius_m: 15.0,
            },
        ),
        instance(
            7,
            [-45.0, 1.0, 35.0],
            WindSourceKind::Vehicle {
                velocity_m_per_s: Vec3::new(-8.0, 0.0, 12.0),
                frontal_area_m2: 3.0,
            },
        ),
        instance(
            8,
            [55.0, 2.0, 50.0],
            WindSourceKind::Radial {
                strength_m_per_s: 5.0,
                radius_m: 10.0,
            },
        ),
    ]);
    field
}

/// Pass-boundary timestamp markers around arbitrary recorded work. Metal uses separate
/// marker/work/marker command buffers (ADR-11316); invalid intervals remain unmeasured.
struct Markers {
    set: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    readback: wgpu::Buffer,
    /// A one-thread no-op keeps each marker pass nonempty. The M5 still requires validation
    /// of the returned interval; nonempty passes alone did not recover its wind timestamps.
    noop: wgpu::ComputePipeline,
}

impl Markers {
    fn new(device: &RenderDevice) -> Option<Self> {
        if !device.device.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            return None;
        }
        let d = &device.device;
        let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("foliage bench marker"),
            source: regia_render::wgsl_source("@compute @workgroup_size(1) fn marker() {}"),
        });
        let layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("foliage bench marker"),
            bind_group_layouts: &[],
            immediate_size: 0,
        });
        let noop = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("foliage bench marker"),
            layout: Some(&layout),
            module: &module,
            entry_point: Some("marker"),
            compilation_options: Default::default(),
            cache: None,
        });
        Some(Self {
            noop,
            set: d.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("foliage bench stamps"),
                ty: wgpu::QueryType::Timestamp,
                count: 2,
            }),
            resolve: d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("foliage bench resolve"),
                size: 16,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            }),
            readback: d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("foliage bench readback"),
                size: 16,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
        })
    }

    fn mark(&self, encoder: &mut wgpu::CommandEncoder, index: u32) {
        let (begin, end) = if index == 0 {
            (None, Some(0))
        } else {
            (Some(1), None)
        };
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("foliage bench marker"),
            timestamp_writes: Some(wgpu::ComputePassTimestampWrites {
                query_set: &self.set,
                beginning_of_pass_write_index: begin,
                end_of_pass_write_index: end,
            }),
        });
        pass.set_pipeline(&self.noop);
        pass.dispatch_workgroups(1, 1, 1);
    }

    /// Records `work` between the markers, submits, waits and returns the GPU ms divided by
    /// `batch`.
    fn time(
        &self,
        device: &RenderDevice,
        batch: u32,
        work: impl FnOnce(&mut wgpu::CommandEncoder),
    ) -> Option<f64> {
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("foliage bench"),
            });
        let metal = device.adapter.get_info().backend == wgpu::Backend::Metal;
        let mut before = metal.then(|| {
            device
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("foliage bench before"),
                })
        });
        self.mark(before.as_mut().unwrap_or(&mut encoder), 0);
        work(&mut encoder);
        let mut after = metal.then(|| {
            device
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("foliage bench after"),
                })
        });
        let end = after.as_mut().unwrap_or(&mut encoder);
        self.mark(end, 1);
        end.resolve_query_set(&self.set, 0..2, &self.resolve, 0);
        end.copy_buffer_to_buffer(&self.resolve, 0, &self.readback, 0, 16);
        if let (Some(before), Some(after)) = (before, after) {
            device
                .queue
                .submit([before.finish(), encoder.finish(), after.finish()]);
        } else {
            device.queue.submit([encoder.finish()]);
        }
        let bytes = map_read(device, &self.readback)?;
        let t = |i: usize| {
            let mut w = [0u8; 8];
            w.copy_from_slice(bytes.get(i * 8..i * 8 + 8)?);
            Some(u64::from_le_bytes(w))
        };
        let period = f64::from(device.queue.get_timestamp_period());
        timestamp_ms(t(0)?, t(1)?, period, batch)
    }
}

/// Invalid or unresolved timestamp pairs must not count as free work (ADR-11316).
fn timestamp_ms(begin: u64, end: u64, period: f64, batch: u32) -> Option<f64> {
    timestamp_interval_ms(begin, end, period, batch)
}

fn map_read(device: &RenderDevice, buffer: &wgpu::Buffer) -> Option<Vec<u8>> {
    let slice = buffer.slice(..);
    slice.map_async(wgpu::MapMode::Read, |_| {});
    let _ = device.device.poll(wgpu::PollType::wait_indefinitely());
    let out = match slice.get_mapped_range() {
        Ok(view) => Some(view.to_vec()),
        Err(err) => {
            eprintln!("map failed: {err:?}");
            None
        }
    };
    buffer.unmap();
    out
}

fn median(mut v: Vec<f64>) -> f64 {
    v.drain(..2.min(v.len().saturating_sub(1)));
    v.sort_by(f64::total_cmp);
    v.get(v.len() / 2).copied().unwrap_or(f64::NAN)
}

/// The nearest-rank `q` quantile (`0 < q <= 1`) after dropping the same two warm-up samples as
/// [`median`]: the smallest sample with at least `q` of the samples at or below it.
fn percentile(mut v: Vec<f64>, q: f64) -> f64 {
    v.drain(..2.min(v.len().saturating_sub(1)));
    v.sort_by(f64::total_cmp);
    let rank = (q * v.len() as f64).ceil() as usize;
    v.get(rank.saturating_sub(1)).copied().unwrap_or(f64::NAN)
}

/// The median and the 99th percentile of one pass's timed frames.
fn p50_p99(v: Vec<f64>) -> (f64, f64) {
    (median(v.clone()), percentile(v, 0.99))
}

/// The trample pass harness: the production shader, its bind layout and buffers (the Rust layout
/// mirrors `regia_terrain`'s 64-byte `TrampleParamsGpu` and `TrampleStampGpu`, checked against the
/// WGSL by that crate's `trample_structs_match_the_wgsl_sizes`).
struct Trample {
    prepare: wgpu::ComputePipeline,
    stamp: wgpu::ComputePipeline,
    bind: wgpu::BindGroup,
    params: wgpu::Buffer,
    stamps: wgpu::Buffer,
    side: u32,
    count: u32,
    texel_m: f32,
}

impl Trample {
    fn new(device: &RenderDevice, side: u32, texel_m: f32, pushers: usize) -> Self {
        let d = &device.device;
        let entry = |binding: u32, ty: wgpu::BufferBindingType| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("bench trample layout"),
            entries: &[
                entry(0, wgpu::BufferBindingType::Storage { read_only: false }),
                entry(1, wgpu::BufferBindingType::Storage { read_only: true }),
                entry(2, wgpu::BufferBindingType::Uniform),
            ],
        });
        let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("grass_trample.wgsl"),
            source: regia_render::wgsl_source(regia_terrain::gpu::grass::trample_source()),
        });
        let pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("bench trample"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let compute = |entry: &str| {
            d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pl),
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        };
        let buffer = |label: &str, size: u64, usage: wgpu::BufferUsages| {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: size.max(16),
                usage: usage | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let texels = buffer(
            "bench trample texels",
            u64::from(side) * u64::from(side) * 4,
            wgpu::BufferUsages::STORAGE,
        );
        let count = pushers.max(1) as u32;
        let stamps = buffer(
            "bench trample stamps",
            u64::from(count) * 64,
            wgpu::BufferUsages::STORAGE,
        );
        let params = buffer("bench trample params", 64, wgpu::BufferUsages::UNIFORM);
        let bind = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bench trample"),
            layout: &layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: texels.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: stamps.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: params.as_entire_binding(),
                },
            ],
        });
        Self {
            prepare: compute("cs_prepare"),
            stamp: compute("cs_stamp"),
            bind,
            params,
            stamps,
            side,
            count,
            texel_m,
        }
    }

    /// Writes frame `frame`'s window (scrolled one texel per frame) and stamps: walkers (r 0.3 m,
    /// 1.5 m/s) spread over the window's middle, stamp 0 a vehicle (4 m axis, r 1 m, 30 m/s).
    fn upload(&self, device: &RenderDevice, frame: u32) {
        let side = self.side as i32;
        let origin = [frame as i32 - side / 2, -side / 2];
        let old = [origin[0] - 1, origin[1], side, 1];
        let words: [u32; 16] = [
            origin[0] as u32,
            origin[1] as u32,
            side as u32,
            self.count,
            old[0] as u32,
            old[1] as u32,
            old[2] as u32,
            old[3] as u32,
            0,
            0,
            0,
            0,
            self.texel_m.to_bits(),
            0,
            0,
            0,
        ];
        device.queue.write_buffer(&self.params, 0, &words_bytes(&words));
        let centre = [
            (origin[0] as f32 + 0.5 * side as f32) * self.texel_m,
            (origin[1] as f32 + 0.5 * side as f32) * self.texel_m,
        ];
        let spread = 0.35 * side as f32 * self.texel_m;
        let dt = 1.0 / 60.0;
        let mut stamps = Vec::with_capacity(self.count as usize * 16);
        for j in 0..self.count {
            let a = j as f32 * 2.399_963;
            let r = spread * ((j as f32 + 0.5) / self.count as f32).sqrt();
            let p = [centre[0] + r * a.cos(), centre[1] + r * a.sin()];
            let (b, radius, speed) = if j == 0 {
                ([p[0] + 4.0, p[1]], 1.0f32, 30.0f32)
            } else {
                (p, 0.3, 1.5)
            };
            let motion = [speed * dt, 0.0];
            let value = (1u32 << 16) | (255u32 << 8);
            stamps.extend([
                p[0].to_bits(),
                p[1].to_bits(),
                b[0].to_bits(),
                b[1].to_bits(),
                motion[0].to_bits(),
                motion[1].to_bits(),
                radius.to_bits(),
                0,
                1.0f32.to_bits(),
                0,
                0,
                0,
                value,
                0,
                0,
                0,
            ]);
        }
        device.queue.write_buffer(&self.stamps, 0, &words_bytes(&stamps));
    }

    fn record(&self, encoder: &mut wgpu::CommandEncoder, batch: u32) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("bench grass trample"),
            timestamp_writes: None,
        });
        pass.set_bind_group(0, &self.bind, &[]);
        let g = self.side.div_ceil(8);
        for _ in 0..batch {
            pass.set_pipeline(&self.prepare);
            pass.dispatch_workgroups(g, g, 1);
            pass.set_pipeline(&self.stamp);
            pass.dispatch_workgroups(self.count, 1, 1);
        }
    }
}

fn words_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// What one tier measured, GPU ms per frame (one simulation tick).
#[derive(Clone, Copy, Debug)]
struct Row {
    wind_refresh: f64,
    wind_tick: f64,
    coarse_tick: f64,
    modal: f64,
    bones: f64,
    bounds: f64,
    trample: f64,
    mirror_cpu: f64,
    /// 99th-percentile frame of each GPU pass, in the order of [`Row::total`]'s terms: wind tick,
    /// coarse tick, modal, bones, bounds, trample.
    p99: [f64; 6],
}

impl Row {
    fn unmeasured() -> Self {
        Self {
            wind_refresh: f64::NAN,
            wind_tick: f64::NAN,
            coarse_tick: f64::NAN,
            modal: f64::NAN,
            bones: f64::NAN,
            bounds: f64::NAN,
            trample: f64::NAN,
            mirror_cpu: f64::NAN,
            p99: [f64::NAN; 6],
        }
    }

    fn total(&self) -> f64 {
        self.wind_tick + self.coarse_tick + self.modal + self.bones + self.bounds + self.trample
    }

    /// The sum of the passes' 99th percentiles. The passes are timed in separate loops, so no
    /// frame holds all six samples; the sum bounds a frame's 99th percentile from above.
    fn total_p99(&self) -> f64 {
        self.p99.iter().sum()
    }
}

/// Partitions a synthetic plant's vertices into [`GROUPS`] cluster groups (`bone b` in group
/// `b * GROUPS / nb`), placing each bone and vertex in exactly one group.
fn cluster_group_vertices(nv: u32, nb: usize) -> Vec<Vec<u32>> {
    let per = VERTS_PER_BONE as u32;
    (0..GROUPS)
        .map(|g| {
            (0..nv)
                .filter(|v| ((*v / per) as usize * GROUPS / nb) == g)
                .collect()
        })
        .collect()
}

fn verdict(total: f64, budget_ms: f64) -> &'static str {
    if !total.is_finite() {
        "UNMEASURED"
    } else if total <= budget_ms {
        "MET"
    } else {
        "MISS"
    }
}

fn run_tier(
    device: &RenderDevice,
    markers: &Markers,
    tier: &Tier,
    batch: u32,
    reps: usize,
    verify: bool,
    topology: Topology,
) -> Row {
    let _span = tracing::info_span!("foliage_dynamics_bench::tier", tier = tier.name).entered();
    let mut row = Row::unmeasured();
    let field = storm_field();

    // 1. Wind: the tier's near volume refreshed every tick for the timing, the coarse level once
    // and then never again (its own timing below).
    let never = u32::MAX;
    let near = WindVolumeConfig {
        refresh_ticks: 1,
        ..tier.volume
    };
    let coarse_off = WindVolumeConfig {
        refresh_ticks: never,
        ..WindVolumeConfig::COARSE
    };
    match WindFieldGpu::new(device, near, coarse_off) {
        Ok(mut wind) => {
            // Warm-up refresh of both levels at tick 1.
            let mut warm = device
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("warm") });
            wind.update(device, &mut warm, &field, [0.0, 10.0, 0.0], 1);
            device.queue.submit([warm.finish()]);
            let mut tick = 2u64;
            let mut times = Vec::with_capacity(reps + 2);
            for _ in 0..reps + 2 {
                let ms = markers.time(device, batch, |enc| {
                    for _ in 0..batch {
                        wind.update(device, enc, &field, [0.0, 10.0, 0.0], tick);
                        tick += 1;
                    }
                });
                times.extend(ms);
            }
            let (p50, p99) = p50_p99(times);
            let every = f64::from(tier.volume.refresh_ticks.max(1));
            row.wind_refresh = p50;
            row.wind_tick = p50 / every;
            row.p99[0] = p99 / every;
        }
        Err(err) => eprintln!("{}: wind volume did not build: {err}", tier.name),
    }
    // The coarse level as a near level of the same size, refreshed once per timing.
    let coarse = WindVolumeConfig {
        refresh_ticks: 1,
        ..WindVolumeConfig::COARSE
    };
    let tiny = WindVolumeConfig {
        dims: [4, 2, 4],
        cell_m: 64.0,
        refresh_ticks: never,
    };
    if let Ok(mut wind) = WindFieldGpu::new(device, coarse, tiny) {
        let mut tick = 2u64;
        let mut times = Vec::with_capacity(reps + 2);
        let mut warm = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("warm") });
        wind.update(device, &mut warm, &field, [0.0, 10.0, 0.0], 1);
        device.queue.submit([warm.finish()]);
        for _ in 0..reps + 2 {
            let ms = markers.time(device, batch, |enc| {
                for _ in 0..batch {
                    wind.update(device, enc, &field, [0.0, 10.0, 0.0], tick);
                    tick += 1;
                }
            });
            times.extend(ms);
        }
        let (p50, p99) = p50_p99(times);
        let every = f64::from(WindVolumeConfig::COARSE.refresh_ticks);
        row.coarse_tick = p50 / every;
        row.p99[1] = p99 / every;
    }

    // 2-3. Modal step and bone rebuild.
    let models: Vec<(PlantDynamics, Vec<[f32; 3]>)> = (0..SPECIES)
        .map(|s| bench_plant(tier.bones_per_plant, tier.modes, 0.3 + 0.12 * s as f32, topology))
        .collect();
    let species: Vec<SpeciesTable> = models
        .iter()
        .map(|(m, _)| SpeciesTable::new(m, 1.0 / 60.0, tier.modes))
        .collect();
    let ids: Vec<u32> = (0..tier.plants)
        .map(|i| (i * SPECIES / tier.plants) as u32)
        .collect();
    let bank = ModalBank::new(species, ids);
    let mut modal = match FoliageModalGpu::new(device, &bank) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("{}: modal passes did not build: {err}", tier.name);
            return row;
        }
    };
    let has_stamps = modal.enable_timestamps(device, batch);
    let inputs = vec![PlantInput::uniform([9.0, 0.0, 3.0], 0.2); tier.plants];
    let points: Vec<PointForce> = (0..tier.pushers)
        .map(|j| PointForce {
            plant: ((j * 7919) % tier.plants) as u32,
            bone: (tier.bones_per_plant / 2) as u16,
            force: [40.0, 0.0, 10.0],
        })
        .collect();
    let mut modal_ms = Vec::with_capacity(reps + 2);
    let mut bone_ms = Vec::with_capacity(reps + 2);
    for _ in 0..reps + 2 {
        modal.run_frame(
            device,
            std::slice::from_ref(&inputs),
            std::slice::from_ref(&points),
        );
        if has_stamps && let Ok(Some([m, b])) = modal.pass_ms(device) {
            modal_ms.push(m);
            bone_ms.push(b);
        }
    }
    (row.modal, row.p99[2]) = p50_p99(modal_ms);
    (row.bones, row.p99[3]) = p50_p99(bone_ms);

    // 4. Bounds: 8 cluster groups per plant (bone b in group b * 8 / B).
    let tables: Vec<ClusterMotionTable> = models
        .iter()
        .filter_map(|(m, positions)| {
            let nv = positions.len() as u32;
            let nb = tier.bones_per_plant;
            let clusters = cluster_group_vertices(nv, nb);
            let refs: Vec<&[u32]> = clusters.iter().map(Vec::as_slice).collect();
            match ClusterMotionTable::new(m, positions, &refs) {
                Ok(t) => Some(t),
                Err(err) => {
                    eprintln!("{}: cluster table: {} ({err})", tier.name, err.code());
                    None
                }
            }
        })
        .collect();
    if tables.len() == SPECIES {
        let pairs: Vec<(&PlantDynamics, &ClusterMotionTable)> =
            models.iter().map(|(m, _)| m).zip(tables.iter()).collect();
        let packed = pack_cluster_tables(&pairs);
        let slots: Vec<BoundsSlot> = (0..tier.plants)
            .flat_map(|i| {
                let s = i * SPECIES / tier.plants;
                let first = packed.species_first_cluster.get(s).copied().unwrap_or(0);
                let bone_base = (i * tier.bones_per_plant) as u32;
                (0..GROUPS as u32).map(move |g| BoundsSlot {
                    bone_base,
                    cluster: first + g,
                    instance: i as u32,
                })
            })
            .collect();
        match FoliageBoundsGpu::new(device, &packed, &slots, tier.plants) {
            Ok(bounds) => {
                bounds.set_extras(device, &vec![0.02; tier.plants]);
                let mut times = Vec::with_capacity(reps + 2);
                for _ in 0..reps + 2 {
                    let ms = markers.time(device, batch, |enc| {
                        for _ in 0..batch {
                            bounds.record(device, enc, modal.bones_buffer());
                        }
                    });
                    times.extend(ms);
                }
                (row.bounds, row.p99[4]) = p50_p99(times);
                if verify {
                    match bounds.read_radii(device) {
                        Ok(r) => {
                            let finite = r.iter().flatten().all(|x| x.is_finite());
                            let moving = r.iter().filter(|x| x[1] > 0.0).count();
                            println!(
                                "  verify {}: {} bounds slots, finite {finite}, {moving} with a radius",
                                tier.name,
                                r.len()
                            );
                        }
                        Err(err) => eprintln!("  verify {}: radii readback failed: {err}", tier.name),
                    }
                }
            }
            Err(err) => eprintln!("{}: bounds pass did not build: {err}", tier.name),
        }
    }

    // 5. Trample.
    let trample = Trample::new(device, tier.trample_side, tier.trample_texel_m, tier.pushers);
    let mut times = Vec::with_capacity(reps + 2);
    for frame in 0..(reps + 2) as u32 {
        trample.upload(device, frame);
        let ms = markers.time(device, batch, |enc| trample.record(enc, batch));
        times.extend(ms);
    }
    (row.trample, row.p99[5]) = p50_p99(times);

    // CPU wind mirror: 16 gameplay samples per tick over 600 ticks (context, not in the GPU total).
    let start = Instant::now();
    let mut sink = 0.0f32;
    for tick in 0..600u64 {
        for j in 0..16 {
            let a = j as f32 * 0.7;
            let s = field.sample([30.0 * a.cos(), 1.0, 30.0 * a.sin()], tick);
            sink += s.velocity[0];
        }
    }
    row.mirror_cpu = start.elapsed().as_secs_f64() * 1000.0 / 600.0;
    if !sink.is_finite() {
        eprintln!("{}: the CPU mirror returned a non-finite wind", tier.name);
    }
    row
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let verify = args.iter().any(|a| a == "--verify");
    let pick = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .map_or("all", String::as_str);
    let tiers: Vec<&Tier> = TIERS.iter().filter(|t| pick == "all" || t.name == pick).collect();
    if tiers.is_empty() {
        let names: Vec<&str> = TIERS.iter().map(|t| t.name).collect();
        eprintln!("unknown tier `{pick}`; one of {} or all", names.join(", "));
        std::process::exit(2);
    }
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("no GPU adapter: {err}");
            std::process::exit(2);
        }
    };
    let info = device.adapter.get_info();
    let cpu = info.device_type == wgpu::DeviceType::Cpu;
    let batch: u32 = if cpu {
        1
    } else {
        env_or("FOLIAGE_BATCH", 16u32).max(1)
    };
    let reps: usize = env_or("FOLIAGE_REPS", if cpu { 4usize } else { 32 }).max(3);
    let topology = match env_or("FOLIAGE_TOPOLOGY", "tree".to_string()).as_str() {
        "chain" => Topology::Chain,
        _ => Topology::Tree,
    };
    println!(
        "adapter: {} ({:?}, {:?}), batch {batch}, median of {reps} (p99 in the row line), topology {}",
        info.name,
        info.backend,
        info.device_type,
        topology.name()
    );
    let Some(markers) = Markers::new(&device) else {
        println!("{}: no timestamp queries; nothing measured", info.name);
        std::process::exit(3);
    };
    println!(
        "{:<13} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>6}  {:>9}",
        "tier", "wind", "coarse", "modal", "bones", "bounds", "trample", "total", "bar", "", "mirror cpu"
    );
    for tier in tiers {
        let row = run_tier(&device, &markers, tier, batch, reps, verify, topology);
        let total = row.total();
        let verdict_p99 = verdict(row.total_p99(), tier.budget_ms);
        let verdict = verdict(total, tier.budget_ms);
        println!(
            "{:<13} {:>8.4} {:>8.4} {:>8.4} {:>8.4} {:>8.4} {:>8.4} {:>8.4} {:>8.2} {:>6}  {:>7.4}ms",
            tier.name,
            row.wind_tick,
            row.coarse_tick,
            row.modal,
            row.bones,
            row.bounds,
            row.trample,
            total,
            tier.budget_ms,
            verdict,
            row.mirror_cpu
        );
        println!(
            "FOLIAGE_BENCH_ROW tier={} adapter=\"{}\" backend={:?} plants={} modes={} bones={} t2_cpu={} pushers={} \
             blades_vertex={} trample={}x{}@{}m volume={}x{}x{}@{}m refresh={} wind_refresh_ms={:.4} wind_tick_ms={:.4} \
             coarse_tick_ms={:.4} modal_ms={:.4} bones_ms={:.4} bounds_ms={:.4} trample_ms={:.4} total_ms={:.4} \
             bar_ms={:.2} verdict={verdict} wind_tick_p99_ms={:.4} coarse_tick_p99_ms={:.4} modal_p99_ms={:.4} \
             bones_p99_ms={:.4} bounds_p99_ms={:.4} trample_p99_ms={:.4} total_p99_ms={:.4} verdict_p99={} \
             mirror_cpu_ms_per_tick={:.4} batch={batch} reps={reps} topology={}",
            tier.name,
            info.name,
            info.backend,
            tier.plants,
            tier.modes,
            tier.plants * tier.bones_per_plant,
            tier.t2,
            tier.pushers,
            tier.blades,
            tier.trample_side,
            tier.trample_side,
            tier.trample_texel_m,
            tier.volume.dims[0],
            tier.volume.dims[1],
            tier.volume.dims[2],
            tier.volume.cell_m,
            tier.volume.refresh_ticks,
            row.wind_refresh,
            row.wind_tick,
            row.coarse_tick,
            row.modal,
            row.bones,
            row.bounds,
            row.trample,
            total,
            tier.budget_ms,
            row.p99[0],
            row.p99[1],
            row.p99[2],
            row.p99[3],
            row.p99[4],
            row.p99[5],
            row.total_p99(),
            verdict_p99,
            row.mirror_cpu,
            topology.name(),
        );
    }
}

#[cfg(test)]
mod tests {
    use regia_render::RenderDevice;
    use regia_render::foliage_dynamics::gpu::{FoliageModalGpu, decode_modal_pass_ms};
    use regia_render::foliage_dynamics::runtime::{ModalBank, SpeciesTable};

    use super::{
        GROUPS, Row, TIERS, Topology, VERTS_PER_BONE, bench_plant, cluster_group_vertices, median,
        percentile, timestamp_ms, verdict,
    };

    #[test]
    fn unresolved_and_reversed_timestamps_are_not_free_work() {
        assert_eq!(timestamp_ms(0, 0, 1.0, 16), None);
        assert_eq!(timestamp_ms(0, 10, 1.0, 16), None);
        assert_eq!(timestamp_ms(10, 0, 1.0, 16), None);
        assert_eq!(timestamp_ms(20, 10, 1.0, 16), None);
        assert_eq!(timestamp_ms(20, 20, 1.0, 16), None);
        assert_eq!(timestamp_ms(100, 300, 0.0, 4), None);
        assert_eq!(timestamp_ms(100, 300, f64::NAN, 4), None);
        assert_eq!(timestamp_ms(100, 300, 2.0, 4), Some(0.0001));
    }

    #[test]
    fn missing_passes_cannot_produce_a_passing_total() {
        assert!(Row::unmeasured().total().is_nan());
    }

    #[test]
    fn the_p99_takes_the_tail_after_the_warm_up_frames() {
        // Two warm-up frames (dropped), then 1..=100 ms: nearest rank 99 is 99 ms, one 100 ms
        // spike sits above it, and the median is the middle sample.
        let mut v = vec![1000.0, 1000.0];
        v.extend((1..=100).map(f64::from));
        assert_eq!(percentile(v.clone(), 0.99), 99.0);
        assert_eq!(percentile(v.clone(), 1.0), 100.0);
        assert_eq!(median(v), 51.0);
        assert!(percentile(Vec::new(), 0.99).is_nan());
        assert!(Row::unmeasured().total_p99().is_nan());
    }

    #[test]
    fn invalid_modal_or_bone_timestamp_pairs_leave_row_unmeasured() {
        let pack = |stamps: [u64; 4]| -> [u32; 8] {
            let mut out = [0u32; 8];
            for (i, t) in stamps.into_iter().enumerate() {
                out[2 * i] = t as u32;
                out[2 * i + 1] = (t >> 32) as u32;
            }
            out
        };
        let invalid_cases = [
            pack([0, 0, 0, 0]),
            pack([0, 1_000, 2_000, 3_000]),
            pack([1_000, 1_000, 2_000, 3_000]),
            pack([2_000, 1_000, 2_000, 3_000]),
            pack([1_000, 2_000, 0, 0]),
            pack([1_000, 2_000, 3_000, 3_000]),
            pack([1_000, 2_000, 4_000, 3_000]),
        ];
        for words in invalid_cases {
            let mut modal_ms = Vec::new();
            let mut bone_ms = Vec::new();
            if let Some([m, b]) = decode_modal_pass_ms(&words, 1.0, 16) {
                modal_ms.push(m);
                bone_ms.push(b);
            }
            let mut row = Row::unmeasured();
            row.wind_tick = 0.01;
            row.coarse_tick = 0.001;
            row.bounds = 0.01;
            row.trample = 0.005;
            row.modal = median(modal_ms);
            row.bones = median(bone_ms);
            let total = row.total();
            assert!(!total.is_finite(), "invalid pair yielded finite total {total}");
            assert_eq!(verdict(total, 0.40), "UNMEASURED");
        }
    }

    #[test]
    fn modal_zero_timestamps_cannot_form_met_verdict() {
        let Ok(device) = RenderDevice::headless() else {
            return;
        };
        let (model, _) = bench_plant(8, 4, 0.4, Topology::Tree);
        let species = vec![SpeciesTable::new(&model, 1.0 / 60.0, 4)];
        let bank = ModalBank::new(species, vec![0]);
        let Ok(mut modal) = FoliageModalGpu::new(&device, &bank) else {
            panic!("foliage modal passes did not build");
        };
        if !modal.enable_timestamps(&device, 1) {
            return;
        }
        // Unresolved zero timestamps in the resolve buffer (before any run_frame) must yield no
        // sample, leaving modal/bones NaN and the row UNMEASURED even when every other pass is
        // small and finite.
        let mut modal_ms = Vec::new();
        let mut bone_ms = Vec::new();
        if let Ok(Some([m, b])) = modal.pass_ms(&device) {
            modal_ms.push(m);
            bone_ms.push(b);
        }
        let mut row = Row::unmeasured();
        row.wind_tick = 0.01;
        row.coarse_tick = 0.001;
        row.bounds = 0.01;
        row.trample = 0.005;
        row.modal = median(modal_ms);
        row.bones = median(bone_ms);
        let total = row.total();
        assert!(
            !total.is_finite(),
            "unresolved modal/bone timestamps formed a finite total {total}"
        );
        assert_eq!(verdict(total, 0.40), "UNMEASURED");
    }

    #[test]
    fn bounds_clusters_partition_each_bone_into_exactly_one_group() {
        let mut bone_counts = vec![8usize, 16usize];
        for tier in &TIERS {
            if !bone_counts.contains(&tier.bones_per_plant) {
                bone_counts.push(tier.bones_per_plant);
            }
        }
        for nb in bone_counts {
            let nv = (nb * VERTS_PER_BONE) as u32;
            let clusters = cluster_group_vertices(nv, nb);
            assert_eq!(clusters.len(), GROUPS);
            let mut bone_groups: Vec<Vec<usize>> = vec![Vec::new(); nb];
            let mut vertex_hits = vec![0usize; nv as usize];
            for (g, verts) in clusters.iter().enumerate() {
                assert!(!verts.is_empty(), "group {g} is empty for {nb} bones");
                for &v in verts {
                    vertex_hits[v as usize] += 1;
                    let bone = (v / VERTS_PER_BONE as u32) as usize;
                    let expected = bone * GROUPS / nb;
                    assert_eq!(
                        g, expected,
                        "bone {bone} (vertex {v}) landed in group {g}, expected {expected} for {nb} bones"
                    );
                    if !bone_groups[bone].contains(&g) {
                        bone_groups[bone].push(g);
                    }
                }
            }
            for (bone, groups) in bone_groups.iter().enumerate() {
                assert_eq!(
                    groups,
                    &[bone * GROUPS / nb],
                    "bone {bone} must belong to exactly one group for {nb} bones, got {groups:?}"
                );
            }
            assert!(
                vertex_hits.iter().all(|&count| count == 1),
                "every vertex must belong to exactly one cluster group for {nb} bones"
            );
        }
    }
}
