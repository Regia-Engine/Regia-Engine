// SPDX-License-Identifier: MPL-2.0
//! Multi-scene GPU physics comparison and stability benchmark binary (`docs/specs/146-gpu-physics.md`
//! § 2, § 4, § 7, § 9; ADR-15690, ADR-15786).
//!
//! Measures step time (`p50` / `p99`, GPU timestamps and host wall time), per-stage breakdown,
//! upload/readback transfer share, and resting-contact jitter (`solver_baseline` window rules)
//! across:
//! - `boxes_2k`: 20×5×20 staggered unit boxes on a static ground plate (60 Hz, sleep off, 600 steps)
//! - `boxes_20k`: 50×8×50 staggered unit boxes on a static ground plate (60 Hz, sleep off, 600 steps)
//! - `debris_100k`: 100,000 scattered dynamic spheres and boxes (`spike_scattered_soa`, 60 Hz)
//! - `debris_8k`: 8,000 scattered dynamic bodies (handheld target)
//! - `debris_2k`: 2,000 scattered dynamic bodies (mobile target)
//! - `stack_10`: 10-box vertical column rest-height and jitter check
//!
//! Usage:
//! `phys_gpu_speed_bench [--scene LIST|all] [--iters K] [--substeps S] [--colors C] [--rounds R] [--steps N] [--reset-spike]`

use std::time::Instant;

use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, Vec3, World, WorldDef};
use regia_phys_gpu::broadphase::gpu::GpuBroadphasePipeline;
use regia_phys_gpu::broadphase::static_bvh::StaticBvhHostData;
use regia_phys_gpu::gpu::GpuPhysicsDevice;
use regia_phys_gpu::narrow_solve::gpu::{
    FullFrameDispatchParams, FullFrameGpuTargets, GpuNarrowSolvePipeline,
};
use regia_phys_gpu::{
    BroadphaseConfig, BroadphaseStageTimes, BroadphaseTimingSource, DEFAULT_SOLVER_ITERATIONS,
    FullFrameTimes, GpuVec4, IntegrateStepParams, SoaHostBuffers, SolverConfig, SolverTimingSource,
    build_static_primitives, center_bounds_from_positions, spike_scattered_soa,
};

const DT_60HZ: f32 = 1.0 / 60.0;
const PILE_SETTLE_STEPS: u32 = 180;
const PILE_JITTER_STEPS: u32 = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SceneKind {
    Boxes2k,
    Boxes20k,
    Debris100k,
    Debris8k,
    Debris2k,
    Stack10,
}

impl SceneKind {
    fn name(self) -> &'static str {
        match self {
            Self::Boxes2k => "boxes_2k",
            Self::Boxes20k => "boxes_20k",
            Self::Debris100k => "debris_100k",
            Self::Debris8k => "debris_8k",
            Self::Debris2k => "debris_2k",
            Self::Stack10 => "stack_10",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "boxes_2k" => Some(Self::Boxes2k),
            "boxes_20k" => Some(Self::Boxes20k),
            "debris_100k" => Some(Self::Debris100k),
            "debris_8k" => Some(Self::Debris8k),
            "debris_2k" => Some(Self::Debris2k),
            "stack_10" => Some(Self::Stack10),
            _ => None,
        }
    }

    fn default_steps(self) -> u32 {
        match self {
            Self::Boxes2k | Self::Boxes20k => 600,
            Self::Debris100k | Self::Debris8k | Self::Debris2k => 60,
            Self::Stack10 => 120,
        }
    }

    fn body_count(self) -> u32 {
        match self {
            Self::Boxes2k => 2_000,
            Self::Boxes20k => 20_000,
            Self::Debris100k => 100_000,
            Self::Debris8k => 8_000,
            Self::Debris2k => 2_000,
            Self::Stack10 => 10,
        }
    }
}

#[derive(Clone, Copy)]
struct BenchOptions {
    dt: f32,
    iters: u32,
    substeps: u32,
    max_colors: u32,
    rounds: u32,
    steps_override: Option<u32>,
    reset_spike: bool,
}

struct BuiltScene {
    host: SoaHostBuffers,
    static_bvh: StaticBvhHostData,
    static_prims: Vec<regia_phys_gpu::GpuStaticPrim>,
    bounds: ([f32; 3], [f32; 3]),
    gravity: [f32; 3],
    friction: f32,
    plate_half: Option<f32>,
    world_enable_sleep: bool,
    jitter_window_from: Option<u32>,
}

#[derive(Clone, Copy, Default)]
struct Percentiles {
    p50: f64,
    p99: f64,
    max: f64,
}

impl Percentiles {
    fn from_samples(samples: &[f64]) -> Self {
        let mut sorted: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
        if sorted.is_empty() {
            return Self::default();
        }
        sorted.sort_by(f64::total_cmp);
        let n = sorted.len();
        let rank = |p: f64| -> f64 {
            let idx = ((p * n as f64).ceil() as usize).clamp(1, n) - 1;
            sorted[idx]
        };
        Self {
            p50: rank(0.50),
            p99: rank(0.99),
            max: sorted[n - 1],
        }
    }
}

struct JitterTracker {
    start: Vec<[f32; 3]>,
    worst: Vec<f32>,
    blew_up: Vec<bool>,
    steps: u32,
}

impl JitterTracker {
    fn open(positions: &[GpuVec4]) -> Self {
        let mut start = Vec::with_capacity(positions.len());
        let mut blew_up = Vec::with_capacity(positions.len());
        for p in positions {
            let xyz = [p.data[0], p.data[1], p.data[2]];
            blew_up.push(!(xyz[0].is_finite() && xyz[1].is_finite() && xyz[2].is_finite()));
            start.push(xyz);
        }
        Self {
            worst: vec![0.0; positions.len()],
            start,
            blew_up,
            steps: 0,
        }
    }

    fn record(&mut self, positions: &[GpuVec4]) {
        self.steps += 1;
        for (((worst, blew), start), now) in self
            .worst
            .iter_mut()
            .zip(&mut self.blew_up)
            .zip(&self.start)
            .zip(positions)
        {
            let dx = now.data[0] - start[0];
            let dy = now.data[1] - start[1];
            let dz = now.data[2] - start[2];
            let d = (dx * dx + dy * dy + dz * dz).sqrt();
            if !d.is_finite() {
                *blew = true;
            } else if d > *worst {
                *worst = d;
            }
        }
    }

    fn nonfinite(&self) -> usize {
        self.blew_up.iter().filter(|b| **b).count()
    }

    fn summary_mm(&self) -> Percentiles {
        let mm: Vec<f64> = self
            .worst
            .iter()
            .zip(&self.blew_up)
            .filter(|(_, blew)| !**blew)
            .map(|(m, _)| f64::from(*m) * 1000.0)
            .collect();
        Percentiles::from_samples(&mm)
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("phys_gpu_speed_bench: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1).peekable();
    let mut scenes = vec![SceneKind::Boxes2k, SceneKind::Boxes20k, SceneKind::Debris100k];
    let mut opts = BenchOptions {
        dt: DT_60HZ,
        iters: DEFAULT_SOLVER_ITERATIONS,
        substeps: 2,
        max_colors: 32,
        rounds: 3,
        steps_override: None,
        reset_spike: true,
    };

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "phys_gpu_speed_bench [--scene LIST|all] [--iters K] [--substeps S] [--colors C] [--rounds R] [--steps N] [--hz F] [--no-reset-spike]"
                );
                return Ok(());
            }
            "--scene" => {
                let val = args.next().ok_or("--scene requires a value")?;
                if val == "all" {
                    scenes = vec![
                        SceneKind::Stack10,
                        SceneKind::Boxes2k,
                        SceneKind::Boxes20k,
                        SceneKind::Debris100k,
                    ];
                } else {
                    let mut parsed = Vec::new();
                    for part in val.split(',') {
                        let s =
                            SceneKind::from_name(part).ok_or_else(|| format!("unknown scene '{part}'"))?;
                        parsed.push(s);
                    }
                    scenes = parsed;
                }
            }
            "--iters" => {
                let v = args.next().ok_or("--iters requires a value")?;
                opts.iters = v.parse().map_err(|e| format!("bad --iters {v}: {e}"))?;
            }
            "--substeps" => {
                let v = args.next().ok_or("--substeps requires a value")?;
                opts.substeps = v.parse().map_err(|e| format!("bad --substeps {v}: {e}"))?;
            }
            "--colors" => {
                let v = args.next().ok_or("--colors requires a value")?;
                opts.max_colors = v.parse().map_err(|e| format!("bad --colors {v}: {e}"))?;
            }
            "--rounds" => {
                let v = args.next().ok_or("--rounds requires a value")?;
                opts.rounds = v.parse().map_err(|e| format!("bad --rounds {v}: {e}"))?;
            }
            "--steps" => {
                let v = args.next().ok_or("--steps requires a value")?;
                opts.steps_override = Some(v.parse().map_err(|e| format!("bad --steps {v}: {e}"))?);
            }
            "--hz" => {
                let v = args.next().ok_or("--hz requires a value")?;
                let hz: f32 = v.parse().map_err(|e| format!("bad --hz {v}: {e}"))?;
                if !hz.is_finite() || hz <= 0.0 {
                    return Err(format!("bad --hz {v}"));
                }
                opts.dt = 1.0 / hz;
            }
            "--no-reset-spike" => {
                opts.reset_spike = false;
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }

    let device = GpuPhysicsDevice::open().map_err(|e| e.to_string())?;
    let bp_pipe = GpuBroadphasePipeline::new(&device).map_err(|e| e.to_string())?;
    let ns_pipe = GpuNarrowSolvePipeline::new(&device).map_err(|e| e.to_string())?;

    println!("host: {}", hostname());
    println!("load1_start: {}", read_load1());
    println!(
        "vk_icd: {}",
        std::env::var("VK_ICD_FILENAMES").unwrap_or_default()
    );
    println!(
        "REGIA_GPU_PCI: {} REGIA_GPU_UUID: {} REGIA_GPU_INDEX: {}",
        std::env::var("REGIA_GPU_PCI").unwrap_or_default(),
        std::env::var("REGIA_GPU_UUID").unwrap_or_default(),
        std::env::var("REGIA_GPU_INDEX").unwrap_or_default(),
    );
    println!("selection: {}", device.selection_line());
    println!("device: {}", device.adapter_line());
    println!("timing: {}", timing_name(ns_pipe.timing_source()));
    println!(
        "limits: storage_budget={} max_bodies_cap={}",
        device.storage_buffer_budget(),
        device.max_bodies_cap()
    );
    println!(
        "config: dt={} hz={:.1} substeps={} iterations={} max_gs_colors={} rounds={}",
        opts.dt,
        1.0 / opts.dt,
        opts.substeps,
        opts.iters,
        opts.max_colors,
        opts.rounds
    );

    for scene in scenes {
        if scene.body_count() > device.max_bodies_cap() {
            println!(
                "scene={} SKIP body_count={} exceeds max_bodies_cap={}",
                scene.name(),
                scene.body_count(),
                device.max_bodies_cap()
            );
            continue;
        }
        bench_scene(&device, &bp_pipe, &ns_pipe, scene, opts)?;
    }

    println!("load1_end: {}", read_load1());
    Ok(())
}

fn build_box_pile_scene(dims: [usize; 3], steps: u32) -> Result<BuiltScene, String> {
    let [nx, ny, nz] = dims;
    let pitch = 1.5_f32;
    let half_x = (nx as f32) * pitch * 0.5;
    let half_z = (nz as f32) * pitch * 0.5;
    let plate_half = half_x.max(half_z) + 20.0;

    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        gravity: Vec3::new(0.0, -9.81, 0.0),
        enable_sleep: false,
        ..WorldDef::default()
    });
    let mut ground_shape = ShapeDef::new(Shape::cuboid(plate_half, 0.5, plate_half));
    ground_shape.material.friction = 0.8;
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ground_shape,
        ))
        .map_err(|e| format!("create static ground: {e:?}"))?;

    let mut host = SoaHostBuffers::default();
    for y in 0..ny {
        let shift = if y.is_multiple_of(2) { 0.0 } else { 0.25 };
        for z in 0..nz {
            for x in 0..nx {
                let at = Vec3::new(
                    (x as f32) * pitch - half_x + shift,
                    1.0 + (y as f32) * pitch,
                    (z as f32) * pitch - half_z + shift,
                );
                let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
                shape.material.friction = 0.6;
                let mut def = BodyDef::new(BodyType::Dynamic, at, shape);
                def.enable_sleep = false;
                let id = world
                    .create_body(&def)
                    .map_err(|e| format!("create box ({x},{y},{z}): {e:?}"))?;
                let generation = world.body_generation(id).unwrap_or(0);
                host.tag_body(&world, id, generation, u32::MAX, u32::MAX)
                    .map_err(|e| format!("tag box ({x},{y},{z}): {e}"))?;
            }
        }
    }

    let static_bvh = StaticBvhHostData::extract_from_world(&world);
    let static_prims = build_static_primitives(&static_bvh, Some(&world));
    let top_bound = 2.0 + (ny as f32) * pitch + 4.0;
    let bounds = (
        [-plate_half - 10.0, -5.0, -plate_half - 10.0],
        [plate_half + 10.0, top_bound, plate_half + 10.0],
    );
    let jitter_from = steps.saturating_sub(PILE_JITTER_STEPS).max(PILE_SETTLE_STEPS);
    let jitter_window_from = (steps > PILE_SETTLE_STEPS).then_some(jitter_from);

    Ok(BuiltScene {
        host,
        static_bvh,
        static_prims,
        bounds,
        gravity: [0.0, -9.81, 0.0],
        friction: 0.6,
        plate_half: Some(plate_half),
        world_enable_sleep: false,
        jitter_window_from,
    })
}

fn build_stack10_scene(steps: u32) -> Result<BuiltScene, String> {
    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        gravity: Vec3::new(0.0, -10.0, 0.0),
        enable_sleep: false,
        ..WorldDef::default()
    });
    let mut ground_shape = ShapeDef::new(Shape::cuboid(25.0, 0.5, 25.0));
    ground_shape.material.friction = 0.8;
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ground_shape,
        ))
        .map_err(|e| format!("create stack ground: {e:?}"))?;

    let mut host = SoaHostBuffers::default();
    for i in 0..10u32 {
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.5 + (i as f32), 0.0),
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        );
        def.enable_sleep = false;
        let id = world
            .create_body(&def)
            .map_err(|e| format!("create stack box {i}: {e:?}"))?;
        let generation = world.body_generation(id).unwrap_or(0);
        host.tag_body(&world, id, generation, u32::MAX, u32::MAX)
            .map_err(|e| format!("tag stack box {i}: {e}"))?;
    }

    let static_bvh = StaticBvhHostData::extract_from_world(&world);
    let static_prims = build_static_primitives(&static_bvh, Some(&world));
    let jitter_window_from = (steps > 60).then_some(steps / 2);
    Ok(BuiltScene {
        host,
        static_bvh,
        static_prims,
        bounds: ([-5.0, -2.0, -5.0], [5.0, 15.0, 5.0]),
        gravity: [0.0, -10.0, 0.0],
        friction: 0.5,
        plate_half: Some(25.0),
        world_enable_sleep: false,
        jitter_window_from,
    })
}

fn build_debris_scene(n: usize, dt: f32) -> BuiltScene {
    let host = spike_scattered_soa(n, 1, dt);
    let (lo, hi) = center_bounds_from_positions(&host.position);
    // Pad scene bounds so bodies falling over 60 steps stay inside the 30-bit Morton box.
    let bounds = (
        [lo[0] - 10.0, lo[1] - 20.0, lo[2] - 10.0],
        [hi[0] + 10.0, hi[1] + 10.0, hi[2] + 10.0],
    );
    BuiltScene {
        host,
        static_bvh: StaticBvhHostData::default(),
        static_prims: Vec::new(),
        bounds,
        gravity: [0.0, -10.0, 0.0],
        friction: 0.5,
        plate_half: None,
        world_enable_sleep: false,
        jitter_window_from: None,
    }
}

fn bench_scene(
    device: &GpuPhysicsDevice,
    bp_pipe: &GpuBroadphasePipeline,
    ns_pipe: &GpuNarrowSolvePipeline,
    scene: SceneKind,
    opts: BenchOptions,
) -> Result<(), String> {
    let steps = opts.steps_override.unwrap_or_else(|| scene.default_steps());
    let built = match scene {
        SceneKind::Boxes2k => build_box_pile_scene([20, 5, 20], steps)?,
        SceneKind::Boxes20k => build_box_pile_scene([50, 8, 50], steps)?,
        SceneKind::Debris100k => build_debris_scene(100_000, opts.dt),
        SceneKind::Debris8k => build_debris_scene(8_000, opts.dt),
        SceneKind::Debris2k => build_debris_scene(2_000, opts.dt),
        SceneKind::Stack10 => build_stack10_scene(steps)?,
    };

    let n = u32::try_from(built.host.len()).map_err(|_| "body count overflow".to_string())?;
    let bp_cfg = BroadphaseConfig::default();
    let solver_cfg = SolverConfig {
        iterations: opts.iters,
        max_gs_colors: opts.max_colors,
        friction: built.friction,
        ..SolverConfig::default()
    };

    let mut bodies = device.allocate_buffers(n, 0).map_err(|e| e.to_string())?;
    let mut static_bvh = bp_pipe.allocate_empty_static(device).map_err(|e| e.to_string())?;
    let mut static_prims = ns_pipe
        .allocate_empty_static_prims(device)
        .map_err(|e| e.to_string())?;
    let t_init = Instant::now();
    if !built.static_bvh.is_empty() {
        bp_pipe
            .upload_static(device, &built.static_bvh, &mut static_bvh)
            .map_err(|e| e.to_string())?;
        ns_pipe
            .upload_static_prims(device, &built.static_prims, &mut static_prims)
            .map_err(|e| e.to_string())?;
    }
    device
        .upload_all(&built.host, &mut bodies)
        .map_err(|e| e.to_string())?;
    let max_pairs = bp_cfg.effective_max_pairs(n);
    let max_static = bp_cfg.effective_max_static_pairs(n);
    let mut bp = bp_pipe
        .allocate_buffers(device, &bodies, &static_bvh, max_pairs, max_static)
        .map_err(|e| e.to_string())?;
    let max_manifolds = solver_cfg.effective_max_manifolds(max_pairs, 64);
    let max_impulses = solver_cfg.effective_max_impulses(n);
    let mut ns = ns_pipe
        .allocate_buffers(device, &bodies, &bp, &static_prims, max_manifolds, max_impulses)
        .map_err(|e| e.to_string())?;
    ns_pipe.upload_slot_body_keys(device, &built.host, &mut ns);
    device.flush_and_wait().map_err(|e| e.to_string())?;
    let init_upload_ms = t_init.elapsed().as_secs_f64() * 1000.0;

    let int_params = IntegrateStepParams {
        h: opts.dt / (opts.substeps as f32),
        inv_dt: 1.0 / opts.dt,
        gravity: built.gravity,
        max_linear_speed: 400.0,
    };

    // Measure isolated upload and pose-readback costs (median of 5 transfers).
    let mut upload_samples = Vec::with_capacity(5);
    let mut pose_rb_samples = Vec::with_capacity(5);
    for _ in 0..5 {
        let t_u = Instant::now();
        device
            .upload_all(&built.host, &mut bodies)
            .map_err(|e| e.to_string())?;
        device.flush_and_wait().map_err(|e| e.to_string())?;
        upload_samples.push(t_u.elapsed().as_secs_f64() * 1000.0);

        let t_r = Instant::now();
        let (_pos, _ori) = device.readback_poses(&bodies, n).map_err(|e| e.to_string())?;
        pose_rb_samples.push(t_r.elapsed().as_secs_f64() * 1000.0);
    }
    let upload_all_p50 = Percentiles::from_samples(&upload_samples).p50;
    let pose_rb_p50 = Percentiles::from_samples(&pose_rb_samples).p50;

    let mut round_gpu_p50s = Vec::with_capacity(opts.rounds as usize);
    let mut round_gpu_p99s = Vec::with_capacity(opts.rounds as usize);
    let mut round_wall_p50s = Vec::with_capacity(opts.rounds as usize);

    // Optional peak-density reset-pose spike timing on debris scenes (matches spec 146 § 9).
    if opts.reset_spike
        && matches!(
            scene,
            SceneKind::Debris100k | SceneKind::Debris8k | SceneKind::Debris2k
        )
    {
        let exact_bounds = center_bounds_from_positions(&built.host.position);
        // 4 warmup frames (to bring GPU clocks to P0 after CPU scene setup) + 5 timed frames.
        let mut spike_gpu = Vec::with_capacity(5);
        let mut spike_int = Vec::with_capacity(5);
        let mut spike_bp = Vec::with_capacity(5);
        let mut spike_np = Vec::with_capacity(5);
        let mut spike_col = Vec::with_capacity(5);
        let mut spike_sol = Vec::with_capacity(5);
        let mut spike_slp = Vec::with_capacity(5);
        for frame in 0..9u64 {
            device
                .upload_all(&built.host, &mut bodies)
                .map_err(|e| e.to_string())?;
            let t = ns_pipe
                .dispatch_full_frame_timed(
                    device,
                    FullFrameGpuTargets {
                        bp_pipe,
                        bodies: &bodies,
                        bp: &mut bp,
                        static_bvh: &static_bvh,
                        static_prims: &static_prims,
                        ns: &mut ns,
                    },
                    FullFrameDispatchParams {
                        active_bodies: n,
                        dt: opts.dt,
                        substeps: opts.substeps,
                        integrate: int_params,
                        time_to_sleep: 0.5,
                        world_enable_sleep: built.world_enable_sleep,
                        scene_bounds: exact_bounds,
                        has_convex: false,
                        frame,
                        broadphase: bp_cfg,
                        solver: solver_cfg,
                    },
                )
                .map_err(|e| e.to_string())?;
            if frame >= 4 {
                spike_gpu.push(f64::from(t.total_ms()));
                spike_int.push(f64::from(t.integrate_ms));
                spike_bp.push(f64::from(t.broadphase_ms));
                spike_np.push(f64::from(t.narrowphase_ms));
                spike_col.push(f64::from(t.color_ms));
                spike_sol.push(f64::from(t.solve_ms));
                spike_slp.push(f64::from(t.sleep_ms));
            }
        }
        let sp = Percentiles::from_samples(&spike_gpu);
        let diag = ns_pipe
            .readback(device, &bodies, &ns, n, opts.max_colors)
            .map_err(|e| e.to_string())?;
        let bp_diag = bp_pipe
            .readback(
                device,
                &bp,
                n,
                BroadphaseStageTimes::zero(BroadphaseTimingSource::GpuTimestamp),
            )
            .map_err(|e| e.to_string())?;
        let rb_share = 100.0 * pose_rb_p50 / (sp.p50 + pose_rb_p50).max(1.0e-9);
        println!(
            "scene={}_spike_reset n={} gpu_p50={:.4} gpu_p99={:.4} int={:.4} bp={:.4} np={:.4} col={:.4} sol={:.4} slp={:.4} pairs={} manifolds={} colors={} jacobi={} bp_flags={} mf_ovf={} pose_rb_ms={:.4} rb_share_pct={:.2}",
            scene.name(),
            n,
            sp.p50,
            sp.p99,
            Percentiles::from_samples(&spike_int).p50,
            Percentiles::from_samples(&spike_bp).p50,
            Percentiles::from_samples(&spike_np).p50,
            Percentiles::from_samples(&spike_col).p50,
            Percentiles::from_samples(&spike_sol).p50,
            Percentiles::from_samples(&spike_slp).p50,
            bp_diag.raw_pair_count,
            diag.raw_manifold_count,
            diag.colors_used,
            diag.jacobi_contact_count,
            diag.broadphase_flags.bits(),
            u32::from(diag.manifold_overflow),
            pose_rb_p50,
            rb_share,
        );
    }

    for round in 0..opts.rounds {
        let load_before = read_load1();
        // Reset initial state cleanly before each round.
        device
            .upload_all(&built.host, &mut bodies)
            .map_err(|e| e.to_string())?;
        device.flush_and_wait().map_err(|e| e.to_string())?;

        let mut gpu_totals = Vec::with_capacity(steps as usize);
        let mut wall_totals = Vec::with_capacity(steps as usize);
        let mut int_ms = Vec::with_capacity(steps as usize);
        let mut bp_ms = Vec::with_capacity(steps as usize);
        let mut np_ms = Vec::with_capacity(steps as usize);
        let mut col_ms = Vec::with_capacity(steps as usize);
        let mut sol_ms = Vec::with_capacity(steps as usize);
        let mut slp_ms = Vec::with_capacity(steps as usize);

        let mut jitter: Option<JitterTracker> = None;
        for step in 0..steps {
            let t_wall = Instant::now();
            let times: FullFrameTimes = ns_pipe
                .dispatch_full_frame_timed(
                    device,
                    FullFrameGpuTargets {
                        bp_pipe,
                        bodies: &bodies,
                        bp: &mut bp,
                        static_bvh: &static_bvh,
                        static_prims: &static_prims,
                        ns: &mut ns,
                    },
                    FullFrameDispatchParams {
                        active_bodies: n,
                        dt: opts.dt,
                        substeps: opts.substeps,
                        integrate: int_params,
                        time_to_sleep: 0.5,
                        world_enable_sleep: built.world_enable_sleep,
                        scene_bounds: built.bounds,
                        has_convex: false,
                        frame: u64::from(step),
                        broadphase: bp_cfg,
                        solver: solver_cfg,
                    },
                )
                .map_err(|e| e.to_string())?;
            let wall_ms = t_wall.elapsed().as_secs_f64() * 1000.0;

            gpu_totals.push(f64::from(times.total_ms()));
            wall_totals.push(wall_ms);
            int_ms.push(f64::from(times.integrate_ms));
            bp_ms.push(f64::from(times.broadphase_ms));
            np_ms.push(f64::from(times.narrowphase_ms));
            col_ms.push(f64::from(times.color_ms));
            sol_ms.push(f64::from(times.solve_ms));
            slp_ms.push(f64::from(times.sleep_ms));

            if let Some(j_from) = built.jitter_window_from
                && step >= j_from
                && round == 0
            {
                let positions = device.readback_positions(&bodies, n).map_err(|e| e.to_string())?;
                if let Some(tracker) = jitter.as_mut() {
                    tracker.record(&positions);
                } else {
                    jitter = Some(JitterTracker::open(&positions));
                }
            }
        }

        let final_pos = device.readback_positions(&bodies, n).map_err(|e| e.to_string())?;
        let diag = ns_pipe
            .readback(device, &bodies, &ns, n, opts.max_colors)
            .map_err(|e| e.to_string())?;
        let bp_diag = bp_pipe
            .readback(
                device,
                &bp,
                n,
                BroadphaseStageTimes::zero(BroadphaseTimingSource::GpuTimestamp),
            )
            .map_err(|e| e.to_string())?;

        let mut nonfinite = 0usize;
        let mut fell_through = 0usize;
        let mut off_plate = 0usize;
        let mut top_y = f32::NEG_INFINITY;
        for p in &final_pos {
            let [x, y, z, _] = p.data;
            if !(x.is_finite() && y.is_finite() && z.is_finite()) {
                nonfinite += 1;
                continue;
            }
            if y > top_y {
                top_y = y;
            }
            if let Some(half) = built.plate_half {
                let on_plate = x.abs() <= half && z.abs() <= half;
                if on_plate && y < -2.0 {
                    fell_through += 1;
                } else if !on_plate {
                    off_plate += 1;
                }
            }
        }
        if let Some(ref tracker) = jitter {
            nonfinite = nonfinite.max(tracker.nonfinite());
        }

        let gpu_pct = Percentiles::from_samples(&gpu_totals);
        let wall_pct = Percentiles::from_samples(&wall_totals);
        round_gpu_p50s.push(gpu_pct.p50);
        round_gpu_p99s.push(gpu_pct.p99);
        round_wall_p50s.push(wall_pct.p50);

        let rb_share = 100.0 * pose_rb_p50 / (gpu_pct.p50 + pose_rb_p50).max(1.0e-9);
        let up_rb_share =
            100.0 * (upload_all_p50 + pose_rb_p50) / (gpu_pct.p50 + upload_all_p50 + pose_rb_p50).max(1.0e-9);
        let (j_p50, j_p99, j_max, j_steps) = if let Some(ref tracker) = jitter {
            let s = tracker.summary_mm();
            (s.p50, s.p99, s.max, tracker.steps)
        } else {
            (f64::NAN, f64::NAN, f64::NAN, 0)
        };
        let load_after = read_load1();

        println!(
            "scene={} round={} n={} steps={} load1={}/{} gpu_p50={:.4} gpu_p99={:.4} wall_p50={:.4} wall_p99={:.4} int={:.4} bp={:.4} np={:.4} col={:.4} sol={:.4} slp={:.4} init_up_ms={:.3} up_all_ms={:.4} pose_rb_ms={:.4} rb_share_pct={:.2} up_rb_share_pct={:.2} pairs={} static_pairs={} manifolds={} colors={} jacobi={} bp_flags={} mf_ovf={} fell={} off={} nonfinite={} top_y={:.4} jitter_p50_mm={:.3} jitter_p99_mm={:.3} jitter_max_mm={:.3} jitter_steps={}",
            scene.name(),
            round + 1,
            n,
            steps,
            load_before,
            load_after,
            gpu_pct.p50,
            gpu_pct.p99,
            wall_pct.p50,
            wall_pct.p99,
            Percentiles::from_samples(&int_ms).p50,
            Percentiles::from_samples(&bp_ms).p50,
            Percentiles::from_samples(&np_ms).p50,
            Percentiles::from_samples(&col_ms).p50,
            Percentiles::from_samples(&sol_ms).p50,
            Percentiles::from_samples(&slp_ms).p50,
            init_upload_ms,
            upload_all_p50,
            pose_rb_p50,
            rb_share,
            up_rb_share,
            bp_diag.raw_pair_count,
            bp_diag.raw_static_pair_count,
            diag.raw_manifold_count,
            diag.colors_used,
            diag.jacobi_contact_count,
            diag.broadphase_flags.bits(),
            u32::from(diag.manifold_overflow),
            fell_through,
            off_plate,
            nonfinite,
            top_y,
            j_p50,
            j_p99,
            j_max,
            j_steps,
        );
    }

    let med_gpu_p50 = Percentiles::from_samples(&round_gpu_p50s).p50;
    let med_gpu_p99 = Percentiles::from_samples(&round_gpu_p99s).p50;
    let med_wall_p50 = Percentiles::from_samples(&round_wall_p50s).p50;
    println!(
        "SUMMARY scene={} n={} rounds={} median_gpu_p50={:.4} median_gpu_p99={:.4} median_wall_p50={:.4} pose_rb_ms={:.4} up_all_ms={:.4}",
        scene.name(),
        n,
        opts.rounds,
        med_gpu_p50,
        med_gpu_p99,
        med_wall_p50,
        pose_rb_p50,
        upload_all_p50,
    );
    Ok(())
}

fn timing_name(source: SolverTimingSource) -> &'static str {
    match source {
        SolverTimingSource::GpuTimestamp => "gpu_timestamp",
        SolverTimingSource::CpuElapsed => "cpu_elapsed",
    }
}

fn hostname() -> String {
    if let Ok(text) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".to_string())
}

fn read_load1() -> String {
    if let Ok(text) = regia_platform::procfs::load_average()
        && let Some(first) = text.split_whitespace().next()
    {
        return first.to_string();
    }
    "n/a".to_string()
}
