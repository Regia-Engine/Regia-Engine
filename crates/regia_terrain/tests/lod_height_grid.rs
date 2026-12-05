// SPDX-License-Identifier: MPL-2.0
//! The terrain draw built for a frame's level-of-detail height (ADR-10126): a low frame gets a
//! coarser node grid and a quadtree that much deeper, so a leaf cell is still one heightfield
//! texel; the default constructor and the 1440-row design height keep the runtime grid.

use std::sync::OnceLock;

use regia_render::RenderDevice;
use regia_terrain::gpu::{SHARED_LOWEST_GRID_SIZE, SHARED_MIN_GRID_SIZE, shared_grid_for_render_height};
use regia_terrain::{CdlodConfig, TerrainLayers, TerrainMap, TerrainSharedDraw};

const WORLD_M: f32 = 512.0;
const SAMPLES: u32 = 257;

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

fn rolling_map() -> TerrainMap {
    let heights = (0..SAMPLES * SAMPLES)
        .map(|i| {
            let (col, row) = ((i % SAMPLES) as f32, (i / SAMPLES) as f32);
            10.0 + 3.0 * (col * 0.11).sin() * (row * 0.07).cos()
        })
        .collect();
    TerrainMap::from_heights(SAMPLES, SAMPLES, heights, WORLD_M, 1.0, 0.0).expect("map")
}

fn layers() -> TerrainLayers {
    TerrainLayers::from_ron(
        r#"
        TerrainLayers(
            version: 1,
            wetness_default: 0.0,
            layers: [
                LayerDesc(
                    name: "dust",
                    albedo: (0.62, 0.40, 0.27),
                    roughness: 0.9,
                    tiling: 4.0,
                    slope_min: 0.0,
                    slope_max: 1.6,
                    altitude_min: -1000.0,
                    altitude_max: 5000.0,
                    blend_sharpness: 0.15,
                    triplanar: false,
                ),
            ],
        )
        "#,
    )
    .expect("layers")
}

/// Metres across a leaf cell of `draw`.
fn leaf_cell_m(draw: &TerrainSharedDraw) -> f32 {
    WORLD_M / (1u32 << draw.root_level()) as f32 / draw.config().grid_size as f32
}

#[test]
fn a_low_frame_draws_a_coarser_grid_on_a_deeper_quadtree() {
    let build = |config: CdlodConfig, lod_height: Option<u32>| {
        let (map, layers) = (rolling_map(), layers());
        match lod_height {
            Some(rows) => TerrainSharedDraw::new_for_lod_height(device(), map, &layers, config, 0, rows),
            None => TerrainSharedDraw::new(device(), map, &layers, config, 0),
        }
        .expect("draw")
    };
    let default = build(CdlodConfig::default(), None);
    assert_eq!(default.config().grid_size, SHARED_MIN_GRID_SIZE);
    let texel_m = WORLD_M / (SAMPLES - 1) as f32;
    assert!((leaf_cell_m(&default) - texel_m).abs() < 1e-4);

    // The design height is the default draw.
    let design = build(CdlodConfig::default(), Some(1440));
    assert_eq!(design.config().grid_size, default.config().grid_size);
    assert_eq!(design.root_level(), default.root_level());

    // Very Low at 1280x720 draws 240 rows: 8 cells, two levels deeper, the same leaf cell.
    let low = build(CdlodConfig::default(), Some(240));
    assert_eq!(low.config().grid_size, SHARED_LOWEST_GRID_SIZE);
    assert_eq!(low.config().grid_size, shared_grid_for_render_height(240));
    assert_eq!(low.root_level(), default.root_level() + 2);
    assert!(
        (leaf_cell_m(&low) - texel_m).abs() < 1e-4,
        "{}",
        leaf_cell_m(&low)
    );
    assert_eq!(low.config().range_factor, default.config().range_factor);

    // The height decides: a larger grid in the configuration is not read.
    let asked = build(CdlodConfig::with_grid_size(64), Some(240));
    assert_eq!(asked.config().grid_size, SHARED_LOWEST_GRID_SIZE);
    // And the default constructor still takes a larger grid as a minimum.
    let dense = build(CdlodConfig::with_grid_size(64), None);
    assert_eq!(dense.config().grid_size, 64);
}
