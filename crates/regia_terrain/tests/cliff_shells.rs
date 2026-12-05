// SPDX-License-Identifier: MPL-2.0
//! ADR-8597: cliff shells are render-only mesh layers whose cover mask hides the drawn
//! heightfield under them. The cover is lattice cover cells, not a hole shape: it adds nothing to the
//! 64-shape hole budget, nothing to picks or colliders, and a map may hold many shells. CPU checks
//! plus one lavapipe frame; no goldens, no timing.

// Test fixtures panic on a broken fixture.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::OnceLock;

use regia_terrain::gpu::{TerrainCamera, TerrainFrame, TerrainGpu, TimeOfDay, render_offscreen};
use regia_terrain::{
    CdlodConfig, HoleEllipse, HoleRaster, HoleShape, HolesError, HolesMask, LATTICE_CUT_LOWER,
    LATTICE_CUT_UPPER, LATTICE_WINDOW_CELLS, LATTICE_WINDOW_MODE, MAX_COVER_WINDOWS, MAX_HOLE_WINDOWS,
    MinMaxPyramid, ShellCover, ShellLayer, ShellSettings, TerrainLayers, TerrainMap, TerrainMeshLayers,
    select_nodes,
};

/// Flat ground 10 m up, `n`² samples at 1 m pitch, centred on the origin.
fn map(n: u32) -> TerrainMap {
    TerrainMap::from_heights(n, n, vec![10.0; (n * n) as usize], (n - 1) as f32, 32.0, 0.0).expect("flat map")
}

/// A shell cover over the node box `[x0, x0 + w) x [z0, z0 + h)` metres at `cell_m`, weight 255
/// where `inside(x, z)` holds at the node.
fn cover(
    origin: [f32; 2],
    size: [u32; 2],
    cell_m: f32,
    hide: f32,
    inside: impl Fn(f32, f32) -> bool,
) -> ShellCover {
    let mut weights = Vec::with_capacity((size[0] * size[1]) as usize);
    for r in 0..size[1] {
        for c in 0..size[0] {
            let (x, z) = (origin[0] + c as f32 * cell_m, origin[1] + r as f32 * cell_m);
            weights.push(if inside(x, z) { 255 } else { 0 });
        }
    }
    ShellCover::new(size, cell_m, origin, weights, hide).expect("cover")
}

/// A wall band 8 m wide (x in [-4, 4]) over z in [-20, 20], on a 4 m node grid.
fn band_shell(id: &str, at: [f32; 2]) -> ShellLayer {
    let c = cover([at[0] - 16.0, at[1] - 24.0], [9, 13], 4.0, 0.6, |x, z| {
        (x - at[0]).abs() <= 4.0 && (z - at[1]).abs() <= 20.0
    });
    ShellLayer::new(id, c).expect("shell")
}

#[test]
fn cliff_shell_hides_ground_without_a_hole_shape() {
    let map = map(257);
    let mut layers = TerrainMeshLayers::new();
    layers.push_shell(band_shell("cliff_a", [0.0, 0.0]));
    // The hole budget is already full: 64 ellipses away from the shell.
    let ellipses: Vec<HoleEllipse> = (0..MAX_HOLE_WINDOWS)
        .map(|k| HoleEllipse {
            center: [-100.0 + (k % 8) as f32 * 4.0, 60.0 + (k / 8) as f32 * 4.0],
            radius: [1.0, 1.0],
            rotation_radians: 0.0,
        })
        .collect();
    let mask = HolesMask::new(ellipses).expect("a full budget");
    let shapes_before = mask.shape_count();

    let cut = layers
        .lattice_hole_cut(&map)
        .expect("a shell cover makes a lattice cut");
    assert!(cut.holes.is_empty(), "a shell fills no hole");
    assert!(cut.has_cover());
    // The shell adds 0 shapes: the mask is unchanged and still valid, and the GPU words hold the 64
    // coverage windows plus the cover windows.
    assert_eq!(mask.shape_count(), shapes_before);
    mask.validate().expect("the full budget is still valid");
    let words = mask
        .gpu_words_with_lattice(Some(&cut))
        .expect("the cover is outside the budget");
    assert_eq!(words[0] as usize, MAX_HOLE_WINDOWS + cut.cover.len());
    let first_cover = 4 + MAX_HOLE_WINDOWS * 8;
    assert_eq!(
        words[first_cover + 6],
        LATTICE_WINDOW_MODE,
        "cover windows are lattice windows"
    );

    // Hidden under the shell, drawn beside it (the CPU mirror of the draw).
    assert!(layers.shell_hides(&map, 0.3, 0.4));
    assert!(layers.shell_hides(&map, -3.2, 17.6));
    assert!(!layers.shell_hides(&map, 9.5, 0.4), "beside the wall");
    assert!(!layers.shell_hides(&map, 0.3, 30.4), "past its end");
    assert!(cut.cuts(0.3, 0.4) && cut.covers(0.3, 0.4));
    // Picks and colliders keep the ground under a shell: the mask does not contain the point, drawn
    // or not.
    assert!(!mask.contains_drawn(0.3, 0.4, Some(&cut)));
    assert!(!mask.contains(0.3, 0.4));
    // Settings turn the cover off.
    let off = ShellSettings {
        hide_ground: false,
        ..ShellSettings::default()
    };
    assert!(layers.lattice_hole_cut_with(&map, &off).is_none());
}

#[test]
fn seventy_shells_cook_without_a_dropped_shape() {
    let map = map(1025);
    let mut layers = TerrainMeshLayers::new();
    for k in 0..70u32 {
        let at = [-450.0 + (k % 10) as f32 * 95.0, -400.0 + (k / 10) as f32 * 120.0];
        layers.push_shell(band_shell(&format!("shell_{k:02}"), at));
    }
    assert_eq!(layers.shells().len(), 70);
    let cut = layers.lattice_hole_cut(&map).expect("cover");
    assert!(cut.cover.len() <= MAX_COVER_WINDOWS);
    // Every shell hides its own wall.
    for k in 0..70u32 {
        let at = [-450.0 + (k % 10) as f32 * 95.0, -400.0 + (k / 10) as f32 * 120.0];
        assert!(cut.covers(at[0] + 0.3, at[1] + 0.4), "shell {k} hides its ground");
    }
    let mask = HolesMask::default();
    let words = mask
        .gpu_words_with_lattice(Some(&cut))
        .expect("no hole-budget error");
    assert_eq!(words[0] as usize, cut.cover.len());
    // What a shell per coverage-raster hole shape did: 70 shapes are a hole-budget error.
    let rasters: Vec<HoleShape> = (0..70)
        .map(|k| {
            HoleShape::Raster(HoleRaster {
                center: [k as f32 * 10.0 - 350.0, 0.0],
                half_extents: [4.0, 20.0],
                rotation_radians: 0.0,
                width: 8,
                height: 8,
                coverage: vec![255; 64],
            })
        })
        .collect();
    assert!(matches!(
        HolesMask::from_shapes(rasters),
        Err(HolesError::TooManyShapes(70))
    ));
}

#[test]
fn cover_mask_matches_the_shell_footprint() {
    // A 129² lattice (1 m), and a diagonal wall footprint on a cover placed off the lattice origin,
    // not square and on a finer pitch (0.5 m), so rows, columns and the placement all matter.
    let map = map(129);
    let footprint = |x: f32, z: f32| (x - 0.5 * z - 3.0).abs() < 6.0 && (-30.0..=34.0).contains(&z);
    let origin = [-29.75, -37.25];
    let size = [121u32, 161u32];
    let cell_m = 0.5;
    let shell = ShellLayer::new("wall", cover(origin, size, cell_m, 0.5, footprint)).expect("shell");
    let weights = shell.cover.weights.clone();
    let mut layers = TerrainMeshLayers::new();
    layers.push_shell(shell);
    let cut = layers.lattice_hole_cut(&map).expect("cover");

    // The oracle: the bilinear weight at each lattice triangle's centroid, computed in f64 from the
    // node indices (row 0 at the minimum Z), over the hide threshold.
    let lat0 = map.sample_to_world(0, 0);
    let weight = |x: f64, z: f64| -> f64 {
        let fx = (x - f64::from(origin[0])) / f64::from(cell_m);
        let fz = (z - f64::from(origin[1])) / f64::from(cell_m);
        if fx < 0.0 || fz < 0.0 || fx > f64::from(size[0] - 1) || fz > f64::from(size[1] - 1) {
            return 0.0;
        }
        let (c0, r0) = (fx.floor() as u32, fz.floor() as u32);
        let (c1, r1) = ((c0 + 1).min(size[0] - 1), (r0 + 1).min(size[1] - 1));
        let (tx, tz) = (fx - f64::from(c0), fz - f64::from(r0));
        let g = |c: u32, r: u32| f64::from(weights[(r * size[0] + c) as usize]) / 255.0;
        let a = g(c0, r0) * (1.0 - tx) + g(c1, r0) * tx;
        let b = g(c0, r1) * (1.0 - tx) + g(c1, r1) * tx;
        a * (1.0 - tz) + b * tz
    };
    let (mut hidden, mut inside_cells, mut outside_cells) = (0u32, 0u32, 0u32);
    for j in 0..128u32 {
        for i in 0..128u32 {
            let byte = cut.cell_byte(i, j);
            for (t, bit) in [(0u8, LATTICE_CUT_LOWER), (1u8, LATTICE_CUT_UPPER)] {
                let f = if t == 0 { 1.0 / 3.0 } else { 2.0 / 3.0 };
                let (x, z) = (
                    f64::from(lat0[0]) + f64::from(i) + f,
                    f64::from(lat0[1]) + f64::from(j) + f,
                );
                let want = weight(x, z) > 0.5;
                // Exact ties are decided by f32 in the engine; the fixture has none within 1e-4.
                let w = weight(x, z);
                assert!((w - 0.5).abs() > 1e-4 || !want, "tie at cell ({i}, {j}) t {t}");
                assert_eq!(
                    byte & bit != 0,
                    want,
                    "cell ({i}, {j}) triangle {t}: weight {w:.4}"
                );
                hidden += u32::from(want);
            }
            // The footprint itself: a cell whose four corners and centre are inside it is hidden; one
            // with none inside is drawn.
            let corners = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0), (0.5, 0.5)];
            let ins = corners
                .iter()
                .filter(|(a, b)| footprint(lat0[0] + i as f32 + a, lat0[1] + j as f32 + b))
                .count();
            if ins == corners.len() {
                inside_cells += 1;
                assert_eq!(byte & 3, 3, "cell ({i}, {j}) inside the footprint is hidden");
            } else if ins == 0 {
                outside_cells += 1;
                assert_eq!(byte & 3, 0, "cell ({i}, {j}) outside the footprint is drawn");
            }
        }
    }
    println!("{hidden} hidden triangles, {inside_cells} cells inside, {outside_cells} outside");
    assert!(inside_cells > 500 && outside_cells > 5000 && hidden > 1000);
    // The windows sit on multiples of the window side.
    for w in &cut.cover {
        assert_eq!(w.cell0[0] % LATTICE_WINDOW_CELLS, 0);
        assert_eq!(w.cell0[1] % LATTICE_WINDOW_CELLS, 0);
    }
}

#[test]
fn removing_the_last_shell_drops_the_cut() {
    let map = map(65);
    let mut layers = TerrainMeshLayers::new();
    let g0 = layers.generation();
    layers.push_shell(band_shell("a", [0.0, 0.0]));
    layers.push_shell(band_shell("b", [12.0, 0.0]));
    assert!(layers.generation() > g0);
    assert_eq!(
        layers.shells().iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert!(layers.remove_shell("a"));
    assert!(!layers.remove_shell("a"));
    assert!(layers.lattice_hole_cut(&map).is_some());
    assert!(layers.remove_shell("b"));
    assert!(layers.lattice_hole_cut(&map).is_none());
}

#[test]
fn the_cook_budget_matches_the_draw_budget() {
    assert_eq!(
        regia_world_geom::cook::MAX_SHELL_COVER_WINDOWS as usize,
        MAX_COVER_WINDOWS
    );
    assert_eq!(
        regia_world_geom::cook::SHELL_COVER_WINDOW_CELLS,
        LATTICE_WINDOW_CELLS
    );
}

// ---- One lavapipe frame: the cover hides the ground in the draw ----

const W: u32 = 160;
const H: u32 = 120;
const CLEAR: [f64; 4] = [0.02, 0.02, 0.05, 1.0];
const ROOT: u32 = 4;

fn device() -> &'static regia_render::RenderDevice {
    static DEVICE: OnceLock<regia_render::RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match regia_render::RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

fn render(layers: Option<&TerrainMeshLayers>) -> Vec<u8> {
    let map = map(257);
    let config = CdlodConfig::with_grid_size(16);
    let mut gpu = TerrainGpu::new(
        device(),
        &map,
        &TerrainLayers::default(),
        &config,
        ROOT,
        None,
        None,
    )
    .expect("terrain gpu");
    gpu.set_hole_lattice(layers.and_then(|l| l.lattice_hole_cut(&map)));
    let pyramid = MinMaxPyramid::build(&map, ROOT).expect("pyramid");
    let selection = select_nodes(&map, &pyramid, &config, ROOT, [0.0, 0.0], None);
    let camera = TerrainCamera {
        position: [0.0, 60.0, 22.0],
        target: [0.0, 10.0, 0.0],
        fov_y_radians: 0.5,
        aspect: W as f32 / H as f32,
        near: 0.5,
        far: 2000.0,
    };
    let frame = TerrainFrame::from_camera(&camera, &TimeOfDay::default(), 0.1, 1.7);
    render_offscreen(&mut gpu, device(), &frame, &selection, W, H, CLEAR).expect("first frame");
    render_offscreen(&mut gpu, device(), &frame, &selection, W, H, CLEAR).expect("second frame")
}

fn box_difference(a: &[u8], b: &[u8], cx: u32, cy: u32, r: u32) -> f64 {
    let (mut sum, mut n) = (0.0, 0u32);
    for y in cy - r..cy + r {
        for x in cx - r..cx + r {
            let i = ((y * W + x) * 4) as usize;
            for c in 0..3 {
                sum += f64::from((i32::from(a[i + c]) - i32::from(b[i + c])).unsigned_abs());
            }
            n += 3;
        }
    }
    sum / f64::from(n)
}

/// Writes `rgba` as a binary PPM under `REGIA_PLATE_DIR` when it is set (a plate for review).
fn write_plate(name: &str, rgba: &[u8]) {
    let Some(dir) = std::env::var_os("REGIA_PLATE_DIR") else {
        return;
    };
    let mut ppm = format!("P6\n{W} {H}\n255\n").into_bytes();
    for px in rgba.as_chunks::<4>().0 {
        ppm.extend_from_slice(&px[..3]);
    }
    let path = std::path::Path::new(&dir).join(name);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &ppm).expect("write plate");
    std::fs::rename(&tmp, &path).expect("rename plate");
}

/// ADR-10408 leaves the cover out of GI (its decision 4 is open). A cover with no
/// lattice mouth still installs an empty mask, and the probe buffer then falls back to the draw
/// words, which carry the cover. The probes must not read that buffer. The separate buffer is the
/// coverage-only words (`HolesMask::gpu_words` of that empty mask, window count 0). A second copy
/// of the draw words is still a GI hole.
#[test]
fn a_shell_cover_is_not_a_gi_hole() {
    let map = map(257);
    let mut layers = TerrainMeshLayers::new();
    layers.push_shell(band_shell("cliff_a", [0.0, 0.0]));
    let config = CdlodConfig::with_grid_size(16);
    let mut gpu = TerrainGpu::new(
        device(),
        &map,
        &TerrainLayers::default(),
        &config,
        ROOT,
        None,
        None,
    )
    .expect("terrain gpu");
    gpu.set_hole_lattice(layers.lattice_hole_cut(&map));
    assert!(
        gpu.holes().is_some_and(|mask| mask.is_empty()),
        "a cover with no hole keeps an empty mask"
    );
    assert!(
        !std::ptr::eq(gpu.gi_holes_buffer(), gpu.holes_buffer()),
        "irradiance probes read the draw buffer, so the shell cover is a GI hole"
    );
}

#[test]
fn a_shell_cover_hides_the_ground_in_the_draw() {
    let ground = render(None);
    let mut layers = TerrainMeshLayers::new();
    layers.push_shell(band_shell("cliff_a", [0.0, 0.0]));
    let covered = render(Some(&layers));
    write_plate("cliff_shell_ground.ppm", &ground);
    write_plate("cliff_shell_covered.ppm", &covered);
    // The view centre looks at the wall band (x in [-4, 4]); the left and right edges look past it.
    let centre = box_difference(&covered, &ground, W / 2, H / 2, 4);
    let left = box_difference(&covered, &ground, 12, H / 2, 6);
    let right = box_difference(&covered, &ground, W - 12, H / 2, 6);
    println!("covered vs ground: centre {centre:.2}, left {left:.2}, right {right:.2}");
    assert!(
        centre > 10.0,
        "the ground under the shell is hidden ({centre:.2})"
    );
    assert!(
        left < 2.0 && right < 2.0,
        "the ground beside it draws ({left:.2}, {right:.2})"
    );
}
