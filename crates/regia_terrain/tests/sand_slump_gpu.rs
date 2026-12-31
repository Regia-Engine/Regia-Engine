// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for GPU sand slumping, per-material repose angles, automatic wake/sleep
//! runtime, and deterministic replay parity (ADR-16944).

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_ecs::ecs::message::Messages;
use regia_terrain::deform::{Crater, apply_crater, apply_dig, apply_drag_furrow};
use regia_terrain::gpu::{GpuSandSlump, GpuSandSlumpHandle};
use regia_terrain::{
    CdlodConfig, DEFAULT_RATE, DeformOp, DeformRegion, FalloffProfile, LayerDesc, LayerWeightMap,
    MinMaxPyramid, SandDragBody, SandLawQ, SandMaterial, SandMaterialAngles, SandMaterialMap,
    SandMaterialTable, SandRelaxRequest, SandSlumpBudget, SandSlumpRuntime, SandSlumpSettings,
    SandSlumpSolverKind, SandWetnessMask, Terrain, TerrainDeformation, TerrainEdits, TerrainHeightsChanged,
    TerrainLayers, TerrainMap, TerrainPlugin, commit_terrain_deformation, crit_drop_mm, max_live_axis_drop,
    rate_to_q16, relax_height_grid_materials, sand_law_from_settings, tan_to_q16,
};
use regia_world_geom::units::m_to_mm;

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn flat_terrain(side: u32, world_m: f32) -> Terrain {
    let map = TerrainMap::from_heights(
        side,
        side,
        vec![0.0; (side * side) as usize],
        world_m,
        100.0,
        -50.0,
    )
    .expect("flat map");
    let minmax = MinMaxPyramid::build(&map, 3).expect("minmax");
    Terrain {
        map,
        cdlod: CdlodConfig::default(),
        root_level: 3,
        minmax,
        layers: TerrainLayers::default(),
        holes: None,
        water: None,
    }
}

fn map_sum_mm(map: &TerrainMap) -> i64 {
    (0..map.heights().len())
        .map(|i| i64::from(m_to_mm(map.heights()[i])))
        .sum()
}

fn max_map_axis_drop_mm(map: &TerrainMap) -> i32 {
    let w = map.width();
    let h = map.height();
    let heights: Vec<i32> = (0..map.heights().len())
        .map(|i| m_to_mm(map.heights()[i]))
        .collect();
    let live = vec![1u8; heights.len()];
    max_live_axis_drop(&heights, w, h, &live)
}

/// Bit-equal heights on 50 seeded grids, wet and dry, window borders included.
#[test]
fn sand_slump_gpu_equals_cpu() {
    let mut gpu = GpuSandSlump::try_headless().expect("headless GPU compute device");
    let base_law = sand_law_from_settings(&SandSlumpSettings::default()).expect("default law");

    for seed_idx in 0u64..50 {
        let mut rng = 0x5A17_C0DE_u64 ^ (seed_idx.wrapping_mul(0xD1B5_4A32_D192_ED03));
        // Mix odd, non-square, tiny, and larger local windows so workgroup edges and borders are exercised.
        let width = 4 + (splitmix64(&mut rng) % 45) as u32;
        let height = 4 + (splitmix64(&mut rng) % 45) as u32;
        let n = (width * height) as usize;

        let mut heights_cpu = vec![0i32; n];
        for h in &mut heights_cpu {
            let r = (splitmix64(&mut rng) % 24_001) as i32 - 12_000;
            *h = r;
        }
        // Include window-border live cells on half the grids so sample_at border clamping is tested.
        let border_live = seed_idx.is_multiple_of(2);
        let mut live = vec![0u8; n];
        for r in 0..height {
            for c in 0..width {
                let on_border = c == 0 || r == 0 || c + 1 == width || r + 1 == height;
                let idx = (r * width + c) as usize;
                live[idx] = if border_live {
                    if splitmix64(&mut rng).is_multiple_of(8) {
                        0
                    } else {
                        1
                    }
                } else if on_border {
                    0
                } else {
                    1
                };
            }
        }

        let use_mask = !seed_idx.is_multiple_of(3);
        let moisture_mask: Vec<u16> = if use_mask {
            (0..n).map(|_| (splitmix64(&mut rng) % 1001) as u16).collect()
        } else {
            Vec::new()
        };
        let uniform_moisture = match seed_idx % 4 {
            0 => 0,
            1 => 200,
            2 => 600,
            _ => 1000,
        };

        // Vary spacing, rate, iteration count, and multi-material laws across seeds.
        let spacing_x_mm = 250 + (splitmix64(&mut rng) % 1751) as i32;
        let spacing_z_mm = 250 + (splitmix64(&mut rng) % 1751) as i32;
        let rate_q16 = (2048 + (splitmix64(&mut rng) % 63_489)) as u32;
        let iterations = 1 + (splitmix64(&mut rng) % 24) as u32;
        let clamp_tight = seed_idx.is_multiple_of(7);
        let min_mm = if clamp_tight { -6000 } else { -50_000 };
        let max_mm = if clamp_tight { 6000 } else { 50_000 };

        let use_materials = seed_idx.is_multiple_of(5);
        let (material_ids, laws): (Vec<u8>, Vec<SandLawQ>) = if use_materials {
            let table = SandMaterialTable::with_material_presets();
            let laws = table.resolve_laws(base_law, None);
            let ids = (0..n).map(|_| (splitmix64(&mut rng) % 4) as u8).collect();
            (ids, laws)
        } else {
            (Vec::new(), Vec::new())
        };

        let mut heights_gpu = heights_cpu.clone();
        let cpu_stats = relax_height_grid_materials(
            SandRelaxRequest {
                heights: &mut heights_cpu,
                width,
                height,
                live: &live,
                moisture_milli: &moisture_mask,
                uniform_moisture_milli: uniform_moisture,
                spacing_x_mm,
                spacing_z_mm,
                law: base_law,
                rate_q16,
                iterations,
                min_mm,
                max_mm,
            },
            &material_ids,
            &laws,
        );

        let gpu_out = gpu
            .relax(
                SandRelaxRequest {
                    heights: &mut heights_gpu,
                    width,
                    height,
                    live: &live,
                    moisture_milli: &moisture_mask,
                    uniform_moisture_milli: uniform_moisture,
                    spacing_x_mm,
                    spacing_z_mm,
                    law: base_law,
                    rate_q16,
                    iterations,
                    min_mm,
                    max_mm,
                },
                &material_ids,
                &laws,
            )
            .expect("gpu relax");

        assert_eq!(
            heights_gpu, heights_cpu,
            "seed {seed_idx} ({width}x{height}, border_live={border_live}, mask={use_mask}, mats={use_materials}) diverged between GPU and CPU"
        );
        assert_eq!(
            gpu_out.stats.samples_moved, cpu_stats.samples_moved,
            "seed {seed_idx} samples_moved"
        );
        assert_eq!(
            gpu_out.stats.mass_error_mm, cpu_stats.mass_error_mm,
            "seed {seed_idx} mass_error_mm"
        );
        assert_eq!(
            gpu_out.stats.max_axis_drop_mm, cpu_stats.max_axis_drop_mm,
            "seed {seed_idx} max_axis_drop_mm"
        );
        assert_eq!(
            gpu_out.stats.iterations_run, cpu_stats.iterations_run,
            "seed {seed_idx} iterations_run"
        );
    }
}

/// Volume/mass is conserved exactly in integer millimeter units on CPU, GPU, multi-material,
/// and multi-frame progressive windows.
#[test]
fn sand_slump_conserves_volume() {
    let mut gpu = GpuSandSlump::try_headless().expect("headless GPU compute device");
    let width = 33u32;
    let height = 33u32;
    let n = (width * height) as usize;
    let base_law = sand_law_from_settings(&SandSlumpSettings::default()).expect("law");
    let table = SandMaterialTable::with_material_presets();
    let laws = table.resolve_laws(base_law, None);
    let rate_q16 = rate_to_q16(DEFAULT_RATE).expect("rate");

    let mut heights = vec![0i32; n];
    let mut live = vec![0u8; n];
    let mut mats = vec![0u8; n];
    let mut moisture = vec![0u16; n];
    for r in 0..height {
        for c in 0..width {
            let idx = (r * width + c) as usize;
            if c > 0 && r > 0 && c + 1 < width && r + 1 < height {
                live[idx] = 1;
            }
            // Four quadrants with distinct materials and moistures, plus steep walls across every seam.
            mats[idx] = match (c >= width / 2, r >= height / 2) {
                (false, false) => SandMaterial::Sand as u8,
                (true, false) => SandMaterial::Gravel as u8,
                (false, true) => SandMaterial::Snow as u8,
                (true, true) => SandMaterial::Soil as u8,
            };
            moisture[idx] = ((c * 31 + r * 17) % 1001) as u16;
            if (10..23).contains(&c) && (10..23).contains(&r) {
                heights[idx] = 4500;
            } else if (4..9).contains(&c) && (12..20).contains(&r) {
                heights[idx] = -3200;
            }
        }
    }

    let sum_before: i64 = heights.iter().map(|h| i64::from(*h)).sum();
    let mut cpu_heights = heights.clone();
    let mut gpu_heights = heights;

    let cpu_stats = relax_height_grid_materials(
        SandRelaxRequest {
            heights: &mut cpu_heights,
            width,
            height,
            live: &live,
            moisture_milli: &moisture,
            uniform_moisture_milli: 0,
            spacing_x_mm: 1000,
            spacing_z_mm: 1000,
            law: base_law,
            rate_q16,
            iterations: 64,
            min_mm: -50_000,
            max_mm: 50_000,
        },
        &mats,
        &laws,
    );
    let gpu_out = gpu
        .relax(
            SandRelaxRequest {
                heights: &mut gpu_heights,
                width,
                height,
                live: &live,
                moisture_milli: &moisture,
                uniform_moisture_milli: 0,
                spacing_x_mm: 1000,
                spacing_z_mm: 1000,
                law: base_law,
                rate_q16,
                iterations: 64,
                min_mm: -50_000,
                max_mm: 50_000,
            },
            &mats,
            &laws,
        )
        .expect("gpu relax");

    let cpu_after: i64 = cpu_heights.iter().map(|h| i64::from(*h)).sum();
    let gpu_after: i64 = gpu_heights.iter().map(|h| i64::from(*h)).sum();
    assert_eq!(cpu_after, sum_before, "CPU slump changed integer height sum");
    assert_eq!(gpu_after, sum_before, "GPU slump changed integer height sum");
    assert_eq!(cpu_stats.mass_error_mm, 0);
    assert_eq!(gpu_out.stats.mass_error_mm, 0);
    assert_eq!(gpu_heights, cpu_heights);
    assert!(gpu_out.stats.samples_moved > 0);
}

/// Two materials side by side settle at their own angles of repose within 1 degree.
#[test]
fn sand_slump_uses_the_material_angle() {
    let mut gpu = GpuSandSlump::try_headless().expect("headless GPU compute device");
    let width = 65u32;
    let height = 25u32;
    let n = (width * height) as usize;
    let spacing_mm = 1000i32;

    // Two distinct materials side by side: sand at 26 deg on the left, snow at 45 deg on the right.
    let sand_deg = 26.0_f32;
    let snow_deg = 45.0_f32;
    let mut table = SandMaterialTable::default();
    table
        .set_material(
            SandMaterial::Sand,
            Some(SandMaterialAngles::from_dry_angle_deg(sand_deg).expect("sand angle")),
        )
        .expect("set sand");
    table
        .set_material(
            SandMaterial::Snow,
            Some(SandMaterialAngles::from_dry_angle_deg(snow_deg).expect("snow angle")),
        )
        .expect("set snow");

    let base_law = sand_law_from_settings(&SandSlumpSettings::default()).expect("base law");
    let laws = table.resolve_laws(base_law, None);
    let rate_q16 = rate_to_q16(0.25).expect("rate");

    let mut heights = vec![0i32; n];
    let mut live = vec![0u8; n];
    let mut mats = vec![0u8; n];
    for r in 0..height {
        for c in 0..width {
            let idx = (r * width + c) as usize;
            if c > 0 && r > 0 && c + 1 < width && r + 1 < height {
                live[idx] = 1;
            }
            mats[idx] = if c < width / 2 {
                SandMaterial::Sand as u8
            } else {
                SandMaterial::Snow as u8
            };
        }
    }
    // Identical tall ridges on the left (sand) and right (snow) halves, far enough apart not to merge.
    for r in 1..height - 1 {
        for c in 14..18 {
            heights[(r * width + c) as usize] = 12_000;
        }
        for c in 47..51 {
            heights[(r * width + c) as usize] = 12_000;
        }
    }

    let sum_before: i64 = heights.iter().map(|h| i64::from(*h)).sum();
    // Run enough batches for tall ridges to reach full repose.
    let mut cpu_heights = heights.clone();
    let mut gpu_heights = heights;
    for _ in 0..4 {
        let _ = relax_height_grid_materials(
            SandRelaxRequest {
                heights: &mut cpu_heights,
                width,
                height,
                live: &live,
                moisture_milli: &[],
                uniform_moisture_milli: 0,
                spacing_x_mm: spacing_mm,
                spacing_z_mm: spacing_mm,
                law: base_law,
                rate_q16,
                iterations: 64,
                min_mm: -50_000,
                max_mm: 50_000,
            },
            &mats,
            &laws,
        );
        let _ = gpu
            .relax(
                SandRelaxRequest {
                    heights: &mut gpu_heights,
                    width,
                    height,
                    live: &live,
                    moisture_milli: &[],
                    uniform_moisture_milli: 0,
                    spacing_x_mm: spacing_mm,
                    spacing_z_mm: spacing_mm,
                    law: base_law,
                    rate_q16,
                    iterations: 64,
                    min_mm: -50_000,
                    max_mm: 50_000,
                },
                &mats,
                &laws,
            )
            .expect("gpu relax");
    }
    assert_eq!(gpu_heights, cpu_heights);
    let sum_after: i64 = gpu_heights.iter().map(|h| i64::from(*h)).sum();
    assert_eq!(sum_after, sum_before, "multi-material slump must conserve volume");

    // Measure settled flank slope along the middle row on each side.
    let mid_r = height / 2;
    let measure_max_slope_deg = |c_start: u32, c_end: u32| -> f32 {
        let mut max_drop = 0i32;
        for c in c_start..c_end {
            let h0 = gpu_heights[(mid_r * width + c) as usize];
            let h1 = gpu_heights[(mid_r * width + c + 1) as usize];
            max_drop = max_drop.max((h0 - h1).abs());
        }
        (max_drop as f32 / spacing_mm as f32).atan().to_degrees()
    };

    let sand_settled_deg = measure_max_slope_deg(2, 30);
    let snow_settled_deg = measure_max_slope_deg(34, width - 2);
    assert!(
        (sand_settled_deg - sand_deg).abs() <= 1.0,
        "sand settled at {sand_settled_deg:.2} deg (expected {sand_deg:.2} +/- 1 deg)"
    );
    assert!(
        (snow_settled_deg - snow_deg).abs() <= 1.0,
        "snow settled at {snow_settled_deg:.2} deg (expected {snow_deg:.2} +/- 1 deg)"
    );
    assert!(
        snow_settled_deg > sand_settled_deg + 10.0,
        "snow ({snow_settled_deg:.2}) must stay markedly steeper than sand ({sand_settled_deg:.2})"
    );

    // Also verify TerrainLayers + TerrainPaint resolves per-material angles automatically.
    let mut app = App::new();
    app.add_plugins(TerrainPlugin);
    let mut terrain = flat_terrain(33, 32.0);
    terrain.layers = TerrainLayers {
        layers: vec![
            LayerDesc {
                name: "beach_sand".into(),
                ..LayerDesc::ground()
            },
            LayerDesc {
                name: "alpine_snow".into(),
                ..LayerDesc::ground()
            },
        ],
        ..Default::default()
    };
    let mut paint = LayerWeightMap::new(33, 33, 2).expect("paint");
    for r in 0..33 {
        for c in 0..33 {
            if c < 16 {
                paint.set(0, c, r, 255);
            } else {
                paint.set(1, c, r, 255);
            }
        }
    }
    let ids = regia_terrain::sample_terrain_material_ids(
        &terrain.map,
        &terrain.layers,
        Some(&paint),
        regia_terrain::DirtyRect {
            col_start: 0,
            col_end: 33,
            row_start: 0,
            row_end: 33,
        },
    );
    assert_eq!(ids[5], 5, "left half resolves to layer 0 (sand)");
    assert_eq!(ids[25], 6, "right half resolves to layer 1 (snow)");
    let resolved = table.resolve_laws(base_law, Some(&terrain.layers));
    assert_eq!(
        resolved[5].dry_q16,
        tan_to_q16(sand_deg.to_radians().tan()).expect("sand tan")
    );
    assert_eq!(
        resolved[6].dry_q16,
        tan_to_q16(snow_deg.to_radians().tan()).expect("snow tan")
    );
}

/// Calling `deform::apply_crater` wakes a dirty window automatically without any agent call,
/// relaxes over several frames within the frame budget, and notifies collision/navigation once at rest.
#[test]
fn crater_slumps_without_an_agent_call() {
    let mut app = App::new();
    app.add_plugins(TerrainPlugin);
    if let Ok(gpu) = GpuSandSlump::try_headless() {
        app.insert_resource(GpuSandSlumpHandle::new(gpu));
    }
    // Small per-frame iteration budget so relaxation visibly spans multiple frames.
    app.world_mut()
        .resource_mut::<SandSlumpRuntime>()
        .set_budget(SandSlumpBudget {
            iterations_per_frame: 2,
            max_cells_per_frame: 4_096,
        })
        .expect("budget");

    let entity = app.world_mut().spawn(flat_terrain(65, 64.0)).id();
    app.update();

    // Direct `deform::apply_crater` with no agent call at all.
    let crater = Crater {
        center: [0.0, 0.0],
        radius: 3.0,
        depth: 4.5,
        rim_height: 1.5,
    };
    let dirty = {
        let mut terrain = app.world_mut().get_mut::<Terrain>(entity).expect("terrain");
        let terrain = terrain.as_mut();
        let dirty = apply_crater(&mut terrain.map, &crater).expect("apply crater");
        terrain.minmax.update_region(&terrain.map, &dirty);
        dirty
    };
    assert!(!dirty.is_empty());

    let (post_crater_sum, post_crater_max_drop) = {
        let terrain = app.world().get::<Terrain>(entity).expect("terrain");
        (map_sum_mm(&terrain.map), max_map_axis_drop_mm(&terrain.map))
    };
    let default_crit = crit_drop_mm(
        tan_to_q16(SandSlumpSettings::default().dry_repose_tan).expect("tan"),
        1000,
    );
    assert!(
        post_crater_max_drop > default_crit + 500,
        "crater wall must start steeper than repose ({post_crater_max_drop} mm vs crit {default_crit} mm)"
    );

    // Frame 1: window wakes and starts relaxing within budget, without publishing to collision/nav yet.
    app.update();
    let rt = app.world().resource::<SandSlumpRuntime>();
    assert!(
        rt.active_windows() >= 1,
        "crater must wake a dirty slump window without any agent call"
    );
    assert!(
        rt.iterations_left() > 0,
        "multi-frame budget should leave iterations for later frames"
    );
    assert!(
        rt.last_frame_cells() <= 4_096,
        "frame budget exceeded: {} > 4096",
        rt.last_frame_cells()
    );
    assert_eq!(
        rt.publish_count(),
        0,
        "collision/navigation must not be notified on intermediate slump iterations"
    );
    let mid_msgs = app.world().resource::<Messages<TerrainHeightsChanged>>().len();
    assert_eq!(mid_msgs, 0, "no TerrainHeightsChanged while still relaxing");

    // Step until rest, tracking every frame's budget and TerrainHeightsChanged messages.
    let mut frames = 1u32;
    let mut total_height_msgs = 0usize;
    while !app.world().resource::<SandSlumpRuntime>().is_sleeping() && frames < 64 {
        app.update();
        frames += 1;
        let rt = app.world().resource::<SandSlumpRuntime>();
        assert!(
            rt.last_frame_cells() <= 4_096,
            "frame {frames} exceeded cell budget: {}",
            rt.last_frame_cells()
        );
        let msgs = app.world().resource::<Messages<TerrainHeightsChanged>>().len();
        total_height_msgs += msgs;
        app.world_mut()
            .resource_mut::<Messages<TerrainHeightsChanged>>()
            .clear();
    }

    assert!(
        frames >= 2,
        "crater slump should relax over several frames (took {frames})"
    );
    let rt = app.world().resource::<SandSlumpRuntime>();
    assert!(rt.is_sleeping(), "window must sleep once settled");
    assert_eq!(
        rt.publish_count(),
        1,
        "final height must publish to collision/nav exactly once at rest"
    );
    assert_eq!(
        total_height_msgs, 1,
        "exactly one TerrainHeightsChanged message emitted when reaching rest"
    );

    let (settled_sum, settled_max_drop) = {
        let terrain = app.world().get::<Terrain>(entity).expect("terrain");
        (map_sum_mm(&terrain.map), max_map_axis_drop_mm(&terrain.map))
    };
    assert_eq!(
        settled_sum, post_crater_sum,
        "crater slump must conserve post-crater mass exactly"
    );
    assert!(
        settled_max_drop <= default_crit + 1,
        "settled crater wall ({settled_max_drop} mm) exceeds repose crit ({default_crit} + 1 mm)"
    );
}

/// After reaching rest, the slump runtime sleeps with zero active windows and dispatches nothing
/// on idle frames, then wakes again on a fresh deformation (dig or dragged body).
#[test]
fn slump_sleeps_at_rest() {
    let mut app = App::new();
    app.add_plugins(TerrainPlugin);
    if let Ok(gpu) = GpuSandSlump::try_headless() {
        app.insert_resource(GpuSandSlumpHandle::new(gpu));
    }

    let entity = app.world_mut().spawn(flat_terrain(65, 64.0)).id();
    app.update();

    // Idle terrain starts asleep and dispatches nothing.
    {
        let rt = app.world().resource::<SandSlumpRuntime>();
        assert!(rt.is_sleeping());
        assert_eq!(rt.active_windows(), 0);
        assert_eq!(rt.iterations_left(), 0);
        assert_eq!(rt.passes_dispatched(), 0);
    }

    // Trigger a direct dig -> wakes and relaxes to rest.
    {
        let mut terrain = app.world_mut().get_mut::<Terrain>(entity).expect("terrain");
        apply_dig(&mut terrain.map, [0.0, 0.0], 2.0, 3.0).expect("apply dig");
    }
    for _ in 0..32 {
        app.update();
        if app.world().resource::<SandSlumpRuntime>().is_sleeping() {
            break;
        }
    }
    let settled_passes = {
        let rt = app.world().resource::<SandSlumpRuntime>();
        assert!(rt.is_sleeping(), "dig slump must reach rest");
        assert_eq!(rt.active_windows(), 0);
        assert_eq!(rt.iterations_left(), 0);
        assert!(rt.passes_dispatched() > 0);
        rt.passes_dispatched()
    };
    let settled_publishes = app.world().resource::<SandSlumpRuntime>().publish_count();
    let settled_heights = app
        .world()
        .get::<Terrain>(entity)
        .expect("terrain")
        .map
        .heights()
        .to_vec();

    // 10 idle frames: zero passes dispatched, zero publishes, heights untouched.
    for _ in 0..10 {
        app.update();
    }
    {
        let rt = app.world().resource::<SandSlumpRuntime>();
        assert!(rt.is_sleeping());
        assert_eq!(rt.active_windows(), 0);
        assert_eq!(rt.iterations_left(), 0);
        assert_eq!(
            rt.passes_dispatched(),
            settled_passes,
            "sleeping runtime must not dispatch passes"
        );
        assert_eq!(
            rt.publish_count(),
            settled_publishes,
            "sleeping runtime must not publish"
        );
    }
    assert_eq!(
        app.world().get::<Terrain>(entity).expect("terrain").map.heights(),
        settled_heights.as_slice()
    );

    // Dragged body carves a furrow and wakes the runtime again automatically.
    let body = app
        .world_mut()
        .spawn(SandDragBody::new([10.0, 10.0], 1.5, 2.5))
        .id();
    app.update();
    app.world_mut()
        .get_mut::<SandDragBody>(body)
        .expect("drag body")
        .position_xz = [14.0, 10.0];
    app.update();
    assert!(
        app.world().resource::<SandSlumpRuntime>().passes_dispatched() > settled_passes,
        "dragged body movement must wake slump automatically"
    );
    for _ in 0..32 {
        app.update();
        if app.world().resource::<SandSlumpRuntime>().is_sleeping() {
            break;
        }
    }
    assert!(
        app.world().resource::<SandSlumpRuntime>().is_sleeping(),
        "dragged body furrow must sleep at rest"
    );

    // Direct `apply_drag_furrow` also wakes and conserves mass.
    let before_furrow = {
        let mut terrain = app.world_mut().get_mut::<Terrain>(entity).expect("terrain");
        apply_drag_furrow(&mut terrain.map, [-12.0, -8.0], [-8.0, -8.0], 1.5, 2.0)
            .expect("apply drag furrow");
        map_sum_mm(&terrain.map)
    };
    for _ in 0..32 {
        app.update();
        if app.world().resource::<SandSlumpRuntime>().is_sleeping() {
            break;
        }
    }
    let after_furrow = map_sum_mm(&app.world().get::<Terrain>(entity).expect("terrain").map);
    assert_eq!(
        after_furrow, before_furrow,
        "furrow slump must conserve post-furrow mass"
    );
}

/// Replay digest and authoritative heights are bit-equal with GPU slumping ON vs OFF.
/// In deterministic/replayed mode the CPU solver on the fixed step owns the height while the
/// GPU result is visual only; in non-deterministic mode the GPU compute pass yields the exact
/// same digest and heights.
#[test]
fn slump_replay_digest_is_equal_with_gpu_on_and_off() {
    let run_session = |gpu_on: bool,
                       deterministic: bool|
     -> (u64, Vec<f32>, regia_terrain::DeformJournal, SandSlumpSolverKind) {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        app.insert_resource(FixedTime::default());
        app.add_plugins(TerrainPlugin);
        if gpu_on {
            let gpu = GpuSandSlump::try_headless().expect("headless GPU compute device");
            app.insert_resource(GpuSandSlumpHandle::new(gpu));
        }
        {
            let mut rt = app.world_mut().resource_mut::<SandSlumpRuntime>();
            rt.set_use_gpu(gpu_on);
            rt.set_deterministic_sim(deterministic);
        }
        let settings = SandSlumpSettings {
            enabled: true,
            iterations: 48,
            ..SandSlumpSettings::default()
        };
        app.insert_resource(settings);
        let mut materials = SandMaterialTable::default();
        materials
            .set_material(
                SandMaterial::Sand,
                Some(SandMaterialAngles::from_dry_angle_deg(30.0).expect("30 deg")),
            )
            .expect("sand");
        materials
            .set_material(
                SandMaterial::Gravel,
                Some(SandMaterialAngles::from_dry_angle_deg(40.0).expect("40 deg")),
            )
            .expect("gravel");
        app.insert_resource(materials);

        let mut mat_map = SandMaterialMap::uniform(65, 65, SandMaterial::Sand);
        mat_map.set_rect(32, 0, 33, 65, SandMaterial::Gravel);
        app.insert_resource(mat_map);

        let mask = SandWetnessMask::try_new(65, 65, vec![200; 65 * 65]).expect("mask");
        app.insert_resource(mask);

        let entity = app.world_mut().spawn(flat_terrain(65, 64.0)).id();
        app.update();

        let tx = app
            .world_mut()
            .resource_mut::<TerrainDeformation>()
            .begin(DeformRegion::Full)
            .expect("begin");
        app.world_mut()
            .resource_mut::<TerrainDeformation>()
            .submit(
                tx,
                DeformOp::Dig {
                    center: [0.0, 0.0],
                    radius_m: 3.0,
                    depth_m: 3.5,
                    falloff: FalloffProfile::Flat,
                },
            )
            .expect("dig");
        app.world_mut()
            .resource_mut::<TerrainDeformation>()
            .submit(
                tx,
                DeformOp::Crater {
                    center: [8.0, -4.0],
                    radius_m: 4.0,
                    depth_m: 3.0,
                    rim_height_m: 0.8,
                    falloff: FalloffProfile::Quadratic,
                },
            )
            .expect("crater");
        let commit = commit_terrain_deformation(app.world_mut(), tx).expect("commit");
        app.update();

        let (heights, journal) = {
            let terrain = app.world().get::<Terrain>(entity).expect("terrain");
            let deform = app.world().resource::<TerrainDeformation>();
            (
                terrain.map.heights().to_vec(),
                deform.export_journal(&terrain.map),
            )
        };
        let solver = app.world().resource::<SandSlumpRuntime>().solver();
        (commit.digest, heights, journal, solver)
    };

    let (digest_off, heights_off, journal_off, solver_off) = run_session(false, true);
    let (digest_det_gpu, heights_det_gpu, journal_det_gpu, solver_det_gpu) = run_session(true, true);
    let (digest_live_gpu, heights_live_gpu, journal_live_gpu, solver_live_gpu) = run_session(true, false);

    assert_eq!(
        digest_det_gpu, digest_off,
        "deterministic replay digest must match with GPU on and off"
    );
    assert_eq!(
        digest_live_gpu, digest_off,
        "live GPU commit digest must match CPU reference bit-for-bit"
    );
    assert_eq!(
        heights_det_gpu, heights_off,
        "deterministic authoritative heights must match bit-for-bit"
    );
    assert_eq!(
        heights_live_gpu, heights_off,
        "live GPU authoritative heights must match CPU reference bit-for-bit"
    );
    assert_eq!(
        journal_det_gpu.to_bytes().expect("encode det gpu"),
        journal_off.to_bytes().expect("encode off"),
        "exported journals must be byte-identical"
    );
    assert_eq!(
        journal_live_gpu.to_bytes().expect("encode live gpu"),
        journal_off.to_bytes().expect("encode off"),
        "live GPU exported journal must match CPU byte-for-byte"
    );
    assert_eq!(
        solver_off,
        SandSlumpSolverKind::Cpu,
        "deterministic sim with GPU off uses CPU"
    );
    assert_eq!(
        solver_det_gpu,
        SandSlumpSolverKind::Cpu,
        "in deterministic/replayed sim, CPU owns authoritative heights even when GPU is on"
    );
    assert_eq!(
        solver_live_gpu,
        SandSlumpSolverKind::Gpu,
        "non-deterministic mode with GPU handle uses GPU compute"
    );

    // Fixed-step automatic crater slump with deterministic_sim=true stays CPU-authoritative and
    // bit-equal whether GPU is on or off.
    let run_fixed_crater = |gpu_on: bool| -> (Vec<f32>, SandSlumpSolverKind) {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        app.insert_resource(FixedTime::default());
        app.add_plugins(TerrainPlugin);
        if gpu_on {
            let gpu = GpuSandSlump::try_headless().expect("headless GPU compute device");
            app.insert_resource(GpuSandSlumpHandle::new(gpu));
        }
        {
            let mut rt = app.world_mut().resource_mut::<SandSlumpRuntime>();
            rt.set_use_gpu(gpu_on);
            rt.set_deterministic_sim(true);
            rt.set_budget(SandSlumpBudget {
                iterations_per_frame: 4,
                max_cells_per_frame: 65_536,
            })
            .expect("budget");
        }
        let entity = app.world_mut().spawn(flat_terrain(65, 64.0)).id();
        app.update();
        {
            let mut terrain = app.world_mut().get_mut::<Terrain>(entity).expect("terrain");
            apply_crater(
                &mut terrain.map,
                &Crater {
                    center: [0.0, 0.0],
                    radius: 3.0,
                    depth: 3.5,
                    rim_height: 0.7,
                },
            )
            .expect("crater");
        }
        for _ in 0..32 {
            app.update();
            if app.world().resource::<SandSlumpRuntime>().is_sleeping() {
                break;
            }
        }
        assert!(
            app.world().resource::<SandSlumpRuntime>().is_sleeping(),
            "fixed-step crater must settle to rest"
        );
        let solver = app.world().resource::<SandSlumpRuntime>().solver();
        let heights = app
            .world()
            .get::<Terrain>(entity)
            .expect("terrain")
            .map
            .heights()
            .to_vec();
        (heights, solver)
    };
    let (fixed_off, fixed_solver_off) = run_fixed_crater(false);
    let (fixed_on, fixed_solver_on) = run_fixed_crater(true);
    assert_eq!(fixed_on, fixed_off, "fixed-step crater heights must match");
    assert_eq!(fixed_solver_off, SandSlumpSolverKind::Cpu);
    assert_eq!(fixed_solver_on, SandSlumpSolverKind::Cpu);

    // Replay the exported journal into a fresh world and verify identical digest and heights.
    let mut replay_map = flat_terrain(65, 64.0).map;
    let mut replay = TerrainDeformation::new();
    let mut materials = SandMaterialTable::default();
    materials
        .set_material(
            SandMaterial::Sand,
            Some(SandMaterialAngles::from_dry_angle_deg(30.0).expect("30 deg")),
        )
        .expect("sand");
    materials
        .set_material(
            SandMaterial::Gravel,
            Some(SandMaterialAngles::from_dry_angle_deg(40.0).expect("40 deg")),
        )
        .expect("gravel");
    replay.set_material_table(materials);
    let mut mat_map = SandMaterialMap::uniform(65, 65, SandMaterial::Sand);
    mat_map.set_rect(32, 0, 33, 65, SandMaterial::Gravel);
    replay.set_material_map(Some(mat_map));
    replay.set_wetness_mask(Some(
        SandWetnessMask::try_new(65, 65, vec![200; 65 * 65]).expect("mask"),
    ));
    replay
        .apply_journal_map(&journal_det_gpu, &mut replay_map)
        .expect("replay journal");
    assert_eq!(replay.state_digest(), digest_off);
    assert_eq!(replay_map.heights(), heights_off.as_slice());
}

/// A furrow shallow enough to hold its slope moves no sand, and its tiles are still saved.
#[test]
fn a_dig_whose_slope_holds_is_still_marked_unsaved() {
    let mut app = App::new();
    app.add_plugins(TerrainPlugin);
    let entity = app
        .world_mut()
        .spawn((flat_terrain(65, 64.0), TerrainEdits::default()))
        .id();
    app.update();

    let dug = {
        let mut terrain = app.world_mut().get_mut::<Terrain>(entity).expect("terrain");
        let terrain = terrain.as_mut();
        apply_drag_furrow(&mut terrain.map, [-4.0, 0.0], [4.0, 0.0], 3.0, 0.05).expect("furrow");
        terrain.map.heights().to_vec()
    };
    let mut frames = 0;
    app.update();
    while !app.world().resource::<SandSlumpRuntime>().is_sleeping() && frames < 64 {
        app.update();
        frames += 1;
    }

    let terrain = app.world().get::<Terrain>(entity).expect("terrain");
    assert_eq!(terrain.map.heights(), &dug[..], "the slope holds");
    let edits = app.world().get::<TerrainEdits>(entity).expect("edits");
    assert!(!edits.unsaved_tiles().is_empty(), "the dig would be lost on save");
}
