// SPDX-License-Identifier: MPL-2.0
//! Suspended soil, visible ground and the explicit transfer to authored terrain (spec 148 § 14).

use regia_render::{RenderDevice, WaterOptics};
use regia_terrain::shallow_water::{
    SedimentBudget, SedimentConfig, SedimentLayer, SedimentMaterial, SedimentSim, ShallowBorder, ShallowDisc,
    ShallowWaterConfig, ShallowWaterGpu, ShallowWaterSim,
};
use regia_terrain::{AnalyticBed, MinMaxPyramid, Terrain, TerrainEdits, TerrainMap};

const DT: f32 = 0.025;

fn basin() -> ShallowWaterConfig {
    ShallowWaterConfig {
        size: 32,
        cell_size: 0.5,
        rest_level: Some(0.8),
        borders: [ShallowBorder::Closed; 4],
        sediment: SedimentConfig {
            enabled: true,
            settling_rate: 1.0,
            relaxation_rate: 0.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn flat(_: f32, _: f32) -> f32 {
    0.0
}

fn dam(x: u32, _: u32) -> f32 {
    if x < 10 { 1.0 } else { 0.2 }
}

fn release(config: ShallowWaterConfig) -> ShallowWaterSim {
    let mut sim = ShallowWaterSim::new(config, [0.0; 2], &AnalyticBed::new(flat)).expect("basin");
    sim.set_depths(dam);
    for _ in 0..32 {
        sim.step(DT);
    }
    sim
}

fn layer(sim: &ShallowWaterSim) -> &SedimentLayer {
    sim.sediment().expect("sediment is enabled")
}

fn closes(t: SedimentBudget, tolerance: f64) {
    assert!(t.removed > 0.0 && t.dropped > 0.0 && t.suspended >= 0.0, "{t:?}");
    let drift = (t.suspended + t.dropped + t.exported - t.removed).abs() / t.removed;
    assert!(drift <= tolerance, "{t:?} relative error {drift:e}");
    eprintln!("{t:?} relative error {drift:e}");
}

#[test]
fn sediment_total_closes() {
    let mut sim = release(basin());
    for _ in 32..10_000 {
        sim.step(DT);
    }
    closes(layer(&sim).budget(), 0.0001);
    assert!(layer(&sim).cells().iter().all(|c| c.suspended >= 0.0));
    sim.follow([4.0, 0.0], &AnalyticBed::new(flat), false);
    closes(layer(&sim).budget(), 0.0001);
}

#[test]
fn gpu_sediment_total_closes() {
    let device = RenderDevice::shared_headless().expect("headless");
    let bed = AnalyticBed::new(flat);
    let mut gpu = ShallowWaterGpu::new(&device, basin(), [0.0; 2], &bed).expect("window");
    gpu.set_depths(dam);
    gpu.step_fixed(DT, 32);
    let snapshot = gpu.read_sediment().expect("read").expect("enabled");
    let cpu = release(basin());
    let reference = layer(&cpu).budget().suspended;
    assert!(reference > 0.0);
    assert!((snapshot.budget().suspended / reference - 1.0).abs() < 0.005);
    gpu.step_fixed(DT, 68);
    for _ in 1..100 {
        gpu.step_fixed(DT, 100);
    }
    let end = gpu.read_sediment().expect("read").expect("enabled");
    closes(end.budget(), 0.005);
    assert!(end.cells().iter().all(|c| c.suspended >= 0.0));
    gpu.follow([4.0, 0.0], &bed, false);
    let shifted = gpu.read_sediment().expect("read").expect("enabled");
    for (row, old) in shifted
        .cells()
        .as_chunks::<32>()
        .0
        .iter()
        .zip(end.cells().as_chunks::<32>().0)
    {
        for (cell, prev) in row.iter().zip(&old[8..]) {
            assert_eq!(cell.offset.to_bits(), prev.offset.to_bits());
            assert_eq!(cell.suspended.to_bits(), prev.suspended.to_bits());
        }
    }
    closes(shifted.budget(), 0.005);
}

#[test]
fn still_water_clears() {
    let mut sim = release(basin());
    sim.set_depths(|_, _| 0.8);
    let initial = layer(&sim).budget().suspended;
    assert!(initial > 0.0);
    for _ in 0..40 {
        sim.step(DT);
    }
    let left = layer(&sim).budget().suspended / initial;
    assert!((left - (-1.0_f64).exp()).abs() < 1e-5, "{left}");
    sim.set_depths(|_, _| 0.0);
    sim.step(DT);
    assert_eq!(layer(&sim).budget().suspended, 0.0);
    closes(layer(&sim).budget(), 0.0001);
}

#[test]
fn fast_water_turns_cloudy() {
    let sand = release(basin());
    let mut soil = basin();
    soil.sediment.material = SedimentMaterial::Soil;
    let soil = release(soil);
    let total = layer(&sand).budget();
    assert!(total.suspended > 0.001 && total.removed >= total.suspended * 0.999);
    assert!(layer(&soil).budget().suspended > 0.0 && layer(&soil).budget().suspended < total.suspended);
    assert!(layer(&sand).cells().iter().any(|c| c.offset < 0.0));
}

#[test]
fn inner_bend_gains_and_outer_bend_loses() {
    // Prescribed flow around a semicircle. Both sides enter with the same load. The inside
    // slows at the bend and the outside speeds up. Inspect the bed downstream of the change.
    let config = basin();
    let bed = AnalyticBed::new(flat);
    let mut water = ShallowWaterSim::new(config.clone(), [0.0; 2], &bed)
        .expect("window")
        .surface();
    let mut sediment = SedimentSim::new(water.window, config.sediment, &bed).expect("layer");
    for (i, cell) in water.cells.iter_mut().enumerate() {
        let [x, z] = water.window.cell_center(i as u32 % 32, i as u32 / 32);
        let r = x.hypot(z);
        let speed = if z < 0.0 {
            1.3
        } else if r < 4.5 {
            0.2
        } else {
            2.5
        };
        *cell = if (2.0..7.0).contains(&r) {
            [0.0, 0.5, -speed * z / r, speed * x / r]
        } else {
            [1.0, 0.0, 0.0, 0.0]
        };
    }
    for _ in 0..240 {
        sediment.step(DT, &water.cells, &[]).expect("flow");
    }
    let mut inner = 0.0;
    let mut outer = 0.0;
    for (i, c) in sediment.layer().cells().iter().enumerate() {
        let [x, z] = water.window.cell_center(i as u32 % 32, i as u32 / 32);
        if x > 0.0 && (0.0..2.0).contains(&z) {
            if (2.5..4.0).contains(&x.hypot(z)) {
                inner += c.offset;
            }
            if (5.0..6.5).contains(&x.hypot(z)) {
                outer += c.offset;
            }
        }
    }
    assert!(inner > 0.0 && outer < 0.0, "inner {inner}, outer {outer}");
    closes(sediment.layer().budget(), 0.0001);
}

#[test]
fn rock_does_not_erode() {
    let mut config = basin();
    config.sediment.material = SedimentMaterial::Rock;
    let sim = release(config);
    assert_eq!(layer(&sim).budget(), SedimentBudget::default());
}

#[test]
fn discs_and_a_dig_stir_sand() {
    let mut config = basin();
    config.coupling.bodies = true;
    let mut sim = ShallowWaterSim::new(config, [0.0; 2], &AnalyticBed::new(flat)).expect("basin");
    sim.set_discs(&[ShallowDisc {
        center: [0.0; 2],
        radius: 1.0,
        bottom: 0.0,
        velocity: [1.0, 0.0],
    }]);
    sim.step(DT);
    assert!(layer(&sim).cells()[16 * 32 + 16].suspended > 0.0);
    sim.set_discs(&[]);
    sim.refresh(&AnalyticBed::new(|_, _| -0.1), Some([3.0, 3.0, 4.0, 4.0]));
    sim.step(DT);
    assert!(layer(&sim).cells()[22 * 32 + 22].suspended > 0.0);
    assert_eq!(layer(&sim).cells()[0].suspended, 0.0);
}

#[test]
fn relaxation_returns_to_authored_ground() {
    let mut config = basin();
    config.sediment.relaxation_rate = 0.5;
    let mut sim = release(config);
    sim.set_depths(|_, _| 0.0);
    sim.step(DT);
    let start = layer(&sim).clone();
    for _ in 0..800 {
        sim.step(DT);
    }
    let amplitude = |s: &SedimentLayer| s.cells().iter().map(|c| c.offset.abs()).fold(0.0, f32::max);
    assert!(amplitude(&start) > 1e-5);
    assert!(amplitude(layer(&sim)) < amplitude(&start) * 0.00005);
    assert_eq!(layer(&sim).budget(), start.budget());
}

#[test]
fn grade_depth_and_named_material_limit_pickup() {
    struct Split;
    impl regia_terrain::SwashBedSource for Split {
        fn bed_height(&self, _: f32, _: f32) -> f32 {
            0.0
        }

        fn sediment_material(&self, x: f32, _: f32) -> Option<SedimentMaterial> {
            (x > 0.0).then_some(SedimentMaterial::Rock)
        }
    }
    let cfg = basin();
    let window = ShallowWaterSim::new(cfg.clone(), [0.0; 2], &Split)
        .expect("water")
        .window();
    let pickup = |slope: f32, depth: f32| {
        let mut sediment = SedimentSim::new(window, cfg.sediment.clone(), &Split).expect("layer");
        let field: Vec<_> = (0..window.size * window.size)
            .map(|i| {
                let x = window.cell_center(i % window.size, i / window.size)[0];
                [-slope * x, depth, 1.0, 0.0]
            })
            .collect();
        sediment.step(DT, &field, &[]).expect("step");
        let cells = sediment.layer().cells();
        assert_eq!(cells[16 * 32 + 24].suspended, 0.0, "rock");
        cells[16 * 32 + 8].suspended
    };
    let level = pickup(0.0, 0.5);
    assert!(pickup(0.3, 0.5) > level);
    assert!(level > pickup(0.0, 0.05));
    assert_eq!(pickup(-0.3, 0.5), 0.0);
}

#[test]
fn a_puff_moves_across_a_face_without_creating_sand() {
    let mut cfg = basin();
    cfg.sediment.settling_rate = 0.0;
    cfg.sediment.relaxation_rate = 0.0;
    let flat = AnalyticBed::new(flat);
    let window = ShallowWaterSim::new(cfg.clone(), [0.0; 2], &flat)
        .expect("water")
        .window();
    let mut layer = SedimentSim::new(window, cfg.sediment, &flat).expect("layer");
    let mut field = vec![[0.0, 0.5, 0.0, 0.0]; 32 * 32];
    let source = 16 * 32 + 16;
    let disc = ShallowDisc {
        center: window.cell_center(16, 16),
        radius: 0.2,
        bottom: -1.0,
        velocity: [1.0, 0.0],
    };
    layer.step(DT, &field, &[disc]).expect("puff");
    let initial = layer.layer().cells()[source].suspended;
    assert!(initial > 0.0);
    // Below the pickup threshold. A one-second step exports 4% of the load across this face.
    field[source][2] = 0.02;
    layer.step(1.0, &field, &[]).expect("drift");
    let cells = layer.layer().cells();
    assert!((cells[source + 1].suspended / initial - 0.04).abs() < 1.0e-6);
    assert!((cells[source].suspended / initial - 0.96).abs() < 1.0e-6);
    let budget = layer.layer().budget();
    assert!((budget.suspended - budget.removed).abs() < 1.0e-9);
    assert_eq!(budget.dropped, 0.0);
}

#[test]
fn underwater_visibility_falls_with_amount() {
    let clear = WaterOptics::default();
    assert_eq!(clear, clear.with_sediment(0.0));
    let stirred = clear.with_sediment(0.25);
    let muddy = clear.with_sediment(1.0);
    assert!(clear.visibility_m() > stirred.visibility_m() && stirred.visibility_m() > muddy.visibility_m());
    for i in 0..3 {
        assert!(muddy.absorption[i] > stirred.absorption[i]);
        assert!(muddy.scattering[i] > stirred.scattering[i]);
    }
    assert_ne!(muddy.to_underwater_fog(), clear.to_underwater_fog());
}

#[test]
fn prescribed_sediment_rejects_invalid_windows() {
    use regia_terrain::shallow_water::ShallowWindow;

    let config = basin();
    let valid = ShallowWindow {
        origin: [-16, -16],
        size: config.size,
        cell_size: config.cell_size,
        datum: 0.0,
    };
    let bed = AnalyticBed::new(flat);
    for window in [
        ShallowWindow { size: 33, ..valid },
        ShallowWindow {
            datum: f32::NAN,
            ..valid
        },
        ShallowWindow {
            origin: [i32::MAX, 0],
            ..valid
        },
        ShallowWindow {
            origin: [0, i32::MAX - 31],
            ..valid
        },
    ] {
        assert!(
            SedimentSim::new(window, config.sediment.clone(), &bed).is_err(),
            "{window:?}"
        );
    }
}

#[test]
fn prescribed_sediment_refuses_bad_water_without_advancing() {
    let config = basin();
    let window = release(config.clone()).window();
    let mut sim = SedimentSim::new(window, config.sediment, &AnalyticBed::new(flat)).expect("layer");
    let mut water = vec![[0.0, 0.5, 1.0, 0.0]; (window.size * window.size) as usize];
    sim.step(DT, &water, &[]).expect("wet flow");
    let before = sim.layer().clone();
    assert!(before.budget().suspended > 0.0);
    let last = water.len() - 1;
    for (component, invalid) in [(0, f32::NAN), (1, -0.1), (2, f32::INFINITY), (3, f32::NAN)] {
        water[last][component] = invalid;
        assert!(sim.step(DT, &water, &[]).is_err(), "{component} = {invalid}");
        assert_eq!(sim.layer().cells(), before.cells());
        water[last] = water[0];
    }
}

#[test]
fn bake_is_one_undoable_edit() {
    let map = TerrainMap::from_heights(65, 65, vec![0.0; 65 * 65], 32.0, 10.0, -5.0).expect("map");
    let minmax = MinMaxPyramid::build(&map, 2).expect("pyramid");
    let mut terrain = Terrain {
        map,
        minmax,
        root_level: 2,
        cdlod: Default::default(),
        layers: Default::default(),
        holes: None,
        water: None,
    };
    let before = terrain.map.heights().to_vec();
    let mut edits = TerrainEdits::default();
    let sim = release(basin());
    let bed = layer(&sim);
    for cap in [0.0, f32::NAN, 10.0] {
        assert!(bed.bake(&mut terrain, &mut edits, cap).is_err());
        assert_eq!(edits.generation(), 0);
    }
    let cap = 0.00001;
    let stroke = bed
        .bake(&mut terrain, &mut edits, cap)
        .expect("bake")
        .expect("nonempty");
    assert_eq!(edits.generation(), 1);
    assert!(stroke.len() > 10);
    let after = terrain.map.heights().to_vec();
    assert!(after.iter().all(|v| v.abs() <= cap));
    assert!(after.iter().any(|v| v.abs() == cap));
    assert_eq!(after[0], 0.0);
    stroke.restore(&mut terrain, None, None, &mut edits, true);
    assert_eq!(terrain.map.heights(), before);
    stroke.restore(&mut terrain, None, None, &mut edits, false);
    assert_eq!(terrain.map.heights(), after);
}

#[test]
fn gpu_sediment_toggle_keeps_the_water_and_resamples_material() {
    let device = RenderDevice::shared_headless().expect("headless");
    let mut config = basin();
    config.sediment.enabled = false;
    let bed = AnalyticBed::new(flat);
    let mut solver = ShallowWaterGpu::new(&device, config.clone(), [0.0; 2], &bed).expect("water");
    let bytes = solver.gpu_bytes();
    assert!(solver.read_sediment().expect("disabled").is_none());
    solver.set_depths(dam);
    solver.step_fixed(DT, 3);
    let before = solver.readback().expect("before");
    config.sediment.enabled = true;
    assert!(solver.retune(&config).expect("switch on"));
    assert!(solver.gpu_bytes() > bytes);
    assert!(!solver.follow([0.0; 2], &bed, false));
    let after = solver.readback().expect("after");
    assert_eq!(after.cells, before.cells);
    assert_eq!(after.flux, before.flux);
    config.sediment.material = SedimentMaterial::Rock;
    assert!(solver.retune(&config).expect("solid rock"));
    solver.step_fixed(DT, 8);
    let balance = |solver: &ShallowWaterGpu| solver.read_sediment().expect("read").expect("enabled").budget();
    assert_eq!(balance(&solver), SedimentBudget::default());
    config.sediment.material = SedimentMaterial::Sand;
    assert!(solver.retune(&config).expect("loose sand"));
    solver.step_fixed(DT, 8);
    assert!(balance(&solver).suspended > 0.0);
    solver.clear_sediment();
    assert_eq!(balance(&solver), SedimentBudget::default());
    config.sediment.enabled = false;
    assert!(solver.retune(&config).expect("switch off"));
    assert_eq!(solver.gpu_bytes(), bytes);
    assert!(solver.read_sediment().expect("disabled").is_none());
}
