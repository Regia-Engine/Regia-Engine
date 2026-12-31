// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 14 integration bars on the GPU (lavapipe): the camera wind volumes equal the CPU
//! mirror at their grid points (ADR-11450).

use regia_core::math::Vec3;
use regia_render::RenderDevice;
use regia_render::foliage_dynamics::{WindFieldGpu, WindLevel, WindVolumeConfig};
use regia_scene::wind_field::{
    GustFront, RoughnessMap, WIND_BLAST_DECAYING_FRONT, WindField, WindSource, WindSourceInstance,
    WindSourceKind,
};

fn device() -> Option<RenderDevice> {
    match RenderDevice::shared_headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skipping: no GPU adapter (lavapipe) available: {err}");
            None
        }
    }
}

fn instance(id: u64, position: [f32; 3], kind: WindSourceKind) -> WindSourceInstance {
    WindSourceInstance {
        id,
        position,
        source: WindSource {
            kind,
            gameplay: false,
        },
    }
}

/// Every layer and every source kind, inside a 128 m × 32 m × 128 m volume around the origin.
fn busy_field() -> WindField {
    let mut field = WindField::with_mean([8.0, 3.0]);
    field.seed = 0xfeed_beef_1234;
    field.gustiness = 0.4;
    field.canopy_height_m = 6.0;
    field.roughness = RoughnessMap {
        origin_m: [-64.0, -64.0],
        cell_m: 32.0,
        width: 4,
        depth: 4,
        z0_m: (0..16).map(|i| [0.0002, 0.03, 0.1, 1.0][i % 4]).collect(),
        default_m: 0.05,
    };
    let gust = |spawn_tick, origin: [f32; 2], direction: [f32; 2]| GustFront {
        spawn_tick,
        origin_m: origin,
        direction,
        speed_m_per_s: 9.0,
        strength_m_per_s: 4.0,
        lateral_extent_m: 60.0,
        rise_m: 15.0,
        decay_m: 50.0,
    };
    field.gusts = vec![
        gust(0, [-150.0, 0.0], [1.0, 0.0]),
        gust(100, [-40.0, -120.0], [0.6, 0.8]),
    ];
    field.set_sources(vec![
        instance(
            1,
            [10.0, 2.0, 5.0],
            WindSourceKind::Blast {
                charge_kg: 20.0,
                front_speed_m_per_s: 60.0,
                start_tick: 200,
            },
        ),
        instance(
            2,
            [-30.0, 25.0, 12.0],
            WindSourceKind::Rotor {
                thrust_n: 30_000.0,
                radius_m: 6.0,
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
    ]);
    field
}

/// Reads a slice buffer back from the device (`COPY_SRC` storage buffer).
fn read_slice_buffer(device: &RenderDevice, buffer: &wgpu::Buffer) -> Vec<[f32; 4]> {
    let d = &device.device;
    let size = buffer.size();
    let staging = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("wind volume slice readback"),
        size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("wind volume slice readback"),
    });
    encoder.copy_buffer_to_buffer(buffer, 0, &staging, 0, size);
    device.queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    staging.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device.wait_idle().expect("poll");
    rx.recv().expect("callback").expect("map");
    let bytes = staging.slice(..).get_mapped_range().expect("mapped").to_vec();
    staging.unmap();
    let (cells, _) = bytes.as_chunks::<16>();
    cells
        .iter()
        .map(|c| {
            let f = |i: usize| f32::from_le_bytes([c[i], c[i + 1], c[i + 2], c[i + 3]]);
            [f(0), f(4), f(8), f(12)]
        })
        .collect()
}

/// Compares a level's slice (`0` current, `1` previous) with the mirror at every grid point;
/// returns the worst relative error, the number of cells with wind, and the read-back cells.
fn compare_slice(
    device: &RenderDevice,
    gpu: &WindFieldGpu,
    level: WindLevel,
    slice_index: usize,
    field: &WindField,
) -> (f64, usize, Vec<[f32; 4]>) {
    let config = gpu.config(level);
    let slices = gpu.slices(level);
    let (buffer, slice) = slices[slice_index];
    let slice = slice.expect("the slice was filled");
    let cells = read_slice_buffer(device, buffer);
    assert_eq!(cells.len(), config.cells() as usize);
    let frame = field.frame(slice.tick);
    let (mut worst, mut moving) = (0.0f64, 0usize);
    for z in 0..config.dims[2] {
        for y in 0..config.dims[1] {
            for x in 0..config.dims[0] {
                let local = [x, y, z];
                let p = config.point(slice.origin, local);
                let world = [
                    slice.origin[0] + x as i32,
                    slice.origin[1] + y as i32,
                    slice.origin[2] + z as i32,
                ];
                let gpu_cell = cells[config.slot(world)];
                let cpu = frame.sample(p);
                let want = [cpu.velocity[0], cpu.velocity[1], cpu.velocity[2], cpu.turbulence];
                let scale = f64::from(
                    (want[0] * want[0] + want[1] * want[1] + want[2] * want[2])
                        .sqrt()
                        .max(1.0),
                );
                if want[0] != 0.0 || want[2] != 0.0 {
                    moving += 1;
                }
                for c in 0..4 {
                    let err = f64::from((gpu_cell[c] - want[c]).abs()) / scale;
                    if err > worst {
                        worst = err;
                    }
                    assert!(
                        err <= 1.0e-4,
                        "{level:?} slice {slice_index} (tick {}) cell {local:?} at {p:?}: gpu {gpu_cell:?}, \
                         mirror {want:?} (component {c}, relative {err:.2e})",
                        slice.tick
                    );
                }
            }
        }
    }
    (worst, moving, cells)
}

/// Compares a level's current slice with the mirror at every grid point; returns the worst
/// relative error (against `max(|mirror|, 1 m/s)`) and the number of cells with wind.
fn compare(device: &RenderDevice, gpu: &WindFieldGpu, level: WindLevel, field: &WindField) -> (f64, usize) {
    let config = gpu.config(level);
    let [(_, slice), _] = gpu.slices(level);
    let slice = slice.expect("the level was filled");
    let cells = gpu.read_current(device, level).expect("readback");
    assert_eq!(cells.len(), config.cells() as usize);
    let frame = field.frame(slice.tick);
    let (mut worst, mut moving) = (0.0f64, 0usize);
    for z in 0..config.dims[2] {
        for y in 0..config.dims[1] {
            for x in 0..config.dims[0] {
                let local = [x, y, z];
                let p = config.point(slice.origin, local);
                let world = [
                    slice.origin[0] + x as i32,
                    slice.origin[1] + y as i32,
                    slice.origin[2] + z as i32,
                ];
                let gpu_cell = cells[config.slot(world)];
                let cpu = frame.sample(p);
                let want = [cpu.velocity[0], cpu.velocity[1], cpu.velocity[2], cpu.turbulence];
                let scale = f64::from(
                    (want[0] * want[0] + want[1] * want[1] + want[2] * want[2])
                        .sqrt()
                        .max(1.0),
                );
                if want[0] != 0.0 || want[2] != 0.0 {
                    moving += 1;
                }
                for c in 0..4 {
                    let err = f64::from((gpu_cell[c] - want[c]).abs()) / scale;
                    if err > worst {
                        worst = err;
                    }
                    assert!(
                        err <= 1.0e-4,
                        "{level:?} cell {local:?} at {p:?}: gpu {gpu_cell:?}, mirror {want:?} \
                         (component {c}, relative {err:.2e})"
                    );
                }
            }
        }
    }
    (worst, moving)
}

/// Spec 141 § 14 Field: the GPU volume equals the mirror at grid points within 1e-4 relative,
/// for both levels, both time slices, and after a re-center (the toroidal slots).
#[test]
fn wind_volume_matches_mirror() {
    let Some(device) = device() else {
        return;
    };
    let near = WindVolumeConfig {
        dims: [32, 8, 32],
        cell_m: 4.0,
        refresh_ticks: 1,
    };
    let coarse = WindVolumeConfig {
        dims: [16, 4, 16],
        cell_m: 16.0,
        refresh_ticks: 15,
    };
    let mut gpu = WindFieldGpu::new(&device, near, coarse).expect("wind volume");
    let field = busy_field();
    let run = |gpu: &mut WindFieldGpu, camera: [f32; 3], tick: u64| {
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("test") });
        let report = gpu.update(&device, &mut encoder, &field, camera, tick);
        device.queue.submit([encoder.finish()]);
        report
    };
    // Tick 230: the blast's front is 30 m out, every gust is in flight.
    let first = run(&mut gpu, [3.0, 10.0, -2.0], 230);
    assert!(first.near && first.coarse, "{first:?}");
    let (worst, moving) = compare(&device, &gpu, WindLevel::Near, &field);
    println!("near tick 230: worst relative error {worst:.2e}, {moving} moving cells");
    assert!(moving > 1000, "the volume is not trivially calm");
    let (worst, _) = compare(&device, &gpu, WindLevel::Coarse, &field);
    println!("coarse tick 230: worst relative error {worst:.2e}");
    // The next tick, after the camera moved 6.5 m (from cell 0 into cell 2 of 4 m): the near
    // volume re-centres by two whole cells and refills, the coarse level waits for its 15-tick
    // cadence, and the previous slice keeps the tick before.
    let second = run(&mut gpu, [9.5, 10.0, -2.0], 231);
    assert!(second.near && !second.coarse, "{second:?}");
    let [(_, now), (_, before)] = gpu.slices(WindLevel::Near);
    let (now, before) = (now.expect("current"), before.expect("previous"));
    assert_eq!((now.tick, before.tick), (231, 230));
    assert_eq!(now.origin, near.origin_cell([9.5, 10.0, -2.0]));
    assert_eq!(now.origin[0], before.origin[0] + 2, "re-centered by whole cells");
    assert_eq!(
        (now.origin[1], now.origin[2]),
        (before.origin[1], before.origin[2])
    );
    let (worst, _) = compare(&device, &gpu, WindLevel::Near, &field);
    println!("near tick 231 after a re-center: worst relative error {worst:.2e}");
    let third = run(&mut gpu, [9.5, 10.0, -2.0], 245);
    assert!(third.near && third.coarse, "{third:?}");
    compare(&device, &gpu, WindLevel::Coarse, &field);
}

/// A blast on its charge's decaying front (ADR-17526): the shader times the pulse behind the front
/// as the mirror does, near the charge (many times the speed of sound) and further out.
#[test]
fn a_decaying_blast_front_matches_the_mirror() {
    let Some(device) = device() else {
        return;
    };
    let near = WindVolumeConfig {
        dims: [32, 8, 32],
        cell_m: 4.0,
        refresh_ticks: 1,
    };
    let coarse = WindVolumeConfig {
        dims: [16, 4, 16],
        cell_m: 16.0,
        refresh_ticks: 1,
    };
    let mut gpu = WindFieldGpu::new(&device, near, coarse).expect("wind volume");
    let mut field = WindField {
        turbulence_override: Some(0.0),
        ..WindField::default()
    };
    field.set_sources(vec![instance(
        1,
        [1.0, 2.0, 5.0],
        WindSourceKind::Blast {
            charge_kg: 2_000.0,
            front_speed_m_per_s: WIND_BLAST_DECAYING_FRONT,
            start_tick: 200,
        },
    )]);
    for tick in [201, 203, 206, 215] {
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("test") });
        gpu.update(&device, &mut encoder, &field, [3.0, 10.0, -2.0], tick);
        device.queue.submit([encoder.finish()]);
        let (near_error, near_moving) = compare(&device, &gpu, WindLevel::Near, &field);
        let (coarse_error, coarse_moving) = compare(&device, &gpu, WindLevel::Coarse, &field);
        println!(
            "tick {tick}: near {near_error:.2e} ({near_moving}), coarse {coarse_error:.2e} ({coarse_moving})"
        );
        assert!(
            near_moving + coarse_moving > 50,
            "tick {tick}: the front is in the volume"
        );
    }
}

/// A field in `Off` fills zeros; an update before the cadence is due records nothing.
#[test]
fn an_off_field_fills_zeros_and_the_cadence_holds() {
    let Some(device) = device() else {
        return;
    };
    let mut gpu =
        WindFieldGpu::new(&device, WindVolumeConfig::MOBILE, WindVolumeConfig::MOBILE).expect("wind volume");
    let field = WindField {
        off: true,
        ..busy_field()
    };
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("test") });
    let report = gpu.update(&device, &mut encoder, &field, [0.0, 5.0, 0.0], 400);
    assert!(report.near && report.coarse);
    let again = gpu.update(&device, &mut encoder, &field, [0.0, 5.0, 0.0], 401);
    assert_eq!(
        again.workgroups, 0,
        "MOBILE refreshes every second tick: {again:?}"
    );
    device.queue.submit([encoder.finish()]);
    let cells = gpu.read_current(&device, WindLevel::Near).expect("readback");
    assert!(cells.iter().all(|c| *c == [0.0; 4]));
}

/// Recording two (and three) due `WindFieldGpu::update` ticks into a
/// single command encoder before one submit must evaluate each slice against its own tick's
/// packed parameters and grid, not overwrite earlier slices with the last tick's pack.
#[test]
fn two_due_ticks_in_one_encoder_each_match_their_own_mirror() {
    let Some(device) = device() else {
        return;
    };
    let near = WindVolumeConfig {
        dims: [32, 8, 32],
        cell_m: 4.0,
        refresh_ticks: 1,
    };
    let coarse = WindVolumeConfig {
        dims: [16, 4, 16],
        cell_m: 16.0,
        refresh_ticks: 15,
    };
    let mut gpu = WindFieldGpu::new(&device, near, coarse).expect("wind volume");
    let field = busy_field();
    let cam = [3.0, 10.0, -2.0];

    // Two due near ticks recorded into ONE encoder with the same camera cell and one submit.
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("two_ticks"),
        });
    let r1 = gpu.update(&device, &mut encoder, &field, cam, 230);
    let r2 = gpu.update(&device, &mut encoder, &field, cam, 231);
    assert!(r1.near && r1.coarse, "{r1:?}");
    assert!(r2.near && !r2.coarse, "{r2:?}");
    device.queue.submit([encoder.finish()]);

    let [(_, cur_meta), (_, prev_meta)] = gpu.slices(WindLevel::Near);
    assert_eq!(cur_meta.expect("current").tick, 231);
    assert_eq!(prev_meta.expect("previous").tick, 230);

    let (worst_cur, moving_cur, cur_cells) = compare_slice(&device, &gpu, WindLevel::Near, 0, &field);
    let (worst_prev, moving_prev, prev_cells) = compare_slice(&device, &gpu, WindLevel::Near, 1, &field);
    println!(
        "two-tick single encoder: cur(231) worst {worst_cur:.2e} ({moving_cur} moving), \
         prev(230) worst {worst_prev:.2e} ({moving_prev} moving)"
    );
    assert_ne!(
        cur_cells, prev_cells,
        "tick 230 and tick 231 must not produce identical slices"
    );

    // Three due near ticks in ONE encoder (including a camera cell shift on the third tick):
    // slice 0 is reused for tick 234 while slice 1 keeps tick 233; neither overwrites the other's
    // params or grid on the GPU timeline.
    let cam_shifted = [11.0, 10.0, -2.0];
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("three_ticks"),
        });
    let r3 = gpu.update(&device, &mut encoder, &field, cam, 232);
    let r4 = gpu.update(&device, &mut encoder, &field, cam, 233);
    let r5 = gpu.update(&device, &mut encoder, &field, cam_shifted, 234);
    assert!(r3.near && r4.near && r5.near);
    device.queue.submit([encoder.finish()]);

    let [(_, cur_meta), (_, prev_meta)] = gpu.slices(WindLevel::Near);
    let (cur_meta, prev_meta) = (cur_meta.expect("current"), prev_meta.expect("previous"));
    assert_eq!((cur_meta.tick, prev_meta.tick), (234, 233));
    assert_eq!(cur_meta.origin, near.origin_cell(cam_shifted));
    assert_eq!(prev_meta.origin, near.origin_cell(cam));

    let (worst_234, _, _) = compare_slice(&device, &gpu, WindLevel::Near, 0, &field);
    let (worst_233, _, _) = compare_slice(&device, &gpu, WindLevel::Near, 1, &field);
    println!("three-tick single encoder: cur(234) worst {worst_234:.2e}, prev(233) worst {worst_233:.2e}");
}

/// Records the Desktop High near-volume refresh time on this adapter (lavapipe: correctness
/// only; the 5080 number belongs to the acceptance lane). Printed, never asserted.
#[test]
fn record_desktop_high_volume_time() {
    let Some(device) = device() else {
        return;
    };
    let mut gpu = WindFieldGpu::new(&device, WindVolumeConfig::DESKTOP_HIGH, WindVolumeConfig::COARSE)
        .expect("wind volume");
    let field = busy_field();
    let mut times = Vec::new();
    for tick in 0..4u64 {
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("time") });
        // Tick 15k + 1 keeps the coarse level off, so the time is the near volume's.
        let report = gpu.update(&device, &mut encoder, &field, [0.0, 10.0, 0.0], 15 * 4 + tick + 1);
        let start = std::time::Instant::now();
        device.queue.submit([encoder.finish()]);
        let _ = gpu.read_current(&device, WindLevel::Near).expect("readback");
        times.push((start.elapsed().as_secs_f64() * 1000.0, report));
    }
    let info = device.adapter.get_info();
    for (ms, report) in &times {
        println!(
            "wind volume 128x32x128 on {} ({:?}): {ms:.2} ms incl. 8 MB readback, {report:?}",
            info.name, info.backend
        );
    }
}

// ---- T1 modal step and bone pass (spec 141 § 4, ADR-10994) ----

use regia_render::foliage_dynamics::gpu::FoliageModalGpu;
use regia_render::foliage_dynamics::runtime::{
    ModalBank, PlantInput, PointForce, RootFrame, SpeciesTable, bone_transforms,
};
use regia_render::foliage_dynamics::{
    ClusterGroupBounds, NO_PARENT, PlantBone, PlantCylinder, PlantDynamics, PlantMode, PlantRuntimeParams,
    VertexBinding, perpendicular_axes,
};

/// A vertical chain of `nb` bones with `nk` synthetic modes (frequency spread `f0`), four samples.
fn chain_plant(nb: usize, nk: usize, f0: f32) -> PlantDynamics {
    let (a0, _) = perpendicular_axes([0.0, 1.0, 0.0]);
    let len = 2.0 / nb as f32;
    let bones = (0..nb)
        .map(|b| {
            let y0 = len * b as f32;
            PlantBone {
                parent: if b == 0 { NO_PARENT } else { (b - 1) as u16 },
                pivot: [0.0, y0, 0.0],
                tip: [0.0, y0 + len, 0.0],
                axis0: a0.map(|c| c as f32),
                radius_m: 0.03,
                capsule_radius_m: 0.08,
                mass_kg: 1.0,
                stiffness: 400.0,
                drag_area_m2: 0.1,
                center_of_pressure: [0.0, y0 + 0.5 * len, 0.0],
                section_modulus_m3: 2e-5,
                sample: (b * 4 / nb) as u8,
                depth: b as u8,
            }
        })
        .collect();
    let mut angle_shapes = Vec::new();
    let mut displacement_shapes = Vec::new();
    for k in 0..nk {
        for b in 0..nb {
            let x = ((k + 1) * (b + 1)) as f32 * 0.4;
            let phi = [0.3 * x.sin() / (k + 1) as f32, 0.1 * x.cos() / (k + 1) as f32];
            angle_shapes.push(phi);
            let h = len * (b + 1) as f32;
            displacement_shapes.push([h * phi[0], 0.0, h * phi[1]]);
        }
    }
    let wind_projections = (0..nk)
        .flat_map(|k| (0..4).map(move |s| (k, s)))
        .map(|(k, s)| displacement_shapes[k * nb + (s * nb / 4)])
        .collect();
    PlantDynamics {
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
        binding: vec![VertexBinding {
            bone: 0,
            parent_weight: 0,
        }],
    }
}

#[test]
fn gpu_modal_matches_cpu_mirror() {
    let Some(device) = device() else {
        return;
    };
    // 240 ticks of 4096 plants of 8 species (sorted by species) under a constant wind, run four
    // ticks per frame: the GPU state equals the f32 CPU recurrence to 1e-4 relative, and so do
    // the posed bones of both kept ticks.
    let species: Vec<SpeciesTable> = (0..8)
        .map(|s| SpeciesTable::new(&chain_plant(4 + s % 3, 8, 0.3 + 0.12 * s as f32), 1.0 / 60.0, 8))
        .collect();
    let plants = 4096usize;
    let ids: Vec<u32> = (0..plants).map(|i| (i * 8 / plants) as u32).collect();
    let mut cpu = ModalBank::new(species.clone(), ids.clone());
    assert!(cpu.is_sorted_by_species());
    let Ok(mut gpu) = FoliageModalGpu::new(&device, &cpu) else {
        panic!("foliage modal passes did not build");
    };
    let input = PlantInput::uniform([6.0, 0.0, 1.5], 0.0);
    let inputs = vec![input; plants];
    for _frame in 0..60 {
        let ticks = vec![inputs.clone(); 4];
        for t in &ticks {
            cpu.step(t, &[]);
        }
        gpu.run_frame(&device, &ticks, &[Vec::new(), Vec::new(), Vec::new(), Vec::new()]);
    }
    assert_eq!(cpu.ticks(), 240);
    let got = gpu.read_state(&device).expect("state readback");
    let want = cpu.raw_state(false);
    let peak = want.iter().fold(0.0f32, |a, s| a.max(s[0].abs()));
    let worst = got.iter().zip(want).fold(0.0f32, |a, (g, c)| {
        a.max((g[0] - c[0]).abs()).max((g[1] - c[1]).abs())
    });
    println!(
        "gpu vs cpu after 240 ticks: max |Δ| = {worst:.3e}, peak |q| = {peak:.3e}, relative {:.3e}",
        worst / peak
    );
    assert!(peak > 1e-3, "the wind moved the plants (peak {peak})");
    assert!(worst <= 1e-4 * peak, "relative {}", worst / peak);
    let bones = gpu.read_bones(&device).expect("bone readback");
    let mut bone_worst = 0.0f32;
    for i in (0..plants).step_by(97) {
        let sp = &species[ids[i] as usize];
        let base_i: usize = ids[..i].iter().map(|s| species[*s as usize].bones).sum();
        let prev = bone_transforms(sp, &cpu.q(i, true), &cpu.forces(i, true), &RootFrame::IDENTITY);
        let cur = bone_transforms(sp, &cpu.q(i, false), &cpu.forces(i, false), &RootFrame::IDENTITY);
        for b in 0..sp.bones {
            let g = bones[base_i + b];
            for (gp, (gc, (p, c))) in g[0]
                .iter()
                .zip(g[2].iter().zip(prev[b].rotation.iter().zip(&cur[b].rotation)))
            {
                bone_worst = bone_worst.max((gp - p).abs()).max((gc - c).abs());
            }
            for (gp, (gc, (p, c))) in g[1]
                .iter()
                .zip(g[3].iter().zip(prev[b].pivot.iter().zip(&cur[b].pivot)))
            {
                bone_worst = bone_worst.max((gp - p).abs()).max((gc - c).abs());
            }
        }
    }
    println!("bone pass vs cpu: max |Δ| = {bone_worst:.3e} (rotation components, pivots in m)");
    assert!(bone_worst <= 1e-4, "bones differ by {bone_worst}");
}

/// Exercises every cache/dispatch boundary with changing tick counts, point loads, root ride
/// and tilt. Every bone and both tick slots are compared, including padding in the final group.
#[test]
fn gpu_bones_match_mirror_at_rig_and_workgroup_boundaries() {
    let Some(device) = device() else {
        return;
    };
    for sizes in [
        &[1usize][..],
        &[2],
        &[3, 4],
        &[5, 7, 8],
        &[3, 7, 16],
        &[17, 31, 32],
        &[17, 33, 64],
        &[65, 128],
        &[129, 256],
    ] {
        let species: Vec<_> = sizes
            .iter()
            .map(|&bones| {
                let mut model = chain_plant(bones, 4, 0.6);
                // Branches and a root after its child ensure caching does not assume a chain
                // or a topological order in the bone indices.
                if (2..=64).contains(&bones) {
                    model.bones[0].parent = 1;
                    model.bones[1].parent = NO_PARENT;
                    for (index, bone) in model.bones.iter_mut().enumerate().skip(2) {
                        if index.is_multiple_of(3) {
                            bone.parent = 1;
                        }
                    }
                }
                // A translated rest root catches confusion between a pivot and a vector.
                for b in &mut model.bones {
                    b.pivot[0] += 0.7;
                    b.tip[0] += 0.7;
                }
                SpeciesTable::new(&model, 1.0 / 60.0, 4)
            })
            .collect();
        // More than a full group even at one bone per plant, plus a partial tail.
        let plants = 67;
        let ids: Vec<_> = (0..plants).map(|i| (i * sizes.len() / plants) as u32).collect();
        let mut cpu = ModalBank::new(species.clone(), ids.clone());
        let mut gpu = FoliageModalGpu::new(&device, &cpu).expect("boundary passes build");
        let mut previous = vec![RootFrame::IDENTITY; ids.len()];
        let mut current = previous.clone();
        for frame in 0..6 {
            let ticks: Vec<Vec<_>> = (0..1 + frame % 4)
                .map(|tick| {
                    ids.iter()
                        .enumerate()
                        .map(|(i, _)| {
                            let angle = 0.01 * (1 + frame + tick + i) as f32;
                            PlantInput {
                                ground_acceleration: [angle, 0.0, -0.5 * angle],
                                root: RootFrame {
                                    translation: [0.01 * i as f32, angle, -angle],
                                    tilt: [angle.sin(), 0.0, 0.0, angle.cos()],
                                },
                                ..PlantInput::uniform([2.0 + angle, 0.0, 1.0], 0.1)
                            }
                        })
                        .collect()
                })
                .collect();
            let points: Vec<_> = ticks
                .iter()
                .map(|_| {
                    vec![regia_render::foliage_dynamics::runtime::PointForce {
                        plant: (plants - 1) as u32,
                        bone: (sizes[sizes.len() - 1] - 1) as u16,
                        force: [0.3, 0.0, -0.1],
                    }]
                })
                .collect();
            for (inputs, forces) in ticks.iter().zip(&points) {
                cpu.step(inputs, forces);
                previous.clone_from(&current);
                current = inputs.iter().map(|input| input.root).collect();
            }
            gpu.run_frame(&device, &ticks, &points);
        }
        let got = gpu.read_bones(&device).expect("boundary bones readback");
        let mut base = 0;
        let mut worst = 0.0f32;
        for (i, &id) in ids.iter().enumerate() {
            let sp = &species[id as usize];
            let prev = bone_transforms(sp, &cpu.q(i, true), &cpu.forces(i, true), &previous[i]);
            let cur = bone_transforms(sp, &cpu.q(i, false), &cpu.forces(i, false), &current[i]);
            for ((g, p), c) in got[base..base + sp.bones].iter().zip(&prev).zip(&cur) {
                for (a, b) in g[0].iter().zip(p.rotation).chain(g[2].iter().zip(c.rotation)) {
                    worst = worst.max((a - b).abs());
                }
                for (a, b) in g[1].iter().zip(p.pivot).chain(g[3].iter().zip(c.pivot)) {
                    worst = worst.max((a - b).abs());
                }
            }
            base += sp.bones;
        }
        assert_eq!(base, got.len());
        println!("rig sizes {sizes:?}: both ticks' bone error {worst:.3e}");
        assert!(worst < 1e-4, "rig sizes {sizes:?}: bone error {worst}");
        gpu.run_frame(&device, &[], &[]);
        assert_eq!(got, gpu.read_bones(&device).expect("unchanged bones"));
    }
}

/// A large rig in an otherwise tiny-bone bank forces a second dispatch layer while keeping
/// memory small. A missed layer leaves the final plant's bones at zero, including rotation w.
#[test]
fn gpu_bones_cover_the_second_dispatch_layer() {
    let Some(device) = device() else {
        return;
    };
    let species: Vec<_> = [1, 65]
        .into_iter()
        .map(|bones| SpeciesTable::new(&chain_plant(bones, 4, 0.6), 1.0 / 60.0, 4))
        .collect();
    let plants = 65_536;
    let mut ids = vec![0; plants];
    ids[plants - 1] = 1;
    let bank = ModalBank::new(species.clone(), ids);
    let mut gpu = FoliageModalGpu::new(&device, &bank).expect("layered bank builds");
    let mut inputs = vec![PlantInput::uniform([2.0, 0.0, 1.0], 0.1); plants];
    inputs[plants - 1].root.translation = [0.5, 1.5, -0.1];
    let mut reference = ModalBank::new(species.clone(), vec![0, 1]);
    reference.step(&[inputs[0], inputs[plants - 1]], &[]);
    gpu.run_frame(&device, std::slice::from_ref(&inputs), &[]);
    let got = gpu.read_bones(&device).expect("layered bones");
    assert_eq!(got.len(), plants - 1 + 65);
    for (base, id) in [(0, 0), (plants - 2, 0), (plants - 1, 1)] {
        let root = if id == 0 {
            inputs[0].root
        } else {
            inputs[plants - 1].root
        };
        for (previous, offset, root) in [(true, 0, RootFrame::IDENTITY), (false, 2, root)] {
            let want = bone_transforms(
                &species[id],
                &reference.q(id, previous),
                &reference.forces(id, previous),
                &root,
            );
            for (g, w) in got[base..base + want.len()].iter().zip(&want) {
                for (actual, expected) in g[offset]
                    .iter()
                    .zip(w.rotation)
                    .chain(g[offset + 1].iter().zip(w.pivot))
                {
                    assert!(
                        (actual - expected).abs() < 1e-4,
                        "layer at {base}: {actual} vs {expected}"
                    );
                }
            }
        }
    }
}

#[test]
fn gpu_bone_cache_refuses_oversized_rigs_and_accepts_empty_banks() {
    let Some(device) = device() else {
        return;
    };
    let species = SpeciesTable::new(&chain_plant(257, 4, 0.6), 1.0 / 60.0, 4);
    let bank = ModalBank::new(vec![species], vec![0]);
    assert!(matches!(
        FoliageModalGpu::new(&device, &bank),
        Err(regia_render::RenderError::UploadTooLarge(message))
            if message.contains("257 bones") && message.contains("256")
    ));
    let bank = ModalBank::new(Vec::new(), Vec::new());
    let mut gpu = FoliageModalGpu::new(&device, &bank).expect("empty bank builds");
    gpu.run_frame(&device, &[Vec::new()], &[]);
    assert_eq!(gpu.total_bones(), 0);
    assert!(gpu.read_bones(&device).expect("empty bones").is_empty());
    assert!(gpu.read_state(&device).expect("empty state").is_empty());
}

// ---- The vertex stages through the joint palette (spec 141 § 4.4, ADR-10994 item 11) ----

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::foliage_dynamics::system::{FoliageDynamicsRuntime, bind_plant_mesh};
use regia_render::foliage_dynamics::{FoliageDynamics, FoliageDynamicsPlugin, FoliagePlantModel};
use regia_render::{
    Camera, CpuMaterial, CpuMesh, ExtractedFrame, FrameRenderer, LabVertex, LodViewport, MeshRenderer,
    SkinJoints, extract_frame,
};
use regia_scene::Transform;
use regia_scene::propagate::propagate_transforms;
use regia_scene::weather::SceneWind;

/// A 2 m square column (0.16 m wide) of four 0.5 m segments, its vertices bound to the chain's
/// bones by height (a vertex on a joint ring takes half its parent).
fn column(model: &mut PlantDynamics) -> CpuMesh {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let h = 0.08f32;
    let sides: [([f32; 3], [f32; 3]); 4] = [
        ([1.0, 0.0, 0.0], [0.0, 0.0, -1.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        ([0.0, 0.0, -1.0], [-1.0, 0.0, 0.0]),
    ];
    let mut binding = Vec::new();
    for seg in 0..4 {
        for (n, u) in sides {
            let base = vertices.len() as u32;
            for (su, y) in [
                (-1.0f32, 0.5 * seg as f32),
                (1.0, 0.5 * seg as f32),
                (1.0, 0.5 * (seg + 1) as f32),
                (-1.0, 0.5 * (seg + 1) as f32),
            ] {
                let p = [h * (n[0] + su * u[0]), y, h * (n[2] + su * u[2])];
                vertices.push(LabVertex::from_pos_normal_uv(p, n, [0.5 * (su + 1.0), y / 2.0]));
                let joint_ring = seg > 0 && y == 0.5 * seg as f32;
                binding.push(regia_render::foliage_dynamics::VertexBinding {
                    bone: seg as u16,
                    parent_weight: if joint_ring { 128 } else { 0 },
                });
            }
            indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
        }
    }
    model.binding = binding;
    let mut mesh = CpuMesh { vertices, indices };
    bind_plant_mesh(&mut mesh, model);
    mesh
}

fn plant_app(wind: [f32; 2], dynamics: bool) -> (App, Entity) {
    let mut app = App::new();
    app.init_resource::<ExtractedFrame>();
    app.insert_resource(LodViewport {
        width: 64,
        height: 48,
    });
    app.insert_resource(SceneWind {
        velocity_m_per_s: wind,
        mean_m_per_s: wind,
        ..SceneWind::CALM
    });
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_systems(Render, extract_frame);
    app.add_plugins(FoliageDynamicsPlugin);
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.world_mut().spawn((
        Transform::default(),
        Camera {
            exposure_ev: Some(10.0),
            ..Camera::default()
        },
    ));
    let mut model = chain_plant(4, 8, 0.3);
    let mesh = Arc::new(column(&mut model));
    let material = Arc::new(CpuMaterial {
        base_color: [0.3, 0.7, 0.2, 1.0],
        ..CpuMaterial::default()
    });
    let mut plant = app.world_mut().spawn((
        Transform::from_translation(regia_core::math::Vec3::new(0.0, -1.0, -4.0)),
        MeshRenderer::new(mesh, material),
    ));
    if dynamics {
        plant.insert((
            FoliageDynamics {
                plant: "plants/column.plantdyn.bin".into(),
                ..FoliageDynamics::default()
            },
            FoliagePlantModel(Arc::new(model)),
        ));
    }
    let id = plant.id();
    (app, id)
}

/// The frame after `updates` more app updates, by a fresh renderer (frame number 1 every time).
fn frame_after(device: &RenderDevice, app: &mut App, updates: usize) -> Vec<u8> {
    for _ in 0..updates {
        app.update();
    }
    let extracted = app.world().resource::<ExtractedFrame>();
    let scene = extracted.frame_scene(0, 64, 48);
    FrameRenderer::new()
        .render_offscreen(device, &scene)
        .expect("frame")
        .pixels
}

#[test]
fn foliage_dynamics_frame() {
    let Some(device) = device() else {
        return;
    };
    // Still air: the rigged plant renders the same bytes on two frames.
    let (mut still, plant) = plant_app([0.0, 0.0], true);
    let a = frame_after(&device, &mut still, 10);
    assert!(
        still.world().get::<SkinJoints>(plant).is_some(),
        "the plant draws through its palette"
    );
    assert!(
        still.world().resource::<FoliageDynamicsRuntime>().is_t1(plant),
        "a near plant is T1"
    );
    let b = frame_after(&device, &mut still, 30);
    assert_eq!(a, b, "still air: the same bytes");
    // A wind moves it.
    let (mut windy, plant) = plant_app([20.0, 0.0], true);
    let c = frame_after(&device, &mut windy, 90);
    let q = windy.world().resource::<FoliageDynamicsRuntime>().plant_q(plant);
    let changed = a.iter().zip(&c).filter(|(x, y)| x != y).count();
    println!(
        "wind 20 m/s: q0 {:.4}, {changed} bytes differ from still air",
        q.first().copied().unwrap_or(0.0)
    );
    assert!(
        q.iter().any(|v| v.abs() > 1e-3),
        "the wind drives the modes: {q:?}"
    );
    assert!(changed > 0, "the wind moves the plant on screen");
    // Dropping the component restores the plain mesh's bytes.
    windy
        .world_mut()
        .entity_mut(plant)
        .remove::<(FoliageDynamics, FoliagePlantModel)>();
    let d = frame_after(&device, &mut windy, 1);
    assert!(
        windy.world().get::<SkinJoints>(plant).is_none(),
        "the palette goes with the component"
    );
    let (mut plain, _) = plant_app([20.0, 0.0], false);
    let e = frame_after(&device, &mut plain, 1);
    assert_eq!(d, e, "without the component the plant renders as the plain mesh");
}

/// Records the modal and bone pass GPU times at a tier's budget (printed, not asserted; spec 141
/// § 15.3). `FOLIAGE_TIER=deck` takes the Deck row (8,192 plants × 8 modes, 8 bones each), the
/// default is Desktop High (65,536 × 16, 16 bones each = 1 M bones). Other rows:
/// `desktop_low` / `macos` (16,384 × 8, 16 bones), `ios` (4,096 × 4, 8 bones),
/// `android` (2,048 × 4, 8 bones). `FOLIAGE_BATCH` (default 16) repeats each dispatch.
#[test]
fn record_modal_and_bone_pass_times() {
    let Some(device) = device() else {
        return;
    };
    // On a CPU adapter (lavapipe) the Deck row once per pass: a correctness run, not a number.
    let cpu = device.adapter.get_info().device_type == wgpu::DeviceType::Cpu;
    let (plants, modes, bones) = if cpu {
        (8_192usize, 8usize, 8usize)
    } else {
        match std::env::var("FOLIAGE_TIER").as_deref() {
            Ok("deck") => (8_192, 8, 8),
            Ok("desktop_low" | "macos") => (16_384, 8, 16),
            Ok("ios") => (4_096, 4, 8),
            Ok("android") => (2_048, 4, 8),
            _ => (65_536, 16, 16),
        }
    };
    let batch: u32 = if cpu {
        1
    } else {
        std::env::var("FOLIAGE_BATCH")
            .ok()
            .and_then(|b| b.parse().ok())
            .unwrap_or(16)
            .max(1)
    };
    let species: Vec<SpeciesTable> = (0..8)
        .map(|s| {
            SpeciesTable::new(
                &chain_plant(bones, modes, 0.3 + 0.12 * s as f32),
                1.0 / 60.0,
                modes,
            )
        })
        .collect();
    let ids: Vec<u32> = (0..plants).map(|i| (i * 8 / plants) as u32).collect();
    let bank = ModalBank::new(species, ids);
    let Ok(mut gpu) = FoliageModalGpu::new(&device, &bank) else {
        panic!("foliage modal passes did not build");
    };
    let info = device.adapter.get_info();
    if !gpu.enable_timestamps(&device, batch) {
        println!("{}: no timestamp queries, nothing recorded", info.name);
        return;
    }
    let inputs = vec![PlantInput::uniform([6.0, 0.0, 1.5], 0.15); plants];
    let mut modal = Vec::new();
    let mut bone = Vec::new();
    for _ in 0..34 {
        gpu.run_frame(&device, std::slice::from_ref(&inputs), &[Vec::new()]);
        if let Ok(Some([m, b])) = gpu.pass_ms(&device) {
            modal.push(m);
            bone.push(b);
        }
    }
    let median = |v: &mut Vec<f64>| {
        v.drain(..2.min(v.len()));
        v.sort_by(f64::total_cmp);
        v.get(v.len() / 2).copied().unwrap_or(0.0)
    };
    println!(
        "{} ({:?}): {plants} plants x {modes} modes, {} bones: modal step {:.4} ms, bone pass {:.4} ms (median of 32, \
         batch {batch})",
        info.name,
        info.backend,
        gpu.total_bones(),
        median(&mut modal),
        median(&mut bone)
    );
}

// ---- T0 in WGSL (spec 141 § 4.5, ADR-10994) ----

use regia_render::foliage_dynamics::t0::{
    T0Event, T0Statistics, pack_t0_counts, pack_t0_events, pack_t0_modes, plant_key, t0_modal, t0_modes,
};

#[test]
fn t0_wgsl_matches_cpu_mirror() {
    let Some(device) = device() else {
        return;
    };
    // The WGSL closed forms (what a vertex stage evaluates, no compute needed) equal the f64 CPU
    // mirror for the stationary synthesis, a gust front, an impulse and a hand-off.
    let sp = SpeciesTable::new(&chain_plant(4, 8, 0.5), 1.0 / 60.0, 8);
    let mut stats = T0Statistics {
        turbulence_intensity: 0.2,
        ..T0Statistics::default()
    };
    for s in 0..4 {
        stats.sample_mean[s] = [6.0 + s as f32, 0.0, 1.0];
        stats.sample_profile[s] = 0.6 + 0.1 * s as f32;
    }
    let modes = t0_modes(&sp, &stats);
    let roots: Vec<[f32; 3]> = (0..64)
        .map(|i| [3.1 * i as f32 - 90.0, 0.0, 1.7 * (i % 7) as f32 - 5.3])
        .collect();
    let handoff_root = roots[5];
    let events = vec![
        T0Event::Gust {
            spawn_tick: 60,
            origin_m: [-120.0, 0.0],
            direction: [1.0, 0.0],
            speed_m_per_s: 9.0,
            strength_m_per_s: 7.0,
            lateral_extent_m: 150.0,
            rise_m: 15.0,
            decay_m: 60.0,
        },
        T0Event::Impulse {
            tick: 120,
            position: roots[10],
            radius_m: 8.0,
            impulse: [30.0, 0.0, -10.0],
        },
        T0Event::Handoff {
            tick: 90,
            plant: plant_key(handoff_root),
            root: handoff_root,
            q: [0.2, -0.1, 0.05, 0.0],
            qd: [0.0, 0.3, 0.0, 0.0],
        },
    ];
    let mut queries = Vec::new();
    for r in &roots {
        for t in [0.5f32, 2.0, 3.3, 7.5, 12.0, 20.0] {
            queries.push([r[0], r[1], r[2], t]);
        }
    }
    let d = &device.device;
    let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("foliage t0"),
        source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/foliage_t0.wgsl").into()),
    });
    let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("t0_eval"),
        layout: None,
        module: &module,
        entry_point: Some("t0_eval"),
        compilation_options: Default::default(),
        cache: None,
    });
    let f32s = |v: &[[f32; 4]]| -> Vec<u8> { v.iter().flatten().flat_map(|x| x.to_le_bytes()).collect() };
    use wgpu::util::DeviceExt;
    let buf = |label: &str, bytes: Vec<u8>, usage: wgpu::BufferUsages| {
        d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents: &bytes,
            usage,
        })
    };
    let counts = pack_t0_counts(queries.len() as u32, modes.len() as u32, events.len() as u32);
    let ub = buf("t0 counts", counts, wgpu::BufferUsages::UNIFORM);
    let mb = buf(
        "t0 modes",
        f32s(&pack_t0_modes(&modes)),
        wgpu::BufferUsages::STORAGE,
    );
    let eb = buf(
        "t0 events",
        f32s(&pack_t0_events(&sp, &stats, &events, 60.0)),
        wgpu::BufferUsages::STORAGE,
    );
    let qb = buf("t0 queries", f32s(&queries), wgpu::BufferUsages::STORAGE);
    let out_size = (queries.len() * 16) as u64;
    let ob = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("t0 out"),
        size: out_size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let rb = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("t0 read"),
        size: out_size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[&ub, &mb, &eb, &qb, &ob]
            .iter()
            .enumerate()
            .map(|(i, b)| wgpu::BindGroupEntry {
                binding: i as u32,
                resource: b.as_entire_binding(),
            })
            .collect::<Vec<_>>(),
    });
    let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    {
        let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bg, &[]);
        pass.dispatch_workgroups((queries.len() as u32).div_ceil(64), 1, 1);
    }
    enc.copy_buffer_to_buffer(&ob, 0, &rb, 0, out_size);
    device.queue.submit([enc.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    rb.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    let _ = d.poll(wgpu::PollType::wait_indefinitely());
    assert!(matches!(rx.recv(), Ok(Ok(()))), "readback");
    let bytes = rb.slice(..).get_mapped_range().expect("mapped").to_vec();
    let (vals, _) = bytes.as_chunks::<4>();
    let got: Vec<f32> = vals.iter().map(|b| f32::from_le_bytes(*b)).collect();
    let mut peak = 0.0f64;
    let mut worst = 0.0f64;
    for (qi, q) in queries.iter().enumerate() {
        let root = [q[0], q[1], q[2]];
        let want = t0_modal(&sp, &modes, &stats, root, &events, f64::from(q[3]), 60.0);
        for k in 0..modes.len() {
            peak = peak.max(want[k].abs());
            worst = worst.max((f64::from(got[qi * 4 + k]) - want[k]).abs());
        }
    }
    println!(
        "T0 WGSL vs CPU: {} queries, max |dq| {worst:.3e}, peak |q| {peak:.3e}",
        queries.len()
    );
    assert!(peak > 1e-4, "T0 moves ({peak})");
    assert!(worst <= 2e-3 * peak, "WGSL T0 differs by {worst} (peak {peak})");
}

#[test]
fn modal_pass_ms_rejects_unresolved_zero_timestamps() {
    let Some(device) = device() else {
        return;
    };
    let species = vec![SpeciesTable::new(&chain_plant(4, 4, 0.5), 1.0 / 60.0, 4)];
    let bank = ModalBank::new(species, vec![0]);
    let Ok(mut gpu) = FoliageModalGpu::new(&device, &bank) else {
        panic!("foliage modal passes did not build");
    };
    if !gpu.enable_timestamps(&device, 1) {
        return;
    }
    // Before any run_frame writes valid queries, the resolve buffer holds unresolved zeros.
    // pass_ms must reject them as None, never a 0.0 ms sample (ADR-11316).
    let sample = gpu.pass_ms(&device).expect("timestamp readback");
    assert_eq!(
        sample, None,
        "unresolved zero timestamps must return None, not a zero-cost sample"
    );
}

#[test]
fn t0_wgsl_matches_cpu_mirror_critical_and_overdamped() {
    let Some(device) = device() else {
        return;
    };
    use regia_render::foliage_dynamics::runtime::zoh_transition;
    // Modes span critically damped (1.0), overdamped (1.6, 2.0) and underdamped (0.08).
    let mut model = chain_plant(4, 4, 0.5);
    let zetas = [1.0f32, 1.6, 2.0, 0.08];
    for (m, &z) in model.modes.iter_mut().zip(&zetas) {
        m.zeta = z;
    }
    let sp = SpeciesTable::new(&model, 1.0 / 60.0, 4);
    let stats = T0Statistics::default();
    let modes = t0_modes(&sp, &stats);
    let roots: Vec<[f32; 3]> = (0..16)
        .map(|i| [4.0 * i as f32 - 20.0, 0.0, 2.0 * (i % 4) as f32 - 3.0])
        .collect();
    let handoff_root = roots[0];
    let handoff_q = [0.3f32, -0.25, 0.2, 0.15];
    let handoff_qd = [-0.2f32, 0.4, -0.1, 0.05];
    let events = vec![
        T0Event::Handoff {
            tick: 0,
            plant: plant_key(handoff_root),
            root: handoff_root,
            q: handoff_q,
            qd: handoff_qd,
        },
        T0Event::Gust {
            spawn_tick: 120,
            origin_m: [-30.0, 0.0],
            direction: [1.0, 0.0],
            speed_m_per_s: 10.0,
            strength_m_per_s: 8.0,
            lateral_extent_m: 100.0,
            rise_m: 10.0,
            // Decay rate 1/(decay_m/speed) ≈ omega_0 tests near-resonant critical/overdamped gust.
            decay_m: 10.0 / sp.omega[0],
        },
        T0Event::Impulse {
            tick: 180,
            position: roots[4],
            radius_m: 6.0,
            impulse: [25.0, 0.0, -5.0],
        },
    ];
    // Query 0: handoff_root at t = 0.5 s (before the gust arrives at t >= 2 s).
    let mut queries = vec![[handoff_root[0], handoff_root[1], handoff_root[2], 0.5f32]];
    for r in &roots {
        for t in [0.25f32, 0.5, 2.5, 4.0, 8.0] {
            queries.push([r[0], r[1], r[2], t]);
        }
    }
    let d = &device.device;
    let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("foliage t0 critical/overdamped"),
        source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/foliage_t0.wgsl").into()),
    });
    let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("t0_eval"),
        layout: None,
        module: &module,
        entry_point: Some("t0_eval"),
        compilation_options: Default::default(),
        cache: None,
    });
    let f32s = |v: &[[f32; 4]]| -> Vec<u8> { v.iter().flatten().flat_map(|x| x.to_le_bytes()).collect() };
    use wgpu::util::DeviceExt;
    let buf = |label: &str, bytes: Vec<u8>, usage: wgpu::BufferUsages| {
        d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents: &bytes,
            usage,
        })
    };
    let counts = pack_t0_counts(queries.len() as u32, modes.len() as u32, events.len() as u32);
    let ub = buf("t0 counts", counts, wgpu::BufferUsages::UNIFORM);
    let mb = buf(
        "t0 modes",
        f32s(&pack_t0_modes(&modes)),
        wgpu::BufferUsages::STORAGE,
    );
    let eb = buf(
        "t0 events",
        f32s(&pack_t0_events(&sp, &stats, &events, 60.0)),
        wgpu::BufferUsages::STORAGE,
    );
    let qb = buf("t0 queries", f32s(&queries), wgpu::BufferUsages::STORAGE);
    let out_size = (queries.len() * 16) as u64;
    let ob = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("t0 out"),
        size: out_size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let rb = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("t0 read"),
        size: out_size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[&ub, &mb, &eb, &qb, &ob]
            .iter()
            .enumerate()
            .map(|(i, b)| wgpu::BindGroupEntry {
                binding: i as u32,
                resource: b.as_entire_binding(),
            })
            .collect::<Vec<_>>(),
    });
    let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    {
        let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bg, &[]);
        pass.dispatch_workgroups((queries.len() as u32).div_ceil(64), 1, 1);
    }
    enc.copy_buffer_to_buffer(&ob, 0, &rb, 0, out_size);
    device.queue.submit([enc.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    rb.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    let _ = d.poll(wgpu::PollType::wait_indefinitely());
    assert!(matches!(rx.recv(), Ok(Ok(()))), "readback");
    let bytes = rb.slice(..).get_mapped_range().expect("mapped").to_vec();
    let (vals, _) = bytes.as_chunks::<4>();
    let got: Vec<f32> = vals.iter().map(|b| f32::from_le_bytes(*b)).collect();
    assert!(got.iter().all(|v| v.is_finite()), "WGSL T0 output must be finite");
    // Query 0: handoff at t = 0.5 s must match the exact ZOH decay for critical & overdamped modes.
    for (k, &z) in zetas.iter().enumerate() {
        let zoh = zoh_transition(f64::from(sp.omega[k]), f64::from(z), 0.5);
        let expected =
            f64::from(zoh.a[0]) * f64::from(handoff_q[k]) + f64::from(zoh.a[1]) * f64::from(handoff_qd[k]);
        let actual = f64::from(got[k]);
        assert!(
            (actual - expected).abs() < 1e-4,
            "WGSL handoff mode {k} (zeta {z}): got {actual}, exact ZOH {expected}"
        );
    }
    // Every query must match the f64 CPU mirror across all four modes.
    let mut peak = 0.0f64;
    let mut worst = 0.0f64;
    for (qi, q) in queries.iter().enumerate() {
        let root = [q[0], q[1], q[2]];
        let want = t0_modal(&sp, &modes, &stats, root, &events, f64::from(q[3]), 60.0);
        for k in 0..modes.len() {
            peak = peak.max(want[k].abs());
            worst = worst.max((f64::from(got[qi * 4 + k]) - want[k]).abs());
        }
    }
    println!(
        "T0 WGSL vs CPU (critical/overdamped): {} queries, max |dq| {worst:.3e}, peak |q| {peak:.3e}",
        queries.len()
    );
    assert!(peak > 1e-3, "T0 moves ({peak})");
    assert!(
        worst <= 2e-3 * peak,
        "WGSL T0 critical/overdamped differs from CPU by {worst} (peak {peak})"
    );
}

#[test]
fn modal_passes_in_a_caller_encoder_match_run_frame() {
    let Some(device) = device() else {
        return;
    };
    // The same bank run through `run_frame` and through `encode_frame` into a frame encoder that
    // records other work before and after: state and bones are bit-identical every frame, and a
    // frame with no ticks records nothing.
    let species: Vec<SpeciesTable> = (0..3)
        .map(|s| SpeciesTable::new(&chain_plant(4 + s, 6, 0.4 + 0.1 * s as f32), 1.0 / 60.0, 6))
        .collect();
    let plants = 300usize;
    let ids: Vec<u32> = (0..plants).map(|i| (i * 3 / plants) as u32).collect();
    let bank = ModalBank::new(species, ids);
    let (Ok(mut own), Ok(mut shared)) = (
        FoliageModalGpu::new(&device, &bank),
        FoliageModalGpu::new(&device, &bank),
    ) else {
        panic!("foliage modal passes did not build");
    };
    let scratch = device.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("frame scratch"),
        size: 256,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut enc = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    assert!(
        !shared.encode_frame(&device, &mut enc, &[], &[]),
        "zero ticks record no pass"
    );
    drop(enc);
    for frame in 0..12u32 {
        let wind = [4.0 + frame as f32, 0.0, 1.0 + 0.25 * frame as f32];
        let inputs = vec![PlantInput::uniform(wind, 0.0); plants];
        let ticks = vec![inputs; 1 + (frame % 4) as usize];
        let points = vec![
            vec![PointForce {
                plant: frame % plants as u32,
                bone: 1,
                force: [2.0, 0.0, -1.0],
            }];
            ticks.len()
        ];
        own.run_frame(&device, &ticks, &points);
        let mut enc = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("frame") });
        enc.clear_buffer(&scratch, 0, None);
        assert!(shared.encode_frame(&device, &mut enc, &ticks, &points));
        enc.clear_buffer(&scratch, 0, None);
        device.queue.submit([enc.finish()]);
        let (a, b) = (
            own.read_state(&device).expect("state"),
            shared.read_state(&device).expect("state"),
        );
        assert!(
            a.iter()
                .zip(&b)
                .all(|(x, y)| x[0].to_bits() == y[0].to_bits() && x[1].to_bits() == y[1].to_bits()),
            "frame {frame}: state differs between run_frame and encode_frame"
        );
        assert_eq!(
            own.read_bones(&device).expect("bones"),
            shared.read_bones(&device).expect("bones"),
            "frame {frame}: bones differ"
        );
    }
    let moved = own
        .read_state(&device)
        .expect("state")
        .iter()
        .any(|s| s[0].abs() > 1e-5);
    assert!(moved, "the wind moved the plants");
}

#[test]
fn gpu_plant_state_seed_matches_cpu_bank() {
    let Some(device) = device() else {
        return;
    };
    // Two plants are seeded mid-run, as a promotion from T0 seeds them, on the CPU bank and on
    // the GPU passes alike; the GPU state then follows the CPU recurrence to 1e-4 relative, for
    // the seeded plants and the rest.
    let species: Vec<SpeciesTable> = (0..2)
        .map(|s| SpeciesTable::new(&chain_plant(4 + s, 6, 0.35 + 0.1 * s as f32), 1.0 / 60.0, 6))
        .collect();
    let plants = 256usize;
    let ids: Vec<u32> = (0..plants).map(|i| (i * 2 / plants) as u32).collect();
    let mut cpu = ModalBank::new(species, ids);
    let Ok(mut gpu) = FoliageModalGpu::new(&device, &cpu) else {
        panic!("foliage modal passes did not build");
    };
    let inputs = vec![PlantInput::uniform([5.0, 0.0, 2.0], 0.0); plants];
    let seeds: [(usize, [f32; 6], [f32; 6]); 2] = [
        (
            7,
            [0.3, -0.2, 0.1, 0.05, -0.04, 0.02],
            [-1.0, 0.5, 0.2, 0.0, 0.1, -0.1],
        ),
        (
            200,
            [-0.25, 0.15, 0.0, -0.06, 0.03, 0.0],
            [0.8, -0.3, 0.1, 0.2, 0.0, 0.05],
        ),
    ];
    for frame in 0..30 {
        if frame == 10 {
            for (i, q, qd) in &seeds {
                cpu.set_plant_state(*i, q, qd);
                gpu.set_plant_state(&device, *i, q, qd);
            }
            // Past the bank: ignored.
            gpu.set_plant_state(&device, plants, &[1.0], &[1.0]);
        }
        let ticks = vec![inputs.clone(); 2];
        for t in &ticks {
            cpu.step(t, &[]);
        }
        gpu.run_frame(&device, &ticks, &[Vec::new(), Vec::new()]);
    }
    let got = gpu.read_state(&device).expect("state readback");
    let want = cpu.raw_state(false);
    let peak = want.iter().fold(0.0f32, |a, s| a.max(s[0].abs()));
    let worst = got.iter().zip(want).fold(0.0f32, |a, (g, c)| {
        a.max((g[0] - c[0]).abs()).max((g[1] - c[1]).abs())
    });
    assert!(peak > 1e-3, "the plants moved (peak {peak})");
    assert!(
        worst <= 1e-4 * peak,
        "GPU differs from CPU after seeding: relative {}",
        worst / peak
    );
    // The seed moved the seeded plants away from an unseeded plant of the same species.
    let mode0 = |i: usize| got[i][0];
    assert!(
        (mode0(7) - mode0(8)).abs() > 1e-4,
        "plant 7's seed shows in its state"
    );
}

#[test]
fn gpu_state_delta_matches_cpu_release() {
    let Some(device) = device() else {
        return;
    };
    // T2 releases queued on the GPU passes (`add_plant_state`) follow the CPU bank's
    // `add_plant_state` to 1e-4 relative: two deltas for one plant sum, a set after an add wins,
    // a frame with no ticks keeps the queue, and a queue of more than `MAX_STATE_DELTAS` plants
    // drains over two frames in plant order. The delta lands in the state the next bone pass
    // reads as its previous tick: that plant's previous-tick bones differ from a control bank's,
    // a neighbour's stay bit-identical.
    use regia_render::foliage_dynamics::gpu::MAX_STATE_DELTAS;
    let species: Vec<SpeciesTable> = (0..2)
        .map(|s| SpeciesTable::new(&chain_plant(4 + s, 6, 0.35 + 0.1 * s as f32), 1.0 / 60.0, 6))
        .collect();
    let plants = 300usize;
    assert!(plants > MAX_STATE_DELTAS);
    let ids: Vec<u32> = (0..plants).map(|i| (i * 2 / plants) as u32).collect();
    let mut cpu = ModalBank::new(species, ids);
    let (Ok(mut gpu), Ok(mut control)) = (
        FoliageModalGpu::new(&device, &cpu),
        FoliageModalGpu::new(&device, &cpu),
    ) else {
        panic!("foliage modal passes did not build");
    };
    let inputs = vec![PlantInput::uniform([5.0, 0.0, 2.0], 0.0); plants];
    let dq = [0.12, -0.08, 0.05, 0.02, -0.03, 0.01];
    let dqd = [-0.6, 0.4, 0.1, -0.05, 0.08, 0.0];
    let scaled = |s: f32| (dq.map(|v| v * s), dqd.map(|v| v * s));
    for frame in 0..24usize {
        if frame == 8 {
            // Plant 7: two releases in one frame sum.
            for s in [1.0, 0.5] {
                let (a, b) = scaled(s);
                cpu.add_plant_state(7, &a, &b);
                gpu.add_plant_state(7, &a, &b);
            }
            // Plant 200: one release with fewer modes than the species keeps (the rest add 0).
            cpu.add_plant_state(200, &dq[..3], &dqd[..3]);
            gpu.add_plant_state(200, &dq[..3], &dqd[..3]);
            // Plant 150: a set after the add wins.
            let (a, b) = scaled(2.0);
            cpu.add_plant_state(150, &a, &b);
            gpu.add_plant_state(150, &a, &b);
            cpu.set_plant_state(150, &[0.1, 0.0, -0.05], &[0.0, 0.2, 0.0]);
            gpu.set_plant_state(&device, 150, &[0.1, 0.0, -0.05], &[0.0, 0.2, 0.0]);
            // Past the bank: ignored.
            gpu.add_plant_state(plants, &dq, &dqd);
            assert_eq!(gpu.pending_state_deltas(), 2, "plants 7 and 200 are queued");
            control.set_plant_state(&device, 150, &[0.1, 0.0, -0.05], &[0.0, 0.2, 0.0]);
            let mut enc = device
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
            assert!(!gpu.encode_frame(&device, &mut enc, &[], &[]));
            drop(enc);
            assert_eq!(
                gpu.pending_state_deltas(),
                2,
                "a frame with no ticks keeps the queue"
            );
        }
        if frame == 15 {
            for i in 0..plants {
                let (a, b) = scaled(0.1 + (i % 7) as f32 * 0.05);
                gpu.add_plant_state(i, &a, &b);
                if i < MAX_STATE_DELTAS {
                    cpu.add_plant_state(i, &a, &b);
                }
            }
        }
        if frame == 16 {
            for i in MAX_STATE_DELTAS..plants {
                let (a, b) = scaled(0.1 + (i % 7) as f32 * 0.05);
                cpu.add_plant_state(i, &a, &b);
            }
        }
        // One tick on the frames that apply deltas, so the bone pass's previous tick is the state
        // the deltas were added to.
        let n_ticks = if (8..=9).contains(&frame) || (15..=16).contains(&frame) {
            1
        } else {
            2
        };
        let ticks = vec![inputs.clone(); n_ticks];
        for t in &ticks {
            cpu.step(t, &[]);
        }
        let none = vec![Vec::new(); n_ticks];
        gpu.run_frame(&device, &ticks, &none);
        control.run_frame(&device, &ticks, &none);
        if frame == 8 {
            assert_eq!(gpu.pending_state_deltas(), 0);
            let (a, b) = (
                gpu.read_bones(&device).expect("bones"),
                control.read_bones(&device).expect("bones"),
            );
            // Species 0 plants have 4 bones: plant 7 is bones 28..32, plant 8 is 32..36.
            let prev_differs = (28..32).any(|j| a[j][0] != b[j][0] || a[j][1] != b[j][1]);
            assert!(prev_differs, "plant 7's previous-tick bones include its delta");
            assert_eq!(a[32..36], b[32..36], "plant 8 has no delta: bones bit-identical");
        }
        if frame == 15 {
            assert_eq!(
                gpu.pending_state_deltas(),
                plants - MAX_STATE_DELTAS,
                "one frame applies MAX_STATE_DELTAS plants"
            );
        }
        if frame == 16 {
            assert_eq!(gpu.pending_state_deltas(), 0, "the rest drain on the next frame");
        }
        if frame == 8 || frame == 16 || frame == 23 {
            let got = gpu.read_state(&device).expect("state readback");
            let want = cpu.raw_state(false);
            let peak = want.iter().fold(0.0f32, |a, s| a.max(s[0].abs()));
            let worst = got.iter().zip(want).fold(0.0f32, |a, (g, c)| {
                a.max((g[0] - c[0]).abs()).max((g[1] - c[1]).abs())
            });
            assert!(peak > 1e-3, "frame {frame}: the plants moved (peak {peak})");
            assert!(
                worst <= 1e-4 * peak,
                "frame {frame}: GPU differs from CPU after the deltas: relative {}",
                worst / peak
            );
        }
    }
}

/// Spec 141 § 6.2 device plant test (ADR-12339): every plant's pusher count and smallest indices
/// equal the CPU mirror, with pushers clustered on the camera, spread past the grid's edges, piled
/// past the per-plant cap, non-finite, or absent.
#[test]
fn gpu_contact_plant_test_matches_cpu_mirror() {
    use regia_render::foliage_dynamics::{FoliageContactGpu, MAX_NEAR_PUSHERS, PusherGrid};
    let Some(device) = device() else {
        return;
    };
    let mut seed = 0x2545_f491u32;
    let mut next = move |a: f32, b: f32| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        a + (b - a) * ((seed >> 8) as f32 / (1u32 << 24) as f32)
    };
    let camera = Vec3::new(-412.7, 3.0, 1290.2);
    let plant_count = 20_000;
    let Ok(mut pass) = FoliageContactGpu::new(&device, plant_count, 512) else {
        panic!("contact pass builds");
    };
    let mut checked_pairs = 0usize;
    let mut capped_plants = 0usize;
    for (case, (count, spread)) in [(300usize, 40.0f32), (500, 300.0), (0, 10.0), (20, 1.0)]
        .into_iter()
        .enumerate()
    {
        let mut bounds: Vec<(Vec3, f32)> = (0..count)
            .map(|_| {
                let c = camera + Vec3::new(next(-spread, spread), next(-1.0, 4.0), next(-spread, spread));
                (c, next(0.2, 3.0))
            })
            .collect();
        if case == 1 {
            bounds[7].0.x = f32::NAN;
            bounds[9].1 = f32::INFINITY;
        }
        let plants: Vec<[f32; 4]> = (0..plant_count)
            .map(|i| {
                if case == 0 && i == 5 {
                    return [f32::NAN, 0.0, 0.0, 1.0];
                }
                let s = spread * 1.1;
                let p = camera + Vec3::new(next(-s, s), next(-1.0, 4.0), next(-s, s));
                [p.x, p.y, p.z, next(0.1, 8.0)]
            })
            .collect();
        let grid = PusherGrid::new(camera, &bounds);
        let (Ok(()), Ok(())) = (
            pass.set_pushers(&device, &grid),
            pass.set_plants(&device, &plants),
        ) else {
            panic!("uploads fit");
        };
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("contact test"),
            });
        pass.encode(&device, &mut encoder);
        device.queue.submit([encoder.finish()]);
        let Ok(near) = pass.read_near(&device) else {
            panic!("readback");
        };
        assert_eq!(near.len(), plant_count);
        for (i, (got, pl)) in near.iter().zip(&plants).enumerate() {
            let p = Vec3::new(pl[0], pl[1], pl[2]);
            let want = grid.near_capped(p, pl[3]);
            if got == &want {
                checked_pairs += want.total as usize;
                capped_plants += usize::from(want.total as usize > MAX_NEAR_PUSHERS);
                continue;
            }
            // A pair may differ only where the squared distance rounds across the limit (the
            // device may fuse the multiply-adds).
            let mut all = Vec::new();
            grid.near(p, pl[3] * (1.0 + 1e-5) + 1e-5, &mut all);
            let mut inner = Vec::new();
            grid.near(p, (pl[3] * (1.0 - 1e-5) - 1e-5).max(0.0), &mut inner);
            assert!(
                (inner.len()..=all.len()).contains(&(got.total as usize)),
                "case {case} plant {i}: device {got:?}, mirror {want:?}"
            );
        }
        if case == 0 {
            assert_eq!(near[5].total, 0, "a non-finite plant matches none");
        }
    }
    assert!(
        checked_pairs > 10_000,
        "the fixture exercises contact: {checked_pairs} pairs"
    );
    assert!(
        capped_plants > 100,
        "the fixture exercises the per-plant cap: {capped_plants} plants"
    );
}

/// Spec 141 § 6.2 device bone capsule test (ADR-12365): after the plant test, every bone of every
/// plant gets the same deepest contact as the CPU mirror over the pushers the device kept, under
/// the bone pass's current pose, with plants rotated, scaled and spread over two species.
#[test]
fn gpu_bone_contact_matches_cpu_mirror() {
    use regia_core::math::{Affine3A, Quat};
    use regia_render::foliage_dynamics::contact::{ContactTable, PusherCapsule, capsule_penetration};
    use regia_render::foliage_dynamics::runtime::BoneXform;
    use regia_render::foliage_dynamics::{
        ContactPlantFrame, FoliageBoneContactGpu, FoliageContactGpu, PusherGrid, mirror_bone_hits,
    };
    let Some(device) = device() else {
        return;
    };
    let mut seed = 0x6b43_a9b5u32;
    let mut next = move |a: f32, b: f32| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        a + (b - a) * ((seed >> 8) as f32 / (1u32 << 24) as f32)
    };
    let models = [chain_plant(4, 6, 0.35), chain_plant(5, 6, 0.45)];
    let species: Vec<SpeciesTable> = models
        .iter()
        .map(|m| SpeciesTable::new(m, 1.0 / 60.0, 6))
        .collect();
    let tables: Vec<ContactTable> = models
        .iter()
        .zip(&species)
        .map(|(m, s)| ContactTable::new(m, s))
        .collect();
    let plants = 600usize;
    let ids: Vec<u32> = (0..plants).map(|i| (i * 2 / plants) as u32).collect();
    let bank = ModalBank::new(species.clone(), ids.clone());
    let Ok(mut modal) = FoliageModalGpu::new(&device, &bank) else {
        panic!("foliage modal passes did not build");
    };
    // Bend the plants so the pose is not the rest pose.
    let inputs = vec![PlantInput::uniform([7.0, 0.0, -3.0], 0.0); plants];
    for _ in 0..20 {
        modal.run_frame(
            &device,
            &[inputs.clone(), inputs.clone()],
            &[Vec::new(), Vec::new()],
        );
    }
    // Plants on a 1.5 m lattice around the camera, each rotated about y, tilted and scaled.
    let camera = Vec3::new(803.0, 12.0, -95.5);
    let mut bone_base = 0u32;
    let mut frames = Vec::with_capacity(plants);
    let mut points = Vec::with_capacity(plants);
    for (i, &s) in ids.iter().enumerate() {
        let scale = next(0.7, 1.4);
        let pos = camera
            + Vec3::new(
                (i % 25) as f32 * 1.5 - 18.0,
                next(-0.2, 0.2),
                (i / 25) as f32 * 1.5 - 18.0,
            );
        let rot =
            Quat::from_rotation_y(next(0.0, std::f32::consts::TAU)) * Quat::from_rotation_x(next(-0.1, 0.1));
        let world = Affine3A::from_scale_rotation_translation(Vec3::splat(scale), rot, pos);
        frames.push(ContactPlantFrame::new(&world.inverse(), scale, bone_base, s));
        let centre = world.transform_point3(Vec3::new(0.0, 1.0, 0.0));
        points.push([centre.x, centre.y, centre.z, 1.6 * scale]);
        bone_base += species[s as usize].bones as u32;
    }
    // Walkers: up to three capsules each, swept bounding sphere from the capsules' extent.
    let walkers: Vec<Vec<PusherCapsule>> = (0..300)
        .map(|_| {
            let base = camera + Vec3::new(next(-19.0, 19.0), next(-0.3, 0.6), next(-19.0, 19.0));
            (0..1 + (next(0.0, 2.99) as usize))
                .map(|k| {
                    let a = base + Vec3::new(next(-0.4, 0.4), 0.3 + 0.5 * k as f32, next(-0.4, 0.4));
                    let b = a + Vec3::new(next(-0.3, 0.3), next(0.1, 0.8), next(-0.3, 0.3));
                    PusherCapsule::new(a, b, next(0.05, 0.4))
                })
                .collect()
        })
        .collect();
    let bounds: Vec<(Vec3, f32)> = walkers
        .iter()
        .map(|caps| {
            let c = caps.iter().fold(Vec3::ZERO, |s, c| s + c.a + c.b) / (2 * caps.len()) as f32;
            let r = caps
                .iter()
                .map(|k| c.distance(k.a).max(c.distance(k.b)) + k.radius)
                .fold(0.0f32, f32::max);
            (c, r)
        })
        .collect();
    let refs: Vec<(&SpeciesTable, &ContactTable)> = species.iter().zip(&tables).collect();
    let (Ok(mut plant_test), Ok(mut bone_test)) = (
        FoliageContactGpu::new(&device, plants, walkers.len()),
        FoliageBoneContactGpu::new(&device, plants, bone_base as usize, walkers.len(), &refs),
    ) else {
        panic!("contact passes build");
    };
    let caps: Vec<&[PusherCapsule]> = walkers.iter().map(Vec::as_slice).collect();
    let grid = PusherGrid::new(camera, &bounds);
    let uploads = [
        plant_test.set_pushers(&device, &grid),
        plant_test.set_plants(&device, &points),
        bone_test.set_frames(&device, &frames),
        bone_test.set_capsules(&device, &caps),
    ];
    assert!(uploads.iter().all(Result::is_ok), "uploads fit: {uploads:?}");
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("bone contact test"),
        });
    plant_test.encode(&device, &mut encoder);
    let encoded = bone_test.encode(&device, &mut encoder, &plant_test, modal.bones_buffer());
    assert!(encoded.is_ok(), "{encoded:?}");
    device.queue.submit([encoder.finish()]);
    let (Ok(near), Ok(hits), Ok(bones)) = (
        plant_test.read_near(&device),
        bone_test.read_hits(&device),
        modal.read_bones(&device),
    ) else {
        panic!("readbacks");
    };
    assert_eq!(hits.len(), bone_base as usize);
    let mut contacts = 0usize;
    let mut worst = 0.0f32;
    for (i, frame) in frames.iter().enumerate() {
        let sp = &species[frame.species as usize];
        let table = &tables[frame.species as usize];
        let base = frame.bone_base as usize;
        let pose: Vec<BoneXform> = bones[base..base + sp.bones]
            .iter()
            .map(|g| BoneXform {
                rotation: g[2],
                pivot: [g[3][0], g[3][1], g[3][2]],
            })
            .collect();
        let local: Vec<(u32, Vec<PusherCapsule>)> = near[i]
            .indices
            .iter()
            .map(|&j| {
                (
                    j,
                    caps[j as usize]
                        .iter()
                        .map(|c| frame.capsule_to_object(c))
                        .collect(),
                )
            })
            .collect();
        let local_refs: Vec<(u32, &[PusherCapsule])> =
            local.iter().map(|(j, c)| (*j, c.as_slice())).collect();
        let want = mirror_bone_hits(sp, table, &pose, &local_refs);
        for (b, (got, want)) in hits[base..base + sp.bones].iter().zip(&want).enumerate() {
            let depth = |h: &Option<regia_render::foliage_dynamics::BoneHit>| h.map_or(0.0, |h| h.depth);
            let diff = (depth(got) - depth(want)).abs();
            worst = worst.max(diff);
            assert!(
                diff <= 1e-4,
                "plant {i} bone {b}: device {got:?}, mirror {want:?}"
            );
            let Some(g) = got else {
                continue;
            };
            contacts += 1;
            // The device's pusher and point give its depth (a tie may pick another pusher).
            let Some((_, cs)) = local.iter().find(|(j, _)| *j == g.pusher) else {
                panic!("plant {i} bone {b}: pusher {} was not kept", g.pusher);
            };
            let r = table.capsule_radius[b];
            let own = cs
                .iter()
                .map(|c| capsule_penetration(g.point, r, c).0)
                .fold(f32::MIN, f32::max);
            assert!(
                (own - g.depth).abs() <= 1e-4,
                "plant {i} bone {b}: {g:?} recomputes to {own}"
            );
            let n = g.normal;
            assert!(((n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt() - 1.0).abs() <= 1e-4);
        }
    }
    println!("bone contact: {contacts} bones in contact, max |Δ depth| = {worst:.3e}");
    assert!(contacts > 100, "the fixture makes contacts: {contacts}");

    // The same plants in reverse order, then only the even plants and the last: each bone finds its
    // plant after a new upload and gets the same hit, and a bone no plant covers keeps its last hit.
    let rerun = |plant_test: &mut FoliageContactGpu,
                 bone_test: &mut FoliageBoneContactGpu,
                 pts: &[[f32; 4]],
                 frs: &[ContactPlantFrame]| {
        let uploads = [
            plant_test.set_plants(&device, pts),
            bone_test.set_frames(&device, frs),
        ];
        assert!(uploads.iter().all(Result::is_ok), "uploads fit: {uploads:?}");
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("bone contact rerun"),
            });
        plant_test.encode(&device, &mut encoder);
        let encoded = bone_test.encode(&device, &mut encoder, plant_test, modal.bones_buffer());
        assert!(encoded.is_ok(), "{encoded:?}");
        device.queue.submit([encoder.finish()]);
        let Ok(again) = bone_test.read_hits(&device) else {
            panic!("hits readback");
        };
        again
    };
    let reversed: Vec<usize> = (0..plants).rev().collect();
    let even: Vec<usize> = (0..plants)
        .filter(|i| i.is_multiple_of(2) || i + 1 == plants)
        .collect();
    for order in [&reversed, &even] {
        let pts: Vec<[f32; 4]> = order.iter().map(|&i| points[i]).collect();
        let frs: Vec<ContactPlantFrame> = order.iter().map(|&i| frames[i]).collect();
        let again = rerun(&mut plant_test, &mut bone_test, &pts, &frs);
        assert_eq!(again, hits, "reordered or sparse plants");
    }

    // The later plant owns an overlapping range, even when the earlier plant would clear it.
    let touching = (1..plants)
        .find(|&i| {
            let base = frames[i].bone_base as usize;
            hits[base..base + species[frames[i].species as usize].bones]
                .iter()
                .any(Option::is_some)
        })
        .expect("the fixture has contacts after the first plant");
    let mut overlaps = frames.clone();
    overlaps[0] = frames[touching];
    let mut overlap_points = points.clone();
    overlap_points[0] = [1e6, 1e6, 1e6, 0.0];
    let again = rerun(&mut plant_test, &mut bone_test, &overlap_points, &overlaps);
    assert_eq!(again, hits, "last plant owns a shared bone range");

    let empty = rerun(&mut plant_test, &mut bone_test, &[], &[]);
    assert!(empty.is_empty(), "no covered bones after an empty upload");
    let again = rerun(&mut plant_test, &mut bone_test, &points, &frames);
    assert_eq!(again, hits, "restore a layout after an empty upload");

    // Moving the plants changes their transforms but keeps the cached bone-to-plant layout.
    let moved: Vec<ContactPlantFrame> = frames
        .iter()
        .map(|f| {
            ContactPlantFrame::new(
                &Affine3A::from_translation(Vec3::splat(-1e6)),
                f.scale,
                f.bone_base,
                f.species,
            )
        })
        .collect();
    let cleared = rerun(&mut plant_test, &mut bone_test, &points, &moved);
    assert!(
        cleared.iter().all(Option::is_none),
        "changed transforms with the same near pushers"
    );
    let restored = rerun(&mut plant_test, &mut bone_test, &points, &frames);
    assert_eq!(restored, hits, "restored transforms with the same cached layout");
    let far = vec![[1e6, 1e6, 1e6, 0.0]; plants];
    for _ in 0..2 {
        let cleared = rerun(&mut plant_test, &mut bone_test, &far, &moved);
        assert_eq!(cleared.len(), hits.len());
        assert!(
            cleared.iter().all(Option::is_none),
            "no stale contacts after moving"
        );
    }
}

/// Spec 141 § 6.3 item 1 device contact force (ADR-12391): after the plant and bone tests, every
/// bone's force in the modal pass's contact buffer equals the CPU mirror over the device's hits,
/// kept pushers and modal rates, with the momentum cap per pusher, and the next frame is armed to
/// add it.
#[test]
fn gpu_contact_force_matches_cpu_mirror() {
    use regia_core::math::{Affine3A, Quat};
    use regia_render::foliage_dynamics::contact::{ContactTable, MOMENTUM_DT_EFF_S, PusherCapsule};
    use regia_render::foliage_dynamics::{
        ContactPlantFrame, FoliageBoneContactGpu, FoliageContactForceGpu, FoliageContactGpu, PusherGrid,
        PusherMotion, mirror_bone_forces,
    };
    let Some(device) = device() else {
        return;
    };
    let mut seed = 0x1f7c_33d5u32;
    let mut next = move |a: f32, b: f32| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        a + (b - a) * ((seed >> 8) as f32 / (1u32 << 24) as f32)
    };
    let models = [chain_plant(4, 6, 0.35), chain_plant(5, 6, 0.45)];
    let species: Vec<SpeciesTable> = models
        .iter()
        .map(|m| SpeciesTable::new(m, 1.0 / 60.0, 6))
        .collect();
    let tables: Vec<ContactTable> = models
        .iter()
        .zip(&species)
        .map(|(m, s)| ContactTable::new(m, s))
        .collect();
    let plants = 600usize;
    let ids: Vec<u32> = (0..plants).map(|i| (i * 2 / plants) as u32).collect();
    let bank = ModalBank::new(species.clone(), ids.clone());
    let Ok(mut modal) = FoliageModalGpu::new(&device, &bank) else {
        panic!("foliage modal passes did not build");
    };
    // Wind gives the plants a pose and nonzero modal rates.
    let inputs = vec![PlantInput::uniform([7.0, 0.0, -3.0], 0.0); plants];
    for _ in 0..20 {
        modal.run_frame(
            &device,
            &[inputs.clone(), inputs.clone()],
            &[Vec::new(), Vec::new()],
        );
    }
    let camera = Vec3::new(-412.0, 3.0, 220.5);
    let mut bone_base = 0u32;
    let mut frames = Vec::with_capacity(plants);
    let mut points = Vec::with_capacity(plants);
    for (i, &s) in ids.iter().enumerate() {
        let scale = next(0.7, 1.4);
        let pos = camera
            + Vec3::new(
                (i % 25) as f32 * 1.5 - 18.0,
                next(-0.2, 0.2),
                (i / 25) as f32 * 1.5 - 18.0,
            );
        let rot =
            Quat::from_rotation_y(next(0.0, std::f32::consts::TAU)) * Quat::from_rotation_x(next(-0.1, 0.1));
        let world = Affine3A::from_scale_rotation_translation(Vec3::splat(scale), rot, pos);
        frames.push(ContactPlantFrame::new(&world.inverse(), scale, bone_base, s));
        let centre = world.transform_point3(Vec3::new(0.0, 1.0, 0.0));
        points.push([centre.x, centre.y, centre.z, 1.6 * scale]);
        bone_base += species[s as usize].bones as u32;
    }
    let walkers: Vec<Vec<PusherCapsule>> = (0..300)
        .map(|_| {
            let base = camera + Vec3::new(next(-19.0, 19.0), next(-0.3, 0.6), next(-19.0, 19.0));
            (0..1 + (next(0.0, 2.99) as usize))
                .map(|k| {
                    let a = base + Vec3::new(next(-0.4, 0.4), 0.3 + 0.5 * k as f32, next(-0.4, 0.4));
                    let b = a + Vec3::new(next(-0.3, 0.3), next(0.1, 0.8), next(-0.3, 0.3));
                    PusherCapsule::new(a, b, next(0.05, 0.4))
                })
                .collect()
        })
        .collect();
    // Light and heavy walkers, so some plants reach the momentum cap and some do not.
    let motions: Vec<PusherMotion> = (0..walkers.len())
        .map(|_| PusherMotion {
            velocity: Vec3::new(next(-3.0, 3.0), next(-0.5, 0.5), next(-3.0, 3.0)),
            mass_kg: if next(0.0, 1.0) < 0.5 {
                next(0.05, 2.0)
            } else {
                next(40.0, 400.0)
            },
            strength: next(0.0, 1.5),
        })
        .collect();
    let bounds: Vec<(Vec3, f32)> = walkers
        .iter()
        .map(|caps| {
            let c = caps.iter().fold(Vec3::ZERO, |s, c| s + c.a + c.b) / (2 * caps.len()) as f32;
            let r = caps
                .iter()
                .map(|k| c.distance(k.a).max(c.distance(k.b)) + k.radius)
                .fold(0.0f32, f32::max);
            (c, r)
        })
        .collect();
    let refs: Vec<(&SpeciesTable, &ContactTable)> = species.iter().zip(&tables).collect();
    let sp_refs: Vec<&SpeciesTable> = species.iter().collect();
    let (Ok(mut plant_test), Ok(mut bone_test), Ok(mut force)) = (
        FoliageContactGpu::new(&device, plants, walkers.len()),
        FoliageBoneContactGpu::new(&device, plants, bone_base as usize, walkers.len(), &refs),
        FoliageContactForceGpu::new(&device, walkers.len(), &sp_refs),
    ) else {
        panic!("contact passes build");
    };
    let caps: Vec<&[PusherCapsule]> = walkers.iter().map(Vec::as_slice).collect();
    let grid = PusherGrid::new(camera, &bounds);
    let uploads = [
        plant_test.set_pushers(&device, &grid),
        plant_test.set_plants(&device, &points),
        bone_test.set_frames(&device, &frames),
        bone_test.set_capsules(&device, &caps),
        force.set_pushers(&device, &motions),
    ];
    assert!(uploads.iter().all(Result::is_ok), "uploads fit: {uploads:?}");
    assert!(!modal.contact_forces_armed());
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("contact force test"),
        });
    plant_test.encode(&device, &mut encoder);
    let bones_encoded = bone_test.encode(&device, &mut encoder, &plant_test, modal.bones_buffer());
    assert!(bones_encoded.is_ok(), "{bones_encoded:?}");
    let encoded = force.encode(&device, &mut encoder, &plant_test, &bone_test, &mut modal);
    assert!(encoded.is_ok(), "{encoded:?}");
    assert!(modal.contact_forces_armed(), "the force pass arms the next frame");
    device.queue.submit([encoder.finish()]);
    let (Ok(near), Ok(hits), Ok(state), Ok(got)) = (
        plant_test.read_near(&device),
        bone_test.read_hits(&device),
        modal.read_state(&device),
        modal.read_contact_forces(&device),
    ) else {
        panic!("readbacks");
    };
    assert_eq!(got.len(), bone_base as usize);
    let (mut pushed, mut capped, mut free) = (0usize, 0usize, 0usize);
    let mut worst = 0.0f32;
    for (i, frame) in frames.iter().enumerate() {
        let sp = &species[frame.species as usize];
        let base = frame.bone_base as usize;
        let qd: Vec<f32> = (0..sp.modes).map(|k| state[k * plants + i][1]).collect();
        let plant_hits = &hits[base..base + sp.bones];
        let want = mirror_bone_forces(sp, frame, plant_hits, &qd, &near[i].indices, &motions);
        let scale = want
            .iter()
            .map(|f| (f[0] * f[0] + f[1] * f[1] + f[2] * f[2]).sqrt())
            .fold(1.0f32, f32::max);
        for (b, (g, w)) in got[base..base + sp.bones].iter().zip(&want).enumerate() {
            for (gc, wc) in g.iter().zip(w) {
                let diff = (gc - wc).abs() / scale;
                worst = worst.max(diff);
                assert!(
                    diff <= 1e-4,
                    "plant {i} bone {b}: device {g:?}, mirror {w:?} (hit {:?})",
                    plant_hits[b]
                );
            }
            pushed += usize::from(w.iter().any(|c| *c != 0.0));
        }
        // Which kept pushers ended at their cap (the same per-pusher totals the mirror caps).
        for &j in &near[i].indices {
            let mine: Vec<&[f32; 3]> = plant_hits
                .iter()
                .zip(&want)
                .filter(|(h, _)| h.is_some_and(|h| h.pusher == j))
                .map(|(_, f)| f)
                .collect();
            if mine.is_empty() {
                continue;
            }
            let t = mine
                .iter()
                .fold([0.0f32; 3], |t, f| [t[0] + f[0], t[1] + f[1], t[2] + f[2]]);
            let m = (t[0] * t[0] + t[1] * t[1] + t[2] * t[2]).sqrt();
            let v = frame.to_object.map(|r| {
                let p = motions[j as usize].velocity;
                r[0] * p.x + r[1] * p.y + r[2] * p.z
            });
            let cap = motions[j as usize].mass_kg * (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
                / MOMENTUM_DT_EFF_S;
            if m > 0.0 && (m - cap).abs() <= 1e-3 * cap {
                capped += 1;
            } else if m > 0.0 {
                free += 1;
            }
        }
    }
    println!(
        "contact force: {pushed} bones pushed, {capped} capped and {free} free pusher totals, \
         max relative |Δ F| = {worst:.3e}"
    );
    assert!(pushed > 100, "the fixture pushes bones: {pushed}");
    assert!(
        capped > 0 && free > 0,
        "the fixture covers both sides of the cap: {capped} {free}"
    );
}

/// ADR-12391: per-bone contact forces step the modal state as point forces on the same bones on
/// the frame's first tick do, and only on the next frame that records ticks.
#[test]
fn gpu_contact_forces_step_like_point_forces() {
    let Some(device) = device() else {
        return;
    };
    let models = [chain_plant(4, 6, 0.35), chain_plant(5, 6, 0.45)];
    let species: Vec<SpeciesTable> = models
        .iter()
        .map(|m| SpeciesTable::new(m, 1.0 / 60.0, 6))
        .collect();
    let plants = 12usize;
    let ids: Vec<u32> = (0..plants).map(|i| (i % 2) as u32).collect();
    let bank = ModalBank::new(species.clone(), ids.clone());
    let (Ok(mut a), Ok(mut b)) = (
        FoliageModalGpu::new(&device, &bank),
        FoliageModalGpu::new(&device, &bank),
    ) else {
        panic!("foliage modal passes did not build");
    };
    let inputs = vec![PlantInput::uniform([5.0, 0.0, 2.0], 0.0); plants];
    let wind = [inputs.clone(), inputs.clone()];
    for _ in 0..5 {
        a.run_frame(&device, &wind, &[Vec::new(), Vec::new()]);
        b.run_frame(&device, &wind, &[Vec::new(), Vec::new()]);
    }
    // One force per bone, in plant and bone order.
    let mut forces = Vec::new();
    let mut listed = Vec::new();
    for (i, &s) in ids.iter().enumerate() {
        for bone in 0..species[s as usize].bones {
            let x = (i * 7 + bone * 3) as f32;
            let f = [
                (x * 0.37).sin() * 20.0,
                (x * 0.11).cos() * 5.0,
                (x * 0.53).sin() * 20.0,
            ];
            forces.push(f);
            listed.push(PointForce {
                plant: i as u32,
                bone: bone as u16,
                force: f,
            });
        }
    }
    assert!(listed.len() <= 256, "one frame's point forces fit");
    a.set_contact_forces(&device, &forces);
    assert!(a.contact_forces_armed());
    a.run_frame(&device, &wind, &[Vec::new(), Vec::new()]);
    b.run_frame(&device, &wind, &[listed, Vec::new()]);
    assert!(!a.contact_forces_armed(), "a frame disarms the forces");
    let compare = |what: &str, a: &FoliageModalGpu, b: &FoliageModalGpu| {
        let (Ok(sa), Ok(sb)) = (a.read_state(&device), b.read_state(&device)) else {
            panic!("readbacks");
        };
        let mut moved = 0.0f32;
        for (k, (x, y)) in sa.iter().zip(&sb).enumerate() {
            for (p, q) in x.iter().zip(y) {
                assert!(
                    (p - q).abs() <= 1e-6 * p.abs().max(q.abs()).max(1e-3),
                    "{what}: state {k}: contact {x:?}, points {y:?}"
                );
                moved = moved.max(p.abs());
            }
        }
        assert!(moved > 0.0, "{what}: the plants move");
    };
    compare("after the forced frame", &a, &b);
    // A second frame without forces: the contact buffer still holds them but is not armed.
    a.run_frame(&device, &wind, &[Vec::new(), Vec::new()]);
    b.run_frame(&device, &wind, &[Vec::new(), Vec::new()]);
    compare("after the next frame", &a, &b);
    // Zero ticks record nothing and keep the forces armed.
    a.set_contact_forces(&device, &forces);
    a.run_frame(&device, &[], &[]);
    assert!(
        a.contact_forces_armed(),
        "a frame with no ticks keeps the forces armed"
    );
}

/// Records the GPU times of the device contact passes (plant test, bone test, contact force) at a
/// tier's capacity (printed, not asserted; spec 141 § 15.1 `pushers`). `FOLIAGE_TIER=deck` takes
/// the Deck row (8,192 plants × 8 modes, 8 bones each, 16 pushers), the default is Desktop High
/// (65,536 × 16, 16 bones each = 1 M bones, 64 pushers); `FOLIAGE_BATCH` (default 16) repeats each
/// dispatch inside its pass. Plants fill the 256 m pusher grid; the pushers, three capsules each,
/// stand next to plants within 12 m of the camera.
#[test]
fn record_contact_pass_times() {
    use regia_core::math::{Affine3A, Quat};
    use regia_render::foliage_dynamics::contact::{ContactTable, PusherCapsule};
    use regia_render::foliage_dynamics::{
        ContactPlantFrame, FoliageBoneContactGpu, FoliageContactForceGpu, FoliageContactGpu, PusherGrid,
        PusherMotion,
    };
    let Some(device) = device() else {
        return;
    };
    // On a CPU adapter (lavapipe) the Deck row once per pass: a correctness run, not a number.
    let cpu = device.adapter.get_info().device_type == wgpu::DeviceType::Cpu;
    let deck = cpu || std::env::var("FOLIAGE_TIER").is_ok_and(|t| t == "deck");
    let (plants, modes, bones, pushers) = if deck {
        (8_192usize, 8usize, 8usize, 16usize)
    } else {
        (65_536, 16, 16, 64)
    };
    let batch: u32 = if cpu {
        1
    } else {
        std::env::var("FOLIAGE_BATCH")
            .ok()
            .and_then(|b| b.parse().ok())
            .unwrap_or(16)
    };
    let mut seed = 0x3c6e_f372u32;
    let mut next = move |a: f32, b: f32| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        a + (b - a) * ((seed >> 8) as f32 / (1u32 << 24) as f32)
    };
    let models: Vec<_> = (0..8)
        .map(|s| chain_plant(bones, modes, 0.3 + 0.12 * s as f32))
        .collect();
    let species: Vec<SpeciesTable> = models
        .iter()
        .map(|m| SpeciesTable::new(m, 1.0 / 60.0, modes))
        .collect();
    let tables: Vec<ContactTable> = models
        .iter()
        .zip(&species)
        .map(|(m, s)| ContactTable::new(m, s))
        .collect();
    let ids: Vec<u32> = (0..plants).map(|i| (i * 8 / plants) as u32).collect();
    let bank = ModalBank::new(species.clone(), ids.clone());
    let Ok(mut modal) = FoliageModalGpu::new(&device, &bank) else {
        panic!("foliage modal passes did not build");
    };
    let inputs = vec![PlantInput::uniform([6.0, 0.0, 1.5], 0.15); plants];
    modal.run_frame(&device, std::slice::from_ref(&inputs), &[Vec::new()]);
    let camera = Vec3::new(140.0, 2.0, -60.0);
    let side = (plants as f32).sqrt().ceil() as usize;
    let spacing = 250.0 / side as f32;
    let mut bone_base = 0u32;
    let mut frames = Vec::with_capacity(plants);
    let mut points = Vec::with_capacity(plants);
    for (i, &s) in ids.iter().enumerate() {
        let scale = next(0.7, 1.4);
        let pos = camera
            + Vec3::new(
                (i % side) as f32 * spacing - 125.0,
                next(-0.2, 0.2),
                (i / side) as f32 * spacing - 125.0,
            );
        let rot = Quat::from_rotation_y(next(0.0, std::f32::consts::TAU));
        let world = Affine3A::from_scale_rotation_translation(Vec3::splat(scale), rot, pos);
        frames.push(ContactPlantFrame::new(&world.inverse(), scale, bone_base, s));
        let centre = world.transform_point3(Vec3::new(0.0, 1.0, 0.0));
        points.push([centre.x, centre.y, centre.z, 1.6 * scale]);
        bone_base += species[s as usize].bones as u32;
    }
    let walkers: Vec<Vec<PusherCapsule>> = (0..pushers)
        .map(|_| {
            // Next to a plant of the lattice within 12 m of the camera.
            let reach = 12.0 / spacing;
            let cell = |off: f32, jitter: f32| ((side / 2) as f32 + off.round()) * spacing - 125.0 + jitter;
            let (ox, jx, oz, jz) = (
                next(-reach, reach),
                next(-0.3, 0.3),
                next(-reach, reach),
                next(-0.3, 0.3),
            );
            let base = camera + Vec3::new(cell(ox, jx), 0.0, cell(oz, jz));
            (0..3)
                .map(|k| {
                    let a = base + Vec3::new(next(-0.2, 0.2), 0.3 + 0.5 * k as f32, next(-0.2, 0.2));
                    let b = a + Vec3::new(0.0, 0.5, 0.0);
                    PusherCapsule::new(a, b, 0.25)
                })
                .collect()
        })
        .collect();
    let motions: Vec<PusherMotion> = (0..pushers)
        .map(|_| PusherMotion {
            velocity: Vec3::new(next(-2.0, 2.0), 0.0, next(-2.0, 2.0)),
            mass_kg: 80.0,
            strength: 1.0,
        })
        .collect();
    let bounds: Vec<(Vec3, f32)> = walkers
        .iter()
        .map(|caps| {
            let c = caps.iter().fold(Vec3::ZERO, |s, c| s + c.a + c.b) / (2 * caps.len()) as f32;
            let r = caps
                .iter()
                .map(|k| c.distance(k.a).max(c.distance(k.b)) + k.radius)
                .fold(0.0f32, f32::max);
            (c, r)
        })
        .collect();
    let refs: Vec<(&SpeciesTable, &ContactTable)> = species.iter().zip(&tables).collect();
    let sp_refs: Vec<&SpeciesTable> = species.iter().collect();
    let (Ok(mut plant_test), Ok(mut bone_test), Ok(mut force)) = (
        FoliageContactGpu::new(&device, plants, pushers),
        FoliageBoneContactGpu::new(&device, plants, bone_base as usize, pushers, &refs),
        FoliageContactForceGpu::new(&device, pushers, &sp_refs),
    ) else {
        panic!("contact passes build");
    };
    let caps: Vec<&[PusherCapsule]> = walkers.iter().map(Vec::as_slice).collect();
    let grid = PusherGrid::new(camera, &bounds);
    let uploads = [
        plant_test.set_pushers(&device, &grid),
        plant_test.set_plants(&device, &points),
        bone_test.set_frames(&device, &frames),
        bone_test.set_capsules(&device, &caps),
        force.set_pushers(&device, &motions),
    ];
    assert!(uploads.iter().all(Result::is_ok), "uploads fit: {uploads:?}");
    let info = device.adapter.get_info();
    let stamped = [
        plant_test.enable_timestamps(&device, batch),
        bone_test.enable_timestamps(&device, batch),
        force.enable_timestamps(&device, batch),
    ];
    if stamped.contains(&false) {
        println!("{}: no timestamp queries, nothing recorded", info.name);
        return;
    }
    let mut times: [Vec<f64>; 3] = Default::default();
    for _ in 0..34 {
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("contact pass times"),
            });
        plant_test.encode(&device, &mut encoder);
        let encoded = [
            bone_test.encode(&device, &mut encoder, &plant_test, modal.bones_buffer()),
            force.encode(&device, &mut encoder, &plant_test, &bone_test, &mut modal),
        ];
        assert!(encoded.iter().all(Result::is_ok), "{encoded:?}");
        device.queue.submit([encoder.finish()]);
        if let (Ok(Some(p)), Ok(Some(b)), Ok(Some(f))) = (
            plant_test.pass_ms(&device),
            bone_test.pass_ms(&device),
            force.pass_ms(&device),
        ) {
            times[0].push(p);
            times[1].push(b);
            times[2].push(f);
        }
    }
    let (Ok(near), Ok(hits)) = (plant_test.read_near(&device), bone_test.read_hits(&device)) else {
        panic!("readbacks");
    };
    let touched = near.iter().filter(|n| n.total > 0).count();
    let contacts = hits.iter().filter(|h| h.is_some()).count();
    assert!(
        touched > 0 && contacts > 0,
        "the walkers reach plants: {touched} {contacts}"
    );
    let [p, b, f] = times.map(|mut v| {
        v.drain(..2.min(v.len()));
        v.sort_by(f64::total_cmp);
        v.get(v.len() / 2).copied().unwrap_or(0.0)
    });
    println!(
        "{} ({:?}): {plants} plants x {modes} modes, {bone_base} bones, {pushers} pushers ({touched} plants and \
         {contacts} bones in contact): plant test {p:.4} ms, bone test {b:.4} ms, contact force {f:.4} ms, total \
         {:.4} ms (median of 32, batch {batch})",
        info.name,
        info.backend,
        p + b + f
    );
}

// ---- `foliage.field_drives_sway` and adoption (spec 141 § 11, ADR-14802) ----

use regia_render::FoliageSway;
use regia_render::foliage_dynamics::config::FoliageConfig;
use regia_render::foliage_dynamics::field_sway::field_mean_wind;
use regia_render::foliage_dynamics::{FoliageDynamicsState, FoliageFieldSway};

/// A plain app with a camera at `eye`, a scene wind, the extraction and optionally the dynamics
/// plugin and a wind field (no GPU: these checks read the extracted frame).
fn sway_app(scene_wind: [f32; 2], field: Option<WindField>, plugin: bool, eye: [f32; 3]) -> App {
    let mut app = App::new();
    app.init_resource::<ExtractedFrame>();
    app.insert_resource(LodViewport {
        width: 64,
        height: 48,
    });
    app.insert_resource(SceneWind::manual(scene_wind));
    if let Some(field) = field {
        app.insert_resource(field);
    }
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_systems(Render, extract_frame);
    if plugin {
        app.add_plugins(FoliageDynamicsPlugin);
    }
    app.world_mut().spawn((
        Transform::from_translation(regia_core::math::Vec3::from(eye)),
        Camera::default(),
    ));
    app
}

fn extracted_scene_wind(app: &App) -> Option<Option<[f32; 2]>> {
    app.world().resource::<ExtractedFrame>().outdoor.scene_wind
}

/// The project defaults (spec 141 § 12): field-driven sway off, T1 out to 120 m, four T0 modes; a
/// project without `config/foliage.ron` gets exactly the defaults.
#[test]
fn foliage_config_defaults_and_missing_file() {
    let d = FoliageConfig::default();
    assert!(!d.field_drives_sway, "field-driven sway is off by default");
    assert_eq!(d.t1_distance_m.to_bits(), 120.0f32.to_bits());
    assert_eq!(d.t0_modes, 4);
    let root = regia_test_utils::unique_temp_dir("foliage-config-missing");
    let loaded = FoliageConfig::load(&root).expect("a missing file is the defaults");
    assert_eq!(loaded, d);
    let reparsed = FoliageConfig::from_ron_str(&d.to_ron_string().expect("writes")).expect("reads");
    assert_eq!(reparsed, d, "the defaults round-trip");
    let _ = std::fs::remove_dir_all(&root);
}

/// Off (the default) the frame reads the scene wind bit for bit, with or without the plugin and a
/// wind field: old projects do not move (spec 141 § 11.1).
#[test]
fn field_drives_sway_off_keeps_the_scene_wind() {
    let scene = [3.25, -1.5];
    let mut plain = sway_app(scene, None, false, [0.0, 1.7, 0.0]);
    let mut field_no_plugin = sway_app(
        scene,
        Some(WindField::with_mean([9.0, 4.0])),
        false,
        [0.0, 1.7, 0.0],
    );
    let mut plugin_off = sway_app(
        scene,
        Some(WindField::with_mean([9.0, 4.0])),
        true,
        [0.0, 1.7, 0.0],
    );
    for _ in 0..3 {
        plain.update();
        field_no_plugin.update();
        plugin_off.update();
    }
    let expected = extracted_scene_wind(&plain);
    assert_eq!(expected, Some(Some(scene)));
    assert_eq!(extracted_scene_wind(&field_no_plugin), expected);
    assert_eq!(extracted_scene_wind(&plugin_off), expected);
    assert_eq!(
        *plugin_off.world().resource::<FoliageFieldSway>(),
        FoliageFieldSway::default(),
        "off: nothing sampled"
    );
    let state = plugin_off.world().resource::<FoliageDynamicsState>();
    assert!(!state.config.field_drives_sway);
    // The renderer reads the same foliage wind as the plain app.
    let mut a = FrameRenderer::new();
    a.set_outdoor(plain.world().resource::<ExtractedFrame>().outdoor.clone());
    let mut b = FrameRenderer::new();
    b.set_outdoor(plugin_off.world().resource::<ExtractedFrame>().outdoor.clone());
    assert_eq!(a.foliage_wind(), b.foliage_wind());
}

/// On, the field's mean at the eye replaces the scene wind the sway reads (graph slot 0 `zw`):
/// over open ground the 10 m profile is 1, so it is the field's mean exactly; a field switched off
/// gives calm air; switching the setting back off restores the scene wind.
#[test]
fn field_drives_sway_on_feeds_the_sway_from_the_field() {
    let scene = [3.25, -1.5];
    let eye = [12.0, 1.7, -30.0];
    let mut app = sway_app(scene, Some(WindField::with_mean([6.0, 2.0])), true, eye);
    app.world_mut()
        .resource_mut::<FoliageDynamicsState>()
        .config
        .field_drives_sway = true;
    app.update();
    let sway = *app.world().resource::<FoliageFieldSway>();
    assert_eq!(
        sway.wind_m_per_s,
        Some([6.0, 2.0]),
        "the field's mean over open ground"
    );
    assert_eq!(sway.sampled_at, eye, "sampled at the camera");
    let field = app.world().resource::<WindField>().clone();
    assert_eq!(sway.wind_m_per_s, Some(field_mean_wind(&field, eye)));
    assert_eq!(extracted_scene_wind(&app), Some(Some([6.0, 2.0])));
    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(app.world().resource::<ExtractedFrame>().outdoor.clone());
    assert_eq!(
        renderer.foliage_wind(),
        Some([6.0, 2.0]),
        "the sway reads the field"
    );
    // Deterministic: a second app gives the same bits.
    let mut twin = sway_app(scene, Some(WindField::with_mean([6.0, 2.0])), true, eye);
    twin.world_mut()
        .resource_mut::<FoliageDynamicsState>()
        .config
        .field_drives_sway = true;
    twin.update();
    assert_eq!(*twin.world().resource::<FoliageFieldSway>(), sway);
    // A rougher column with a canopy weakens it (the profile at 10 m drops below 1).
    let mut rough = WindField::with_mean([6.0, 2.0]);
    rough.canopy_height_m = 20.0;
    let weak = field_mean_wind(&rough, eye);
    assert!(
        weak[0] > 0.0 && weak[0] < 6.0 && (weak[1] / weak[0] - 2.0 / 6.0).abs() < 1e-5,
        "a canopy over the reference height scales the mean, same direction: {weak:?}"
    );
    // An off field is calm air for the sway.
    app.world_mut().resource_mut::<WindField>().off = true;
    app.update();
    assert_eq!(extracted_scene_wind(&app), Some(Some([0.0, 0.0])));
    // Back off: the scene wind again.
    app.world_mut()
        .resource_mut::<FoliageDynamicsState>()
        .config
        .field_drives_sway = false;
    app.update();
    assert_eq!(extracted_scene_wind(&app), Some(Some(scene)));
    assert_eq!(app.world().resource::<FoliageFieldSway>().wind_m_per_s, None);
}

/// A plant the dynamics run time drives loses its legacy sway stage (no double bend, spec 141
/// § 11.2); a plant without the component keeps it.
#[test]
fn adopted_plant_drops_the_legacy_sway() {
    let (mut app, plant) = plant_app([8.0, 0.0], true);
    let base = CpuMaterial {
        base_color: [0.3, 0.7, 0.2, 1.0],
        ..CpuMaterial::default()
    };
    let swaying = FoliageSway::default()
        .adopt(&base)
        .expect("adopts a plain material");
    assert!(FoliageSway::of_material(&swaying).is_some());
    let swaying = Arc::new(swaying);
    app.world_mut()
        .get_mut::<MeshRenderer>(plant)
        .expect("renderer")
        .material = swaying.clone();
    let bystander = app
        .world_mut()
        .spawn((
            Transform::from_translation(regia_core::math::Vec3::new(2.0, -1.0, -4.0)),
            MeshRenderer::new(
                Arc::new(CpuMesh {
                    vertices: Vec::new(),
                    indices: Vec::new(),
                }),
                swaying.clone(),
            ),
        ))
        .id();
    app.update();
    let drawn = app.world().get::<MeshRenderer>(plant).expect("renderer");
    assert!(
        FoliageSway::of_material(&drawn.material).is_none(),
        "the dynamics plant draws without the vertex sway"
    );
    assert_eq!(drawn.material.base_color, base.base_color, "the surface stays");
    let kept = app.world().get::<MeshRenderer>(bystander).expect("renderer");
    assert!(
        FoliageSway::of_material(&kept.material).is_some(),
        "a plant without dynamics keeps its sway"
    );
    // A material swapped back in later is stripped again.
    app.world_mut()
        .get_mut::<MeshRenderer>(plant)
        .expect("renderer")
        .material = swaying;
    app.update();
    let drawn = app.world().get::<MeshRenderer>(plant).expect("renderer");
    assert!(FoliageSway::of_material(&drawn.material).is_none());
}
