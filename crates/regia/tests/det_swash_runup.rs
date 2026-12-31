// SPDX-License-Identifier: MPL-2.0
//! Swash on a terrain sand bed next to the default plugins, on the deterministic parallel executor.
//!
//! The executor may refuse no schedule of that app, and the waves must climb the sand above the still
//! water line.

use regia::DefaultPlugins;
use regia_app::{App, ScheduleExecutor, ScheduleExecutorSetting};
use regia_render::RenderDevice;
use regia_terrain::{
    CdlodConfig, SwashBedSource, SwashConfig, SwashSettings, SwashSim, SwashWetnessMask, Terrain,
    TerrainLayers, TerrainMap, TerrainPlugin, WaterPlugin, WaterState,
};

/// Frames of the run: 14 s, close to three wave periods.
const TICKS: u32 = 14 * 30;
/// Length of one swash step (s).
const STEP_SECONDS: f32 = 1.0 / 30.0;
/// Depth from which a cell counts as wet (m), the threshold of the wetness mask.
const WET_DEPTH_M: f32 = 0.0005;
/// Samples per side of the sand heightfield, one per meter.
const SAND_SAMPLES: u32 = 65;
/// Rise of the sand per meter toward +Z.
const SAND_SLOPE: f32 = 0.1;
/// Lowest run-up the waves must reach above the still water line (m).
const MIN_RUN_UP_M: f32 = 0.05;
/// Pairs printed per refused schedule; the count in front of them is the full one.
const PAIRS_SHOWN: usize = 40;

/// Sand rising toward +Z through sea level at `z = 0`.
fn sand() -> Terrain {
    let n = SAND_SAMPLES;
    let width = (n - 1) as f32;
    let heights = (0..n * n)
        .map(|i| ((i / n) as f32 - 0.5 * width) * SAND_SLOPE)
        .collect();
    let map = TerrainMap::from_heights(n, n, heights, width, 10.0, -5.0).expect("sand map");
    Terrain::new(
        &map.to_heightfield(),
        width,
        10.0,
        -5.0,
        CdlodConfig::default(),
        3,
        TerrainLayers::default(),
    )
    .expect("sand terrain")
}

/// A strip across the waterline whose bed is the scene's terrain.
fn swash() -> SwashSettings {
    SwashSettings {
        enabled: true,
        generation: 1,
        config: SwashConfig {
            origin: [0.0, -4.0],
            strip_size: [16.0, 32.0],
            cell_size: 0.5,
            edge_margin: [1.0, 1.0],
            rim_width: 5.0,
            wave_amplitude: 0.4,
            wave_period: 5.0,
            ..SwashConfig::default()
        },
        ..SwashSettings::default()
    }
}

fn beach_app(device: Option<RenderDevice>) -> App {
    let mut app = App::new();
    app.insert_resource(regia::audio::AudioSettings {
        headless: true,
        ..Default::default()
    });
    if let Some(device) = device {
        app.insert_resource(device);
    }
    app.add_plugins(DefaultPlugins)
        .add_plugins((TerrainPlugin, WaterPlugin))
        .insert_resource(swash());
    // Requested by name, so the environment and a single-threaded platform default do not skip the check.
    app.set_schedule_executor(ScheduleExecutor::DeterministicParallel);
    app.world_mut().spawn(sand());
    app.finish_plugins();
    app
}

#[track_caller]
fn assert_no_refused_schedule(app: &App) {
    let setting = app.world().resource::<ScheduleExecutorSetting>();
    assert_eq!(setting.applied(), ScheduleExecutor::DeterministicParallel);
    let refused = setting.deterministic_rejections();
    let lines: Vec<String> = refused
        .iter()
        .map(|r| {
            let shown: Vec<String> = r
                .pairs
                .iter()
                .take(PAIRS_SHOWN)
                .map(|pair| format!("{} <-> {}", pair.a, pair.b))
                .collect();
            format!(
                "{} ({}, {} pairs): {}",
                r.schedule,
                r.reason,
                r.pairs.len(),
                shown.join(", ")
            )
        })
        .collect();
    assert!(
        refused.is_empty(),
        "{} schedules refused\n{}",
        refused.len(),
        lines.join("\n")
    );
    assert!(
        !setting.deterministic_schedules().is_empty(),
        "no schedule runs on the deterministic executor"
    );
}

/// The app's strip settings and the terrain bed under them.
fn strip_and_bed(app: &mut App) -> (SwashConfig, TerrainMap) {
    let config = app.world().resource::<SwashSettings>().config;
    let mut terrains = app.world_mut().query::<&Terrain>();
    let map = terrains.single(app.world()).expect("one terrain").map.clone();
    (config, map)
}

/// The reference solver, over the settings and the terrain the app holds after its frames.
#[test]
fn waves_climb_the_terrain_sand_with_no_refused_schedule() {
    let mut app = beach_app(None);
    for _ in 0..TICKS {
        app.update();
    }
    assert_no_refused_schedule(&app);

    let (config, map) = strip_and_bed(&mut app);
    let mut sim = SwashSim::new(config, &map).expect("strip");
    let [nx, _] = sim.grid_size();
    let mut run_up_m = 0.0_f32;
    for _ in 0..TICKS {
        sim.step(STEP_SECONDS);
        for (cell, state) in sim.state().iter().enumerate() {
            let [x, z] = config.cell_center(cell as u32 % nx, cell as u32 / nx);
            if state[0] >= WET_DEPTH_M {
                run_up_m = run_up_m.max(map.bed_height(x, z) - config.sea_level);
            }
        }
    }
    assert!(run_up_m > MIN_RUN_UP_M, "run-up {run_up_m} m");
}

/// The strip `WaterPlugin` itself builds and exports, stepped once per frame. Needs a GPU adapter; a
/// software one is enough.
#[test]
fn the_plugin_strip_wets_the_terrain_sand_with_no_refused_schedule() {
    let Ok(device) = RenderDevice::shared_headless() else {
        eprintln!("skipping: no GPU adapter (lavapipe) available");
        return;
    };
    let mut app = beach_app(Some(device));
    for _ in 0..TICKS {
        app.update();
        if let Some(water) = app.world().get_resource::<WaterState>() {
            water.renderer.step_swash_once(STEP_SECONDS);
        }
    }
    assert_no_refused_schedule(&app);

    let (config, map) = strip_and_bed(&mut app);
    let [nx, nz] = config.grid_size();
    assert_eq!(app.world().resource::<SwashWetnessMask>().grid_size, [nx, nz]);
    let submerged = (0..nx * nz)
        .filter(|cell| {
            let [x, z] = config.cell_center(cell % nx, cell / nx);
            map.bed_height(x, z) < config.sea_level
        })
        .count() as u32;
    let stats = app
        .world()
        .resource::<WaterState>()
        .renderer
        .swash_stats_readback()
        .expect("swash readback");
    assert!(stats.frames_stepped > 0, "the strip never stepped");
    // Sand dries over minutes, so a damp cell beyond the still water is one a wave reached.
    assert!(
        stats.damp_cells > submerged,
        "{} damp cells, {submerged} under still water",
        stats.damp_cells
    );
}
