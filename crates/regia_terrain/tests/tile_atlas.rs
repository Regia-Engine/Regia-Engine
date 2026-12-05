// SPDX-License-Identifier: MPL-2.0
//! A map's own per-tile surface on the terrain pass (ADR-11442), on lavapipe, no golden:
//!
//! - the tile's albedo replaces the layer stack's colour, and the orientation code moves the image
//!   the way `tile_atlas::orient` (the CPU mirror) says: a mirror swaps the two halves of a split,
//!   a quarter turn moves the split to the other axis;
//! - nothing bleeds between tiles: the atlas's middle rectangle (green) is never used by the map,
//!   so no green may appear on the ground, near a tile border at the finest level or far away
//!   where the tiles are a few pixels and the far blend mixes neighbouring tiles;
//! - the tile normal map turns with the orientation: a uniform tilt along the image's +u faces
//!   a sun from +X with code 0, faces away from it mirrored (code 4), and is side-on after a
//!   quarter turn (code 1), so the lit grey orders identity > flat > turned > mirrored;
//! - `set_tile_atlas` refuses an atlas that does not cover the tile grid with a stable code, keeps
//!   the previous state, reports what it installed, and removes it with `None`.

use std::sync::OnceLock;

use regia_terrain::gpu::{TerrainCamera, TerrainFrame, TerrainGpu, TimeOfDay, render_offscreen_opts};
use regia_terrain::{
    CdlodConfig, MinMaxPyramid, Rgba8Image, TerrainError, TerrainLayers, TerrainMap, TileAtlas, TileRect,
    select_nodes,
};

const W: u32 = 96;
const H: u32 = 96;
const BLACK: [f64; 4] = [0.0, 0.0, 0.0, 1.0];

fn device() -> &'static regia_render::RenderDevice {
    static DEVICE: OnceLock<regia_render::RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match regia_render::RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

/// A flat map of `n` × `n` samples over `n - 1` metres (1 m spacing).
fn flat(n: u32) -> TerrainMap {
    TerrainMap::from_heights(n, n, vec![0.0; (n * n) as usize], (n - 1) as f32, 8.0, -4.0).expect("flat map")
}

/// An atlas image of `colors.len()` square `side`-texel rectangles side by side.
fn strip(side: u32, colors: &[[u8; 4]]) -> Rgba8Image {
    let width = side * colors.len() as u32;
    let mut data = Vec::with_capacity((width * side * 4) as usize);
    for _ in 0..side {
        for x in 0..width {
            data.extend_from_slice(&colors[(x / side) as usize]);
        }
    }
    Rgba8Image {
        width,
        height: side,
        data,
    }
}

fn rect(i: u32, of: u32) -> [f32; 4] {
    [i as f32 / of as f32, 0.0, 1.0 / of as f32, 1.0]
}

/// The quadtree depth whose root covers the map with the 16-quad grid: `16 · 2^root = width − 1`.
fn root_level(map: &TerrainMap) -> u32 {
    ((map.width() - 1) / 16).max(1).ilog2()
}

fn render(gpu: &mut TerrainGpu, map: &TerrainMap, eye: [f32; 3], target: [f32; 3]) -> Vec<u8> {
    render_lit(gpu, map, eye, target, None)
}

/// [`render`] with the sun toward `sun` (a unit vector) instead of the default time of day's.
fn render_lit(
    gpu: &mut TerrainGpu,
    map: &TerrainMap,
    eye: [f32; 3],
    target: [f32; 3],
    sun: Option<[f32; 3]>,
) -> Vec<u8> {
    let camera = TerrainCamera {
        position: eye,
        target,
        fov_y_radians: 1.0,
        aspect: W as f32 / H as f32,
        near: 0.1,
        far: 2000.0,
    };
    let mut frame = TerrainFrame::from_camera(&camera, &TimeOfDay::default(), 0.1, 1.7);
    if let Some(sun) = sun {
        frame.sun_dir = sun;
    }
    let config = CdlodConfig::with_grid_size(16);
    let root = root_level(map);
    let pyramid = MinMaxPyramid::build(map, root).expect("pyramid");
    let selection = select_nodes(map, &pyramid, &config, root, [eye[0], eye[2]], None);
    render_offscreen_opts(gpu, device(), &frame, &selection, W, H, BLACK, false).expect("render")
}

fn gpu_for(map: &TerrainMap) -> TerrainGpu {
    TerrainGpu::new(
        device(),
        map,
        &TerrainLayers::default(),
        &CdlodConfig::with_grid_size(16),
        root_level(map),
        None,
        None,
    )
    .expect("terrain gpu")
}

/// Whether `channel` clearly dominates the pixel (by 40 levels over each other channel; the
/// display transform desaturates a lit primary, so not more).
fn dominated(p: &[u8], channel: usize) -> bool {
    let c = i32::from(p[channel]);
    c > 50 && (0..3).filter(|&k| k != channel).all(|k| c > i32::from(p[k]) + 40)
}

/// Pixels of `pixels` in the rectangle `[x0, x1) × [y0, y1)` dominated by `channel`.
fn count(pixels: &[u8], channel: usize, x0: u32, x1: u32, y0: u32, y1: u32) -> usize {
    let mut n = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let i = ((y * W + x) * 4) as usize;
            if dominated(&pixels[i..i + 4], channel) {
                n += 1;
            }
        }
    }
    n
}

const RED: [u8; 4] = [230, 20, 20, 255];
const GREEN: [u8; 4] = [20, 230, 20, 255];
const BLUE: [u8; 4] = [20, 20, 230, 255];

#[test]
fn the_orientation_code_turns_and_mirrors_the_tile_image() {
    // One 32 m tile; its image is red on the left half, green on the right.
    let map = flat(33);
    let mut gpu = gpu_for(&map);
    let atlas = |orientation: u8| TileAtlas {
        albedo: strip(8, &[RED, GREEN]),
        normal: None,
        params: None,
        samples_per_tile: 32,
        tiles: vec![TileRect {
            rect: [0.0, 0.0, 1.0, 1.0],
            orientation,
        }],
        max_texels: 0,
    };
    // Straight down over the centre: the tile fills the view.
    let shot = |gpu: &mut TerrainGpu, code: u8| {
        gpu.set_tile_atlas(Some(&atlas(code))).expect("atlas installs");
        render(gpu, &map, [0.0, 20.0, 0.0], [0.0, 0.0, 0.0])
    };
    // Red pixels in the left minus the right half, and in the top minus the bottom half. Which
    // screen axis world X lands on depends on the straight-down camera's fallback up vector, so
    // the checks only compare the three codes with each other.
    let splits = |p: &[u8]| {
        let lr = count(p, 0, 0, W / 2, 0, H) as i64 - count(p, 0, W / 2, W, 0, H) as i64;
        let tb = count(p, 0, 0, W, 0, H / 2) as i64 - count(p, 0, 0, W, H / 2, H) as i64;
        [lr, tb]
    };
    let quarter = i64::from(W * H / 4);
    let identity = shot(&mut gpu, 0);
    let [lr, tb] = splits(&identity);
    // The axis of the identity's split (0: left/right on screen, 1: top/bottom).
    let axis = usize::from(tb.abs() > lr.abs());
    let id = [lr, tb];
    assert!(id[axis].abs() > quarter, "a clean split: {id:?}");
    assert!(id[1 - axis].abs() < quarter / 4, "along one axis only: {id:?}");
    assert!(
        count(&identity, 1, 0, W, 0, H) as i64 > quarter,
        "the green half shows"
    );

    let mirrored = splits(&shot(&mut gpu, 4));
    assert!(
        mirrored[axis].abs() > quarter,
        "the mirror keeps the split axis: {mirrored:?}"
    );
    assert_eq!(
        mirrored[axis].signum(),
        -id[axis].signum(),
        "the mirror swaps the halves: {id:?} -> {mirrored:?}"
    );

    let turned = splits(&shot(&mut gpu, 1));
    assert!(
        turned[1 - axis].abs() > quarter,
        "a quarter turn moves the split to the other axis: {turned:?}"
    );
    assert!(turned[axis].abs() < quarter / 4, "and off the first: {turned:?}");

    // Without the atlas the layer stack's colour (the default grass) is back: no red.
    gpu.set_tile_atlas(None).expect("removed");
    let plain = render(&mut gpu, &map, [0.0, 20.0, 0.0], [0.0, 0.0, 0.0]);
    assert_eq!(count(&plain, 0, 0, W, 0, H), 0, "no tile colour once removed");
    assert!(gpu.tile_atlas().is_none());
}

#[test]
fn no_tile_bleeds_into_another_near_a_border_or_far_away() {
    // 4 x 4 tiles of 16 m, a red/blue checkerboard from an atlas red | green | blue: green is the
    // atlas neighbour of both and is never used by the map.
    let map = flat(65);
    let mut gpu = gpu_for(&map);
    let tiles = (0..16)
        .map(|k| TileRect {
            rect: if (k % 4 + k / 4) % 2 == 0 {
                rect(0, 3)
            } else {
                rect(2, 3)
            },
            orientation: (k % 8) as u8,
        })
        .collect();
    let atlas = TileAtlas {
        albedo: strip(32, &[RED, GREEN, BLUE]),
        normal: None,
        params: None,
        samples_per_tile: 16,
        tiles,
        max_texels: 0,
    };
    gpu.set_tile_atlas(Some(&atlas)).expect("atlas installs");
    let stats = gpu.tile_atlas().expect("installed");
    assert_eq!((stats.cols, stats.rows, stats.slots, stats.side), (4, 4, 2, 32));

    // Near: eye 3 m up, looking at the border x = 0 between two tiles (finest level).
    let near = render(&mut gpu, &map, [0.5, 3.0, 5.0], [0.0, 0.0, 0.0]);
    // Far: the whole map from 250 m, a tile a few pixels wide (the far blend's levels).
    let far = render(&mut gpu, &map, [0.0, 180.0, 180.0], [0.0, 0.0, 0.0]);
    for (name, shot) in [("near", &near), ("far", &far)] {
        let red = count(shot, 0, 0, W, 0, H);
        let blue = count(shot, 2, 0, W, 0, H);
        let green = count(shot, 1, 0, W, 0, H);
        assert!(
            red > 20 && blue > 20,
            "{name}: both tiles show (red {red}, blue {blue})"
        );
        assert_eq!(
            green, 0,
            "{name}: the atlas neighbour bled into a tile ({green} green pixels)"
        );
    }
}

#[test]
fn a_bad_atlas_is_refused_and_keeps_the_previous_one() {
    let map = flat(65);
    let mut gpu = gpu_for(&map);
    let good = TileAtlas {
        albedo: strip(8, &[RED, BLUE]),
        normal: Some(strip(8, &[[128, 128, 255, 255], [128, 128, 255, 255]])),
        params: Some(strip(8, &[[255, 128, 0, 255], [200, 255, 0, 255]])),
        samples_per_tile: 32,
        tiles: vec![
            TileRect {
                rect: rect(0, 2),
                orientation: 0,
            };
            4
        ],
        max_texels: 0,
    };
    gpu.set_tile_atlas(Some(&good)).expect("a 2 x 2 grid installs");
    let before = gpu.tile_atlas().expect("installed");
    assert_eq!((before.cols, before.rows, before.slots), (2, 2, 1));
    assert!(before.normal && before.params);
    assert_eq!(
        before.layers,
        1 + 3,
        "one index layer, then albedo, normal and parameters"
    );
    let mut wrong = good.clone();
    wrong.tiles.pop();
    match gpu.set_tile_atlas(Some(&wrong)) {
        Err(TerrainError::TileAtlas(e)) => assert_eq!(e.code(), "tile_atlas_tile_count"),
        other => panic!("expected tile_atlas_tile_count, got {other:?}"),
    }
    assert_eq!(
        gpu.tile_atlas(),
        Some(before),
        "the refused atlas left the previous one in place"
    );
    gpu.set_tile_atlas(None).expect("removed");
    assert!(gpu.tile_atlas().is_none());
}

#[test]
fn the_tile_normal_map_turns_with_the_orientation() {
    let map = flat(33);
    let mut gpu = gpu_for(&map);
    const GREY: [u8; 4] = [150, 150, 150, 255];
    // Every texel tilted ~37 degrees toward the image's +u; the flat map for reference.
    const TILT: [u8; 4] = [204, 128, 230, 255];
    const FLAT: [u8; 4] = [128, 128, 255, 255];
    let sun = [0.8, 0.6, 0.0];
    let mut shot = |normal: [u8; 4], orientation: u8| {
        let atlas = TileAtlas {
            albedo: strip(8, &[GREY]),
            normal: Some(strip(8, &[normal])),
            params: None,
            samples_per_tile: 32,
            tiles: vec![TileRect {
                rect: [0.0, 0.0, 1.0, 1.0],
                orientation,
            }],
            max_texels: 0,
        };
        gpu.set_tile_atlas(Some(&atlas)).expect("atlas installs");
        let p = render_lit(&mut gpu, &map, [0.0, 20.0, 0.0], [0.0, 0.0, 0.0], Some(sun));
        let i = (((H / 2) * W + W / 2) * 4) as usize;
        u32::from(p[i]) + u32::from(p[i + 1]) + u32::from(p[i + 2])
    };
    let flat = shot(FLAT, 0);
    let toward = shot(TILT, 0);
    let side_on = shot(TILT, 1);
    let away = shot(TILT, 4);
    assert!(
        toward > flat + 6 && flat > side_on + 3 && side_on > away + 3,
        "lit grey orders toward {toward} > flat {flat} > side-on {side_on} > away {away}"
    );
}
