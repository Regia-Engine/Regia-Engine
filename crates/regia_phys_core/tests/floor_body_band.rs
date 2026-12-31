// SPDX-License-Identifier: MPL-2.0
//! Body floor candidates in `floor_under_with`: the search band is inclusive at both ends, including
//! a zero-width band and an upper bound at large coordinates, and an unbounded downward search is
//! not cut off by a fixed probe depth.

use regia_phys_core::Mode;
use regia_phys_core::body::BodyType;
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::geom::tris::LayeredGroundParams;
use regia_phys_core::linalg::{Quaternion, Transform, Vec3};
use regia_phys_core::query::floor::{
    FloorBodyPolicy, FloorHitId, FloorKind, FloorSample, FloorUnderParams, FloorUnderRule,
};
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::query::unified::{BodyEntry, SliceBodyBackend};

const BODY_ID: u64 = 42;

fn flat_grid(y: f32) -> HeightGrid {
    let cols = 9;
    let rows = 9;
    let frame = GridFrame {
        origin: [-16.0, -16.0],
        spacing: 4.0,
        mirror_x: false,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    HeightGrid::new(frame, HeightInterp::Bilinear, cols, rows, vec![y; cols * rows]).expect("flat grid")
}

/// Unit-half-extent box whose top face is exactly at `top`.
fn box_with_top(shape: &Shape, top: f32) -> [BodyEntry<'_>; 1] {
    let center = top - 1.0;
    assert_eq!(center + 1.0, top, "fixture top {top} must be exact");
    [BodyEntry {
        stable_id: BODY_ID,
        body_type: BodyType::Kinematic,
        layer_mask: u32::MAX,
        transform: Transform {
            p: Vec3::new(0.0, center, 0.0),
            q: Quaternion::IDENTITY,
        },
        shape,
    }]
}

fn band_rule(above: f32, below: f32) -> FloorUnderRule {
    FloorUnderRule::from_params(FloorUnderParams {
        search_above: Some(above),
        search_below: below,
        body_policy: FloorBodyPolicy::include_all(0.5),
        allow_lost_depth_recovery: false,
        ..FloorUnderParams::REGIA
    })
}

fn query(terrain_y: f32, top: f32, y: f32, rule: &FloorUnderRule) -> Option<FloorSample> {
    let grid = flat_grid(terrain_y);
    let ground = LayeredGround::new(&grid, None, LayeredGroundParams::default());
    let cube = Shape::cuboid(1.0, 1.0, 1.0);
    let entries = box_with_top(&cube, top);
    let bodies = SliceBodyBackend(&entries);
    ground.floor_under_with([0.5, 0.25], y, rule, Some(&bodies), Mode::Strict)
}

fn assert_body_at(sample: Option<FloorSample>, top: f32, ctx: &str) {
    let s = sample.unwrap_or_else(|| panic!("{ctx}: no floor"));
    assert_eq!(s.kind, FloorKind::Body, "{ctx}: {s:?}");
    assert_eq!(s.hit_id, FloorHitId::Body(BODY_ID), "{ctx}");
    assert_eq!(s.y.to_bits(), top.to_bits(), "{ctx}: y {} vs {top}", s.y);
    assert_eq!(
        s.normal[1].to_bits(),
        1.0f32.to_bits(),
        "{ctx}: normal {:?}",
        s.normal
    );
}

fn next_up(y: f32) -> f32 {
    if y >= 0.0 {
        f32::from_bits(y.to_bits() + 1)
    } else {
        f32::from_bits(y.to_bits() - 1)
    }
}

fn next_down(y: f32) -> f32 {
    if y > 0.0 {
        f32::from_bits(y.to_bits() - 1)
    } else {
        f32::from_bits(y.to_bits() + 1)
    }
}

const LARGE: f32 = 2_097_152.0; // 2^21: 1/16 m is below half a representable step here.

#[test]
fn zero_width_band_accepts_a_body_top_at_the_query_height() {
    for top in [2.0f32, -3.5, LARGE, -LARGE] {
        let s = query(top - 100.0, top, top, &band_rule(0.0, 0.0));
        assert_body_at(s, top, &format!("zero band at {top}"));
    }
}

#[test]
fn upper_band_bound_is_inclusive_at_large_coordinates() {
    for top in [LARGE, -LARGE, 2.0 * LARGE, -2.0 * LARGE] {
        let s = query(top - 100.0, top, top, &band_rule(0.0, 1.0));
        assert_body_at(s, top, &format!("upper bound at {top}"));
    }
}

#[test]
fn adjacent_representable_heights_bracket_the_upper_bound() {
    for top in [2.0f32, LARGE, -LARGE] {
        // One step above the top: the top is inside the band.
        let above = next_up(top);
        let s = query(top - 100.0, top, above, &band_rule(0.0, 1.0));
        assert_body_at(s, top, &format!("one step above {top}"));
        // One step below the top: the top is above `max_y` and must be rejected.
        let below = next_down(top);
        assert_eq!(
            query(top - 100.0, top, below, &band_rule(0.0, 1.0)),
            None,
            "one step below {top}"
        );
    }
}

#[test]
fn unbounded_drop_reaches_a_body_below_ten_kilometers() {
    let unbounded = band_rule(0.5, f32::INFINITY);
    let s = query(-30_000.0, -20_000.0, 0.0, &unbounded);
    assert_body_at(s, -20_000.0, "body at -20 km over terrain at -30 km");
}

#[test]
fn unbounded_drop_answer_does_not_depend_on_vertical_translation() {
    let unbounded = band_rule(0.5, f32::INFINITY);
    for shift in [-50_000.0f32, 0.0, 50_000.0] {
        let s = query(shift - 30_000.0, shift - 20_000.0, shift, &unbounded);
        assert_body_at(s, shift - 20_000.0, &format!("scene shifted by {shift}"));
    }
}

#[test]
fn lower_band_bound_is_inclusive_on_non_zero_width_band() {
    for top in [2.0f32, -3.5, LARGE, -LARGE] {
        let s = query(top - 100.0, top, top + 1.0, &band_rule(0.0, 1.0));
        assert_body_at(s, top, &format!("lower bound at {top}"));
    }
}

#[test]
fn column_extent_ignores_body_with_non_finite_transform() {
    let grid = flat_grid(-30_000.0);
    let ground = LayeredGround::new(&grid, None, LayeredGroundParams::default());
    let cube = Shape::cuboid(1.0, 1.0, 1.0);
    let entries = [
        BodyEntry {
            stable_id: 99,
            body_type: BodyType::Kinematic,
            layer_mask: u32::MAX,
            transform: Transform {
                p: Vec3::new(0.0, f32::NEG_INFINITY, 0.0),
                q: Quaternion::IDENTITY,
            },
            shape: &cube,
        },
        box_with_top(&cube, -20_000.0)[0],
    ];
    let bodies = SliceBodyBackend(&entries);
    let s = ground.floor_under_with(
        [0.5, 0.25],
        0.0,
        &band_rule(0.5, f32::INFINITY),
        Some(&bodies),
        Mode::Strict,
    );
    assert_body_at(s, -20_000.0, "valid body below 10 km with non-finite peer");
}
