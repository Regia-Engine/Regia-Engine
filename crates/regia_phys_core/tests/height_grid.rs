// SPDX-License-Identifier: MPL-2.0
//! `geom::height`: the height grid's interpolations, slopes and ray-skip bound.

use regia_phys_core::float::{det_max, det_min};
use regia_phys_core::geom::TerrainHeight;
use regia_phys_core::geom::height::{
    CustomInterp, Diagonal, DiagonalTie, GridConvention, GridFrame, HeightGrid, HeightGridError,
    HeightInterp, PeakBound, TriangleForm, normal,
};

const RISING: HeightInterp = HeightInterp::two_triangle(Diagonal::Rising);
const FALLING: HeightInterp = HeightInterp::two_triangle(Diagonal::Falling);

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}

/// Rough ground: 129 x 97 samples 3 m apart from `(-50, 20)`, -6 m to 20 m from a small LCG.
fn rough(interp: HeightInterp, mirror_x: bool) -> HeightGrid {
    let (cols, rows) = (129usize, 97usize);
    let mut s = 12345u32;
    let samples = (0..cols * rows)
        .map(|_| {
            s = s.wrapping_mul(1_103_515_245).wrapping_add(12345);
            ((s >> 16) % 261) as f32 * 0.1 - 6.0
        })
        .collect();
    let frame = GridFrame {
        origin: [-50.0, 20.0],
        spacing: 3.0,
        mirror_x,
        ..GridFrame::default()
    };
    HeightGrid::new(frame, interp, cols, rows, samples).expect("grid")
}

/// A small unmirrored grid in metres: `h(ix, iz)` at 2 m spacing from the origin.
fn small(interp: HeightInterp, h: impl Fn(usize, usize) -> f32) -> HeightGrid {
    let (cols, rows) = (9, 7);
    let samples = (0..rows)
        .flat_map(|iz| (0..cols).map(move |ix| (ix, iz)))
        .map(|(ix, iz)| h(ix, iz))
        .collect();
    let frame = GridFrame {
        spacing: 2.0,
        ..GridFrame::default()
    };
    HeightGrid::new(frame, interp, cols, rows, samples).expect("grid")
}

/// One cell 0..2 m: corners 0 (low x, low z), 2 (high x, low z), 6 (low x, high z), 4 (high x, high z).
fn one_cell(ix: usize, iz: usize) -> f32 {
    [[0.0, 2.0], [6.0, 4.0]][iz.min(1)][ix.min(1)]
}

/// The largest change of slope rate between neighbouring steps of 0.05 m along a line that crosses
/// many cell edges at an angle: a kink shows as a jump in the first difference.
fn worst_kink(f: impl Fn(f32, f32) -> [f32; 2]) -> f32 {
    let step = 0.05;
    let at = |i: usize| {
        let t = 40.0 + i as f32 * step;
        let g = f(t, 30.0 + 0.6 * t);
        0.8 * g[0] + 0.6 * g[1]
    };
    let mut worst = 0.0f32;
    for i in 1..2000 {
        let second = (at(i + 1) - at(i)) - (at(i) - at(i - 1));
        if second.abs() > worst {
            worst = second.abs();
        }
    }
    worst
}

#[test]
fn the_footprint_gradient_has_no_kinks_at_cell_edges() {
    let g = rough(HeightInterp::Bilinear, false);
    let point = worst_kink(|x, z| g.gradient_with(x, z, None));
    let footprint = worst_kink(|x, z| g.footprint_gradient(x, z));
    // Both are continuous; the point gradient's rate jumps at each edge, the B-spline's not.
    assert!(
        footprint * 10.0 < point,
        "kinks: point {point}, footprint {footprint}"
    );
    // On a plane the B-spline's slope is the plane's.
    let plane = small(HeightInterp::Bilinear, |_, iz| iz as f32 * 0.3);
    let [gx, gz] = plane.footprint_gradient(7.1, 6.3);
    assert!(gx.abs() < 1e-5 && (gz - 0.15).abs() < 1e-5, "{gx} {gz}");
}

#[test]
fn the_rising_diagonal_takes_the_plane_of_three_corners() {
    let g = small(RISING, one_cell);
    let blend = small(HeightInterp::Bilinear, one_cell);
    // The cell centre: bilinear is the four corners' mean, the rising diagonal the mean of 0 and 4.
    assert!(close(blend.base_height(1.0, 1.0), 3.0));
    assert!(close(g.base_height(1.0, 1.0), 2.0));
    // v <= u: the triangle (0, 0), (1, 0), (1, 1), slope (2 - 0, 4 - 2) / 2.
    assert!(close(g.base_height(1.6, 0.4), 0.0 * 0.2 + 2.0 * 0.6 + 4.0 * 0.2));
    let [gx, gz] = g.base_gradient(1.6, 0.4);
    assert!(close(gx, 1.0) && close(gz, 1.0), "{gx} {gz}");
    // v > u: the triangle (0, 0), (0, 1), (1, 1), slope (4 - 6, 6 - 0) / 2.
    assert!(close(g.base_height(0.4, 1.6), 0.0 * 0.2 + 6.0 * 0.6 + 4.0 * 0.2));
    let [gx, gz] = g.base_gradient(0.4, 1.6);
    assert!(close(gx, -1.0) && close(gz, 3.0), "{gx} {gz}");
    // The corners themselves, and no step across the diagonal.
    for (x, z, h) in [(0.0, 0.0, 0.0), (2.0, 0.0, 2.0), (0.0, 2.0, 6.0), (2.0, 2.0, 4.0)] {
        assert!(close(g.base_height(x, z), h), "corner ({x}, {z})");
    }
    assert!((g.base_height(1.0 + 1e-3, 1.0) - g.base_height(1.0, 1.0 + 1e-3)).abs() < 1e-2);
}

#[test]
fn the_falling_diagonal_splits_the_other_way_and_meets_the_corners() {
    let rise = small(RISING, one_cell);
    let fall = small(FALLING, one_cell);
    for (x, z, h) in [
        (0.0, 0.0, 0.0),
        (2.0 - 1e-4, 0.0, 2.0),
        (0.0, 2.0 - 1e-4, 6.0),
        (2.0 - 1e-4, 2.0 - 1e-4, 4.0),
    ] {
        assert!(
            (fall.base_height(x, z) - h).abs() < 1e-2,
            "falling corner ({x}, {z})"
        );
        assert!(
            (rise.base_height(x, z) - h).abs() < 1e-2,
            "rising corner ({x}, {z})"
        );
    }
    // The cell centre: the rising diagonal averages 0 and 4, the falling one 2 and 6.
    assert!(close(rise.base_height(1.0, 1.0), 2.0) && close(fall.base_height(1.0, 1.0), 4.0));
    // Below the falling diagonal, the low-x low-z triangle's plane: slope (2 - 0, 6 - 0) / 2.
    let [gx, gz] = fall.base_gradient(0.4, 0.4);
    assert!(close(gx, 1.0) && close(gz, 3.0), "{gx} {gz}");
    // Above it, the high-x high-z triangle's: (4 - 6, 4 - 2) / 2.
    let [gx, gz] = fall.base_gradient(1.6, 1.6);
    assert!(close(gx, -1.0) && close(gz, 1.0), "{gx} {gz}");
    // No step across the falling diagonal.
    assert!(
        (fall.base_height(1.0 + 1e-3, 1.0 - 1e-3) - fall.base_height(1.0 - 1e-3, 1.0 + 1e-3)).abs() < 1e-2
    );
}

#[test]
fn every_height_is_a_mean_of_its_cell_and_a_mirror_only_reorders_storage() {
    // A mirror changes which stored column a world position reads, nothing else: the same ground stored
    // the other way round answers with the same bits under the same interpolation.
    for interp in [
        RISING,
        FALLING,
        HeightInterp::Bilinear,
        HeightInterp::TwoTriangle {
            diagonal: Diagonal::CheckerRising,
            tie: DiagonalTie::Second,
            form: TriangleForm::Corner,
        },
    ] {
        let g = rough(interp, true);
        let samples: Vec<f32> = (0..g.rows())
            .flat_map(|iz| (0..g.cols()).map(move |ix| (ix, iz)))
            .map(|(ix, iz)| g.sample(g.cols() - 1 - ix, iz))
            .collect();
        let frame = GridFrame {
            mirror_x: false,
            ..*g.frame()
        };
        let plain = HeightGrid::new(frame, interp, g.cols(), g.rows(), samples).expect("grid");
        for a in 0..97 {
            for b in 0..71 {
                let (x, z) = (-50.0 + a as f32 * 3.97 + 0.31, 20.0 + b as f32 * 4.03 + 0.17);
                let h = g.base_height(x, z);
                if interp == HeightInterp::Bilinear {
                    // Bilinear reads the stored lattice, whose fractions round differently when mirrored.
                    assert!(
                        (h - plain.base_height(x, z)).abs() < 1e-4,
                        "{interp:?} ({x}, {z})"
                    );
                    let [gx, gz] = g.base_gradient(x, z);
                    let [px, pz] = plain.base_gradient(x, z);
                    assert!(
                        (gx - px).abs() < 1e-4 && (gz - pz).abs() < 1e-4,
                        "{interp:?} ({x}, {z})"
                    );
                } else {
                    assert_eq!(
                        h.to_bits(),
                        plain.base_height(x, z).to_bits(),
                        "{interp:?} ({x}, {z})"
                    );
                    assert_eq!(
                        g.base_gradient(x, z).map(f32::to_bits),
                        plain.base_gradient(x, z).map(f32::to_bits),
                        "{interp:?} ({x}, {z})"
                    );
                }
                // The cell's samples bound the height.
                let kx = ((x + 50.0) / 3.0) as usize;
                let kz = ((z - 20.0) / 3.0) as usize;
                let corners = [(kx, kz), (kx + 1, kz), (kx, kz + 1), (kx + 1, kz + 1)]
                    .map(|(ix, iz)| plain.sample(ix, iz));
                let lo = corners
                    .iter()
                    .fold(f32::INFINITY, |m, &c| if c < m { c } else { m });
                let hi = corners
                    .iter()
                    .fold(f32::NEG_INFINITY, |m, &c| if c > m { c } else { m });
                assert!(
                    h >= lo - 1e-4 && h <= hi + 1e-4,
                    "{interp:?} ({x}, {z}): {h} not in [{lo}, {hi}]"
                );
            }
        }
    }
}

#[test]
fn off_the_grid_the_triangles_read_the_edge_line() {
    let g = small(RISING, |ix, iz| ix as f32 * 0.5 + iz as f32 * 0.25);
    // West of the grid along row z = 3: the edge line, flat along x, sloped along z.
    let h = g.base_height(-10.0, 3.0);
    assert!(close(h, 0.375), "{h}");
    let [gx, gz] = g.base_gradient(-10.0, 3.0);
    assert!(gx == 0.0 && close(gz, 0.125), "{gx} {gz}");
    // Past the far corner: the corner sample, flat both ways.
    assert_eq!(g.base_height(100.0, 100.0), g.sample(8, 6));
    assert_eq!(g.base_gradient(100.0, 100.0), [0.0, 0.0]);
    // On the far edge itself, still on the grid: the last cell's slope.
    let [gx, gz] = g.base_gradient(16.0, 5.0);
    assert!(close(gx, 0.25) && close(gz, 0.125), "{gx} {gz}");
}

#[test]
fn an_unmirrored_grid_runs_its_columns_with_world_x() {
    let plane = small(HeightInterp::Bilinear, |ix, iz| {
        ix as f32 * 0.5 + iz as f32 * 0.25
    });
    // 0.5 m per 2 m column along +x, 0.25 m per 2 m row along +z.
    let [gx, gz] = plane.footprint_gradient(7.3, 5.1);
    assert!(close(gx, 0.25) && close(gz, 0.125), "{gx} {gz}");
    let [gx, gz] = plane.base_gradient(7.3, 5.1);
    assert!(close(gx, 0.25) && close(gz, 0.125), "{gx} {gz}");
    assert!(close(plane.base_height(4.0, 2.0), 1.0 + 0.25));
    // Edges clamp to the last sample.
    assert_eq!(plane.base_height(-50.0, -50.0), 0.0);
    assert_eq!(plane.base_height(500.0, 500.0), plane.sample(8, 6));
    let n = normal([gx, gz]);
    let len = n[0] * n[0] + n[1] * n[1] + n[2] * n[2];
    assert!((len - 1.0).abs() < 1e-6 && n[1] > 0.0 && n[0] < 0.0 && n[2] < 0.0);
}

#[test]
fn both_conventions_place_the_samples() {
    // 101 samples over 100 m: 1 m apart with both edges sampled; 100 over 100 m: 1 m apart, far edge
    // unsampled.
    assert_eq!(GridConvention::SpanNMinus1.spacing(100.0, 101), 1.0);
    assert_eq!(GridConvention::SpanN.spacing(100.0, 100), 1.0);
    assert_eq!(GridConvention::SpanN.spacing(640.0, 128), 5.0);
    assert_eq!(GridConvention::SpanNMinus1.spacing(640.0, 128), 640.0 / 127.0);
    assert_eq!(GridConvention::SpanNMinus1.spacing(10.0, 1), 0.0);
    for c in [GridConvention::SpanNMinus1, GridConvention::SpanN] {
        let f = GridFrame::from_extent([3.0, -4.0], 64.0, 33, c);
        assert_eq!(f.convention, c);
        let g = HeightGrid::new(f, HeightInterp::Bilinear, 33, 33, vec![1.0; 33 * 33]).expect("grid");
        assert_eq!(g.extent(), [64.0, 64.0], "{c:?}");
        assert_eq!(c.extent(f.spacing, 33), 64.0);
    }
}

#[test]
fn a_bad_grid_is_refused() {
    let f = GridFrame::default();
    assert_eq!(
        HeightGrid::new(f, HeightInterp::Bilinear, 1, 4, vec![0.0; 4]).err(),
        Some(HeightGridError::TooSmall { cols: 1, rows: 4 })
    );
    assert_eq!(
        HeightGrid::new(f, HeightInterp::Bilinear, 3, 3, vec![0.0; 8]).err(),
        Some(HeightGridError::SampleCount { expected: 9, got: 8 })
    );
    for spacing in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        let f = GridFrame { spacing, ..f };
        assert_eq!(
            HeightGrid::new(f, HeightInterp::Bilinear, 2, 2, vec![0.0; 4]).err(),
            Some(HeightGridError::BadSpacing)
        );
    }
}

#[test]
fn the_peak_bound_covers_every_height_and_a_high_run_skips() {
    for interp in [HeightInterp::Bilinear, RISING, FALLING] {
        for mirror_x in [false, true] {
            let g = rough(interp, mirror_x);
            let mut seed = 0x2545_f491u32;
            let mut rnd = move || {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 8) as f32 / (1u32 << 24) as f32
            };
            for _ in 0..2000 {
                let (x0, z0) = (rnd() * 400.0 - 60.0, rnd() * 310.0 + 10.0);
                let (x1, z1) = (x0 + rnd() * 60.0 - 30.0, z0 + rnd() * 60.0 - 30.0);
                let top = g.peak_between([x0, 0.0, z0], [x1, 0.0, z1]).expect("finite");
                for k in 0..=16 {
                    let t = k as f32 / 16.0;
                    let (x, z) = (x0 + (x1 - x0) * t, z0 + (z1 - z0) * t);
                    assert!(
                        g.base_height(x, z) <= top,
                        "{interp:?} ({x}, {z}) above the bound {top}"
                    );
                }
            }
            assert!(g.peak_between([f32::NAN, 0.0, 0.0], [0.0; 3]).is_none());
            // A ray 30 m over the highest sample skips; one at ground level does not.
            assert!(g.above_run([10.0, 50.0, 100.0], [50.0, 0.0, 50.0], 0, 16, 16));
            assert!(TerrainHeight::above_run(
                &g,
                [10.0, 50.0, 100.0],
                [50.0, 0.0, 50.0],
                0,
                16,
                16
            ));
            assert!(!g.above_run([10.0, 0.0, 100.0], [50.0, 0.0, 50.0], 0, 16, 16));
            assert!(!g.above_run([10.0, f32::NAN, 100.0], [50.0, 0.0, 50.0], 0, 16, 16));
            // 128 cells along x and 96 along z: 16 x 12 tiles, each the highest of its samples.
            let p = g.peaks();
            assert_eq!((p.cols(), p.maxima().len()), (16, 16 * 12));
            for (t, &m) in p.maxima().iter().enumerate() {
                let (tx, tz) = (t % 16, t / 16);
                let mut top = f32::NEG_INFINITY;
                for iz in tz * 8..=tz * 8 + 8 {
                    for ix in tx * 8..=tx * 8 + 8 {
                        let h = g.sample(ix, iz);
                        top = if h > top { h } else { top };
                    }
                }
                assert_eq!(m, top, "tile ({tx}, {tz})");
            }
        }
    }
}

#[test]
fn the_grid_answers_the_terrain_trait() {
    let g = rough(HeightInterp::Bilinear, false);
    for (x, z) in [(10.0, 20.0), (233.3, 87.1), (-50.0, 2000.0)] {
        assert_eq!(TerrainHeight::height(&g, x, z), Some(g.base_height(x, z)));
        assert_eq!(TerrainHeight::base_height(&g, x, z), Some(g.base_height(x, z)));
        assert_eq!(
            TerrainHeight::gradient(&g, x, z),
            Some(g.gradient_with(x, z, None))
        );
    }
    assert!(!g.displaced());
}

fn tri(diagonal: Diagonal, tie: DiagonalTie, form: TriangleForm) -> HeightInterp {
    HeightInterp::TwoTriangle { diagonal, tie, form }
}

#[test]
fn the_corner_form_matches_the_barycentric_form_and_both_are_exact_on_a_plane() {
    let plane = |ix: usize, iz: usize| 1.5 + 0.25 * ix as f32 - 0.5 * iz as f32;
    for diagonal in [
        Diagonal::Rising,
        Diagonal::Falling,
        Diagonal::CheckerRising,
        Diagonal::CheckerFalling,
    ] {
        for tie in [DiagonalTie::First, DiagonalTie::Second] {
            let bary = rough(tri(diagonal, tie, TriangleForm::Barycentric), false);
            let corner = rough(tri(diagonal, tie, TriangleForm::Corner), false);
            for k in 0..3000 {
                let (x, z) = (-55.0 + k as f32 * 0.137, 18.0 + k as f32 * 0.0971);
                let (a, b) = (bary.base_height(x, z), corner.base_height(x, z));
                assert!(
                    (a - b).abs() < 1e-3,
                    "{diagonal:?} {tie:?} ({x}, {z}): {a} vs {b}"
                );
                let (ga, gb) = (bary.base_gradient(x, z), corner.base_gradient(x, z));
                assert!(
                    close(ga[0], gb[0]) && close(ga[1], gb[1]),
                    "{diagonal:?} slope at ({x}, {z})"
                );
            }
            for form in [TriangleForm::Barycentric, TriangleForm::Corner] {
                let g = small(tri(diagonal, tie, form), plane);
                for k in 0..200 {
                    let (x, z) = (k as f32 * 0.0801, 11.9 - k as f32 * 0.0597);
                    let want = 1.5 + 0.25 * (x / 2.0) - 0.5 * (z / 2.0);
                    assert!(
                        close(g.base_height(x, z), want),
                        "{diagonal:?} {form:?} plane at ({x}, {z})"
                    );
                }
            }
        }
    }
}

#[test]
fn checker_diagonals_alternate_cell_by_cell() {
    // A point off both diagonals (u = 0.75, v = 0.15) tells which diagonal split its cell: on a saddle the
    // two splits give different values there.
    let saddle = |ix: usize, iz: usize| if (ix + iz).is_multiple_of(2) { 0.0 } else { 4.0 };
    let rising = small(
        tri(Diagonal::Rising, DiagonalTie::First, TriangleForm::Barycentric),
        saddle,
    );
    let falling = small(
        tri(Diagonal::Falling, DiagonalTie::First, TriangleForm::Barycentric),
        saddle,
    );
    let checker = small(
        tri(
            Diagonal::CheckerRising,
            DiagonalTie::First,
            TriangleForm::Barycentric,
        ),
        saddle,
    );
    let checker_f = small(
        tri(
            Diagonal::CheckerFalling,
            DiagonalTie::First,
            TriangleForm::Barycentric,
        ),
        saddle,
    );
    for iz in 0..6_u32 {
        for ix in 0..8_u32 {
            let (x, z) = (ix as f32 * 2.0 + 1.5, iz as f32 * 2.0 + 0.3);
            let (r, f) = (rising.base_height(x, z), falling.base_height(x, z));
            assert!((r - f).abs() > 0.5, "cell ({ix}, {iz}) the splits differ");
            let (even, odd) = if (ix + iz).is_multiple_of(2) {
                (r, f)
            } else {
                (f, r)
            };
            assert_eq!(checker.base_height(x, z), even, "checker rising ({ix}, {iz})");
            assert_eq!(checker_f.base_height(x, z), odd, "checker falling ({ix}, {iz})");
        }
    }
}

#[test]
fn the_tie_only_moves_points_on_the_diagonal() {
    for diagonal in [Diagonal::Rising, Diagonal::Falling] {
        let first = small(
            tri(diagonal, DiagonalTie::First, TriangleForm::Barycentric),
            one_cell,
        );
        let second = small(
            tri(diagonal, DiagonalTie::Second, TriangleForm::Barycentric),
            one_cell,
        );
        for k in 0..=40 {
            let t = k as f32 / 40.0 * 2.0;
            // On the diagonal both triangles meet, so the height agrees; the slope is the side's.
            let z = if diagonal == Diagonal::Rising { t } else { 2.0 - t };
            assert!(
                close(first.base_height(t, z), second.base_height(t, z)),
                "{diagonal:?} at {t}"
            );
            // Off the diagonal the two ties are the same function.
            let (x, z2) = (t, det_min(z + 0.3, 1.99));
            if (x - z2).abs() > 1e-3 && (x + z2 - 2.0).abs() > 1e-3 {
                assert_eq!(first.base_height(x, z2), second.base_height(x, z2));
                assert_eq!(first.base_gradient(x, z2), second.base_gradient(x, z2));
            }
        }
        // Strictly inside, on the diagonal, the two ties read the two triangles' slopes.
        assert_ne!(
            first.base_gradient(1.0, 1.0),
            second.base_gradient(1.0, 1.0),
            "{diagonal:?}"
        );
    }
}

fn nearest_height(g: &HeightGrid, x: f32, z: f32) -> f32 {
    let [c, r] = g.lattice(x, z);
    let ix = det_min(det_max((c + 0.5).floor(), 0.0), (g.cols() - 1) as f32) as usize;
    let iz = det_min(det_max((r + 0.5).floor(), 0.0), (g.rows() - 1) as f32) as usize;
    g.sample(ix, iz)
}

fn flat_slope(_: &HeightGrid, _: f32, _: f32) -> [f32; 2] {
    [0.0, 0.0]
}

const NEAREST: CustomInterp = CustomInterp {
    height: nearest_height,
    gradient: flat_slope,
    within_cell: true,
};

#[test]
fn a_custom_interpolation_is_called_and_its_bound_follows_its_promise() {
    let g = small(HeightInterp::Custom(NEAREST), one_cell);
    assert_eq!(g.base_height(0.4, 0.4), 0.0);
    assert_eq!(g.base_height(1.6, 0.4), 2.0);
    assert_eq!(g.base_height(0.4, 1.6), 6.0);
    assert_eq!(g.base_gradient(0.7, 1.3), [0.0, 0.0]);
    assert_eq!(HeightInterp::Custom(NEAREST), HeightInterp::Custom(NEAREST));
    assert!(g.peak_between([0.0; 3], [3.0, 0.0, 3.0]).is_some());
    assert!(g.above_run([0.0, 50.0, 0.0], [3.0, 0.0, 3.0], 0, 4, 4));
    // A function that can leave its cell's samples gets no bound, so no run is skipped.
    let open = CustomInterp {
        within_cell: false,
        ..NEAREST
    };
    let g = small(HeightInterp::Custom(open), one_cell);
    assert!(g.peak_between([0.0; 3], [3.0, 0.0, 3.0]).is_none());
    assert!(!g.above_run([0.0, 500.0, 0.0], [3.0, 0.0, 3.0], 0, 4, 4));
}

#[test]
fn the_peak_bound_takes_its_tile_padding_and_margin() {
    assert_eq!(PeakBound::default(), PeakBound::REGIA);
    let bound = PeakBound {
        tile_cells: 5,
        pad_cells: 2,
        relative: 1e-3,
        absolute: 0.25,
    };
    let g = rough(HeightInterp::Bilinear, false).with_peak_bound(bound);
    assert_eq!(*g.peak_bound(), bound);
    // 128 x 96 cells in tiles of 5: 26 x 20 tiles.
    assert_eq!((g.peaks().cols(), g.peaks().maxima().len()), (26, 26 * 20));
    let mut lowest = f32::INFINITY;
    for iz in 0..g.rows() {
        for ix in 0..g.cols() {
            lowest = det_min(lowest, g.sample(ix, iz));
        }
    }
    // One point in cell (40, 30): tiles 7..=8 across and 5..=6 down once padded by two cells.
    let (x, z) = (-50.0 + 40.5 * 3.0, 20.0 + 30.5 * 3.0);
    let mut top = f32::NEG_INFINITY;
    for tz in 5..=6 {
        for tx in 7..=8 {
            top = det_max(top, g.peaks().maxima()[tz * 26 + tx]);
        }
    }
    let m = (top.abs() + lowest.abs()) * 1e-3;
    let want = (top + m) + 0.25;
    assert_eq!(g.peak_between([x, 0.0, z], [x, 0.0, z]), Some(want));
    // A zero tile size reads as one cell.
    let one = rough(HeightInterp::Bilinear, false).with_peak_bound(PeakBound {
        tile_cells: 0,
        ..PeakBound::REGIA
    });
    assert_eq!(one.peaks().maxima().len(), 128 * 96);
}
