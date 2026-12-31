// SPDX-License-Identifier: MPL-2.0
//! Bake-time heightfield carving behavior and collision integration.

use regia_phys_core::float::{det_max, det_min};
use regia_phys_core::geom::height::{Diagonal, GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tri_source::TriangleSource;
use regia_phys_core::geom::tris::{StaticTriSet, height_on_tri};
use regia_phys_core::tools::cave_carve::{CarveError, HeightQuantizer, split_shell};
use regia_phys_core::tools::cave_carve::{CarveParams, IdentityQuantizer, carve};
use regia_phys_core::{Mode, StateHash};

type Tri = [[f32; 3]; 3];

fn flat(h: f32) -> HeightGrid {
    HeightGrid::new(
        GridFrame {
            spacing: 40.0,
            mirror_x: true,
            ..GridFrame::default()
        },
        HeightInterp::two_triangle(Diagonal::Rising),
        32,
        32,
        vec![h; 32 * 32],
    )
    .expect("valid grid")
}

fn partner_fixture() -> CarveParams {
    CarveParams {
        raise_min: 1.0,
        hollow_min: 3.0,
        mouth_headroom: 4.0,
        top_min_ny: 0.05,
        edge_slack: 1e-5,
        normal_epsilon: 1e-9,
        segment_epsilon: 1e-9,
        clip_area_sq_min: 1e-8,
        ..CarveParams::default()
    }
}

struct PartnerQuantizer;

impl HeightQuantizer for PartnerQuantizer {
    fn raw_sample(&self, height: f32, height_scale: regia_phys_core::geom::height::Scale) -> f32 {
        let sample = regia_phys_core::float::det_max(height * 10.0 + 0.5, 0.0) as u32;
        height_scale.invert(sample as f32 / 10.0)
    }
}

fn quad(a: f32, b: f32, y: f32, down: bool) -> Vec<Tri> {
    let t = vec![
        [[a, y, a], [a, y, b], [b, y, b]],
        [[a, y, a], [b, y, b], [b, y, a]],
    ];
    t.into_iter()
        .map(|t| if down { [t[0], t[2], t[1]] } else { t })
        .collect()
}

#[test]
fn a_slab_without_a_roof_is_solid_rock() {
    let map = flat(10.0);
    let original = map.state_hash();
    let c = carve(
        Mode::Strict,
        &map,
        &quad(320.0, 800.0, 40.0, false),
        &[],
        &[],
        &partner_fixture(),
        &PartnerQuantizer,
    )
    .expect("carve");
    let m = c.map.expect("raised");
    assert_eq!(m.sample(21, 10), 40.0);
    assert_eq!(m.sample(1, 30), 10.0);
    assert!(c.floors.is_empty() && c.walls.is_empty() && c.holes.is_empty());
    assert_eq!(map.state_hash(), original);
}

#[test]
fn a_shell_with_a_roof_opens_on_low_ground() {
    let c = carve(
        Mode::Strict,
        &flat(10.0),
        &quad(320.0, 800.0, 40.0, false),
        &quad(320.0, 800.0, 30.0, true),
        &[],
        &partner_fixture(),
        &PartnerQuantizer,
    )
    .expect("carve");
    assert!(c.map.is_some() && !c.floors.is_empty() && !c.holes.is_empty());
    assert_eq!(c.counts.0, 13 * 13);
    assert!(c.raised.iter().all(|r| r.before == 10.0 && r.after == 40.0));
    assert!(c.walls.iter().any(|t| {
        let a = t[1];
        let b = t[0];
        let d = t[2];
        (a[2] - b[2]) * (d[0] - b[0]) - (a[0] - b[0]) * (d[2] - b[2]) < 0.0
    }));
}

#[test]
fn every_diagonal_mouth_has_a_complete_lintel() {
    let diamond = |y, down| {
        let (c, r) = (560.0, 240.0);
        let (n, e, s, w) = ([c, y, c + r], [c + r, y, c], [c, y, c - r], [c - r, y, c]);
        vec![[s, n, e], [s, w, n]]
            .into_iter()
            .map(|t| if down { [t[0], t[2], t[1]] } else { t })
            .collect::<Vec<Tri>>()
    };
    let c = carve(
        Mode::Strict,
        &flat(10.0),
        &diamond(40.0, false),
        &diamond(30.0, true),
        &[],
        &partner_fixture(),
        &PartnerQuantizer,
    )
    .expect("carve");
    assert!(!c.holes.is_empty() && !c.lintels.is_empty());
    for h in &c.holes {
        let x0 = h.iter().map(|p| p[0]).fold(f32::MAX, det_min);
        let x1 = h.iter().map(|p| p[0]).fold(f32::MIN, det_max);
        let z0 = h.iter().map(|p| p[1]).fold(f32::MAX, det_min);
        let z1 = h.iter().map(|p| p[1]).fold(f32::MIN, det_max);
        for i in 0..8 {
            for j in 0..8 {
                let x = x0 + (i as f32 + 0.5) * (x1 - x0) / 8.0;
                let z = z0 + (j as f32 + 0.5) * (z1 - z0) / 8.0;
                assert!(
                    c.lintels
                        .iter()
                        .filter_map(|t| height_on_tri(t[0], t[1], t[2], x, z, 0.0))
                        .any(|y| (y - 30.0).abs() < 0.01),
                    "lintel at {x},{z}"
                );
            }
        }
    }
    assert!(c.lintels.iter().all(|t| c.walls.contains(t)));
}

#[test]
fn a_top_below_ground_raises_nothing() {
    let c = carve(
        Mode::Strict,
        &flat(50.0),
        &quad(0.0, 400.0, 20.0, false),
        &[],
        &[],
        &partner_fixture(),
        &PartnerQuantizer,
    )
    .expect("carve");
    assert!(c.map.is_none() && c.floors.is_empty() && c.holes.is_empty());
}

#[test]
fn cold_and_prewarmed_carves_merge_with_equal_collision_and_fingerprint() {
    let map = flat(10.0);
    let base = StaticTriSet::new(&[], &[]).expect("empty");
    let make = || {
        carve(
            Mode::Strict,
            &map,
            &quad(320.0, 800.0, 40.0, false),
            &quad(320.0, 800.0, 30.0, true),
            &[],
            &partner_fixture(),
            &PartnerQuantizer,
        )
        .expect("carve")
    };
    let cold = make().merge_into(&base).expect("merge");
    let _warm = make().merge_into(&base).expect("warm");
    let hot = make().merge_into(&base).expect("merge");
    assert_eq!(cold.fingerprint(), base.fingerprint());
    assert_eq!(cold.state_hash(), hot.state_hash());
    assert_eq!(cold.highest_floor(560.0, 560.0, 20.0).map(|h| h.0), Some(10.0));
    assert!(
        cold.segment_hit([560.0, 20.0, 560.0], [0.0, 30.0, 0.0], &mut Vec::new())
            .is_some()
    );
}

#[test]
fn every_cell_uses_the_height_grids_own_triangle_enumeration() {
    for mirror_x in [false, true] {
        for diagonal in [
            Diagonal::Rising,
            Diagonal::Falling,
            Diagonal::CheckerRising,
            Diagonal::CheckerFalling,
        ] {
            let frame = GridFrame {
                origin: [-16.0, 8.0],
                spacing: 2.0,
                mirror_x,
                height_scale: regia_phys_core::geom::height::Scale::Mul(0.5),
                ..GridFrame::default()
            };
            let map = HeightGrid::new(
                frame,
                HeightInterp::two_triangle(diagonal),
                7,
                6,
                (0..42).map(|i| (i % 7) as f32 * 0.125).collect(),
            )
            .expect("grid");
            let make_quad = |y, down| {
                let t = vec![
                    [[-16.0, y, 8.0], [-16.0, y, 18.0], [-4.0, y, 18.0]],
                    [[-16.0, y, 8.0], [-4.0, y, 18.0], [-4.0, y, 8.0]],
                ];
                t.into_iter()
                    .map(|t| if down { [t[0], t[2], t[1]] } else { t })
                    .collect::<Vec<Tri>>()
            };
            let c = carve(
                Mode::Strict,
                &map,
                &make_quad(24.0, false),
                &make_quad(16.0, true),
                &[],
                &partner_fixture(),
                &PartnerQuantizer,
            )
            .expect("carve");
            let mut expected: Vec<[u32; 9]> = (0..60)
                .filter_map(|id| map.triangle_by_id(id))
                .map(|t| {
                    let v = t.vertices;
                    [
                        v[0].x.to_bits(),
                        v[0].y.to_bits(),
                        v[0].z.to_bits(),
                        v[1].x.to_bits(),
                        v[1].y.to_bits(),
                        v[1].z.to_bits(),
                        v[2].x.to_bits(),
                        v[2].y.to_bits(),
                        v[2].z.to_bits(),
                    ]
                })
                .collect();
            let mut actual: Vec<[u32; 9]> = c
                .floors
                .iter()
                .map(|t| {
                    let mut v = [0; 9];
                    for (dst, src) in v.iter_mut().zip(t.iter().flatten()) {
                        *dst = src.to_bits();
                    }
                    v
                })
                .collect();
            expected.sort_unstable();
            actual.sort_unstable();
            assert_eq!(actual, expected, "{diagonal:?}, mirror {mirror_x}");
            assert!(c.holes.is_empty());
            let raised = c.map.expect("raised");
            assert!(
                raised
                    .peak_between([-16.0, 0.0, 8.0], [-4.0, 0.0, 18.0])
                    .is_some_and(|v| v >= 24.0)
            );
            assert!(raised.peaks().maxima().iter().all(|v| *v >= 24.0));
        }
    }
}

#[test]
fn sample_cap_still_updates_selected_keys_and_zero_disables_raising() {
    let map = flat(10.0);
    let mut tops = quad(320.0, 800.0, 30.0, false);
    tops.extend(quad(320.0, 800.0, 50.0, false));
    let mut params = partner_fixture();
    params.max_raised_samples = 3;
    let c = carve(Mode::Strict, &map, &tops, &[], &[], &params, &PartnerQuantizer).expect("carve");
    assert_eq!(c.counts.0, 3);
    assert!(c.raised.iter().all(|v| v.after == 50.0));
    params.max_raised_samples = 0;
    assert!(
        carve(Mode::Strict, &map, &tops, &[], &[], &params, &PartnerQuantizer)
            .expect("carve")
            .map
            .is_none()
    );
}

#[test]
fn quantization_is_reflected_in_the_map_geometry_and_diagnostics() {
    struct WholeRaw;
    impl HeightQuantizer for WholeRaw {
        fn raw_sample(&self, height: f32, scale: regia_phys_core::geom::height::Scale) -> f32 {
            scale.invert(height).floor()
        }
    }
    let frame = GridFrame {
        height_scale: regia_phys_core::geom::height::Scale::Mul(0.25),
        ..GridFrame::default()
    };
    let map = HeightGrid::new(
        frame,
        HeightInterp::two_triangle(Diagonal::Falling),
        6,
        6,
        vec![0.0; 36],
    )
    .expect("grid");
    let c = carve(
        Mode::Strict,
        &map,
        &quad(1.0, 4.0, 8.2, false),
        &quad(1.0, 4.0, 6.0, true),
        &[],
        &partner_fixture(),
        &WholeRaw,
    )
    .expect("carve");
    assert!(c.raised.iter().all(|r| r.after == 8.0));
    let raised = c.map.expect("raised");
    assert!(
        c.raised
            .iter()
            .all(|r| raised.raw_samples()[r.iz * 6 + r.ix] == 32.0)
    );
    assert!(c.walls.iter().flatten().all(|v| v[1] <= 8.0));
}

#[test]
fn bad_inputs_return_stable_errors_without_mutating_the_grid() {
    struct Invalid;
    impl HeightQuantizer for Invalid {
        fn raw_sample(&self, _height: f32, _scale: regia_phys_core::geom::height::Scale) -> f32 {
            f32::INFINITY
        }
    }
    let map = flat(10.0);
    let before = map.state_hash();
    let params = partner_fixture();
    let tops = quad(320.0, 800.0, 40.0, false);
    assert_eq!(
        carve(Mode::Strict, &map, &tops, &[], &[], &params, &Invalid).expect_err("invalid bake input"),
        CarveError::Quantization
    );
    let invalid = CarveParams {
        mouth_headroom: f32::NAN,
        ..params
    };
    assert_eq!(
        carve(Mode::Strict, &map, &tops, &[], &[], &invalid, &PartnerQuantizer)
            .expect_err("invalid bake input"),
        CarveError::InvalidParams
    );
    let bad = [[[f32::NAN; 3]; 3]];
    assert_eq!(
        carve(Mode::Strict, &map, &bad, &[], &[], &params, &PartnerQuantizer)
            .expect_err("invalid bake input"),
        CarveError::NotFinite
    );
    let bilinear =
        HeightGrid::new(GridFrame::default(), HeightInterp::Bilinear, 2, 2, vec![0.0; 4]).expect("grid");
    assert_eq!(
        carve(
            Mode::Strict,
            &bilinear,
            &tops,
            &[],
            &[],
            &params,
            &PartnerQuantizer
        )
        .expect_err("invalid bake input"),
        CarveError::UnsupportedGrid
    );
    assert_eq!(map.state_hash(), before);
    for e in [
        CarveError::Quantization,
        CarveError::InvalidParams,
        CarveError::NotFinite,
        CarveError::UnsupportedGrid,
        CarveError::TriangleIdOverflow,
    ] {
        assert!(e.code().bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
        assert!(!e.to_string().is_empty());
    }
}

#[test]
fn shell_classification_uses_the_callers_threshold() {
    let mut tris = quad(0.0, 4.0, 5.0, false);
    tris.extend(quad(0.0, 4.0, 4.0, true));
    tris.push([[0.0, 0.0, 0.0], [0.0, 4.0, 0.0], [0.0, 4.0, 4.0]]);
    let s = split_shell(Mode::Strict, &tris, &partner_fixture()).expect("shell");
    assert_eq!((s.tops.len(), s.roofs.len(), s.sides.len()), (2, 2, 1));
    let params = CarveParams {
        top_min_ny: 1.0,
        ..partner_fixture()
    };
    assert_eq!(
        split_shell(Mode::Strict, &tris, &params)
            .expect("shell")
            .sides
            .len(),
        5
    );
    assert_eq!(CarveParams::default().raise_min, 0.0);
    assert_eq!(CarveParams::default().mouth_headroom, 0.0);
}

#[test]
fn upright_sides_close_mouths_and_the_lowest_roof_sets_opening_height() {
    let map = HeightGrid::new(
        GridFrame::default(),
        HeightInterp::two_triangle(Diagonal::Rising),
        9,
        9,
        vec![0.0; 81],
    )
    .expect("grid");
    let tops = quad(2.0, 6.0, 20.0, false);
    let mut roofs = quad(2.0, 6.0, 8.0, true);
    roofs.extend(quad(2.0, 6.0, 12.0, true));
    let params = partner_fixture();
    let open = carve(Mode::Strict, &map, &tops, &roofs, &[], &params, &PartnerQuantizer).expect("open shell");
    assert!(!open.holes.is_empty());
    assert!(open.lintels.iter().all(|t| t.iter().all(|p| p[1] >= 8.0)));
    assert!(open.lintels.iter().any(|t| t.iter().all(|p| p[1] == 8.0)));
    let points = [[2.0, 2.0], [6.0, 2.0], [6.0, 6.0], [2.0, 6.0]];
    let mut sides = Vec::new();
    for i in 0..4 {
        let a = points[i];
        let b = points[(i + 1) % 4];
        sides.push([[a[0], 0.0, a[1]], [b[0], 0.0, b[1]], [b[0], 20.0, b[1]]]);
        sides.push([[a[0], 0.0, a[1]], [b[0], 20.0, b[1]], [a[0], 20.0, a[1]]]);
    }
    let closed = carve(
        Mode::Strict,
        &map,
        &tops,
        &roofs,
        &sides,
        &params,
        &PartnerQuantizer,
    )
    .expect("closed shell");
    assert_eq!(closed.counts.2, 0);
    assert!(closed.holes.is_empty() && closed.lintels.is_empty());
    assert_eq!(closed.counts.0, open.counts.0);
}

#[test]
fn preexisting_grid_holes_keep_their_mask_and_emit_no_floor_faces() {
    let mut map = HeightGrid::new(
        GridFrame::default(),
        HeightInterp::two_triangle(Diagonal::Falling),
        5,
        5,
        vec![0.0; 25],
    )
    .expect("grid");
    map.set_cell_hole(1, 1, true);
    let c = carve(
        Mode::Strict,
        &map,
        &quad(0.0, 4.0, 20.0, false),
        &quad(0.0, 4.0, 12.0, true),
        &[],
        &partner_fixture(),
        &PartnerQuantizer,
    )
    .expect("carve");
    assert_eq!(c.floors.len(), 30);
    assert!(c.map.expect("raised").is_cell_hole(1, 1));
    assert!(
        c.floors
            .iter()
            .all(|t| height_on_tri(t[0], t[1], t[2], 1.25, 1.5, 0.0).is_none())
    );
}

#[test]
fn identity_storage_keeps_the_requested_bits_at_unit_scale() {
    for height in [0.0, -0.0, 0.125, 17.25, f32::from_bits(0x421f_ffff)] {
        assert_eq!(
            IdentityQuantizer
                .raw_sample(height, regia_phys_core::geom::height::Scale::IDENTITY)
                .to_bits(),
            height.to_bits()
        );
    }
}

#[test]
fn merging_keeps_the_placed_shell_ceiling_and_adds_the_old_ground_floor() {
    let tops = quad(320.0, 800.0, 40.0, false);
    let roofs = quad(320.0, 800.0, 30.0, true);
    let base = StaticTriSet::build(&tops, &roofs, &[], Default::default()).expect("placed shell");
    let c = carve(
        Mode::Strict,
        &flat(10.0),
        &tops,
        &roofs,
        &[],
        &partner_fixture(),
        &PartnerQuantizer,
    )
    .expect("carve");
    let merged = c.merge_into(&base).expect("merge");
    assert_eq!(merged.fingerprint(), base.fingerprint());
    assert_eq!(merged.highest_floor(560.0, 560.0, 20.0).map(|h| h.0), Some(10.0));
    assert_eq!(merged.overhead(560.0, 560.0, 20.0, 30.0), Some(30.0));
}
