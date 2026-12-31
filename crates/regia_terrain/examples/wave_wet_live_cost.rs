// SPDX-License-Identifier: MPL-2.0
//! CPU time of the live wave film per frame: the shore solver copy plus one row band of the film.
//!
//! `cargo run --release -p regia_terrain --example wave_wet_live_cost`

use regia_app::App;
use regia_scene::GlobalTransform;
use regia_terrain::water_body::{SwashConfig, SwashSettings, WaterPlugin};
use regia_terrain::wave_wet_live::{SwashTwin, WaveWetLive};
use regia_terrain::{CdlodConfig, LayerDesc, Terrain, TerrainLayers, TerrainMap};

const SIDE: u32 = 257;
const EXTENT_M: f32 = 256.0;
const WARM_FRAMES: usize = 240;
const FRAMES: usize = 1200;

fn median_and_p95(strip_size: [f32; 2], walk_m_per_s: f32) -> Result<(f32, f32), Box<dyn std::error::Error>> {
    let heights = (0..SIDE * SIDE)
        .map(|i| ((i / SIDE) as f32 - 128.0) * 0.05)
        .collect();
    let map = TerrainMap::from_heights(SIDE, SIDE, heights, EXTENT_M, 20.0, -10.0)?;
    let layers = TerrainLayers {
        layers: vec![LayerDesc {
            name: "sand".into(),
            ..LayerDesc::ground()
        }],
        ..Default::default()
    };
    let terrain = Terrain::new(
        &map.to_heightfield(),
        EXTENT_M,
        20.0,
        -10.0,
        CdlodConfig::default(),
        4,
        layers,
    )?;
    let config = SwashConfig {
        strip_size,
        ..SwashConfig::default()
    };
    let twin = SwashTwin::config_for(&config);
    println!(
        "strip {strip_size:?} m, solver copy {:?} cells of {} m, camera {walk_m_per_s} m/s",
        twin.grid_size(),
        twin.cell_size
    );
    let mut app = App::new();
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.add_plugins(WaterPlugin);
    app.insert_resource(SwashSettings {
        enabled: true,
        config,
        generation: 1,
        ..Default::default()
    });
    app.world_mut().spawn(terrain);
    let at = |x: f32| GlobalTransform(glam::Affine3A::from_translation(glam::Vec3::new(x, 2.0, 0.0)));
    let camera = app
        .world_mut()
        .spawn((regia_render::Camera::default(), at(0.0)))
        .id();
    let mut times = Vec::with_capacity(FRAMES);
    for frame in 0..WARM_FRAMES + FRAMES {
        let x = (frame as f32 / 60.0 * walk_m_per_s) % 60.0;
        app.world_mut().entity_mut(camera).insert(at(x));
        app.update();
        if frame >= WARM_FRAMES {
            times.push(app.world().resource::<WaveWetLive>().step_us());
        }
    }
    times.sort_by(f32::total_cmp);
    Ok((times[FRAMES / 2], times[FRAMES * 95 / 100]))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    for (strip, walk) in [([32.0, 32.0], 0.0), ([128.0, 64.0], 0.0), ([128.0, 64.0], 6.0)] {
        let (median, p95) = median_and_p95(strip, walk)?;
        println!("  step: median {median:.0} us, p95 {p95:.0} us");
    }
    Ok(())
}
