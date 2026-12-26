// SPDX-License-Identifier: MPL-2.0
//! 50,000-instance forest blowdown benchmark and acceptance runner (ADR-15928).
//!
//! Measures per-frame CPU cost of [`BlowdownForest`] on a 50k-instance mixed forest (conifers,
//! broadleaf trees, shrubs, and grass clumps across a 4 km x 4 km area) during:
//! 1. Calm idle frames
//! 2. Moving downwash cone (rotor wash) sweep
//! 3. Expanding 1.5 km radial shock front (flattening grass, snapping trees, radial felling)
//! 4. Aftermath snapshot encode/decode and fixed-step determinism verification
//!
//! With `--gpu`, also benchmarks the [`FoliageModalGpu`] compute passes (modal + bone passes with
//! permanent root lean) on the active adapter (lavapipe or farm GPU).
//!
//! Usage: `cargo run --release -p regia_render --example foliage_blowdown_bench -- [instances 50000] [--gpu] [--verify]`

use std::time::Instant;

use regia_render::RenderDevice;
use regia_render::foliage_dynamics::blowdown::{
    BlowdownForest, BlowdownForestSnapshot, BlowdownSpecies, FoliageForceKind, FoliageForceSources,
    lean_xz_to_quat,
};
use regia_render::foliage_dynamics::gpu::FoliageModalGpu;
use regia_render::foliage_dynamics::perpendicular_axes;
use regia_render::foliage_dynamics::runtime::{ModalBank, PlantInput, RootFrame, SpeciesTable};
use regia_render::foliage_dynamics::{
    ClusterGroupBounds, NO_PARENT, PlantBone, PlantCylinder, PlantDynamics, PlantMode, PlantRuntimeParams,
};

fn build_forest(instances: usize, seed: u64) -> BlowdownForest {
    let mut forest = BlowdownForest::new(seed);
    forest.reserve(instances);
    let conifer = forest.add_species(BlowdownSpecies::from_preset("conifer", 18.0, 0.24));
    let broadleaf = forest.add_species(BlowdownSpecies::from_preset("broadleaf_tree", 15.0, 0.22));
    let shrub = forest.add_species(BlowdownSpecies::from_preset("shrub", 2.0, 0.035));
    let grass = forest.add_species(BlowdownSpecies::from_preset("grass_clump", 0.55, 0.008));

    // Deterministic golden-angle disk distribution over radii [60 m, 1900 m].
    let golden = std::f32::consts::PI * (3.0 - 5.0f32.sqrt());
    let n_f = instances.max(1) as f32;
    for i in 0..instances {
        let frac = (i as f32 + 0.5) / n_f;
        let r = 60.0 + frac.sqrt() * 1_840.0;
        let theta = i as f32 * golden;
        let pos = [r * theta.cos(), 0.0, r * theta.sin()];
        let species = match i % 10 {
            0..=3 => conifer,
            4..=5 => broadleaf,
            6..=7 => shrub,
            _ => grass,
        };
        let scale = 0.8 + ((i.wrapping_mul(2654435761) >> 24) as f32 / 255.0) * 0.45;
        forest.add_instance(species, pos, scale);
    }
    forest
}

fn stats_ms(samples: &[f64]) -> (f64, f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mean = samples.iter().sum::<f64>() / samples.len() as f64;
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let p99 = sorted[((sorted.len() * 99) / 100).min(sorted.len() - 1)];
    let max = *sorted.last().unwrap_or(&0.0);
    (mean, p99, max)
}

fn gpu_tree_model() -> PlantDynamics {
    let (a0, _) = perpendicular_axes([0.0, 1.0, 0.0]);
    let nb = 4usize;
    let bones: Vec<PlantBone> = (0..nb)
        .map(|b| PlantBone {
            parent: if b == 0 { NO_PARENT } else { (b - 1) as u16 },
            pivot: [0.0, b as f32 * 3.0, 0.0],
            tip: [0.0, (b + 1) as f32 * 3.0, 0.0],
            axis0: a0.map(|v| v as f32),
            radius_m: 0.20 - 0.03 * b as f32,
            capsule_radius_m: 0.4,
            mass_kg: 60.0 - 10.0 * b as f32,
            stiffness: 8_000.0 / (b + 1) as f32,
            drag_area_m2: 2.0,
            center_of_pressure: [0.0, (b as f32 + 0.5) * 3.0, 0.0],
            section_modulus_m3: 6.0e-3,
            sample: b as u8,
            depth: b as u8,
        })
        .collect();
    let nk = 4usize;
    let modes: Vec<PlantMode> = (0..nk)
        .map(|k| PlantMode {
            omega: std::f32::consts::TAU * (0.6 + 0.7 * k as f32),
            zeta: 0.08,
            participation: [0.5, 0.0, 0.5],
        })
        .collect();
    let angle_shapes = vec![[0.08, 0.04]; nk * nb];
    let displacement_shapes = vec![[0.2, 0.0, 0.2]; nk * nb];
    let wind_projections = vec![[0.2, 0.0, 0.2]; nk * nb];
    let residual = vec![[[0.0001, 0.0, 0.0], [0.0, 0.0, 0.0001]]; nb * nb];
    PlantDynamics {
        preset: "conifer".into(),
        params: PlantRuntimeParams {
            drag_coefficient: 0.75,
            reconfiguration_exponent: -0.45,
            leaf_width_m: 0.02,
            alpha_max_rad: 1.2,
            modulus_of_rupture_pa: 5.5e7,
            breakable: true,
        },
        bones,
        total_mass_kg: 180.0,
        cylinder: PlantCylinder {
            base: [0.0; 3],
            radius: 2.5,
            height: 12.0,
        },
        sample_points: vec![
            [0.0, 1.5, 0.0],
            [0.0, 4.5, 0.0],
            [0.0, 7.5, 0.0],
            [0.0, 10.5, 0.0],
        ],
        modes,
        angle_shapes,
        displacement_shapes,
        wind_projections,
        residual,
        binding: Vec::new(),
        cluster_groups: ClusterGroupBounds::default(),
    }
}

fn run_gpu_bench(instances: usize, forest: &BlowdownForest) {
    let device = match RenderDevice::headless() {
        Ok(d) => d,
        Err(e) => {
            println!("gpu_bench: skipped ({e})");
            return;
        }
    };
    let info = device.adapter.get_info();
    let model = gpu_tree_model();
    let table = SpeciesTable::new(&model, 1.0 / 60.0, 4);
    let bank = ModalBank::new(vec![table], vec![0u32; instances]);
    let mut gpu = match FoliageModalGpu::new(&device, &bank) {
        Ok(g) => g,
        Err(e) => {
            println!("gpu_bench: FoliageModalGpu init failed ({e})");
            return;
        }
    };
    let has_ts = gpu.enable_timestamps(&device, 1);

    let mut inputs = Vec::with_capacity(instances);
    for i in 0..instances {
        let lean = forest.instance_state(i).map_or([0.0, 0.0], |st| st.lean_xz);
        let mut inp = PlantInput::uniform([8.0, 0.0, 3.0], 0.15);
        inp.root = RootFrame {
            translation: [0.0; 3],
            tilt: lean_xz_to_quat(lean),
        };
        inputs.push(inp);
    }

    // Warmup
    let ticks = vec![inputs];
    let pts = vec![Vec::new()];
    gpu.run_frame(&device, &ticks, &pts);
    let _ = device.device.poll(wgpu::PollType::wait_indefinitely());

    let reps = 16usize;
    let mut wall_ms = Vec::with_capacity(reps);
    let mut gpu_modal_ms = Vec::with_capacity(reps);
    let mut gpu_bone_ms = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t0 = Instant::now();
        gpu.run_frame(&device, &ticks, &pts);
        let _ = device.device.poll(wgpu::PollType::wait_indefinitely());
        wall_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        if has_ts && let Ok(Some([m, b])) = gpu.pass_ms(&device) {
            gpu_modal_ms.push(m);
            gpu_bone_ms.push(b);
        }
    }
    let (w_avg, w_p99, _) = stats_ms(&wall_ms);
    println!(
        "gpu_bench adapter=\"{}\" backend={:?} instances={} wall_avg_ms={:.3} wall_p99_ms={:.3}",
        info.name, info.backend, instances, w_avg, w_p99
    );
    if !gpu_modal_ms.is_empty() {
        let (m_avg, _, _) = stats_ms(&gpu_modal_ms);
        let (b_avg, _, _) = stats_ms(&gpu_bone_ms);
        println!(
            "gpu_timestamps modal_avg_ms={:.3} bones_avg_ms={:.3} total_gpu_ms={:.3}",
            m_avg,
            b_avg,
            m_avg + b_avg
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut instances = 50_000usize;
    let mut run_gpu = false;
    let mut verify = false;
    for arg in &args {
        if arg == "--gpu" {
            run_gpu = true;
        } else if arg == "--verify" {
            verify = true;
        } else if let Ok(n) = arg.parse::<usize>() {
            instances = n.max(100);
        }
    }

    let seed = 0x0005_0000_b10d;
    let mut forest = build_forest(instances, seed);
    let mut sources = FoliageForceSources::default();

    // Phase 1: Idle calm forest (60 frames).
    let mut idle_ms = Vec::with_capacity(60);
    for tick in 0..60u64 {
        let t0 = Instant::now();
        let _ = forest.step(tick, 60.0, [0.0, 0.0], &sources);
        idle_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    // Phase 2: Moving downwash cone sweeping across forest (120 frames).
    let dw_id = sources
        .add(
            [120.0, 14.0, 0.0],
            FoliageForceKind::downwash_from_thrust(12_000.0),
            None,
        )
        .expect("downwash");
    let mut downwash_ms = Vec::with_capacity(120);
    for step in 0..120u64 {
        let x = 120.0 + step as f32 * 0.7;
        sources.set_position(dw_id, [x, 14.0, 0.0]);
        let t0 = Instant::now();
        let _ = forest.step(60 + step, 60.0, [2.5, 0.5], &sources);
        downwash_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    sources.remove(dw_id);

    // Phase 3: Expanding 1.5 km radial shock front (320 fixed ticks = 5.33 s at 60 Hz).
    sources
        .add(
            [0.0, 0.0, 0.0],
            FoliageForceKind::shock_front(343.0, 420_000.0, 0.85, 180),
            None,
        )
        .expect("shock");
    let mut shock_ms = Vec::with_capacity(320);
    let mut total_fractures = 0usize;
    for step in 0..320u64 {
        let tick = 180 + step;
        let t0 = Instant::now();
        let _ = forest.step(tick, 60.0, [2.5, 0.5], &sources);
        let fracs = forest.take_fractures();
        total_fractures += fracs.len();
        shock_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    // Radial alignment and aftermath snapshot metrics.
    let summary = forest.summary();
    let mut felled_dot_sum = 0.0f64;
    let mut felled_min_dot = 1.0f32;
    let mut felled_count = 0usize;
    let mut outer_grass_flat = 0usize;
    let mut outer_grass_total = 0usize;
    for i in 0..forest.len() {
        let Some(st) = forest.instance_state(i) else {
            continue;
        };
        let dist = st.position[0].hypot(st.position[2]).max(1.0);
        let rhat = [st.position[0] / dist, st.position[2] / dist];
        if st.felled {
            let dir = st.lean_direction_xz();
            let d = dir[0] * rhat[0] + dir[1] * rhat[1];
            felled_dot_sum += f64::from(d);
            felled_min_dot = felled_min_dot.min(d);
            felled_count += 1;
        }
        if st.species == "grass_clump" && (1400.0..=1550.0).contains(&dist) {
            outer_grass_total += 1;
            if st.flatten >= 0.55 {
                outer_grass_flat += 1;
            }
        }
    }

    let snap_t0 = Instant::now();
    let snap = forest.snapshot();
    let snap_bytes = snap.to_bytes();
    let snap_enc_ms = snap_t0.elapsed().as_secs_f64() * 1000.0;
    let dec_t0 = Instant::now();
    let decoded = BlowdownForestSnapshot::from_bytes(&snap_bytes).expect("decode snapshot");
    let snap_dec_ms = dec_t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(decoded.damaged.len(), snap.damaged.len());

    let (idle_avg, idle_p99, idle_max) = stats_ms(&idle_ms);
    let (dw_avg, dw_p99, dw_max) = stats_ms(&downwash_ms);
    let (sh_avg, sh_p99, sh_max) = stats_ms(&shock_ms);
    let mean_dot = if felled_count > 0 {
        felled_dot_sum / felled_count as f64
    } else {
        0.0
    };

    println!("forest_instances={instances}");
    println!("cpu_idle_ms      avg={idle_avg:.3} p99={idle_p99:.3} max={idle_max:.3}");
    println!("cpu_downwash_ms  avg={dw_avg:.3} p99={dw_p99:.3} max={dw_max:.3}");
    println!("cpu_shock_ms     avg={sh_avg:.3} p99={sh_p99:.3} max={sh_max:.3}");
    println!(
        "summary          total={} leaned={} flattened={} felled={} limb_fractured={} trunk_fractured={} fractures={}",
        summary.total,
        summary.leaned,
        summary.flattened,
        summary.felled,
        summary.limb_fractured,
        summary.trunk_fractured,
        total_fractures
    );
    println!(
        "radial_check     felled={} mean_dot={:.5} min_dot={:.5} grass_at_1.5km={}/{}",
        felled_count, mean_dot, felled_min_dot, outer_grass_flat, outer_grass_total
    );
    println!(
        "snapshot         damaged={} bytes={} encode_ms={:.3} decode_ms={:.3} digest={:#018x}",
        snap.damaged.len(),
        snap_bytes.len(),
        snap_enc_ms,
        snap_dec_ms,
        forest.state_digest()
    );

    if verify {
        let mut forest2 = build_forest(instances, seed);
        let mut sources2 = FoliageForceSources::default();
        for tick in 0..60u64 {
            let _ = forest2.step(tick, 60.0, [0.0, 0.0], &sources2);
        }
        let dw2 = sources2
            .add(
                [120.0, 14.0, 0.0],
                FoliageForceKind::downwash_from_thrust(12_000.0),
                None,
            )
            .expect("downwash");
        for step in 0..120u64 {
            sources2.set_position(dw2, [120.0 + step as f32 * 0.7, 14.0, 0.0]);
            let _ = forest2.step(60 + step, 60.0, [2.5, 0.5], &sources2);
        }
        sources2.remove(dw2);
        sources2
            .add(
                [0.0, 0.0, 0.0],
                FoliageForceKind::shock_front(343.0, 420_000.0, 0.85, 180),
                None,
            )
            .expect("shock");
        for step in 0..320u64 {
            let _ = forest2.step(180 + step, 60.0, [2.5, 0.5], &sources2);
            let _ = forest2.take_fractures();
        }
        assert_eq!(
            forest.state_digest(),
            forest2.state_digest(),
            "50k forest determinism check failed"
        );
        println!("determinism      PASS (digest={:#018x})", forest.state_digest());
    }

    if run_gpu {
        run_gpu_bench(instances, &forest);
    }
}
