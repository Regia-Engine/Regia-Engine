// SPDX-License-Identifier: MPL-2.0
//! Tests for generic height-grid and impact-damage parameterization extensions (ADR-15911):
//! 1. `EdgeRule::Extrapolate`, `CellRule::TruncateWorld`, `TriangleForm::Origin`, corner-origin
//!    frames, and both diagonals.
//! 2. `PeakBound` configurable `PeakMargin::TopOnly` (`top + |top| * rel + abs`), tile split size,
//!    and `negative_side_scale` with negative-coordinate conservatism sweep under `TruncateWorld`.
//! 3. `ImpactDamageCurve` / `ImpactDamageParams` parameterized mass (`ImpactDamageMass`,
//!    `hover_quadratic_with_mass`, `eval_with_mass`).
//! 5. `Scale::{Mul, Div}` for exact IEEE f32 division vs reciprocal multiplication across 4096 raws.
//!
//! Plus `StateHash` stability on defaults, distinct hashes on non-defaults, and `DetState`
//! round-trip and migration from previous snapshot versions.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::{
    Basis3, ColliderShape, ContactSolver, GroundImpactKind, HullRegistry, HullSatBody, HullSatMeta,
    HullSatParams, HullSatSolver, HullSatWorld, ImpactDamageMass, ImpactDamageParams, NoStatics,
};
use regia_phys_core::geom::height::{
    CellRule, Diagonal, DiagonalTie, EdgeRule, GridConvention, GridFrame, HeightGrid, HeightInterp,
    PeakBound, PeakMargin, Scale, TriangleForm, normal, upgrade_height_grid_snapshot,
};
use regia_phys_core::geom::height_edit::{HeightEditLimits, cone_dig, ring_raise};
use regia_phys_core::geom::tri_source::{HeightField, TriangleSource, eval_source_triangle_height};
use regia_phys_core::hash::StateHash;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::state::{self, DetState, DetWriter, SnapshotKind};

fn id(index: u32) -> EntityId {
    EntityId { index, generation: 0 }
}

// ================================================================================================
// Item 1: EdgeRule::Extrapolate, CellRule::TruncateWorld, TriangleForm::Origin, corner-origin
//         frames, and both diagonals
// ================================================================================================

#[test]
fn edge_extrapolate_extends_edge_plane_and_default_clamps() {
    // 1 m/sample along x, 0.5 m/sample along z, spacing 5 m on a 5x5 grid starting at (0, 0).
    let frame = GridFrame {
        origin: [0.0, 0.0],
        spacing: 5.0,
        mirror_x: false,
        height_scale: Scale::IDENTITY,
        convention: GridConvention::SpanNMinus1,
    };
    let samples: Vec<f32> = (0..5)
        .flat_map(|iz| (0..5).map(move |ix| 1.0 * ix as f32 + 0.5 * iz as f32))
        .collect();

    for diagonal in [Diagonal::Rising, Diagonal::Falling] {
        for form in [
            TriangleForm::Barycentric,
            TriangleForm::Corner,
            TriangleForm::Origin,
        ] {
            let interp = HeightInterp::TwoTriangle {
                diagonal,
                tie: DiagonalTie::First,
                form,
            };
            let clamped = HeightGrid::new(frame, interp, 5, 5, samples.clone()).expect("clamped grid");
            let extrap = clamped.clone().with_edge_rule(EdgeRule::Extrapolate);

            assert_eq!(clamped.edge_rule(), EdgeRule::Clamp);
            assert_eq!(extrap.edge_rule(), EdgeRule::Extrapolate);

            // At (-2.5, 10.0): Extrapolate yields height 0.5 and normal.x = -0.19518003;
            // default Clamp yields height 1.0 and normal.x = -0.0.
            let h_extrap = extrap.base_height(-2.5, 10.0);
            let n_extrap = normal(extrap.base_gradient(-2.5, 10.0));
            assert_eq!(h_extrap, 0.5);
            assert_eq!(n_extrap[0].to_bits(), (-0.195_180_03_f32).to_bits());

            let h_clamp = clamped.base_height(-2.5, 10.0);
            let n_clamp = normal(clamped.base_gradient(-2.5, 10.0));
            assert_eq!(h_clamp, 1.0);
            assert_eq!(n_clamp[0].to_bits(), (-0.0_f32).to_bits());

            // Interior points agree bit for bit.
            assert_eq!(
                clamped.base_height(7.5, 12.5).to_bits(),
                extrap.base_height(7.5, 12.5).to_bits()
            );

            // Past the far +x and +z borders: Extrapolate continues linearly with non-zero slope.
            assert_eq!(clamped.base_height(22.5, 22.5), 6.0);
            assert_eq!(clamped.base_gradient(22.5, 22.5), [0.0, 0.0]);
            assert_eq!(extrap.base_height(22.5, 22.5), 6.75);
            assert_eq!(extrap.base_gradient(22.5, 22.5), [0.2, 0.1]);

            // Peak bound stays active for interior segments and disables off-map where an extended
            // plane can exceed every sample.
            assert!(extrap.peak_between([1.0, 0.0, 1.0], [19.0, 0.0, 19.0]).is_some());
            assert!(
                extrap
                    .peak_between([-2.5, 0.0, 10.0], [10.0, 0.0, 10.0])
                    .is_none()
            );
            assert!(extrap.peak_between([1.0, 0.0, 1.0], [22.5, 0.0, 10.0]).is_none());
            assert!(
                clamped
                    .peak_between([-2.5, 0.0, 10.0], [22.5, 0.0, 10.0])
                    .is_some()
            );

            // Mirror invariance: mirrored storage of the same surface agrees bit for bit.
            let mut mirrored_samples = vec![0.0; 25];
            for iz in 0..5 {
                for ix in 0..5 {
                    mirrored_samples[iz * 5 + (4 - ix)] = samples[iz * 5 + ix];
                }
            }
            let mirrored = HeightGrid::new(
                GridFrame {
                    mirror_x: true,
                    ..frame
                },
                interp,
                5,
                5,
                mirrored_samples,
            )
            .expect("mirrored grid")
            .with_edge_rule(EdgeRule::Extrapolate);
            for (x, z) in [(-2.5, 10.0), (22.5, 22.5), (-2.5, -2.5), (7.5, 12.5)] {
                assert_eq!(
                    extrap.base_height(x, z).to_bits(),
                    mirrored.base_height(x, z).to_bits()
                );
                assert_eq!(extrap.base_gradient(x, z), mirrored.base_gradient(x, z));
            }
        }
    }

    // Finite collision height fields reject unbounded extrapolated planes.
    let extrap = HeightGrid::new(frame, HeightInterp::two_triangle(Diagonal::Rising), 5, 5, samples)
        .expect("grid")
        .with_edge_rule(EdgeRule::Extrapolate);
    assert!(HeightField::from_grid(extrap).is_none());
}

#[test]
fn truncate_world_cell_rule_diverges_on_negative_world_coords_and_default_floors() {
    // Symmetric V-valley h(x) = |x| / 5 on a 5x5 centred grid spanning [-10, 10] x [-10, 10] at
    // spacing 5 m: sample columns along x are [2, 1, 0, 1, 2].
    let frame = GridFrame {
        origin: [-10.0, -10.0],
        spacing: 5.0,
        mirror_x: false,
        height_scale: Scale::IDENTITY,
        convention: GridConvention::SpanNMinus1,
    };
    let samples: Vec<f32> = (0..5)
        .flat_map(|_| (0..5).map(|ix| (ix as f32 - 2.0).abs()))
        .collect();

    let floor_grid = HeightGrid::new(frame, HeightInterp::two_triangle(Diagonal::Rising), 5, 5, samples)
        .expect("floor grid");
    let trunc_grid = floor_grid.clone().with_cell_rule(CellRule::TruncateWorld);

    assert_eq!(floor_grid.cell_rule(), CellRule::Floor);
    assert_eq!(trunc_grid.cell_rule(), CellRule::TruncateWorld);

    // At (-2.5, 2.5):
    // - Floor selects cell ix = 1 (u = +0.5) on the descending left slope -> +0.5.
    // - TruncateWorld selects cell ix = trunc(-2.5/5) - trunc(-10/5) = 2 (u = -0.5) on the
    //   ascending right slope -> -0.5.
    assert_eq!(floor_grid.base_height(-2.5, 2.5), 0.5);
    assert_eq!(trunc_grid.base_height(-2.5, 2.5), -0.5);

    // On non-negative world coordinates with integer-aligned origin, TruncateWorld matches Floor
    // bit for bit.
    for (x, z) in [(0.0, 0.0), (2.5, 2.5), (7.25, 8.5), (10.0, 10.0)] {
        assert_eq!(
            floor_grid.base_height(x, z).to_bits(),
            trunc_grid.base_height(x, z).to_bits()
        );
        assert_eq!(floor_grid.base_gradient(x, z), trunc_grid.base_gradient(x, z));
    }
}

#[test]
fn triangle_form_origin_evaluates_from_h00_and_matches_exact_ulps() {
    // 10x10 grid, spacing 5.0, origin [0, 0]. Cell (1, 8) spans x in [5, 10], z in [40, 45].
    // Point (6.706, 42.185997) lies in the second triangle (v > u) of Rising.
    let frame = GridFrame {
        origin: [0.0, 0.0],
        spacing: 5.0,
        mirror_x: false,
        height_scale: Scale::IDENTITY,
        convention: GridConvention::SpanNMinus1,
    };
    let (cols, rows) = (10, 10);
    let mut samples = vec![0.0_f32; cols * rows];
    samples[8 * cols + 1] = 30.6; // h00
    samples[8 * cols + 2] = 39.0; // h10
    samples[9 * cols + 1] = 38.0; // h01
    samples[9 * cols + 2] = 46.4; // h11

    let g_origin = HeightGrid::new(
        frame,
        HeightInterp::TwoTriangle {
            diagonal: Diagonal::Rising,
            tie: DiagonalTie::First,
            form: TriangleForm::Origin,
        },
        cols,
        rows,
        samples.clone(),
    )
    .expect("origin");
    let g_corner = HeightGrid::new(
        frame,
        HeightInterp::TwoTriangle {
            diagonal: Diagonal::Rising,
            tie: DiagonalTie::First,
            form: TriangleForm::Corner,
        },
        cols,
        rows,
        samples,
    )
    .expect("corner");

    let h_origin = g_origin.base_height(6.706, 42.185_997);
    let h_corner = g_corner.base_height(6.706, 42.185_997);
    assert_eq!(h_origin.to_bits(), 0x4212_ce30);
    assert_eq!(h_corner.to_bits(), 0x4212_ce31);

    // HeightField / eval_source_triangle_height matches HeightGrid bit for bit under Origin.
    let hf = HeightField::from_grid(g_origin.clone()).expect("height field");
    let cell_cols = cols - 1;
    let tri_id = (2 * (8 * cell_cols + 1) + 1) as u32;
    let tri = hf.triangle_by_id(tri_id).expect("tri");
    let u = (6.706 - 5.0) / 5.0;
    let v = (42.185_997 - 40.0) / 5.0;
    assert_eq!(
        eval_source_triangle_height(tri, true, 1, u, v, TriangleForm::Origin).to_bits(),
        h_origin.to_bits()
    );

    // Sweep 16000 interior points over a non-flat grid to verify Origin vs Corner diverge in the
    // last 1-2 ULPs on a non-empty subset while remaining within 2 ULPs everywhere.
    let (sc, sr) = (17, 17);
    let rough_samples: Vec<f32> = (0..sr)
        .flat_map(|iz| {
            (0..sc).map(move |ix| {
                let a = (ix as f32) * 3.7 + (iz as f32) * 5.3;
                let b = ((ix * 7 + iz * 13) % 19) as f32 * 0.4;
                10.0 + a + b
            })
        })
        .collect();
    let r_origin = HeightGrid::new(
        frame,
        HeightInterp::TwoTriangle {
            diagonal: Diagonal::Rising,
            tie: DiagonalTie::First,
            form: TriangleForm::Origin,
        },
        sc,
        sr,
        rough_samples.clone(),
    )
    .expect("rough origin");
    let r_corner = HeightGrid::new(
        frame,
        HeightInterp::TwoTriangle {
            diagonal: Diagonal::Rising,
            tie: DiagonalTie::First,
            form: TriangleForm::Corner,
        },
        sc,
        sr,
        rough_samples,
    )
    .expect("rough corner");

    let mut diff_count = 0usize;
    let mut max_ulp_diff = 0u32;
    for iz in 0..100 {
        for ix in 0..160 {
            let x = 0.13 + (ix as f32) * 0.49;
            let z = 0.17 + (iz as f32) * 0.77;
            let ho = r_origin.base_height(x, z).to_bits();
            let hc = r_corner.base_height(x, z).to_bits();
            if ho != hc {
                diff_count += 1;
                max_ulp_diff = max_ulp_diff.max(ho.abs_diff(hc));
            }
        }
    }
    assert!(
        diff_count > 100,
        "expected ULP differences between Origin and Corner, got {diff_count}"
    );
    assert!(
        max_ulp_diff <= 2,
        "expected <= 2 ULP difference, got {max_ulp_diff}"
    );
}

#[test]
fn corner_origin_and_both_diagonals_work_with_existing_fields() {
    // Corner-origin frame: origin = [10.0, 20.0] places sample (0, 0) directly at (10, 20) and
    // spans [10, 18] x [20, 28]. Saddle cell (h00=0, h10=0, h01=0, h11=10) splits differently on
    // Rising vs Falling diagonals at cell center (14, 24).
    let frame = GridFrame {
        origin: [10.0, 20.0],
        spacing: 8.0,
        mirror_x: false,
        height_scale: Scale::IDENTITY,
        convention: GridConvention::SpanNMinus1,
    };
    let samples = vec![0.0, 0.0, 0.0, 10.0];
    let rising = HeightGrid::new(
        frame,
        HeightInterp::two_triangle(Diagonal::Rising),
        2,
        2,
        samples.clone(),
    )
    .expect("rising");
    let falling = HeightGrid::new(
        frame,
        HeightInterp::two_triangle(Diagonal::Falling),
        2,
        2,
        samples,
    )
    .expect("falling");

    assert_eq!(rising.base_height(10.0, 20.0), 0.0);
    assert_eq!(rising.base_height(18.0, 28.0), 10.0);
    assert_eq!(rising.base_height(14.0, 24.0), 5.0);
    assert_eq!(falling.base_height(14.0, 24.0), 0.0);
}

// ================================================================================================
// Item 2: PeakBound top-only margin, configurable tile split size, and negative-side conservatism
// ================================================================================================

#[test]
fn peak_bound_top_only_margin_tile_split_and_exact_flat_bits() {
    // 100 m flat grid, rel = 1e-5, abs = 1e-3, tile_cells = 8:
    // - PeakMargin::TopOnly -> 100.002 (0x42c80106)
    // - PeakMargin::TopAndLowest (default) -> 100.003 (0x42c80189)
    let flat = HeightGrid::new(
        GridFrame::default(),
        HeightInterp::two_triangle(Diagonal::Rising),
        17,
        17,
        vec![100.0_f32; 17 * 17],
    )
    .expect("flat");

    let top_only = flat.clone().with_peak_bound(PeakBound::top_margin(8, 1e-5, 1e-3));
    let top_and_lowest = flat.clone().with_peak_bound(PeakBound {
        tile_cells: 8,
        pad_cells: 0,
        relative: 1e-5,
        absolute: 1e-3,
        margin: PeakMargin::TopAndLowest,
        negative_side_scale: 1.0,
    });
    let got_only = top_only
        .peak_between([1.0, 0.0, 1.0], [5.0, 0.0, 5.0])
        .expect("top-only");
    let got_both = top_and_lowest
        .peak_between([1.0, 0.0, 1.0], [5.0, 0.0, 5.0])
        .expect("top-and-lowest");
    assert_eq!(got_only.to_bits(), 0x42c8_0106);
    assert_eq!(got_both.to_bits(), 0x42c8_0189);

    // Finer tile split size (tile_cells = 4 vs default 8) isolates a distant spire at (6, 6) from
    // tile (0, 0) while keeping PeakBound::REGIA unchanged as the default.
    let mut samples = vec![10.0_f32; 17 * 17];
    samples[16 * 17 + 16] = -500.0;
    samples[6 * 17 + 6] = 100.0;
    let base = HeightGrid::new(GridFrame::default(), HeightInterp::Bilinear, 17, 17, samples).expect("grid");
    assert_eq!(*base.peak_bound(), PeakBound::REGIA);
    assert_eq!(base.peak_bound().negative_side_scale, 1.0);
    let default_want = (100.0_f32 + (100.0_f32 + 500.0_f32) * 1e-5_f32) + 1e-6_f32;
    assert_eq!(
        base.peak_between([0.5, 0.0, 0.5], [1.5, 0.0, 1.5]),
        Some(default_want)
    );

    let tight = base.with_peak_bound(PeakBound::top_margin(4, 1e-5, 1e-3));
    assert_eq!(tight.peaks().cols(), 4);
    assert_eq!(tight.peaks().maxima().len(), 16);
    let tight_want = (10.0_f32 + 10.0_f32 * 1e-5_f32) + 1e-3_f32;
    assert_eq!(
        tight
            .peak_between([0.5, 0.0, 0.5], [1.5, 0.0, 1.5])
            .expect("tight")
            .to_bits(),
        tight_want.to_bits()
    );
}

#[test]
fn peak_bound_negative_side_scale_and_truncate_world_conservatism_sweep() {
    // Verify negative_side_scale scales margin on negative coordinates under TruncateWorld (3x)
    // while leaving positive coordinates and Floor unaffected.
    let frame = GridFrame {
        origin: [-40.0, -40.0],
        spacing: 5.0,
        mirror_x: false,
        height_scale: Scale::IDENTITY,
        convention: GridConvention::SpanNMinus1,
    };
    let flat = HeightGrid::new(
        frame,
        HeightInterp::two_triangle(Diagonal::Rising),
        17,
        17,
        vec![100.0_f32; 17 * 17],
    )
    .expect("flat")
    .with_cell_rule(CellRule::TruncateWorld)
    .with_peak_bound(PeakBound::top_margin(8, 1e-5, 1e-3).with_negative_side_scale(3.0));

    let pos_peak = flat
        .peak_between([2.0, 0.0, 2.0], [12.0, 0.0, 12.0])
        .expect("pos peak");
    let neg_peak = flat
        .peak_between([-12.0, 0.0, -12.0], [-2.0, 0.0, -2.0])
        .expect("neg peak");
    assert_eq!(pos_peak.to_bits(), 0x42c8_0106); // 100.002
    assert!((neg_peak - 100.006).abs() < 1e-5, "got {neg_peak}");
    assert!(neg_peak > pos_peak);

    // Exhaustive conservatism sweep over negative x and z under CellRule::TruncateWorld across
    // multiple terrain shapes, diagonals, triangle forms, bilinear modes, and negative_side_scale
    // values (1.0 and 3.0): peak_between(a, b) must never fall below base_height(p.x, p.z).
    let (cols, rows): (usize, usize) = (17, 17);
    let terrains: [Vec<f32>; 4] = [
        // 1. V-valley across origin
        (0..rows)
            .flat_map(|iz| {
                (0..cols).map(move |ix| {
                    let dx = (ix as f32 - 8.0).abs();
                    let dz = (iz as f32 - 8.0).abs();
                    dx * 2.5 + dz * 1.25
                })
            })
            .collect(),
        // 2. Inverted ridge / central peak (worst case for negative u/v extrapolation)
        (0..rows)
            .flat_map(|iz| {
                (0..cols).map(move |ix| {
                    let dx = (ix as f32 - 8.0).abs();
                    let dz = (iz as f32 - 8.0).abs();
                    80.0 - dx * 6.0 - dz * 4.0
                })
            })
            .collect(),
        // 3. Sharp checkerboard spikes
        (0..rows)
            .flat_map(|iz| {
                (0..cols).map(move |ix| {
                    if (ix + iz).is_multiple_of(2) {
                        50.0 + (ix as f32) * 1.3
                    } else {
                        -25.0 - (iz as f32) * 0.9
                    }
                })
            })
            .collect(),
        // 4. Deterministic rough terrain with steep steps and cliffs
        (0..rows)
            .flat_map(|iz| {
                (0..cols).map(move |ix| {
                    let h = ((ix * 37 + iz * 73 + ix * iz * 11) % 97) as f32;
                    h * 2.0 - 60.0
                })
            })
            .collect(),
    ];

    let interps = [
        HeightInterp::TwoTriangle {
            diagonal: Diagonal::Rising,
            tie: DiagonalTie::First,
            form: TriangleForm::Origin,
        },
        HeightInterp::TwoTriangle {
            diagonal: Diagonal::Rising,
            tie: DiagonalTie::Second,
            form: TriangleForm::Corner,
        },
        HeightInterp::TwoTriangle {
            diagonal: Diagonal::Falling,
            tie: DiagonalTie::First,
            form: TriangleForm::Barycentric,
        },
        HeightInterp::TwoTriangle {
            diagonal: Diagonal::CheckerRising,
            tie: DiagonalTie::First,
            form: TriangleForm::Origin,
        },
        HeightInterp::Bilinear,
        HeightInterp::BilinearDiff,
    ];

    let segments: [([f32; 2], [f32; 2]); 12] = [
        ([-39.9, -39.9], [-0.1, -0.1]),
        ([-22.5, -17.5], [-2.5, -2.5]),
        ([-7.4, -7.4], [-0.01, -0.01]),
        ([-15.0, -5.0], [-5.0, -15.0]),
        ([-38.0, 2.5], [-1.0, 14.0]),
        ([2.5, -38.0], [14.0, -1.0]),
        ([-12.3, -8.7], [6.4, 9.1]),
        ([-4.99, -4.99], [-0.001, -0.001]),
        ([-20.0, -20.0], [-19.99, -19.99]),
        ([-30.1, -10.2], [-29.8, -9.9]),
        ([-1.25, -27.5], [1.25, -22.5]),
        ([-40.0, -40.0], [40.0, 40.0]),
    ];

    for samples in &terrains {
        for &interp in &interps {
            for neg_scale in [1.0_f32, 3.0_f32] {
                let grid = HeightGrid::new(frame, interp, cols, rows, samples.clone())
                    .expect("grid")
                    .with_cell_rule(CellRule::TruncateWorld)
                    .with_peak_bound(
                        PeakBound::top_margin(8, 1e-5, 1e-3).with_negative_side_scale(neg_scale),
                    );
                for &(a2, b2) in &segments {
                    let a = [a2[0], 0.0, a2[1]];
                    let b = [b2[0], 0.0, b2[1]];
                    let peak = grid.peak_between(a, b).expect("finite interior segment");
                    for step in 0..=40 {
                        let t = step as f32 / 40.0;
                        let x = a2[0] + (b2[0] - a2[0]) * t;
                        let z = a2[1] + (b2[1] - a2[1]) * t;
                        let h = grid.base_height(x, z);
                        assert!(
                            peak >= h,
                            "peak {peak} cut surface {h} at ({x}, {z}) on segment {a2:?}->{b2:?} \
                             (interp={interp:?}, neg_scale={neg_scale})"
                        );
                    }
                }
            }
        }
    }
}

// ================================================================================================
// Item 3: Damage curve mass parameter
// ================================================================================================

#[test]
fn impact_damage_mass_parameter_changes_damage_and_default_keeps_today() {
    // Quadratic curve: nominal_mass 1500, factor 0.25, divisor 10000, speed 20 m/s.
    // Default (Nominal) scores 15 for every striker mass; Striker / eval_with_mass scores:
    // 1000 kg -> 10, 1750 kg -> 17, 4000 kg -> 40.
    let default_dmg = ImpactDamageParams::hover_quadratic();
    assert_eq!(default_dmg.mass_source, ImpactDamageMass::Nominal);
    let striker_dmg = default_dmg.with_mass_source(ImpactDamageMass::Striker);

    for (striker_mass, expected_with_striker) in [(1000.0_f32, 10.0_f32), (1750.0, 17.0), (4000.0, 40.0)] {
        assert_eq!(
            default_dmg.eval_moving_contact_with_mass(20.0, 1500.0, striker_mass),
            15.0
        );
        assert_eq!(
            striker_dmg.eval_moving_contact_with_mass(20.0, 1500.0, striker_mass),
            expected_with_striker
        );
        assert_eq!(
            default_dmg.moving_contact.eval_with_mass(20.0, striker_mass),
            expected_with_striker
        );
    }

    assert_eq!(default_dmg.eval_static_contact(20.0), 22.0);
    assert_eq!(default_dmg.eval_foot_contact(20.0), 150.0);

    // Parameterized nominal mass constructor reproduces default at 1500 kg and changes at 3000 kg.
    assert_eq!(
        ImpactDamageParams::hover_quadratic_with_mass(ImpactDamageParams::DEFAULT_QUADRATIC_MASS),
        default_dmg
    );
    let heavy_nominal = ImpactDamageParams::hover_quadratic_with_mass(3000.0);
    assert_eq!(heavy_nominal.eval_moving_contact(20.0), 30.0);
    assert_eq!(heavy_nominal.eval_static_contact(20.0), 45.0);
    assert_eq!(heavy_nominal.eval_foot_contact(20.0), 300.0);

    // Fixed mass override on ImpactDamageParams.
    let fixed_override = default_dmg.with_mass_source(ImpactDamageMass::Fixed(3000.0));
    assert_eq!(fixed_override.eval_moving_contact(20.0), 30.0);
    assert_eq!(fixed_override.eval_static_contact(20.0), 45.0);

    // End-to-end HullSatSolver check with two colliding bodies.
    let run_pair = |mass_a: f32, mass_b: f32, mass_source: ImpactDamageMass| -> Vec<(u32, f32)> {
        let mut bodies = [
            HullSatBody::new(
                id(1),
                Vec3::new(0.0, 1.0, -1.0),
                Basis3::IDENTITY,
                ColliderShape::Sphere { radius: 2.0 },
                mass_a,
                true,
                HullSatMeta {
                    team: 1,
                    ..HullSatMeta::default()
                },
            ),
            HullSatBody::new(
                id(2),
                Vec3::new(0.0, 1.0, 1.0),
                Basis3::IDENTITY,
                ColliderShape::Sphere { radius: 2.0 },
                mass_b,
                true,
                HullSatMeta {
                    team: 2,
                    ..HullSatMeta::default()
                },
            ),
        ];
        bodies[0].velocity = Vec3::new(0.0, 0.0, 20.0);
        bodies[1].velocity = Vec3::new(0.0, 0.0, -20.0);
        let mut params = HullSatParams::hover_legacy();
        params.impact_damage.mass_source = mass_source;
        let mut solver = HullSatSolver::new();
        let hulls = HullRegistry::new();
        let mut events = Vec::new();
        solver
            .solve(
                HullSatWorld {
                    bodies: &mut bodies,
                    hulls: &hulls,
                    statics: &NoStatics,
                    tick: 1,
                    allow: None,
                },
                &params,
                &mut events,
            )
            .expect("solve");
        solver
            .damages()
            .iter()
            .map(|d| (d.body.index, d.damage))
            .collect()
    };

    assert_eq!(
        run_pair(3000.0, 3000.0, ImpactDamageMass::Nominal),
        vec![(1, 21.0), (2, 21.0)]
    );
    assert_eq!(
        run_pair(3000.0, 3000.0, ImpactDamageMass::Striker),
        vec![(1, 43.0), (2, 43.0)]
    );
    assert_eq!(
        run_pair(3000.0, 3000.0, ImpactDamageMass::SelfMass),
        vec![(1, 43.0), (2, 43.0)]
    );
    assert_eq!(
        run_pair(3000.0, 3000.0, ImpactDamageMass::Fixed(3000.0)),
        vec![(1, 43.0), (2, 43.0)]
    );

    // Asymmetric 600 kg vs 3000 kg: SelfMass vs Striker swap which body's mass scales each side
    // (absent entry means 0 HP damage).
    let damage_of = |list: &[(u32, f32)], body_id: u32| -> f32 {
        list.iter()
            .find(|&&(id, _)| id == body_id)
            .map_or(0.0, |&(_, d)| d)
    };
    let self_pair = run_pair(600.0, 3000.0, ImpactDamageMass::SelfMass);
    let striker_pair = run_pair(600.0, 3000.0, ImpactDamageMass::Striker);
    assert!(damage_of(&striker_pair, 1) > damage_of(&self_pair, 1));
    assert!(damage_of(&striker_pair, 2) < damage_of(&self_pair, 2));

    // Ground impact scoring with explicit body mass.
    let mut solver = HullSatSolver::new();
    let mut land_params = ImpactDamageParams::hover_quadratic().with_mass_source(ImpactDamageMass::Striker);
    land_params.hover_landing_damage = true;
    assert_eq!(
        solver.record_ground_impact_with_mass(
            id(9),
            GroundImpactKind::HardLanding,
            20.0,
            0.0,
            3000.0,
            &land_params,
        ),
        45.0
    );
    assert_eq!(
        solver.record_ground_impact_with_mass(
            id(9),
            GroundImpactKind::HardLanding,
            20.0,
            0.0,
            1500.0,
            &land_params,
        ),
        22.0
    );
}

// ================================================================================================
// Item 5: Grid scale divide form (Scale::Div vs Scale::Mul) across all 4096 raws
// ================================================================================================

#[test]
fn grid_scale_div_performs_ieee_division_across_all_4096_raws_and_default_mul_is_unchanged() {
    // 64 x 64 grid holding every raw integer 0..4096.
    let samples: Vec<f32> = (0..4096).map(|r| r as f32).collect();
    let g_div = HeightGrid::new(
        GridFrame {
            height_scale: Scale::Div(10.0),
            ..GridFrame::default()
        },
        HeightInterp::Bilinear,
        64,
        64,
        samples.clone(),
    )
    .expect("div grid");
    let g_mul = HeightGrid::new(
        GridFrame {
            height_scale: Scale::Mul(0.1_f32),
            ..GridFrame::default()
        },
        HeightInterp::Bilinear,
        64,
        64,
        samples,
    )
    .expect("mul grid");

    let mut diff_count = 0usize;
    for raw in 0..4096usize {
        let (ix, iz) = (raw % 64, raw / 64);
        let div_bits = g_div.sample(ix, iz).to_bits();
        let mul_bits = g_mul.sample(ix, iz).to_bits();
        assert_eq!(div_bits, (raw as f32 / 10.0_f32).to_bits());
        assert_eq!(mul_bits, (raw as f32 * 0.1_f32).to_bits());
        if div_bits != mul_bits {
            diff_count += 1;
        }
    }
    assert_eq!(diff_count, 818);
    assert_eq!(g_div.sample(9, 0).to_bits(), 0x3f66_6666);
    assert_eq!(g_mul.sample(9, 0).to_bits(), 0x3f66_6667);

    // Default frame uses Scale::IDENTITY (Scale::Mul(1.0)), preserving raw samples bit for bit.
    assert_eq!(GridFrame::default().height_scale, Scale::Mul(1.0));
    let g_default =
        HeightGrid::new(GridFrame::default(), HeightInterp::Bilinear, 2, 2, vec![9.0; 4]).expect("default");
    assert_eq!(g_default.sample(0, 0).to_bits(), 9.0_f32.to_bits());

    // Height edits invert Scale::Div by multiplying back to raw units.
    let mut editable = HeightGrid::new(
        GridFrame {
            height_scale: Scale::Div(10.0),
            ..GridFrame::default()
        },
        HeightInterp::Bilinear,
        5,
        5,
        vec![0.0; 25],
    )
    .expect("editable");
    let dirty = cone_dig(&mut editable, 2, 2, 2, 2000, &HeightEditLimits::compat_fixture());
    assert!(!dirty.is_empty());
    assert_eq!(editable.raw_samples()[2 * 5 + 2], -20.0);
    assert_eq!(editable.sample(2, 2), -2.0);
    let before_ring = editable.sample(1, 1);
    let raised = ring_raise(
        &mut editable,
        2,
        2,
        1,
        1,
        2000,
        &HeightEditLimits::compat_fixture(),
    );
    assert!(raised.contains(&(1, 1)));
    assert_eq!(editable.sample(1, 1), before_ring + 0.5);
}

// ================================================================================================
// StateHash sensitivity and DetState round-trip / migration
// ================================================================================================

#[test]
fn state_hash_distinguishes_every_new_option_and_snapshots_round_trip() {
    let base = HeightGrid::new(
        GridFrame::default(),
        HeightInterp::two_triangle(Diagonal::Rising),
        4,
        4,
        (0..16).map(|i| i as f32).collect(),
    )
    .expect("base");
    let h_base = base.state_hash();

    let g_extrap = base.clone().with_edge_rule(EdgeRule::Extrapolate);
    let g_trunc = base.clone().with_cell_rule(CellRule::TruncateWorld);
    let g_origin_form = HeightGrid::new(
        GridFrame::default(),
        HeightInterp::TwoTriangle {
            diagonal: Diagonal::Rising,
            tie: DiagonalTie::First,
            form: TriangleForm::Origin,
        },
        4,
        4,
        (0..16).map(|i| i as f32).collect(),
    )
    .expect("origin form");
    let g_top_only = base.clone().with_peak_bound(PeakBound {
        margin: PeakMargin::TopOnly,
        ..PeakBound::REGIA
    });
    let g_neg_scale = base.clone().with_peak_bound(PeakBound {
        negative_side_scale: 3.0,
        ..PeakBound::REGIA
    });
    let g_div = HeightGrid::new(
        GridFrame {
            height_scale: Scale::Div(1.0),
            ..GridFrame::default()
        },
        HeightInterp::two_triangle(Diagonal::Rising),
        4,
        4,
        (0..16).map(|i| i as f32).collect(),
    )
    .expect("div");

    assert_ne!(h_base, g_extrap.state_hash());
    assert_ne!(h_base, g_trunc.state_hash());
    assert_ne!(h_base, g_origin_form.state_hash());
    assert_ne!(h_base, g_top_only.state_hash());
    assert_ne!(h_base, g_neg_scale.state_hash());
    assert_ne!(h_base, g_div.state_hash());

    // Combined v3 HeightGrid round-trip (with Origin form, Extrapolate, TruncateWorld, TopOnly,
    // negative_side_scale = 3.0, Scale::Div).
    let combined = HeightGrid::new(
        GridFrame {
            height_scale: Scale::Div(10.0),
            ..GridFrame::default()
        },
        HeightInterp::TwoTriangle {
            diagonal: Diagonal::Rising,
            tie: DiagonalTie::First,
            form: TriangleForm::Origin,
        },
        4,
        4,
        (0..16).map(|i| i as f32).collect(),
    )
    .expect("combined")
    .with_edge_rule(EdgeRule::Extrapolate)
    .with_cell_rule(CellRule::TruncateWorld)
    .with_peak_bound(PeakBound::top_margin(2, 1e-5, 1e-3).with_negative_side_scale(3.0));
    let bytes = state::snapshot(&combined, 42).expect("snapshot grid");
    let (tick, restored): (u64, HeightGrid) = state::restore(&bytes).expect("restore grid");
    assert_eq!(tick, 42);
    assert_eq!(restored, combined);
    assert_eq!(restored.state_hash(), combined.state_hash());

    // v3 HeightField round-trip with Scale::Div, Origin form, TruncateWorld, and PeakMargin::TopOnly.
    let hf_grid = HeightGrid::new(
        GridFrame {
            height_scale: Scale::Div(10.0),
            ..GridFrame::default()
        },
        HeightInterp::TwoTriangle {
            diagonal: Diagonal::Rising,
            tie: DiagonalTie::First,
            form: TriangleForm::Origin,
        },
        4,
        4,
        (0..16).map(|i| i as f32).collect(),
    )
    .expect("hf_grid")
    .with_cell_rule(CellRule::TruncateWorld)
    .with_peak_bound(PeakBound::top_margin(2, 1e-5, 1e-3).with_negative_side_scale(3.0));
    let hf = HeightField::from_grid(hf_grid).expect("height field");
    let hf_bytes = state::snapshot(&hf, 7).expect("snapshot hf");
    let (hf_tick, hf_back): (u64, HeightField) = state::restore(&hf_bytes).expect("restore hf");
    assert_eq!(hf_tick, 7);
    assert_eq!(hf_back, hf);

    // ImpactDamageParams and HullSatParams hash and v2 round-trip.
    let dmg_base = ImpactDamageParams::hover_quadratic();
    let dmg_self = dmg_base.with_mass_source(ImpactDamageMass::SelfMass);
    let dmg_fixed = dmg_base.with_mass_source(ImpactDamageMass::Fixed(2400.0));
    let dmg_striker = dmg_base.with_mass_source(ImpactDamageMass::Striker);
    assert_ne!(dmg_base.state_hash(), dmg_self.state_hash());
    assert_ne!(dmg_base.state_hash(), dmg_fixed.state_hash());
    assert_ne!(dmg_base.state_hash(), dmg_striker.state_hash());
    assert_ne!(dmg_self.state_hash(), dmg_striker.state_hash());

    let mut sat = HullSatParams::hover_legacy();
    sat.impact_damage = dmg_striker;
    let sat_bytes = state::snapshot(&sat, 11).expect("snapshot sat");
    let (sat_tick, sat_back): (u64, HullSatParams) = state::restore(&sat_bytes).expect("restore sat");
    assert_eq!(sat_tick, 11);
    assert_eq!(sat_back, sat);
}

#[test]
fn migrators_upgrade_previous_snapshot_versions_and_restore_rejects_stale() {
    // Build a genuine v2 HeightGrid frame body (pre-Scale/CellRule/PeakMargin/negative_side_scale).
    let expected_grid = HeightGrid::new(
        GridFrame {
            origin: [-8.0, 4.0],
            spacing: 2.0,
            mirror_x: true,
            height_scale: Scale::Mul(0.5),
            convention: GridConvention::SpanN,
        },
        HeightInterp::two_triangle(Diagonal::Falling),
        3,
        2,
        vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0],
    )
    .expect("grid")
    .with_peak_bound(PeakBound {
        tile_cells: 4,
        pad_cells: 1,
        relative: 2e-5,
        absolute: 1e-4,
        margin: PeakMargin::TopAndLowest,
        negative_side_scale: 1.0,
    });

    let mut v2_body = DetWriter::new();
    v2_body.f32(-8.0);
    v2_body.f32(4.0);
    v2_body.f32(2.0);
    v2_body.bool(true);
    v2_body.f32(0.5);
    v2_body.u8(1); // SpanN
    v2_body.u8(1); // TwoTriangle
    v2_body.u8(Diagonal::Falling as u8);
    v2_body.u8(DiagonalTie::First as u8);
    v2_body.u8(TriangleForm::Barycentric as u8);
    v2_body.u8(0); // Clamp
    v2_body.u32(4);
    v2_body.u32(1);
    v2_body.f32(2e-5);
    v2_body.f32(1e-4);
    v2_body.u32(3);
    v2_body.u32(2);
    for s in [1.0_f32, 2.0, 3.0, 4.0, 5.0, 6.0] {
        v2_body.f32(s);
    }
    v2_body.length(0); // cell_holes
    v2_body.u8(0); // MinWithGrid
    v2_body.length(0); // patches
    let v2_frame =
        state::frame(SnapshotKind::State, HeightGrid::STATE_TAG, 2, 99, v2_body).expect("v2 grid frame");

    assert_eq!(
        state::restore::<HeightGrid>(&v2_frame)
            .expect_err("v2 must be rejected")
            .code(),
        "bad_version"
    );
    let v3_frame = upgrade_height_grid_snapshot(&v2_frame).expect("migrate grid v2->v3");
    let (tick, migrated_grid): (u64, HeightGrid) = state::restore(&v3_frame).expect("restore migrated grid");
    assert_eq!(tick, 99);
    assert_eq!(migrated_grid, expected_grid);

    // Build a genuine v1 ImpactDamageParams frame and migrate v1 -> v2.
    let expected_dmg = ImpactDamageParams::hover_quadratic();
    let mut dmg_v1 = DetWriter::new();
    expected_dmg.moving_contact.save(&mut dmg_v1);
    expected_dmg.static_contact.save(&mut dmg_v1);
    expected_dmg.foot_contact.save(&mut dmg_v1);
    expected_dmg.terrain_hit.save(&mut dmg_v1);
    expected_dmg.hard_landing.save(&mut dmg_v1);
    dmg_v1.bool(expected_dmg.hover_landing_damage);
    dmg_v1.bool(expected_dmg.friendly_fire_moving);
    dmg_v1.bool(expected_dmg.score_floor_clamp);
    let dmg_v1_frame = state::frame(SnapshotKind::State, ImpactDamageParams::STATE_TAG, 1, 17, dmg_v1)
        .expect("v1 dmg frame");
    assert_eq!(
        state::restore::<ImpactDamageParams>(&dmg_v1_frame)
            .expect_err("v1 must be rejected")
            .code(),
        "bad_version"
    );
    let dmg_v2_frame = ImpactDamageParams::migrate_v1_to_v2(&dmg_v1_frame).expect("migrate dmg v1->v2");
    let (dmg_tick, migrated_dmg): (u64, ImpactDamageParams) =
        state::restore(&dmg_v2_frame).expect("restore migrated dmg");
    assert_eq!(dmg_tick, 17);
    assert_eq!(migrated_dmg, expected_dmg);

    // Build a genuine v1 HullSatParams frame and migrate v1 -> v2.
    let expected_sat = HullSatParams::hover_legacy();
    let mut sat_v1 = DetWriter::new();
    expected_sat.step.save(&mut sat_v1);
    expected_sat.moving.save(&mut sat_v1);
    expected_sat.fixed.save(&mut sat_v1);
    expected_sat.foot.save(&mut sat_v1);
    sat_v1.f32(expected_sat.foot_rest_speed);
    expected_sat.relief.save(&mut sat_v1);
    expected_sat.sweep.save(&mut sat_v1);
    sat_v1.bool(expected_sat.sweep_enabled);
    sat_v1.bool(true);
    expected_sat.head_on_cone.expect("cone").save(&mut sat_v1);
    expected_sat.impact_damage.moving_contact.save(&mut sat_v1);
    expected_sat.impact_damage.static_contact.save(&mut sat_v1);
    expected_sat.impact_damage.foot_contact.save(&mut sat_v1);
    expected_sat.impact_damage.terrain_hit.save(&mut sat_v1);
    expected_sat.impact_damage.hard_landing.save(&mut sat_v1);
    sat_v1.bool(expected_sat.impact_damage.hover_landing_damage);
    sat_v1.bool(expected_sat.impact_damage.friendly_fire_moving);
    sat_v1.bool(expected_sat.impact_damage.score_floor_clamp);
    sat_v1.f32(expected_sat.dt);
    let sat_v1_frame =
        state::frame(SnapshotKind::State, HullSatParams::STATE_TAG, 1, 23, sat_v1).expect("v1 sat frame");
    assert_eq!(
        state::restore::<HullSatParams>(&sat_v1_frame)
            .expect_err("v1 sat must be rejected")
            .code(),
        "bad_version"
    );
    let sat_v2_frame = HullSatParams::migrate_v1_to_v2(&sat_v1_frame).expect("migrate sat v1->v2");
    let (sat_tick, migrated_sat): (u64, HullSatParams) =
        state::restore(&sat_v2_frame).expect("restore migrated sat");
    assert_eq!(sat_tick, 23);
    assert_eq!(migrated_sat, expected_sat);
}

#[test]
fn grid_extension_block_is_written_only_for_non_default_options() {
    let grid = |height_scale| {
        HeightGrid::new(
            GridFrame {
                height_scale,
                ..GridFrame::default()
            },
            HeightInterp::Bilinear,
            2,
            2,
            vec![0.0, 1.0, 2.0, 3.0],
        )
        .expect("grid")
    };
    let body = |g: &HeightGrid| {
        let mut w = DetWriter::new();
        g.save(&mut w);
        w.into_bytes().expect("grid body")
    };
    let plain = body(&grid(Scale::Mul(4.0)));
    let extended = body(&grid(Scale::Div(4.0)));
    // Origin (8), spacing (4), mirror (1) and scale (4) come before the convention byte.
    const CONVENTION: usize = 17;
    assert_eq!(plain[CONVENTION] & 0x80, 0);
    assert_eq!(extended[CONVENTION] & 0x80, 0x80);
    assert_eq!(extended.len(), plain.len() + 7);

    // A block that holds only defaults is not the canonical form of any grid.
    let mut defaults_only = DetWriter::new();
    defaults_only.f32(0.0);
    defaults_only.f32(0.0);
    defaults_only.f32(1.0);
    defaults_only.bool(false);
    defaults_only.f32(1.0);
    defaults_only.u8(plain[CONVENTION] | 0x80);
    defaults_only.u8(0);
    defaults_only.u8(0);
    defaults_only.u8(0);
    defaults_only.f32(1.0);
    let frame = state::frame(SnapshotKind::State, HeightGrid::STATE_TAG, 3, 0, defaults_only).expect("frame");
    assert_eq!(
        state::restore::<HeightGrid>(&frame)
            .expect_err("a defaults-only block must be rejected")
            .code(),
        "bad_value"
    );
}
