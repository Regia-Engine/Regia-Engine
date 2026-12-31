// SPDX-License-Identifier: MPL-2.0
//! The shallow-water window beside terrain edits, the sea, the swash strip and wet sand (spec 148 § 12).

use regia_app::prelude::*;
use regia_ecs::ecs::system::SystemState;
use regia_render::RenderDevice;
use regia_terrain::sand_wet::WetnessMask;
use regia_terrain::shallow_water::{
    DRY_DEPTH, SeaPoint, ShallowBorder, ShallowBudget, ShallowCoupling, ShallowDisc, ShallowSea,
    ShallowSoakLayer, ShallowSourceKind, ShallowWaterConfig, ShallowWaterGpu, ShallowWaterPlugin,
    ShallowWaterSettings, ShallowWaterSim, ShallowWaterState, ShoreOwner, sand_moisture, shore_owner,
};
use regia_terrain::{
    AnalyticBed, CdlodConfig, DeformOp, DeformRegion, FalloffProfile, SandSlumpSettings, SandWetnessMask,
    SwashBedSource, SwashConfig, SwashSettings, Terrain, TerrainDeformation, TerrainLayers, TerrainMap,
    VisualWaterQuery, WaterClock, WaterPlane, commit_terrain_deformation,
};

const FRAME: f32 = 0.05;
/// Seepage of the test sand (m/s). It is fast, so that a pit fills in simulated minutes.
const COARSE: f32 = 0.02;

/// A 32 m window with the sea on its −X side and walls on the others.
fn shore(coupling: ShallowCoupling) -> ShallowWaterConfig {
    ShallowWaterConfig {
        size: 64,
        cell_size: 0.5,
        borders: [
            ShallowBorder::Open,
            ShallowBorder::Closed,
            ShallowBorder::Closed,
            ShallowBorder::Closed,
        ],
        coupling: ShallowCoupling {
            sea: true,
            sea_sides: [true, false, false, false],
            ..coupling
        },
        ..ShallowWaterConfig::default()
    }
}

fn sand(rate: f32) -> ShallowCoupling {
    ShallowCoupling {
        soak: rate > 0.0,
        soak_rate: rate,
        ..ShallowCoupling::default()
    }
}

/// A beach that rises 1 m in 10 m along +X and meets level 0 at `x = 0`.
fn beach(x: f32, _z: f32) -> f32 {
    0.1 * x
}

/// The pit at `x` 4 to 8 and `z` −2 to 2.
fn in_pit(x: f32, z: f32) -> bool {
    (4.0..8.0).contains(&x) && (-2.0..2.0).contains(&z)
}

/// The beach with the pit dug down to `floor`.
fn dug(floor: f32) -> impl Fn(f32, f32) -> f32 {
    move |x, z| if in_pit(x, z) { floor } else { beach(x, z) }
}

fn run(sim: &mut ShallowWaterSim, level: f32, seconds: f32) {
    sim.set_sea(Some(ShallowSea::still(level)));
    for _ in 0..(seconds / FRAME) as u32 {
        sim.advance(FRAME);
    }
}

fn start(config: ShallowWaterConfig, bed: &dyn SwashBedSource) -> ShallowWaterSim {
    ShallowWaterSim::new(config, [0.0, 0.0], bed).expect("valid config")
}

fn surface(sim: &ShallowWaterSim, x: f32, z: f32) -> Option<f32> {
    sim.surface().surface_at(x, z).map(|surface| surface.height)
}

#[test]
fn dug_hole_below_sea_level_floods() {
    // Through the sand: a dry ridge stands between the pit and the sea.
    let mut sim = start(shore(sand(COARSE)), &AnalyticBed::new(beach));
    run(&mut sim, 0.0, 20.0);
    assert_eq!(surface(&sim, 6.0, 0.0), None, "the beach is dry before the dig");
    sim.refresh(&AnalyticBed::new(dug(-0.8)), Some([4.0, -2.0, 8.0, 2.0]));
    run(&mut sim, 0.0, 120.0);
    let level = surface(&sim, 6.0, 0.0).expect("the pit floods through the sand");
    assert!(level.abs() < 0.03, "the pit stands at {level} m");
    assert_eq!(surface(&sim, 2.5, 0.0), None, "the ridge stays dry");

    // Over the rim: the sand holds water, and a channel leads to the sea.
    let channel = |x: f32, z: f32| {
        if z.abs() < 1.0 && (-4.0..5.0).contains(&x) {
            beach(x, z).min(-0.3)
        } else {
            dug(-0.8)(x, z)
        }
    };
    let mut sim = start(shore(sand(0.0)), &AnalyticBed::new(beach));
    run(&mut sim, 0.0, 20.0);
    sim.refresh(&AnalyticBed::new(dug(-0.8)), Some([4.0, -2.0, 8.0, 2.0]));
    run(&mut sim, 0.0, 20.0);
    assert_eq!(
        surface(&sim, 6.0, 0.0),
        None,
        "no water comes through tight ground"
    );
    sim.refresh(&AnalyticBed::new(channel), Some([-4.0, -1.0, 5.0, 1.0]));
    run(&mut sim, 0.0, 120.0);
    let level = surface(&sim, 6.0, 0.0).expect("the pit floods over its rim");
    assert!(level.abs() < 0.03, "the pit stands at {level} m");
}

#[test]
fn hole_above_the_tide_stays_dry() {
    let mut sim = start(shore(sand(COARSE)), &AnalyticBed::new(beach));
    run(&mut sim, 0.0, 10.0);
    sim.refresh(&AnalyticBed::new(dug(0.2)), Some([4.0, -2.0, 8.0, 2.0]));
    run(&mut sim, 0.0, 120.0);
    let water = sim.surface();
    for cell in 0..water.cells.len() as u32 {
        let [x, z] = water.window.cell_center(cell % 64, cell / 64);
        if in_pit(x, z) {
            assert_eq!(water.cells[cell as usize][1], 0.0, "water in the pit at {x}, {z}");
        }
    }
}

#[test]
fn falling_tide_drains_the_hole() {
    let mut sim = start(shore(sand(COARSE)), &AnalyticBed::new(dug(-0.8)));
    run(&mut sim, 0.0, 10.0);
    assert!(surface(&sim, 6.0, 0.0).is_some_and(|level| level.abs() < 0.03));
    let full = sim.surface().depth_at(6.0, 0.0).expect("in the window");
    for step in 0..20 {
        run(&mut sim, -0.1 * step as f32, 5.0);
    }
    run(&mut sim, -2.0, 30.0);
    let left = sim.surface().depth_at(6.0, 0.0).expect("in the window");
    assert!(
        full > 0.7 && left < 0.001,
        "the pit held {full} m and holds {left} m"
    );
}

/// Two walled basins 5 m above the datum; the −X one has loose ground.
struct TwoGrounds;

impl SwashBedSource for TwoGrounds {
    fn bed_height(&self, x: f32, _z: f32) -> f32 {
        if x.abs() < 1.0 { 9.0 } else { 5.0 }
    }

    fn bed_revision(&self) -> u64 {
        0
    }

    fn soak_rate(&self, x: f32, _z: f32) -> Option<f32> {
        Some(if x < 0.0 { 4e-3 } else { 1e-3 })
    }
}

#[test]
fn trapped_pool_soaks_away() {
    let mut config = shore(sand(COARSE));
    config.borders = [ShallowBorder::Closed; 4];
    config.coupling.sea = false;
    let mut sim = start(config, &TwoGrounds);
    sim.set_depths(|x, _| if (30..34).contains(&x) { 0.0 } else { 0.5 });
    run(&mut sim, 0.0, 60.0);
    for (x, rate) in [(-8.0, 4e-3), (8.0, 1e-3)] {
        let lost = 0.5 - sim.surface().depth_at(x, 0.0).expect("in the window");
        let due = rate * 60.0;
        assert!((lost / due - 1.0).abs() < 0.02, "lost {lost} m of {due} m at {x}");
    }
    run(&mut sim, 0.0, 480.0);
    let left = sim.surface().depth_at(8.0, 0.0).expect("in the window");
    assert_eq!(left, 0.0, "the pool is gone");

    let coupling = ShallowCoupling {
        soak_layers: vec![ShallowSoakLayer {
            layer: "gravel".into(),
            rate: 0.03,
        }],
        ..sand(COARSE)
    };
    assert_eq!(
        [coupling.layer_rate("gravel"), coupling.layer_rate("silt")],
        [0.03, COARSE]
    );
}

#[test]
fn the_sea_fills_the_shore_again_after_it_was_off() {
    let inland = |sim: &ShallowWaterSim| sim.surface().depth_at(8.0, 0.0).expect("inside the window");
    let mut sim = start(shore(sand(0.0)), &AnalyticBed::new(beach));
    run(&mut sim, 0.0, 1.0);
    // A level that rises while the sea is on comes in from the border and takes time.
    run(&mut sim, 1.0, FRAME);
    assert_eq!(inland(&sim), 0.0);
    // A sea that comes back fills the ground below its level in the first frame.
    sim.set_sea(None);
    sim.advance(FRAME);
    assert_eq!(inland(&sim), 0.0);
    run(&mut sim, 1.0, FRAME);
    let depth = inland(&sim);
    assert!((depth - 0.2).abs() < 0.03, "{depth}");
}

/// Sea, seepage, rain, a drain, a body and a moving window at once.
fn busy_config() -> ShallowWaterConfig {
    let mut config = shore(ShallowCoupling {
        bodies: true,
        ..sand(1e-3)
    });
    config
        .add_source(ShallowSourceKind::Rain, [8.0, 0.0], 6.0, 2e-3)
        .expect("rain");
    config
        .add_source(ShallowSourceKind::Drain, [-6.0, 4.0], 2.0, 0.5)
        .expect("drain");
    config
}

const BODY: ShallowDisc = ShallowDisc {
    center: [-8.0, -3.0],
    radius: 2.0,
    bottom: -2.0,
    velocity: [1.0, 0.5],
};

fn assert_budget_closes(budget: &ShallowBudget) {
    let scale = budget.stored.max(budget.start);
    assert!(
        budget.error().abs() < 0.005 * scale,
        "{budget:?} is off by {} m³",
        budget.error()
    );
    for (name, part) in [
        ("sources", budget.sources),
        ("sea and borders", budget.sea + budget.borders),
        ("soak", budget.soaked),
    ] {
        assert!(part.abs() > 1e-3 * scale, "{name} moved no water: {budget:?}");
    }
}

#[test]
fn volume_budget_closes() {
    let bed = AnalyticBed::new(beach);
    let mut sim = start(busy_config(), &bed);
    sim.set_discs(&[BODY]);
    for step in 0..60 {
        let tide = 0.4 * (step as f32 * 0.2).sin();
        run(&mut sim, tide, 1.0);
        if step % 20 == 19 {
            sim.follow([0.25 * step as f32, 0.0], &bed, false);
        }
    }
    let budget = sim.budget();
    assert_budget_closes(&budget);
    assert!(budget.moved != 0.0, "the window moved: {budget:?}");
    assert!((sim.volume() - budget.stored).abs() < 1e-3 * budget.stored);
}

/// Advances a closed basin until both potential and kinetic sloshing energy have damped out: wet-cell
/// surface spread under 5 mm (half the 1 cm surface assertion) and maximum flow speed under 1 cm/s.
/// Checking both avoids stopping at a flat zero-crossing of a standing wave.
fn settle_closed_basin(sim: &mut ShallowWaterSim, max_frames: u32) {
    let mut spread = f32::INFINITY;
    let mut max_speed = f32::INFINITY;
    for frame in 1..=max_frames {
        sim.advance(FRAME);
        if !frame.is_multiple_of(25) {
            continue;
        }
        let datum = sim.window().datum;
        let (mut low, mut high) = (f32::INFINITY, f32::NEG_INFINITY);
        max_speed = 0.0;
        for cell in sim.cells() {
            if cell[1] > DRY_DEPTH {
                let surface = datum + cell[0] + cell[1];
                low = low.min(surface);
                high = high.max(surface);
                max_speed = max_speed.max(cell[2].hypot(cell[3]));
            }
        }
        spread = high - low;
        if spread < 0.005 && max_speed < 0.01 {
            return;
        }
    }
    panic!(
        "closed basin did not settle within {max_frames} frames: surface spread {spread} m, max speed {max_speed} m/s"
    );
}

#[test]
fn ground_raised_under_water_keeps_volume() {
    let mut config = shore(sand(0.0));
    config.borders = [ShallowBorder::Closed; 4];
    config.coupling.sea = false;
    config.rest_level = Some(1.0);
    let mut sim = start(config, &AnalyticBed::new(|_, _| 0.0));
    let before = sim.volume();
    let area = Some([4.0, -2.0, 8.0, 2.0]);
    // A bump under the surface, an island through it, and a pit.
    // A 32 m closed basin of 1 m water (manning 0.03) has a 20.4 s fundamental sloshing period, so a
    // fixed 60 s run still carries several centimeters of standing wave; advance until settled.
    for height in [0.5, 1.6, -0.7] {
        let bed = AnalyticBed::new(move |x, z| if in_pit(x, z) { height } else { 0.0 });
        assert_eq!(sim.refresh(&bed, area), 64);
        let after = sim.volume();
        assert!(
            (after / before - 1.0).abs() < 1e-5,
            "{before} m³ became {after} m³"
        );
        settle_closed_basin(&mut sim, 25_000);
        let after = sim.volume();
        assert!(
            (after / before - 1.0).abs() < 1e-4,
            "{before} m³ became {after} m³"
        );
        let level = surface(&sim, -8.0, 0.0).expect("water");
        let due = if height > 1.0 {
            before / (1024.0 - 16.0)
        } else {
            (before + 16.0 * f64::from(height)) / 1024.0
        };
        assert!(
            (f64::from(level) - due).abs() < 0.01,
            "height {height}: the surface stands at {level}, not {due}"
        );
    }
}

/// A long wave that moves toward +X over ground at −4 m.
fn long_wave(x: f32, time: f32) -> SeaPoint {
    let (depth, wavelength) = (4.0f32, 80.0);
    let speed = (9.81 * depth).sqrt();
    let height = 0.1 * (std::f32::consts::TAU / wavelength * (x - speed * time)).sin();
    SeaPoint {
        height,
        velocity: [height * speed / depth, 0.0],
    }
}

#[test]
fn ocean_border_has_no_step() {
    let mut config = shore(sand(0.0));
    config.coupling.sea_sides = [true; 4];
    let strip = config.coupling.strip_cells;
    let mut sim = start(config.clone(), &AnalyticBed::new(|_, _| -4.0));
    let mut worst = [0.0f32; 2];
    for frame in 0..1200 {
        let time = frame as f32 * FRAME;
        let sea = ShallowSea::sampled(0.0, &sim.window(), &config.coupling, |x, _| {
            Some(long_wave(x, time))
        });
        sim.set_sea(Some(sea));
        sim.advance(FRAME);
        if frame < 600 {
            continue;
        }
        // Where the two surfaces meet, and from cell to cell through the strip.
        let water = sim.surface();
        let gap = |ring: u32| {
            let [x, z] = water.window.cell_center(ring, 32);
            water.surface_at(x, z).expect("sea").height - long_wave(x, time).height
        };
        worst[0] = worst[0].max(gap(0).abs());
        for ring in 0..strip {
            worst[1] = worst[1].max((gap(ring + 1) - gap(ring)).abs());
        }
    }
    assert!(worst[0] < 0.01, "the surfaces meet with a step of {} m", worst[0]);
    assert!(worst[1] < 0.01, "a step of {} m inside the strip", worst[1]);
}

fn strip() -> SwashConfig {
    SwashConfig {
        origin: [0.0, 0.0],
        strip_size: [12.0, 20.0],
        cell_size: 0.5,
        sea_level: 0.0,
        yaw: 0.4,
        ..SwashConfig::default()
    }
}

#[test]
fn swash_and_shallow_never_own_the_same_cell() {
    let sim = start(shore(sand(0.0)), &AnalyticBed::new(beach));
    let (water, strip) = (sim.surface(), strip());
    let area = water.window.world_bounds();
    let mut owners = [0u32; 3];
    for i in 0..200 * 200 {
        let (x, z) = (-20.0 + 0.2 * (i % 200) as f32, -20.0 + 0.2 * (i / 200) as f32);
        let on = shore_owner(x, z, Some(area), Some(&strip));
        assert_eq!(
            on == ShoreOwner::Shallow,
            water.cell_at(x, z).is_some(),
            "at {x}, {z}"
        );
        let off = shore_owner(x, z, None, Some(&strip));
        assert_eq!(
            off == ShoreOwner::Swash,
            strip.world_to_grid(x, z).is_some(),
            "at {x}, {z}"
        );
        for owner in [on, off] {
            owners[owner as usize] += 1;
        }
    }
    assert!(owners.iter().all(|cells| *cells > 0), "{owners:?}");

    // While the strip owns the shore, the window wets nothing under it.
    let mut sim = start(shore(sand(0.0)), &AnalyticBed::new(beach));
    run(&mut sim, 1.0, 1.0);
    let mut mask = WetnessMask::try_new(-16.0, -16.0, 0.5, 64, 64, 90.0).expect("mask");
    let skip = |x: f32, z: f32| shore_owner(x, z, None, Some(&strip)) == ShoreOwner::Swash;
    sim.surface().wet_mask(&mut mask, 1.0, skip).expect("wets");
    assert_eq!(mask.sample(0.25, 0.25), 0.0, "under the strip");
    assert!(mask.sample(-14.25, 0.25) > 0.9, "beside the strip");
}

/// The beach just after a tide of 0.5 m fell to −1 m, with the wetness it left.
///
/// The tide holds at 0.5 m for 11 s (`second = 0..=10`), falls at 0.1 m/s to −1 m at `second = 25`,
/// and holds 2 s more so the lower beach through `x = -6.25` drains bare without idling through an
/// extra drying period (`wave_wet::DRY_BASE` is 0.02/s, a 50 s drying time constant).
fn retreat() -> (ShallowWaterSim, WetnessMask) {
    let mut sim = start(shore(sand(COARSE)), &AnalyticBed::new(beach));
    let mut mask = WetnessMask::try_new(-16.0, -16.0, 0.5, 64, 64, 90.0).expect("mask");
    for second in 0..28 {
        run(
            &mut sim,
            (0.5 - 0.1 * (second as f32 - 10.0).max(0.0)).max(-1.0),
            1.0,
        );
        sim.surface()
            .wet_mask(&mut mask, 1.0, |_, _| false)
            .expect("wets");
    }
    (sim, mask)
}

#[test]
fn wet_mask_follows_the_retreat() {
    let (sim, mut mask) = retreat();
    let water = sim.surface();
    assert_eq!(water.surface_at(0.25, 0.25), None, "the water has gone");
    assert_eq!(
        water.surface_at(-6.25, 0.25),
        None,
        "the lower beach has also drained"
    );
    assert!(
        mask.sample(0.25, 0.25) > 0.6,
        "the sand it left is wet: {}",
        mask.sample(0.25, 0.25)
    );
    assert_eq!(mask.sample(12.25, 0.25), 0.0, "the tide never came here");
    // The water left the upper beach before the lower one.
    assert!(mask.sample(-6.25, 0.25) > mask.sample(3.25, 0.25));
    for _ in 0..60 {
        water.wet_mask(&mut mask, 10.0, |_, _| false).expect("dries");
    }
    assert!(
        mask.sample(0.25, 0.25) < 0.1,
        "and dries: {}",
        mask.sample(0.25, 0.25)
    );
}

/// Heights after two pits, one on the lower beach and one on the upper.
fn two_pits(moisture: Option<SandWetnessMask>) -> TerrainMap {
    let mut map = TerrainMap::from_heights(129, 129, vec![2.0; 129 * 129], 32.0, 100.0, -50.0).expect("map");
    let mut deform = TerrainDeformation::new();
    let settings = SandSlumpSettings {
        enabled: true,
        iterations: 48,
        ..SandSlumpSettings::default()
    };
    deform.set_slump_settings(settings).expect("settings");
    deform.set_wetness_mask(moisture);
    for x in [-2.0, 11.0] {
        let tx = deform.begin(DeformRegion::Full).expect("begin");
        let dig = DeformOp::Dig {
            center: [x, 0.0],
            radius_m: 1.5,
            depth_m: 1.5,
            falloff: FalloffProfile::Flat,
        };
        deform.submit(tx, dig).expect("dig");
        deform.commit_map(tx, &mut map).expect("commit");
    }
    map
}

#[test]
fn sand_angle_uses_it() {
    let (_, mask) = retreat();
    let dry = two_pits(None);
    let moisture = sand_moisture(&dry, &mask, None).expect("moisture");
    let wet = two_pits(Some(moisture));
    let changed = |from: u32, to: u32| {
        (0..129 * 129u32)
            .filter(|i| (from..to).contains(&(i % 129)))
            .filter(|i| dry.heights()[*i as usize] != wet.heights()[*i as usize])
            .count()
    };
    assert!(changed(0, 90) > 20, "wet sand slumps at another angle");
    assert_eq!(changed(90, 129), 0, "dry sand keeps its angle");
}

#[test]
fn edit_updates_only_its_rectangle() {
    let mut sim = start(shore(sand(0.0)), &AnalyticBed::new(|_, _| 0.0));
    let before = sim.cells().to_vec();
    // The new ground differs everywhere, so a cell outside the rectangle would show.
    let bed = AnalyticBed::new(|_, _| 3.0);
    assert_eq!(sim.refresh(&bed, Some([1.0, 2.0, 4.0, 4.0])), 24);
    let window = sim.window();
    for (i, (old, new)) in before.iter().zip(sim.cells()).enumerate() {
        let [x, z] = window.cell_center(i as u32 % 64, i as u32 / 64);
        let inside = (1.0..4.0).contains(&x) && (2.0..4.0).contains(&z);
        assert_eq!(old[0] != new[0], inside, "cell at {x}, {z}");
    }
    assert_eq!(sim.stats().edited_cells, 24);
    assert_eq!(
        sim.refresh(&bed, Some([50.0, 50.0, 60.0, 60.0])),
        0,
        "outside the window"
    );
}

// The compute solver and the plugin.

fn device() -> RenderDevice {
    RenderDevice::shared_headless().expect("headless GPU device")
}

#[test]
fn gpu_coupling_matches_the_cpu_reference() {
    let config = busy_config();
    let bed = AnalyticBed::new(beach);
    let mut cpu = start(config.clone(), &bed);
    let mut gpu = ShallowWaterGpu::new(&device(), config.clone(), [0.0, 0.0], &bed).expect("solver");
    cpu.set_discs(&[BODY]);
    gpu.set_discs(&[BODY]);
    for frame in 0..200 {
        let time = frame as f32 * FRAME;
        let sea = ShallowSea::sampled(0.0, &cpu.window(), &config.coupling, |x, _| {
            Some(long_wave(x, time))
        });
        cpu.set_sea(Some(sea.clone()));
        gpu.set_sea(Some(sea));
        if frame == 100 {
            let pit = AnalyticBed::new(dug(-0.8));
            let area = Some([4.0, -2.0, 8.0, 2.0]);
            assert_eq!([cpu.refresh(&pit, area), gpu.refresh(&pit, area)], [64, 64]);
        }
        cpu.advance(FRAME);
        gpu.advance(FRAME);
    }
    let copy = gpu.readback().expect("readback");
    for (i, (a, b)) in cpu.cells().iter().zip(&copy.cells).enumerate() {
        assert!(
            (a[0] - b[0]).abs() < 1e-5,
            "ground of cell {i}: {} and {}",
            a[0],
            b[0]
        );
        assert!(
            (a[1] - b[1]).abs() < 2e-3,
            "depth of cell {i}: {} and {}",
            a[1],
            b[1]
        );
    }
    assert_budget_closes(&copy.budget);
    let (a, b) = (cpu.budget(), copy.budget);
    for (name, a, b) in [
        ("sources", a.sources, b.sources),
        ("sea and borders", a.sea + a.borders, b.sea + b.borders),
        ("soak", a.soaked, b.soaked),
    ] {
        assert!(
            (a - b).abs() < 0.01 * a.abs().max(1.0),
            "{name}: {a} m³ and {b} m³"
        );
    }
}

/// A flat 64 m terrain at 1 m with its water at level 0.
fn app(coupling: ShallowCoupling) -> App {
    let mut app = App::new();
    app.add_plugins(ShallowWaterPlugin);
    app.init_resource::<WaterClock>();
    app.insert_resource(TerrainDeformation::new());
    app.insert_resource(device());
    let map = TerrainMap::from_heights(129, 129, vec![1.0; 129 * 129], 64.0, 100.0, -50.0).expect("map");
    let mut terrain = Terrain::new(
        &map.to_heightfield(),
        64.0,
        100.0,
        -50.0,
        CdlodConfig::default(),
        3,
        TerrainLayers::default(),
    )
    .expect("terrain");
    terrain.map = map;
    terrain.water = Some(WaterPlane {
        level: 0.0,
        ..WaterPlane::default()
    });
    app.world_mut().spawn(terrain);
    let mut settings = app.world_mut().resource_mut::<ShallowWaterSettings>();
    settings.enabled = true;
    settings.config = shore(coupling);
    app
}

fn tick(app: &mut App, frames: u32) {
    for _ in 0..frames {
        app.world_mut().resource_mut::<WaterClock>().tick += 3;
        app.world_mut().run_schedule(Render);
    }
}

fn dig(app: &mut App) {
    let mut deform = app.world_mut().resource_mut::<TerrainDeformation>();
    let tx = deform.begin(DeformRegion::Full).expect("begin");
    let op = DeformOp::Dig {
        center: [2.0, 0.0],
        radius_m: 2.0,
        depth_m: 2.0,
        falloff: FalloffProfile::Flat,
    };
    deform.submit(tx, op).expect("dig");
    commit_terrain_deformation(app.world_mut(), tx).expect("commit");
}

#[test]
fn a_terrain_edit_reaches_the_window_and_the_visual_query() {
    let mut app = app(ShallowCoupling {
        query: true,
        wetness: true,
        ..sand(COARSE)
    });
    tick(&mut app, 3);
    dig(&mut app);
    tick(&mut app, 2);
    let state = app.world().resource::<ShallowWaterState>();
    let edited = state.gpu().expect("runs").stats().edited_cells;
    assert!(
        (40..400).contains(&edited),
        "{edited} of 4096 cells were read again"
    );

    tick(&mut app, 2400);
    let world = app.world_mut();
    let mut query = SystemState::<VisualWaterQuery>::new(world);
    let query = query.get(world).expect("valid params");
    let (body, surface) = query.surface(2.0, 0.0).expect("the pit is flooded");
    assert!(
        body.is_none() && surface.height.abs() < 0.05,
        "it stands at {} m",
        surface.height
    );
    assert!(
        query.water.surface(2.0, 0.0, None).is_none(),
        "the deterministic water does not know it"
    );
    assert!(
        world.resource::<WetnessMask>().sample(2.0, 0.0) > 0.9,
        "and its ground is wet"
    );
}

#[test]
fn the_window_owns_the_shore_only_while_it_runs() {
    let mut app = app(ShallowCoupling {
        own_shore: true,
        ..sand(0.0)
    });
    app.insert_resource(SwashSettings {
        enabled: true,
        config: strip(),
        ..SwashSettings::default()
    });
    assert_eq!(app.world().resource::<ShallowWaterState>().owned_area(), None);
    tick(&mut app, 2);
    let state = app.world().resource::<ShallowWaterState>();
    assert_eq!(
        state.owned_area(),
        Some(state.gpu().expect("runs").window().world_bounds())
    );
    app.world_mut()
        .resource_mut::<ShallowWaterSettings>()
        .config
        .coupling
        .own_shore = false;
    tick(&mut app, 1);
    assert_eq!(app.world().resource::<ShallowWaterState>().owned_area(), None);
}
