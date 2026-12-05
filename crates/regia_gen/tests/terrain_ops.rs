// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests of `regia_gen::terrain_ops` (DO27 absorb row C-19, ADR-8515): the brief's
//! named cases plus DO27's own tool tests rewritten in Rust with their assertions kept
//! (`tools/terrain/test_terrain_features.py` channel, groove, fjord, slope, curvature and path
//! cases; `tools/terrain/test_open_pit.py`; the max-slope cases of
//! `tools/terrain/test_terrain_erosion.py`; requirements read at `regia-absorb-4` = c9513623f).

use regia_gen::terrain_ops::{
    ChannelParams, FjordParams, GrooveParams, GrooveSet, OpGrid, PathParams, PitParams, PitResult,
    SeedStream, TerrainOpError, VisualClampParams, carve_channel, carve_fjord, carve_open_pit,
    clamp_visual_to_sim, curvature_map, ellipse_outline, find_path, groove_field, max_slope_degrees,
    passable_components, slope_map,
};
use regia_gen::{Erosion, Heightfield, HeightfieldLimits, HeightfieldRecipe, build_heightfield};

// ---- shared helpers ---------------------------------------------------------------------------

const CELL: f64 = 5.0;

fn grid(rows: u32, cols: u32, cell: f64) -> OpGrid {
    OpGrid::square(cols, rows, cell).expect("grid")
}

fn flat(rows: u32, cols: u32, value: f32) -> Vec<f32> {
    vec![value; (rows * cols) as usize]
}

/// Heights rising to +X: `x · slope` with `x = col · CELL`.
fn ramp(rows: u32, cols: u32, slope: f64) -> Vec<f32> {
    (0..rows * cols)
        .map(|i| (f64::from(i % cols) * CELL * slope) as f32)
        .collect()
}

fn at(h: &[f32], cols: u32, r: u32, c: u32) -> f32 {
    h[(r * cols + c) as usize]
}

/// Bilinear sample at fractional `(row, col)` (scipy `map_coordinates`, order 1).
fn bilerp(h: &[f32], rows: u32, cols: u32, rr: f64, cc: f64) -> f64 {
    let rr = rr.clamp(0.0, f64::from(rows - 1));
    let cc = cc.clamp(0.0, f64::from(cols - 1));
    let r0 = (rr.floor() as u32).min(rows - 2);
    let c0 = (cc.floor() as u32).min(cols - 2);
    let (fr, fc) = (rr - f64::from(r0), cc - f64::from(c0));
    let a = |r, c| f64::from(at(h, cols, r, c));
    let top = a(r0, c0) * (1.0 - fc) + a(r0, c0 + 1) * fc;
    let bot = a(r0 + 1, c0) * (1.0 - fc) + a(r0 + 1, c0 + 1) * fc;
    top * (1.0 - fr) + bot * fr
}

fn approx(a: f64, b: f64, tol: f64) -> bool {
    (a - b).abs() <= tol
}

fn tan_deg(d: f64) -> f64 {
    d.to_radians().tan()
}

// ---- channel ----------------------------------------------------------------------------------

fn line() -> Vec<[f64; 2]> {
    vec![[20.0, 160.0], [160.0, 160.0], [300.0, 160.0]]
}

#[test]
fn channel_floor_banks_and_untouched_far() {
    let g = grid(64, 64, CELL);
    let h = flat(64, 64, 20.0);
    let mut p = ChannelParams::new(line(), 30.0, 8.0);
    p.bank_slope_deg = 30.0;
    let out = carve_channel(&g, &h, &p).expect("carve");
    let row = 32; // z = 160
    assert!(approx(f64::from(at(&out, 64, row, 30)), 12.0, 1e-3));
    assert!(approx(f64::from(at(&out, 64, row + 2, 30)), 12.0, 1e-3));
    let z_cell = ((160.0 + 15.0 + 10.0) / CELL).round() as u32; // 10 m out on the bank
    let want = 12.0 + 10.0 * tan_deg(30.0);
    assert!(approx(f64::from(at(&out, 64, z_cell, 30)), want, 0.5));
    assert!(approx(f64::from(at(&out, 64, 5, 30)), 20.0, 1e-6));
    assert!(out.iter().all(|v| *v <= 20.0 + 1e-4));
}

#[test]
fn channel_floor_never_rises_downstream() {
    let g = grid(64, 64, CELL);
    let h = ramp(64, 64, 0.1); // ground rises to +X; flow also runs to +X
    let out = carve_channel(&g, &h, &ChannelParams::new(line(), 20.0, 5.0)).expect("carve");
    let floor: Vec<f32> = (4..60).map(|c| at(&out, 64, 32, c)).collect();
    let rise = floor.windows(2).map(|w| w[1] - w[0]).fold(f32::MIN, f32::max);
    assert!(rise <= 1e-4, "the floor rises {rise} m downstream");
    let mut free = ChannelParams::new(line(), 20.0, 5.0);
    free.downhill_only = false;
    let up = carve_channel(&g, &h, &free).expect("carve");
    let rise_up = (4..59)
        .map(|c| at(&up, 64, 32, c + 1) - at(&up, 64, 32, c))
        .fold(f32::MIN, f32::max);
    assert!(
        rise_up > 0.1,
        "without downhill_only the floor follows the ground"
    );
}

#[test]
fn channel_islands_left_standing() {
    let g = grid(64, 64, CELL);
    let h = flat(64, 64, 20.0);
    let plain = carve_channel(&g, &h, &ChannelParams::new(line(), 40.0, 6.0)).expect("plain");
    let mut p = ChannelParams::new(line(), 40.0, 6.0);
    p.islands = 1;
    p.seed = 3;
    p.island_length_m = Some(100.0);
    p.island_width_m = Some(20.0);
    let isl = carve_channel(&g, &h, &p).expect("islands");
    let raised: Vec<bool> = isl.iter().zip(&plain).map(|(a, b)| *a > *b + 1.0).collect();
    assert!(raised.iter().filter(|r| **r).count() > 20);
    assert!(isl.iter().all(|v| *v <= 20.0 + 1e-4));
    let top = isl
        .iter()
        .zip(&raised)
        .filter(|(_, r)| **r)
        .map(|(v, _)| *v)
        .fold(f32::MIN, f32::max);
    assert!(
        approx(f64::from(top), 20.0, 1e-3),
        "standing island cells return to ground level"
    );
    let rows: Vec<u32> = (0..64)
        .filter(|r| (0..64).any(|c| raised[(r * 64 + c) as usize]))
        .collect();
    assert!(rows[0] >= 28 && rows[rows.len() - 1] <= 36, "{rows:?}");
    // Teardrop: the blunt nose is wider than the tail.
    let cols: Vec<u32> = (0..64)
        .filter(|c| (0..64).any(|r| raised[(r * 64 + c) as usize]))
        .collect();
    let widths: Vec<usize> = cols
        .iter()
        .map(|c| (0..64).filter(|r| raised[(r * 64 + c) as usize]).count())
        .collect();
    let nose = widths[..widths.len() / 2].iter().copied().max().unwrap_or(0);
    assert!(nose > widths[widths.len() - 1], "{widths:?}");
    assert_eq!(isl, carve_channel(&g, &h, &p).expect("again"));
}

// ---- grooves ----------------------------------------------------------------------------------

#[test]
fn grooves_spacing_depth_direction() {
    let g = grid(64, 64, CELL);
    let h = flat(64, 64, 0.0);
    let p = GrooveParams::new(GrooveSet::new(40.0, 3.0, 0.0, 0.4));
    let out = groove_field(&g, &h, &p).expect("grooves");
    let min = out.iter().copied().fold(f32::MAX, f32::min);
    assert!(approx(f64::from(min), -3.0, 0.05), "{min}");
    assert!(out.iter().all(|v| *v <= 1e-6));
    // Grooves run along +X: every column is identical.
    for r in 0..64 {
        for c in 0..64 {
            assert!(approx(
                f64::from(at(&out, 64, r, c)),
                f64::from(at(&out, 64, r, 0)),
                1e-6
            ));
        }
    }
    let col: Vec<f32> = (0..64).map(|r| at(&out, 64, r, 0)).collect();
    let mins: Vec<usize> = (1..63)
        .filter(|&i| col[i] < col[i - 1] && col[i] <= col[i + 1] && col[i] < -2.5)
        .collect();
    assert!(mins.len() >= 6, "{mins:?}");
    for w in mins.windows(2) {
        assert!(approx((w[1] - w[0]) as f64 * CELL, 40.0, CELL), "{mins:?}");
    }
    let rot = groove_field(&g, &h, &GrooveParams::new(GrooveSet::new(40.0, 3.0, 90.0, 0.3))).expect("rot");
    for r in 0..64 {
        for c in 0..64 {
            assert!(approx(
                f64::from(at(&rot, 64, r, c)),
                f64::from(at(&rot, 64, 0, c)),
                1e-6
            ));
        }
    }
}

#[test]
fn grooves_cross_set_adds_cuts() {
    let g = grid(64, 64, CELL);
    let h = flat(64, 64, 0.0);
    let one = groove_field(&g, &h, &GrooveParams::new(GrooveSet::new(40.0, 2.0, 0.0, 0.3))).expect("one");
    let mut p = GrooveParams::new(GrooveSet::new(40.0, 2.0, 0.0, 0.3));
    p.cross = Some(GrooveSet::new(60.0, 3.0, 90.0, 0.3));
    let two = groove_field(&g, &h, &p).expect("two");
    let share = |v: &[f32]| v.iter().filter(|x| **x < -0.5).count();
    assert!(share(&two) > share(&one));
    let min = two.iter().copied().fold(f32::MAX, f32::min);
    assert!(approx(f64::from(min), -3.0, 0.1), "{min}");
    assert!((0..64).any(|r| (0..64).any(|c| at(&two, 64, r, c) != at(&two, 64, r, 0))));
}

#[test]
fn grooves_wobble_and_variation_are_seeded() {
    let g = grid(48, 48, CELL);
    let h = flat(48, 48, 0.0);
    let mut p = GrooveParams::new(GrooveSet::new(30.0, 2.0, 30.0, 0.4));
    p.wobble_m = 6.0;
    p.depth_variation = 0.5;
    p.seed = 9;
    let a = groove_field(&g, &h, &p).expect("a");
    assert_eq!(a, groove_field(&g, &h, &p).expect("b"));
    p.seed = 10;
    assert_ne!(a, groove_field(&g, &h, &p).expect("c"));
    assert!(a.iter().all(|v| *v <= 1e-6 && *v >= -3.0 - 1e-4));
}

// ---- fjord ------------------------------------------------------------------------------------

#[test]
fn fjord_has_a_flat_floor_and_steep_walls() {
    let g = grid(64, 64, CELL);
    let h = flat(64, 64, 80.0);
    let mut p = FjordParams::new(line(), -10.0, 40.0);
    p.wall_slope_deg = 60.0;
    let out = carve_fjord(&g, &h, &p).expect("fjord");
    for r in 30..35 {
        for c in 10..50 {
            assert!(
                approx(f64::from(at(&out, 64, r, c)), -10.0, 1e-4),
                "floor at ({c}, {r})"
            );
        }
    }
    assert!(approx(f64::from(at(&out, 64, 5, 30)), 80.0, 1e-6));
    let slope = slope_map(&g, &out, true).expect("slope");
    let steepest = (0..64).map(|r| at(&slope, 64, r, 30)).fold(f32::MIN, f32::max);
    assert!(
        steepest > 50.0 && steepest < 75.0,
        "wall {steepest} degrees (60 nominal)"
    );
    // Lower ground is not raised.
    let low = flat(64, 64, -30.0);
    let carved = carve_fjord(&g, &low, &FjordParams::new(line(), -10.0, 40.0)).expect("low");
    assert!(carved.iter().all(|v| approx(f64::from(*v), -30.0, 1e-6)));
}

// ---- analysis ---------------------------------------------------------------------------------

#[test]
fn slope_map_known_values() {
    let g = grid(64, 64, CELL);
    let s = slope_map(&g, &ramp(64, 64, 1.0), true).expect("deg");
    assert!(s.iter().all(|v| approx(f64::from(*v), 45.0, 1e-3)));
    let r = slope_map(&g, &ramp(64, 64, 1.0), false).expect("rise");
    assert!(r.iter().all(|v| approx(f64::from(*v), 1.0, 1e-5)));
    assert!(
        slope_map(&g, &flat(64, 64, 3.0), true)
            .expect("flat")
            .iter()
            .all(|v| *v == 0.0)
    );
}

#[test]
fn curvature_sign_and_value() {
    let g = grid(33, 33, CELL);
    // A valley along Z: h = 0.01 x², h'' = +0.02.
    let bowl: Vec<f32> = (0..33 * 33)
        .map(|i| {
            let x = (f64::from(i % 33) - 16.0) * CELL;
            (0.01 * x * x) as f32
        })
        .collect();
    let k = curvature_map(&g, &bowl).expect("k");
    assert!(approx(f64::from(at(&k, 33, 10, 16)), -0.02, 0.02 * 1e-3));
    let hill: Vec<f32> = bowl.iter().map(|v| -v).collect();
    assert!(at(&curvature_map(&g, &hill).expect("hill"), 33, 10, 16) > 0.0);
    let flatk = curvature_map(&g, &ramp(33, 33, 0.3)).expect("ramp");
    for r in 0..33 {
        for c in 2..31 {
            assert!(approx(f64::from(at(&flatk, 33, r, c)), 0.0, 1e-6));
        }
    }
}

#[test]
fn max_slope_of_a_cone_a_ramp_and_a_plane() {
    // DO27's `_cone`: 48 x 64, peak 120 m, falling 8 m per cell.
    let (rows, cols) = (48u32, 64u32);
    let cone: Vec<f32> = (0..rows * cols)
        .map(|i| {
            let (r, c) = (f64::from(i / cols), f64::from(i % cols));
            let (dr, dc) = (r - f64::from(rows) / 2.0, c - f64::from(cols) / 2.0);
            (120.0 - 8.0 * (dr * dr + dc * dc).sqrt()).max(0.0) as f32
        })
        .collect();
    let g = grid(rows, cols, CELL);
    let before = max_slope_degrees(&g, &cone).expect("cone");
    assert!(before > 50.0, "{before}");
    assert!(approx(
        max_slope_degrees(&g, &ramp(rows, cols, 1.0)).expect("ramp"),
        45.0,
        1e-3
    ));
    assert_eq!(max_slope_degrees(&g, &flat(rows, cols, 7.0)).expect("flat"), 0.0);
    // Regia's thermal erosion at a 30 degree talus brings the cone under 36 degrees (DO27's
    // `test_thermal_reduces_steep_slopes` bound).
    let mut hf = Heightfield {
        width: cols,
        height: rows,
        spacing: CELL as f32,
        heights: cone.clone(),
    };
    let erosion = Erosion {
        iterations: 300,
        talus: tan_deg(30.0) as f32,
        rate: 0.25,
    };
    hf.thermal_erode(&erosion).expect("erode");
    let after = max_slope_degrees(&g, &hf.heights).expect("after");
    assert!(after < before && after < 36.0, "{before} -> {after}");
}

#[test]
fn passable_components_split_at_a_cliff() {
    let (rows, cols) = (40u32, 40u32);
    let g = grid(rows, cols, CELL);
    // A 20 m cliff between columns 19 and 20.
    let cliff: Vec<f32> = (0..rows * cols)
        .map(|i| if i % cols >= 20 { 20.0 } else { 0.0 })
        .collect();
    let comps = passable_components(&g, &cliff, 0.25).expect("components");
    assert_eq!(comps.count, 2);
    assert_eq!(comps.sizes, vec![20 * 40, 20 * 40]);
    assert!(comps.connected(0, 19));
    assert!(!comps.connected(0, 20));
    assert_eq!(comps.labels[0], 0, "components are numbered in row-major order");
    // A corridor rising at 0.2 from the low side to the plateau joins them.
    let mut cut = cliff.clone();
    for r in 18..22 {
        for c in 0..cols {
            cut[(r * cols + c) as usize] = (f64::from(c) * CELL * 0.2).min(20.0) as f32;
        }
    }
    let joined = passable_components(&g, &cut, 0.25).expect("joined");
    assert!(joined.connected(0, 39), "{}", joined.count);
    // A permissive limit sees one component.
    assert_eq!(passable_components(&g, &cliff, 20.0).expect("steep").count, 1);
    assert_eq!(
        passable_components(&g, &cliff, -1.0).expect_err("bad").code(),
        "op_bad_param"
    );
}

#[test]
fn path_on_flat_is_straight() {
    let g = grid(32, 32, CELL);
    let r = find_path(
        &g,
        &flat(32, 32, 0.0),
        [10.0, 10.0],
        [120.0, 10.0],
        &PathParams::default(),
    )
    .expect("path");
    assert!(r.connected);
    assert_eq!(r.path[0], [10.0, 10.0]);
    assert_eq!(r.path[r.path.len() - 1], [120.0, 10.0]);
    assert!(approx(r.length_m, 110.0, 1e-9));
}

#[test]
fn path_blocked_by_wall_and_found_through_gap() {
    let g = grid(40, 40, CELL);
    let mut h = flat(40, 40, 0.0);
    for r in 0..40 {
        for c in 20..22 {
            h[(r * 40 + c) as usize] = 100.0; // a steep ridge across the whole map
        }
    }
    let p = PathParams::new(30.0);
    let r = find_path(&g, &h, [20.0, 100.0], [180.0, 100.0], &p).expect("blocked");
    assert!(!r.connected && r.path.is_empty() && r.length_m.is_infinite() && !r.reason.is_empty());
    for r in 18..22 {
        for c in 20..22 {
            h[(r * 40 + c) as usize] = 0.0; // gap
        }
    }
    let r2 = find_path(&g, &h, [20.0, 100.0], [180.0, 100.0], &p).expect("gap");
    assert!(r2.connected);
    assert!(
        r2.path
            .iter()
            .any(|q| (q[0] - 100.0).abs() < 6.0 && q[1] > 85.0 && q[1] < 115.0)
    );
    let slope = slope_map(&g, &h, true).expect("slope");
    for q in &r2.path {
        let (c, r) = ((q[0] / CELL).round() as u32, (q[1] / CELL).round() as u32);
        assert!(at(&slope, 40, r, c) <= 30.0, "every path sample is passable");
    }
    let r3 = find_path(&g, &h, [20.0, 100.0], [180.0, 100.0], &PathParams::new(89.9)).expect("over");
    assert!(r3.connected);
}

#[test]
fn path_rejects_impassable_endpoints_and_blocked_mask() {
    let g = grid(20, 20, CELL);
    let mut h = flat(20, 20, 0.0);
    h[10 * 20 + 10] = 500.0;
    let p = PathParams::default();
    assert!(
        !find_path(&g, &h, [50.0, 50.0], [10.0, 10.0], &p)
            .expect("peak")
            .connected
    );
    let out = find_path(&g, &h, [-50.0, 0.0], [10.0, 10.0], &p).expect("outside");
    assert!(!out.connected && out.reason.contains("outside"));
    let mut blocked = PathParams::default();
    blocked.blocked = (0..400).map(|i| i % 20 == 10).collect();
    let r3 = find_path(&g, &flat(20, 20, 0.0), [10.0, 10.0], [90.0, 10.0], &blocked).expect("mask");
    assert!(!r3.connected);
    blocked.blocked = vec![false; 3];
    assert_eq!(
        find_path(&g, &h, [10.0, 10.0], [90.0, 10.0], &blocked)
            .expect_err("size")
            .code(),
        "op_bad_param"
    );
}

// ---- open pit ---------------------------------------------------------------------------------

const PIT_CELL: f64 = 2.5;
const N: u32 = 240; // 600 m square
const BASE: f32 = 100.0;

fn pit_params() -> PitParams {
    let mut p = PitParams::new(ellipse_outline(300.0, 300.0, 200.0, 200.0, 0.0, 120).expect("outline"));
    p.bench_height_m = 10.0;
    p.bench_width_m = 20.0;
    p.face_angle_deg = 60.0;
    p.benches = 3;
    p.ramp_width_m = 12.0;
    p.ramp_grade_pct = 10.0;
    p.ramps = 1;
    p.seed = 7;
    p
}

fn pit_grid() -> OpGrid {
    grid(N, N, PIT_CELL)
}

fn carve(p: &PitParams) -> PitResult {
    carve_open_pit(&pit_grid(), &flat(N, N, BASE), p).expect("pit")
}

/// The outline's signed distance (positive inside), written independently of the crate's.
fn sdf(outline: &[[f64; 2]], x: f64, z: f64) -> f64 {
    let n = outline.len();
    let (mut best, mut inside) = (f64::INFINITY, false);
    for i in 0..n {
        let (a, b) = (outline[i], outline[(i + 1) % n]);
        let (dx, dz) = (b[0] - a[0], b[1] - a[1]);
        let t = (((x - a[0]) * dx + (z - a[1]) * dz) / (dx * dx + dz * dz)).clamp(0.0, 1.0);
        let (ex, ez) = (x - a[0] - t * dx, z - a[1] - t * dz);
        best = best.min(ex * ex + ez * ez);
        if (a[1] > z) != (b[1] > z) && x < a[0] + (z - a[1]) * dx / dz {
            inside = !inside;
        }
    }
    if inside { best.sqrt() } else { -best.sqrt() }
}

fn label_at(labels: &[u32], cols: u32, x: f64, z: f64) -> u32 {
    let (c, r) = ((x / PIT_CELL).round() as u32, (z / PIT_CELL).round() as u32);
    labels[(r * cols + c) as usize]
}

#[test]
fn bench_heights_are_exact_on_flats() {
    let mut p = pit_params();
    p.ramps = 0;
    let res = carve(&p);
    let (run, w) = (p.face_run_m(), p.bench_width_m);
    assert!(approx(res.rim_level_m, f64::from(BASE), 1e-9));
    let g = pit_grid();
    let d: Vec<f64> = (0..N * N)
        .map(|i| {
            let [x, z] = g.position(i % N, i / N);
            sdf(&p.outline, x, z)
        })
        .collect();
    for k in 1..p.benches {
        let lo = f64::from(k - 1) * (run + w) + run + PIT_CELL;
        let hi = f64::from(k) * (run + w) - PIT_CELL;
        let sel: Vec<usize> = (0..d.len()).filter(|&i| d[i] > lo && d[i] < hi).collect();
        assert!(sel.len() > 100);
        let level = f64::from(BASE) - f64::from(k) * p.bench_height_m;
        assert!(
            sel.iter()
                .all(|&i| approx(f64::from(res.heights[i]), level, 1e-3)),
            "bench {k}"
        );
    }
    for (di, hi) in d.iter().zip(&res.heights) {
        if *di > p.floor_inset_m() + PIT_CELL {
            assert!(approx(f64::from(*hi), res.floor_level_m, 1e-3));
        }
        if *di < 0.0 {
            assert_eq!(*hi, BASE);
        }
    }
}

#[test]
fn bench_widths_within_tolerance() {
    let mut p = pit_params();
    p.ramps = 0;
    let res = carve(&p);
    let step = 0.5;
    for deg in [0.0f64, 40.0, 100.0, 170.0, 230.0, 300.0] {
        let (s, c) = deg.to_radians().sin_cos();
        for k in 1..p.benches {
            let level = f64::from(BASE) - f64::from(k) * p.bench_height_m;
            let flat_n = (0..400)
                .filter(|j| {
                    let r = f64::from(*j) * step;
                    let h = bilerp(
                        &res.heights,
                        N,
                        N,
                        (300.0 + r * s) / PIT_CELL,
                        (300.0 + r * c) / PIT_CELL,
                    );
                    (h - level).abs() < 0.05
                })
                .count();
            let measured = flat_n as f64 * step;
            assert!(
                (measured - p.bench_width_m).abs() <= 1.5 * PIT_CELL,
                "{deg} deg bench {k}: {measured} m"
            );
        }
    }
    for b in &res.benches[..res.benches.len() - 1] {
        assert_eq!(b.width_m, Some(p.bench_width_m));
        assert!(b.inner.as_ref().is_some_and(|i| i.len() > 60));
    }
}

#[test]
fn face_angle_matches_design() {
    let mut p = pit_params();
    p.ramps = 0;
    let res = carve(&p);
    let h: Vec<f64> = (0..320)
        .map(|j| {
            let r = 120.0 + f64::from(j) * 0.25;
            bilerp(&res.heights, N, N, 300.0 / PIT_CELL, (300.0 + r) / PIT_CELL)
        })
        .collect();
    let steepest = h
        .windows(2)
        .map(|w| (w[1] - w[0]).abs() / 0.25)
        .fold(0.0, f64::max);
    assert!(steepest <= tan_deg(60.0) * 1.15, "{steepest}");
}

#[test]
fn haul_ramp_grade_within_limit() {
    let mut p = pit_params();
    p.ramps = 2;
    p.ramp_grade_pct = 9.0;
    let res = carve(&p);
    assert_eq!(res.ramps.len(), 2);
    for ramp in &res.ramps {
        assert!(
            ramp.max_grade <= 0.09 + 1e-9,
            "ramp {}: centreline grade {}",
            ramp.index,
            ramp.max_grade
        );
        let c = &ramp.centerline;
        let h: Vec<f64> = c
            .iter()
            .map(|q| bilerp(&res.heights, N, N, q[1] / PIT_CELL, q[0] / PIT_CELL))
            .collect();
        let mut worst = 0.0f64;
        for i in 1..c.len() {
            let seg = ((c[i][0] - c[i - 1][0]).powi(2) + (c[i][1] - c[i - 1][1]).powi(2)).sqrt();
            worst = worst.max((h[i] - h[i - 1]).abs() / seg);
        }
        assert!(worst <= 0.09 + 0.02, "ramp {}: carved grade {worst}", ramp.index);
        assert!(
            approx(h[h.len() - 1], res.floor_level_m, 0.5),
            "the ramp reaches the floor"
        );
        assert!(approx(h[0], res.rim_level_m, 0.5), "the ramp starts at the rim");
    }
}

#[test]
fn floor_reachable_from_rim_over_passable_cells() {
    let p = pit_params();
    let res = carve(&p);
    let labels = passable_components(&pit_grid(), &res.heights, 0.25)
        .expect("labels")
        .labels;
    let start = res.ramps[0].centerline[0];
    let rim_label = label_at(&labels, N, start[0], start[1]);
    let floor_label = labels[((N / 2) * N + N / 2) as usize];
    assert_eq!(rim_label, floor_label);
    // Without a ramp the walls are impassable, so the check is meaningful.
    let mut q = pit_params();
    q.ramps = 0;
    let plain = carve(&q);
    let lab2 = passable_components(&pit_grid(), &plain.heights, 0.25)
        .expect("labels")
        .labels;
    assert_ne!(lab2[(5 * N + 5) as usize], lab2[((N / 2) * N + N / 2) as usize]);
}

#[test]
fn reachable_with_slumps_and_polygon_on_nonsquare_grid() {
    let outline: Vec<[f64; 2]> = (0..90)
        .map(|i| {
            let t = 2.0 * std::f64::consts::PI * f64::from(i) / 90.0;
            [
                350.0 + (170.0 + 30.0 * (5.0 * t).sin()) * t.cos(),
                250.0 + (130.0 + 20.0 * (5.0 * t).sin()) * t.sin(),
            ]
        })
        .collect();
    let mut p = pit_params();
    p.outline = outline;
    p.slumps = 3;
    p.ramps = 1;
    p.seed = 11;
    let (rows, cols) = (200u32, 280u32);
    let g = grid(rows, cols, PIT_CELL);
    let res = carve_open_pit(&g, &flat(rows, cols, BASE), &p).expect("pit");
    assert_eq!(res.heights.len(), (rows * cols) as usize);
    assert!(!res.slumps.is_empty());
    let labels = passable_components(&g, &res.heights, 0.25)
        .expect("labels")
        .labels;
    let start = res.ramps[0].centerline[0];
    assert_eq!(
        label_at(&labels, cols, start[0], start[1]),
        label_at(&labels, cols, 350.0, 250.0)
    );
    assert!(res.ramps[0].max_grade <= 0.10 + 1e-9);
}

#[test]
fn slumps_change_walls_and_keep_ramp_clear() {
    let clean = carve(&pit_params());
    let mut p = pit_params();
    p.slumps = 2;
    let slumped = carve(&p);
    assert!(!slumped.slumps.is_empty());
    assert_ne!(clean.heights, slumped.heights);
    for s in &slumped.slumps {
        assert!(s.removed_m3 > 0.0 && s.deposited_m3 > 0.0, "{s:?}");
        let nearest = slumped.ramps[0]
            .centerline
            .iter()
            .map(|q| ((q[0] - s.center[0]).powi(2) + (q[1] - s.center[1]).powi(2)).sqrt())
            .fold(f64::INFINITY, f64::min);
        assert!(nearest >= s.radius_m);
    }
}

#[test]
fn open_pit_is_deterministic_per_seed() {
    let mut p = pit_params();
    p.slumps = 2;
    p.seed = 3;
    let a = carve(&p);
    let b = carve(&p);
    assert_eq!(a.heights, b.heights);
    assert_eq!(
        serde_json::to_string(&a).expect("json"),
        serde_json::to_string(&b).expect("json")
    );
    p.seed = 4;
    assert_ne!(a.heights, carve(&p).heights);
}

#[test]
fn portals_sit_on_bench_faces_facing_the_pit() {
    let mut p = pit_params();
    p.portals_per_bench = 3;
    let res = carve(&p);
    assert!(
        res.portals.len() >= p.benches as usize * 2,
        "{}",
        res.portals.len()
    );
    let (run, w) = (p.face_run_m(), p.bench_width_m);
    for q in &res.portals {
        let d = sdf(&p.outline, q.position[0], q.position[1]);
        assert!(approx(d, f64::from(q.bench_index - 1) * (run + w) + run, 0.5));
        assert!(approx(
            q.elevation_m,
            f64::from(BASE) - f64::from(q.bench_index) * p.bench_height_m,
            1e-9
        ));
        assert!(approx(
            (q.facing[0] * q.facing[0] + q.facing[1] * q.facing[1]).sqrt(),
            1.0,
            1e-9
        ));
        let ahead = sdf(
            &p.outline,
            q.position[0] + 5.0 * q.facing[0],
            q.position[1] + 5.0 * q.facing[1],
        );
        assert!(ahead > d, "facing points into the pit");
        assert_eq!(q.tunnel_direction, [-q.facing[0], -q.facing[1]]);
        let nearest = res.ramps[0]
            .centerline
            .iter()
            .map(|c| ((c[0] - q.position[0]).powi(2) + (c[1] - q.position[1]).powi(2)).sqrt())
            .fold(f64::INFINITY, f64::min);
        assert!(nearest >= p.ramp_width_m);
    }
}

#[test]
fn pit_metadata_is_json_serializable() {
    let mut p = pit_params();
    p.slumps = 1;
    let res = carve(&p);
    let meta: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&res).expect("json")).expect("parse");
    assert_eq!(meta["benches"].as_array().map(Vec::len), Some(3));
    assert_eq!(meta["benches"][2]["is_floor"], serde_json::json!(true));
    assert_eq!(meta["ramps"].as_array().map(Vec::len), Some(1));
    assert!(meta.get("heights").is_none(), "heights stay out of the metadata");
}

#[test]
fn origin_offset_moves_everything() {
    let mut p = pit_params();
    p.portals_per_bench = 1;
    let mut shifted = p.clone();
    shifted.outline = p.outline.iter().map(|q| [q[0] + 1000.0, q[1] - 500.0]).collect();
    let a = carve(&p);
    let g = OpGrid::new(N, N, [PIT_CELL, PIT_CELL], [1000.0, -500.0]).expect("grid");
    let b = carve_open_pit(&g, &flat(N, N, BASE), &shifted).expect("shifted");
    for (x, y) in a.heights.iter().zip(&b.heights) {
        assert!(approx(f64::from(*x), f64::from(*y), 1e-4));
    }
    assert!(approx(
        b.ramps[0].centerline[0][0],
        a.ramps[0].centerline[0][0] + 1000.0,
        1e-6
    ));
}

#[test]
fn pit_never_raises_terrain() {
    let mut rng = SeedStream::new(1);
    let base: Vec<f32> = (0..N * N)
        .map(|_| BASE + (rng.unit() * 2.0 - 1.0) as f32)
        .collect();
    let mut p = pit_params();
    p.ramps = 0;
    let res = carve_open_pit(&pit_grid(), &base, &p).expect("pit");
    assert!(res.heights.iter().zip(&base).all(|(a, b)| a - b <= 1e-4));
}

#[test]
fn pit_validation_errors() {
    let g = pit_grid();
    let h = flat(N, N, BASE);
    let mut leaves = pit_params();
    leaves.outline = ellipse_outline(10.0, 10.0, 200.0, 200.0, 0.0, 180).expect("outline");
    assert_eq!(
        carve_open_pit(&g, &h, &leaves).expect_err("leaves"),
        TerrainOpError::OutlineLeavesGrid
    );
    let mut small = pit_params();
    small.outline = ellipse_outline(300.0, 300.0, 40.0, 40.0, 0.0, 180).expect("outline");
    let e = carve_open_pit(&g, &h, &small).expect_err("small");
    assert_eq!(e.code(), "op_pit_too_small");
    assert!(e.to_string().contains("too small"));
    let mut none = pit_params();
    none.benches = 0;
    assert_eq!(
        carve_open_pit(&g, &h, &none).expect_err("benches").code(),
        "op_bad_param"
    );
    let tiny = grid(3, 400, PIT_CELL);
    assert_eq!(
        carve_open_pit(&tiny, &flat(3, 400, BASE), &pit_params())
            .expect_err("tiny")
            .code(),
        "op_bad_grid"
    );
}

// ---- visual versus sim ------------------------------------------------------------------------

/// A coarse sim (33 x 33 cells of 5 m) with rolling ground and a 30 m cliff, and a visual
/// lattice 4 times finer over the same square carrying up to 1.5 m of detail.
fn visual_and_sim() -> (OpGrid, Vec<f32>, OpGrid, Vec<f32>) {
    let sim_grid = grid(33, 33, 5.0);
    let sim: Vec<f32> = (0..33 * 33)
        .map(|i| {
            let (c, r) = (f64::from(i % 33), f64::from(i / 33));
            let roll = 0.08 * (c - 16.0) * (c - 16.0) * 0.25 + 0.6 * r;
            (roll + if c >= 22.0 { 30.0 } else { 0.0 }) as f32
        })
        .collect();
    let vis_grid = grid(129, 129, 1.25);
    let simh: Vec<f64> = sim.iter().map(|v| f64::from(*v)).collect();
    let mut rng = SeedStream::new(5);
    let visual: Vec<f32> = (0..129 * 129)
        .map(|i| {
            let [x, z] = vis_grid.position(i % 129, i / 129);
            let s = bilerp(&sim, 33, 33, z / 5.0, x / 5.0);
            let _ = &simh;
            (s + (rng.unit() * 2.0 - 1.0) * 1.5) as f32
        })
        .collect();
    (vis_grid, visual, sim_grid, sim)
}

#[test]
fn visual_clamp_keeps_triangles_within_the_limit() {
    let (vg, visual, sg, sim) = visual_and_sim();
    let p = VisualClampParams::default();
    let (out, report) = clamp_visual_to_sim(&vg, &visual, &sg, &sim, &p).expect("clamp");
    assert!(report.drive_max_before_m > 1.0, "{report:?}");
    assert_eq!(report.triangles_over, 0, "{report:?}");
    assert!(report.worst_centroid_m <= p.limit_m, "{report:?}");
    // Check it independently: every drawn triangle (both diagonals) of a quad touching driveable
    // ground has its centroid within the limit of the sim at that centroid; cliffs stay within
    // the cliff cap.
    let sim_at = |x: f64, z: f64| bilerp(&sim, 33, 33, z / 5.0, x / 5.0);
    let rise = |x: f64, z: f64| {
        let cx = (sim_at(x + 2.5, z) - sim_at(x - 2.5, z)) / 5.0;
        let cz = (sim_at(x, z + 2.5) - sim_at(x, z - 2.5)) / 5.0;
        (cx * cx + cz * cz).sqrt()
    };
    let mut checked = 0;
    for r in 0..128u32 {
        for c in 0..128u32 {
            let v = |dc: u32, dr: u32| f64::from(at(&out, 129, r + dr, c + dc));
            let [x, z] = vg.position(c, r);
            let corners = [(0, 0), (1, 0), (0, 1), (1, 1)];
            let drive = corners.iter().any(|(dc, dr)| {
                let [px, pz] = vg.position(c + dc, r + dr);
                rise(px, pz) < p.drive_max_rise
            });
            for (dc, dr) in corners {
                let [px, pz] = vg.position(c + dc, r + dr);
                assert!((v(dc, dr) - sim_at(px, pz)).abs() <= p.cliff_cap_m + 1e-6);
            }
            if !drive {
                continue;
            }
            let t = 1.0 / 3.0;
            let tris = [
                (
                    (v(0, 0) + v(1, 1) + v(0, 1)) / 3.0,
                    sim_at(x + t * 1.25, z + 2.0 * t * 1.25),
                ),
                (
                    (v(0, 0) + v(1, 1) + v(1, 0)) / 3.0,
                    sim_at(x + 2.0 * t * 1.25, z + t * 1.25),
                ),
                (
                    (v(1, 0) + v(0, 1) + v(0, 0)) / 3.0,
                    sim_at(x + t * 1.25, z + t * 1.25),
                ),
                (
                    (v(1, 0) + v(0, 1) + v(1, 1)) / 3.0,
                    sim_at(x + 2.0 * t * 1.25, z + 2.0 * t * 1.25),
                ),
            ];
            for (drawn, want) in tris {
                assert!(
                    (drawn - want).abs() <= p.limit_m + 1e-6,
                    "quad ({c}, {r}): {drawn} vs {want}"
                );
                checked += 1;
            }
        }
    }
    assert!(checked > 10_000, "{checked}");
}

#[test]
fn visual_clamp_with_quantized_heights_and_lowpass() {
    let (vg, visual, sg, sim) = visual_and_sim();
    let mut p = VisualClampParams::default();
    p.quantum_m = Some(1.0 / 32.0);
    p.quantum_offset_m = 100.0;
    p.sigma_texels = 1.0;
    let (out, report) = clamp_visual_to_sim(&vg, &visual, &sg, &sim, &p).expect("clamp");
    assert_eq!(report.triangles_over, 0, "{report:?}");
    for v in &out {
        let steps = (f64::from(*v) + 100.0) * 32.0;
        assert!(
            (steps - steps.round()).abs() < 1e-3,
            "{v} is not on the 1/32 m grid"
        );
    }
    let (again, _) = clamp_visual_to_sim(&vg, &visual, &sg, &sim, &p).expect("again");
    assert_eq!(out, again);
    // A visual surface that already matches the sim is left alone.
    let matching: Vec<f32> = (0..129 * 129)
        .map(|i| {
            let [x, z] = vg.position(i % 129, i / 129);
            bilerp(&sim, 33, 33, z / 5.0, x / 5.0) as f32
        })
        .collect();
    let (same, rep) =
        clamp_visual_to_sim(&vg, &matching, &sg, &sim, &VisualClampParams::default()).expect("same");
    assert_eq!(rep.passes_run, 0);
    assert!(same.iter().zip(&matching).all(|(a, b)| (a - b).abs() <= 1e-4));
}

// ---- recipes ----------------------------------------------------------------------------------

#[test]
fn heightfield_recipe_runs_the_new_ops() {
    let recipe: HeightfieldRecipe = serde_json::from_value(serde_json::json!({
        "width": 129, "height": 129, "spacing": 2.5,
        "ops": [
            { "clamp": { "min": 0.0, "max": 0.0 } },
            { "grooves": { "spacing_m": 20.0, "depth_m": 0.5, "depth_variation": 0.0 } },
            { "carve_channel": { "polyline": [[-150.0, -40.0], [150.0, -40.0]], "width_m": 12.0, "depth_m": 3.0 } },
            { "carve_fjord": { "polyline": [[-150.0, 60.0], [150.0, 60.0]], "floor_height_m": -12.0, "floor_width_m": 16.0 } },
            { "open_pit": {
                "outline": [[-60.0, -10.0], [60.0, -10.0], [60.0, 40.0], [-60.0, 40.0]],
                "bench_height_m": 4.0, "bench_width_m": 6.0, "benches": 2,
                "ramp_width_m": 5.0, "ramp_grade_pct": 12.0, "ramps": 1, "seed": 2 } }
        ]
    }))
    .expect("recipe");
    let hf = build_heightfield(&recipe, &HeightfieldLimits::default()).expect("build");
    let s = hf.stats();
    assert!(approx(f64::from(s.min), -12.0, 1e-3), "{s:?}");
    assert!(s.max <= 1e-6, "{s:?}");
    let again = build_heightfield(&recipe, &HeightfieldLimits::default()).expect("again");
    assert_eq!(hf.hash(), again.hash());
    let bad: Result<HeightfieldRecipe, _> = serde_json::from_value(serde_json::json!({
        "width": 9, "height": 9, "ops": [ { "carve_channel": { "polyline": [[0.0, 0.0]], "width_m": 2.0, "depth_m": 1.0 } } ]
    }));
    let e = build_heightfield(&bad.expect("parses"), &HeightfieldLimits::default()).expect_err("one point");
    assert_eq!(e.code(), "gen_invalid_input");
    assert!(e.to_string().contains("op_bad_param"), "{e}");
}

/// Byte pins: the carving operators give the same bits on every platform (x86-64, aarch64, Windows).
/// A change here is a deliberate output change: re-pin with the reason in the commit message.
#[test]
fn carving_ops_are_pinned() {
    let recipe: HeightfieldRecipe = serde_json::from_value(serde_json::json!({
        "width": 97, "height": 97, "spacing": 2.5,
        "ops": [
            { "noise": { "noise": { "kind": "value", "seed": 4, "octaves": 4 }, "amplitude": 6.0 } },
            { "grooves": { "spacing_m": 18.0, "depth_m": 0.8, "angle_deg": 33.0, "wobble_m": 2.0, "seed": 5,
                "cross": { "spacing_m": 27.0, "depth_m": 0.5, "angle_deg": 101.0, "width_frac": 0.3 } } },
            { "carve_channel": { "polyline": [[-110.0, -50.0], [-20.0, -35.0], [110.0, -60.0]],
                "width_m": 9.0, "depth_m": 2.5, "bank_slope_deg": 35.0, "islands": 1, "seed": 6 } },
            { "carve_fjord": { "polyline": [[-110.0, 80.0], [110.0, 70.0]], "floor_height_m": -6.0,
                "floor_width_m": 10.0, "wall_slope_deg": 63.0 } },
            { "open_pit": { "outline": [[-60.0, -20.0], [55.0, -25.0], [60.0, 45.0], [-50.0, 50.0]],
                "bench_height_m": 3.0, "bench_width_m": 6.0, "face_angle_deg": 58.0, "benches": 3,
                "ramp_width_m": 5.0, "ramp_grade_pct": 9.0, "ramps": 2, "slumps": 1, "seed": 7 } }
        ]
    }))
    .expect("recipe");
    let hf = build_heightfield(&recipe, &HeightfieldLimits::default()).expect("build");
    assert_eq!(
        hf.hash(),
        "185a1d195117cd271ea01e33266c050aef8f6f654deffa54e6d8b3dfb28d2280",
        "carving ops output changed"
    );
}
