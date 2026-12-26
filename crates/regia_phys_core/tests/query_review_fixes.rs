// SPDX-License-Identifier: MPL-2.0
//! Regression tests of the layered query rules (ADR-14370): the free-fall decision, the layer count
//! over stacked roofs, the bounds of `RayMarchParams`, the full-scan fallback of a non-finite
//! segment, and a static set without triangles or holes answering like no set.

use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::StateHash;
use regia_phys_core::query::floor::{FloorQuery, FloorRule};
use regia_phys_core::query::layered::{
    EmptySetRule, FreeFallDecision, FreeFallParams, LayeredGround, LayeredPolicy, RoofCountRule,
    TerrainRoofReach, ViewSpanParams,
};
use regia_phys_core::query::segment_grid::{
    SegmentGrid, SegmentGridItem, SegmentGridParams, SegmentGridPhase,
};
use regia_phys_core::query::terrain_ray::{RayMarchParams, terrain_entry, terrain_ray_height};
use regia_phys_core::state::{self, DetState, DetWriter};

fn flat_grid(height: f32) -> HeightGrid {
    let frame = GridFrame {
        origin: [-160.0, -160.0],
        spacing: 5.0,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    HeightGrid::new(frame, HeightInterp::Bilinear, 64, 64, vec![height; 64 * 64]).expect("flat grid")
}

fn quad(y: f32, x0: f32, x1: f32, z0: f32, z1: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[x0, y, z0], [x1, y, z1], [x1, y, z0]],
        [[x0, y, z0], [x0, y, z1], [x1, y, z1]],
    ]
}

/// One downward-facing ceiling triangle over the origin, 2 m by 2 m.
fn down_tri(y: f32) -> [[f32; 3]; 3] {
    [[-1.0, y, -1.0], [1.0, y, -1.0], [1.0, y, 1.0]]
}

/// The height-sentinel rules: a floor at or below `y - 999` is free fall for the floor queries,
/// strictly below for the view span.
fn sentinel_policy() -> LayeredPolicy {
    LayeredPolicy {
        free_fall: FreeFallParams::HEIGHT_SENTINEL,
        view_span_free_fall: FreeFallDecision::StrictlyBelow { threshold: 999.0 },
        ..LayeredPolicy::REGIA
    }
}

fn opt_floor(value: Option<f32>) -> Option<u32> {
    value.map(f32::to_bits)
}

// ---------------------------------------------------------------------------
// Free-fall decision: a real floor far below is not the sentinel.
// ---------------------------------------------------------------------------

#[test]
fn real_floor_far_below_is_not_free_fall() {
    let grid = flat_grid(0.0);
    let params = LayeredGroundParams::default();
    let pos = [0.0, 1000.0, 0.0];
    let terrain_only = LayeredGround::terrain_only(&grid, params);
    let floor = terrain_only
        .ground_below(pos)
        .expect("terrain 1000 m below is a real floor");
    assert_eq!(floor.height.to_bits(), 0.0f32.to_bits());
    assert!(floor.terrain);

    let far = quad(5.0, 120.0, 140.0, 120.0, 140.0);
    let surfaces = StaticTriSet::build(&far, &[], &[], params).expect("surfaces");
    let layered = LayeredGround::new(&grid, Some(&surfaces), params);
    assert_eq!(
        opt_floor(layered.ground_below(pos).map(|h| h.height)),
        Some(0.0f32.to_bits())
    );
    for g in [layered, terrain_only] {
        let (vf, vc) = g.view_span(pos, 2.0);
        assert_eq!(vf.to_bits(), 0.0f32.to_bits(), "view_span floor");
        assert!(vc.is_none());
        let (wf, wc) = g.view_span_with(pos, ViewSpanParams::default());
        assert_eq!(wf.to_bits(), 0.0f32.to_bits(), "view_span_with floor");
        assert!(wc.is_none());
    }

    // The sentinel rules answer free fall for the same inputs.
    assert!(layered.with_policy(sentinel_policy()).ground_below(pos).is_none());
    let (sf, sc) = layered.with_policy(sentinel_policy()).view_span(pos, 2.0);
    assert_eq!(sf.to_bits(), f32::MIN.to_bits());
    assert!(sc.is_none());
}

#[test]
fn post_motion_keeps_a_real_floor_far_below() {
    // A body steps off terrain at 1200 down to a point 1000 m above a static floor.
    let grid = flat_grid(1200.0);
    let params = LayeredGroundParams::default();
    // Power-of-two edge lengths keep the barycentric height exactly representable.
    let low = quad(-1000.0, -16.0, 112.0, -16.0, 16.0);
    let surfaces = StaticTriSet::build(&low, &[], &[], params).expect("surfaces");
    let ground = LayeredGround::new(&grid, Some(&surfaces), params);
    let from = [-32.0, 1200.0, 0.0];
    let to = [16.0, 0.0, 0.0];
    assert_eq!(
        opt_floor(Some(ground.floor_after_motion(from, to).0)),
        Some((-1000.0f32).to_bits())
    );
    assert_eq!(
        opt_floor(Some(ground.floor_and_tilt_after_motion(from, to).0)),
        Some((-1000.0f32).to_bits())
    );
    // Under the sentinel rules the same floor reads as free fall and the terrain carry takes over.
    let legacy = ground.with_policy(sentinel_policy());
    assert_eq!(
        opt_floor(Some(legacy.floor_after_motion(from, to).0)),
        Some(1200.0f32.to_bits())
    );
    assert_eq!(
        opt_floor(Some(legacy.floor_and_tilt_after_motion(from, to).0)),
        Some(1200.0f32.to_bits())
    );
}

#[test]
fn sentinel_edges_follow_their_comparison() {
    let grid = flat_grid(0.0);
    let params = LayeredGroundParams::default();
    let far = quad(5.0, 120.0, 140.0, 120.0, 140.0);
    let surfaces = StaticTriSet::build(&far, &[], &[], params).expect("surfaces");
    let legacy = LayeredGround::new(&grid, Some(&surfaces), params).with_policy(sentinel_policy());
    // The floor lies exactly 999 m below the point.
    let pos = [0.0, 999.0, 0.0];
    assert!(legacy.ground_below(pos).is_none(), "`<= y - 999` is free fall");
    let (vf, vc) = legacy.view_span(pos, 2.0);
    assert_eq!(vf.to_bits(), 0.0f32.to_bits(), "`< y - 999` keeps the floor");
    assert!(vc.is_none());
    // One metre higher the floor is beyond the strict edge too.
    let (hf, hc) = legacy.view_span([0.0, 1000.0, 0.0], 2.0);
    assert_eq!(hf.to_bits(), f32::MIN.to_bits());
    assert!(hc.is_none());
    // Only the view-span rule changes when the floor rule is still the selection's own result.
    let span_only = LayeredGround::new(&grid, Some(&surfaces), params).with_policy(LayeredPolicy {
        view_span_free_fall: FreeFallDecision::StrictlyBelow { threshold: 999.0 },
        ..LayeredPolicy::REGIA
    });
    assert!(span_only.ground_below(pos).is_some());
    assert_eq!(span_only.view_span(pos, 2.0).0.to_bits(), 0.0f32.to_bits());
}

#[test]
fn true_free_fall_reports_the_configured_drop() {
    let grid = flat_grid(100.0);
    let params = LayeredGroundParams::default();
    let hole = vec![vec![[40.0, 40.0], [60.0, 40.0], [60.0, 60.0], [40.0, 60.0]]];
    let hole_only = StaticTriSet::build(&[], &[], &hole, params).expect("hole");
    let ground = LayeredGround::new(&grid, Some(&hole_only), params);
    // Inside the hole, above the lost depth: nothing is in reach.
    let p = [50.0, 80.0, 50.0];
    assert_eq!(ground.floor_hit(p).height.to_bits(), (-920.0f32).to_bits());
    assert!(!ground.floor_hit(p).terrain);
    assert!(ground.ground_below(p).is_none());
    assert!(ground.floor_under([50.0, 50.0], 80.0).is_none());
    let (vf, vc) = ground.view_span(p, 2.0);
    assert_eq!((vf.to_bits(), vc), (f32::MIN.to_bits(), None));
    // The drop is a parameter: the same free fall reports `y - 500`.
    let half = ground.with_policy(LayeredPolicy {
        free_fall: FreeFallParams {
            drop: 500.0,
            ..FreeFallParams::REGIA
        },
        ..LayeredPolicy::REGIA
    });
    assert_eq!(half.floor_hit(p).height.to_bits(), (-420.0f32).to_bits());
    assert!(half.ground_below(p).is_none());
    assert_eq!(half.view_span(p, 2.0).0.to_bits(), f32::MIN.to_bits());
    // `ground_below` keeps the selection's own result even when the sentinel height lies inside the threshold.
    let sentinel_half = half.with_policy(LayeredPolicy {
        free_fall: FreeFallParams {
            drop: 500.0,
            decision: FreeFallDecision::AtOrBelow { threshold: 999.0 },
        },
        ..LayeredPolicy::REGIA
    });
    assert!(sentinel_half.ground_below(p).is_none());
}

// ---------------------------------------------------------------------------
// Layer count: every stacked roof counts.
// ---------------------------------------------------------------------------

#[test]
fn layer_counts_stacked_ceiling_only_roofs() {
    let grid = flat_grid(-10.0);
    let params = LayeredGroundParams::default();
    let solid = [down_tri(10.0), down_tri(20.0)];
    let surfaces = StaticTriSet::build(&[], &solid, &[], params).expect("surfaces");
    let ground = LayeredGround::new(&grid, Some(&surfaces), params);
    let indexed = LayeredGround::with_index(&grid, &surfaces, &surfaces, params);
    for g in [ground, indexed] {
        assert_eq!(g.layer_of_point([0.0, 0.0, 0.0]), 2);
        // Above both roofs: open sky.
        assert_eq!(g.layer_of_point([0.0, 25.0, 0.0]), 0);
        // The sample under each FloorQuery answers with the same layer.
        let under = g.floor_under([0.0, 0.0], 0.0).expect("terrain under the roofs");
        assert_eq!(under.layer, 2);
        // The origin lies on the triangles' shared diagonal; (0.5, -0.5) is strictly inside both,
        // so the count does not depend on how edges are classified.
        assert_eq!(g.layer_of_point([0.5, 0.0, -0.5]), 2);
        let inside = g.floor_under([0.5, -0.5], 0.0).expect("terrain under the roofs");
        assert_eq!(inside.layer, 2);
    }
    // The nearest-roof-only rule counts the lower roof alone for the same geometry.
    let legacy = ground.with_policy(LayeredPolicy {
        roof_count: RoofCountRule::NearestRoofOnly,
        ..LayeredPolicy::REGIA
    });
    assert_eq!(legacy.layer_of_point([0.0, 0.0, 0.0]), 1);
}

#[test]
fn layer_coalesces_roofs_within_head_clearance_and_counts_floors() {
    let grid = flat_grid(-10.0);
    let params = LayeredGroundParams::default();
    // Ceilings at 10 and 20, a third at 21 coalesces with the one at 20 (clearance 1.8).
    let spaced = [down_tri(10.0), down_tri(20.0), down_tri(21.0)];
    let surfaces = StaticTriSet::build(&[], &spaced, &[], params).expect("surfaces");
    let ground = LayeredGround::new(&grid, Some(&surfaces), params);
    assert_eq!(ground.layer_of_point([0.0, 0.0, 0.0]), 2);
    assert_eq!(ground.layer_of_point([0.0, 11.0, 0.0]), 1);
    // A floor roof under two ceilings: three levels.
    let floor = quad(4.0, -10.0, 10.0, -10.0, 10.0);
    let stacked = [down_tri(12.0), down_tri(20.0)];
    let surfaces = StaticTriSet::build(&floor, &stacked, &[], params).expect("surfaces");
    let ground = LayeredGround::new(&grid, Some(&surfaces), params);
    assert_eq!(ground.layer_of_point([0.0, 0.0, 0.0]), 3);
    // With a reach of 15 m the roof at 20 is out of range.
    let high = LayeredGroundParams {
        overhead_reach: 15.0,
        ..params
    };
    let surfaces = StaticTriSet::build(&floor, &stacked, &[], high).expect("surfaces");
    let ground = LayeredGround::new(&grid, Some(&surfaces), high);
    assert_eq!(ground.layer_of_point([0.0, 0.0, 0.0]), 2);
}

#[test]
fn terrain_roof_counts_at_any_height_unless_limited_to_the_reach() {
    let grid = flat_grid(100.0);
    let params = LayeredGroundParams::default();
    // One distant triangle keeps the set non-empty, so the layered rules apply.
    let distant = quad(5.0, 120.0, 140.0, 120.0, 140.0);
    let surfaces = StaticTriSet::build(&distant, &[], &[], params).expect("surfaces");
    let ground = LayeredGround::new(&grid, Some(&surfaces), params);
    assert_eq!(
        ground.layer_of_point([0.0, 0.0, 0.0]),
        1,
        "terrain cover 100 m up"
    );
    let limited = ground.with_policy(LayeredPolicy {
        terrain_roof_reach: TerrainRoofReach::WithinOverheadReach,
        ..LayeredPolicy::REGIA
    });
    assert_eq!(
        limited.layer_of_point([0.0, 0.0, 0.0]),
        0,
        "terrain 100 m up is out of reach"
    );
    assert_eq!(
        limited.layer_of_point([0.0, 50.0, 0.0]),
        1,
        "terrain 50 m up is within reach"
    );
    assert_eq!(ground.layer_of_point([0.0, 50.0, 0.0]), 1);
}

// ---------------------------------------------------------------------------
// RayMarchParams: every accepted value round-trips and no accepted value panics.
// ---------------------------------------------------------------------------

#[test]
fn ray_march_params_round_trip_every_accepted_value() {
    let mut values = Vec::new();
    for peak_run in [0u32, 1, 16, 1 << 31, u32::MAX] {
        for max_steps in [0u32, 1, 1024, u32::MAX] {
            values.push(RayMarchParams {
                peak_run,
                max_steps,
                refine: u32::MAX,
                min_dir_len2: -0.0,
                step: f32::MIN_POSITIVE,
            });
        }
    }
    values.push(RayMarchParams::default());
    for (i, params) in values.iter().enumerate() {
        let bytes = state::snapshot(params, 1).expect("snap");
        let (_, back): (u64, RayMarchParams) = state::restore(&bytes).expect("restore");
        assert_eq!(*params, back, "params #{i}");
        assert_eq!(params.state_hash(), back.state_hash(), "hash #{i}");
    }
    // Distinct stored values give distinct words.
    let huge = RayMarchParams {
        peak_run: u32::MAX,
        ..RayMarchParams::default()
    };
    assert_ne!(huge.state_hash(), RayMarchParams::default().state_hash());
    assert_ne!(
        RayMarchParams {
            min_dir_len2: 0.0,
            ..RayMarchParams::default()
        }
        .state_hash(),
        RayMarchParams::default().state_hash()
    );
    // A version 1 snapshot (no `min_dir_len2`) is refused by name.
    let mut body = DetWriter::new();
    body.f32(2.0);
    body.u32(1024);
    body.u32(10);
    body.u32(16);
    let bytes =
        state::frame(state::SnapshotKind::State, RayMarchParams::STATE_TAG, 1, 0, body).expect("frame");
    let err = state::restore::<RayMarchParams>(&bytes).expect_err("version 1 must be refused");
    assert_eq!(err.code(), "bad_version");
    assert_eq!(<RayMarchParams as DetState>::STATE_VERSION, 2);
}

#[test]
fn ray_march_largest_peak_run_does_not_panic_and_changes_no_bits() {
    let grid = flat_grid(0.0);
    let huge = RayMarchParams {
        peak_run: u32::MAX,
        ..RayMarchParams::default()
    };
    let uncapped = RayMarchParams {
        peak_run: u32::MAX,
        max_steps: u32::MAX,
        ..RayMarchParams::default()
    };
    let level =
        |params: RayMarchParams| terrain_entry::<HeightGrid>(None, [0.0, 1.0, 0.0], [1.0, 0.0, 0.0], params);
    assert!(level(huge).is_none());
    assert!(level(uncapped).is_none());
    let down =
        |params: RayMarchParams| terrain_entry::<HeightGrid>(None, [0.0, 1.0, 0.0], [3.0, -2.0, 4.0], params);
    assert_eq!(
        down(huge).map(f32::to_bits),
        down(RayMarchParams::default()).map(f32::to_bits)
    );
    let slope =
        |params: RayMarchParams| terrain_entry(Some(&grid), [0.0, 500.0, 0.0], [40.0, -3.0, 90.0], params);
    assert_eq!(
        slope(huge).map(f32::to_bits),
        slope(RayMarchParams::default()).map(f32::to_bits)
    );
    assert!(down(uncapped).is_some());
    // The layered solid entry shares the march.
    let terrain_only = LayeredGround::terrain_only(&grid, LayeredGroundParams::default());
    assert_eq!(
        terrain_only
            .solid_entry_with_params([0.0, 1.0, 0.0], [3.0, -2.0, 4.0], huge)
            .map(f32::to_bits),
        down(RayMarchParams::default()).map(f32::to_bits)
    );
}

#[test]
fn ray_normalization_cutoff_is_a_parameter() {
    let grid = flat_grid(0.0);
    let ground = LayeredGround::terrain_only(&grid, LayeredGroundParams::default());
    let origin = [100.0, 10.0, 20.0];
    let tiny = [1e-7, -1e-7, 1e-7];
    let unit = [1.0, -1.0, 1.0];
    let (want_dist, want_point) = ground
        .terrain_ray_with_params(origin, unit, 200.0, RayMarchParams::default())
        .expect("unit ray hits");
    // The squared length of `tiny` is about 3e-14, under the default cutoff of 1e-12.
    assert!(
        ground
            .terrain_ray_with_params(origin, tiny, 200.0, RayMarchParams::default())
            .is_none()
    );
    let lowered = RayMarchParams {
        min_dir_len2: 0.0,
        ..RayMarchParams::default()
    };
    let (got_dist, got_point) = ground
        .terrain_ray_with_params(origin, tiny, 200.0, lowered)
        .expect("the same ray once the cutoff allows it");
    assert!((got_dist - want_dist).abs() < 1e-3, "{got_dist} vs {want_dist}");
    for i in 0..3 {
        assert!(
            (got_point[i] - want_point[i]).abs() < 1e-3,
            "{got_point:?} vs {want_point:?}"
        );
    }
    // The height-only ray shares the parameter and the normalization.
    assert!(
        terrain_ray_height::<HeightGrid>(Some(&grid), origin, tiny, 200.0, RayMarchParams::default())
            .is_none()
    );
    let (h_dist, h_point) = terrain_ray_height::<HeightGrid>(Some(&grid), origin, tiny, 200.0, lowered)
        .expect("height-only ray with the lowered cutoff");
    assert_eq!(h_dist.to_bits(), got_dist.to_bits());
    assert_eq!(h_point.map(f32::to_bits), got_point.map(f32::to_bits));
    // A zero direction is still no ray, whatever the cutoff, and a NaN cutoff rejects everything.
    assert!(
        ground
            .terrain_ray_with_params(origin, [0.0; 3], 200.0, lowered)
            .is_none()
    );
    let nan_cutoff = RayMarchParams {
        min_dir_len2: f32::NAN,
        ..RayMarchParams::default()
    };
    assert!(
        ground
            .terrain_ray_with_params(origin, unit, 200.0, nan_cutoff)
            .is_none()
    );
}

// ---------------------------------------------------------------------------
// Segment grid: a non-finite segment takes the full-scan fallback.
// ---------------------------------------------------------------------------

#[test]
fn non_finite_segment_takes_the_full_scan_fallback() {
    let mut grid = SegmentGrid::new(SegmentGridParams::default());
    let mut scratch = Vec::new();
    grid.build(1, []);
    assert!(
        grid.query([0.0, 0.0, 0.0], [f32::NAN, 0.0, 0.0], 0.0, &mut scratch)
            .is_none(),
        "NaN direction on an empty grid"
    );
    let item = SegmentGridItem {
        slot: 0,
        x: 0.0,
        z: 0.0,
        reach: 5.0,
    };
    grid.build(2, [item]);
    let bad = [
        ([0.0, 0.0, 0.0], [f32::NAN, 0.0, 0.0]),
        ([0.0, 0.0, 0.0], [1.0, f32::NAN, 0.0]),
        ([f32::NAN, 0.0, 0.0], [1.0, 0.0, 0.0]),
        ([0.0, f32::NAN, 0.0], [1.0, 0.0, 0.0]),
        ([0.0, 0.0, 0.0], [f32::NEG_INFINITY, 0.0, 0.0]),
    ];
    for (p0, d) in bad {
        assert!(
            grid.query(p0, d, 0.0, &mut scratch).is_none(),
            "non-finite segment {p0:?} + {d:?} must fall back"
        );
    }
    assert!(
        grid.query([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], f32::NAN, &mut scratch)
            .is_none(),
        "NaN pad must fall back"
    );
    // Finite segments keep their local lookup.
    assert_eq!(
        grid.query([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], 0.0, &mut scratch),
        Some(&[0u32][..])
    );
    // The phase wrapper answers the same.
    let mut phase = SegmentGridPhase::new(SegmentGridParams::default());
    phase.open();
    assert!(
        phase
            .query(
                2,
                || [item],
                [0.0, 0.0, 0.0],
                [f32::NAN, 0.0, 0.0],
                0.0,
                &mut scratch
            )
            .is_none()
    );
    assert!(
        phase
            .query_readonly(2, [0.0, 0.0, 0.0], [f32::NAN, 0.0, 0.0], 0.0, &mut scratch)
            .is_none()
    );
    assert_eq!(
        phase.query_readonly(2, [0.0, 0.0, 0.0], [1.0, 0.0, 0.0], 0.0, &mut scratch),
        Some(&[0u32][..])
    );
}

// ---------------------------------------------------------------------------
// A static set without triangles or holes answers exactly like no set.
// ---------------------------------------------------------------------------

fn assert_same_answers(
    a: &LayeredGround<'_, HeightGrid>,
    b: &LayeredGround<'_, HeightGrid>,
    p: [f32; 3],
    from: [f32; 3],
) {
    let xz = [p[0], p[2]];
    assert_eq!(
        a.floor_hit(p).state_hash(),
        b.floor_hit(p).state_hash(),
        "floor_hit at {p:?}"
    );
    let (af, ag) = a.floor(p);
    let (bf, bg) = b.floor(p);
    assert_eq!(
        (af.to_bits(), ag.map(f32::to_bits)),
        (bf.to_bits(), bg.map(f32::to_bits)),
        "floor at {p:?}"
    );
    let (at, ar, ai) = a.floor_and_tilt(p);
    let (bt, br, bi) = b.floor_and_tilt(p);
    assert_eq!(
        (at.to_bits(), ar.map(f32::to_bits), ai.map(f32::to_bits)),
        (bt.to_bits(), br.map(f32::to_bits), bi.map(f32::to_bits)),
        "floor_and_tilt at {p:?}"
    );
    assert_eq!(
        a.ride_gradient(p, af).map(f32::to_bits),
        b.ride_gradient(p, bf).map(f32::to_bits),
        "ride_gradient at {p:?}"
    );
    assert_eq!(
        a.terrain_after_motion(from, p).map(f32::to_bits),
        b.terrain_after_motion(from, p).map(f32::to_bits),
        "terrain_after_motion to {p:?}"
    );
    assert_eq!(
        a.floor_after_motion(from, p).0.to_bits(),
        b.floor_after_motion(from, p).0.to_bits(),
        "floor_after_motion to {p:?}"
    );
    assert_eq!(
        a.floor_and_tilt_after_motion(from, p).0.to_bits(),
        b.floor_and_tilt_after_motion(from, p).0.to_bits(),
        "floor_and_tilt_after_motion to {p:?}"
    );
    assert_eq!(
        a.ground_below(p).map(|h| h.state_hash()),
        b.ground_below(p).map(|h| h.state_hash())
    );
    assert_eq!(
        opt_floor(a.solid_entry(p, [1.0, 0.0, 0.0])),
        opt_floor(b.solid_entry(p, [1.0, 0.0, 0.0]))
    );
    assert_eq!(
        opt_floor(a.solid_entry(p, [2.0, -1.0, 2.0])),
        opt_floor(b.solid_entry(p, [2.0, -1.0, 2.0]))
    );
    assert_eq!(
        a.terrain_ray(p, [1.0, -1.0, 1.0], 50.0)
            .map(|(d, q)| (d.to_bits(), q.map(f32::to_bits))),
        b.terrain_ray(p, [1.0, -1.0, 1.0], 50.0)
            .map(|(d, q)| (d.to_bits(), q.map(f32::to_bits))),
        "terrain_ray at {p:?}"
    );
    let (avs, avc) = a.view_span(p, 2.0);
    let (bvs, bvc) = b.view_span(p, 2.0);
    assert_eq!(
        (avs.to_bits(), avc.map(f32::to_bits)),
        (bvs.to_bits(), bvc.map(f32::to_bits))
    );
    for xz in [xz, [300.0, 300.0]] {
        assert_eq!(
            a.floor_under(xz, p[1]).map(|s| s.state_hash()),
            b.floor_under(xz, p[1]).map(|s| s.state_hash()),
            "floor_under at {xz:?}"
        );
        assert_eq!(
            a.nearest_floor(xz, p[1]).map(|s| s.state_hash()),
            b.nearest_floor(xz, p[1]).map(|s| s.state_hash())
        );
        assert_eq!(
            a.rest_floor(xz, p[1], 2.0).map(|s| s.state_hash()),
            b.rest_floor(xz, p[1], 2.0).map(|s| s.state_hash())
        );
        assert_eq!(
            a.ceiling_over(xz, p[1]).map(f32::to_bits),
            b.ceiling_over(xz, p[1]).map(f32::to_bits)
        );
        assert_eq!(
            a.layer_of_point([xz[0], p[1], xz[1]]),
            b.layer_of_point([xz[0], p[1], xz[1]])
        );
        assert_eq!(
            a.raw_ground(xz).map(|s| s.state_hash()),
            b.raw_ground(xz).map(|s| s.state_hash())
        );
    }
}

#[test]
fn empty_static_set_behaves_like_no_static_set() {
    let grid = flat_grid(0.0);
    let params = LayeredGroundParams::default();
    let empty = StaticTriSet::build(&[], &[], &[], params).expect("empty");
    let none = LayeredGround::terrain_only(&grid, params);
    let some = LayeredGround::new(&grid, Some(&empty), params);
    let indexed = LayeredGround::with_index(&grid, &empty, &empty, params);
    // Below the surface, at the surface, above it and far from the origin.
    for (p, from) in [
        ([0.0, -1.0, 0.0], [-4.0, 0.5, 0.0]),
        ([0.0, 0.0, 0.0], [-4.0, 0.0, 0.0]),
        ([40.0, 7.25, -30.0], [44.0, 9.0, -30.0]),
        ([0.0, -80.0, 0.0], [-4.0, -80.0, 0.0]),
        ([300.0, 2.0, 300.0], [296.0, 2.0, 300.0]),
    ] {
        assert_same_answers(&none, &some, p, from);
        assert_same_answers(&none, &indexed, p, from);
    }
    // A floor under the surface and a ray from below answer the same with and without the set.
    let p = [0.0, -1.0, 0.0];
    assert!(some.floor_under([p[0], p[2]], p[1]).is_some());
    assert_eq!(
        opt_floor(some.solid_entry(p, [1.0, 0.0, 0.0])),
        Some(0.0f32.to_bits())
    );
    assert_eq!(none.policy(), some.policy(), "both use the default policy");
}

#[test]
fn layered_empty_set_rule_keeps_the_layered_answers() {
    let grid = flat_grid(0.0);
    let params = LayeredGroundParams::default();
    let empty = StaticTriSet::build(&[], &[], &[], params).expect("empty");
    let layered = LayeredGround::new(&grid, Some(&empty), params).with_policy(LayeredPolicy {
        empty_set: EmptySetRule::Layered,
        ..LayeredPolicy::REGIA
    });
    // Step-up reach 0.5: a point 1 m under the surface is in free fall, not on the terrain.
    assert!(layered.floor_under([0.0, 0.0], -1.0).is_none());
    assert_eq!(
        opt_floor(Some(layered.floor([0.0, -1.0, 0.0]).0)),
        Some((-1001.0f32).to_bits())
    );
    assert_eq!(layered.solid_entry([0.0, -1.0, 0.0], [1.0, 0.0, 0.0]), None);
    // The terrain roof counts, and the terrain carry answers.
    assert_eq!(layered.layer_of_point([0.0, -5.0, 0.0]), 1);
    assert_eq!(
        opt_floor(layered.terrain_after_motion([-4.0, 0.5, 0.0], [0.0, 0.5, 0.0])),
        Some(0.0f32.to_bits())
    );
    // Beyond the lost depth the floor recovers onto the terrain.
    let recovered = layered.floor_under([0.0, 0.0], -80.0).expect("recovered");
    assert_eq!(recovered.rule, FloorRule::LostDepthRecovery);
    assert_eq!(recovered.y.to_bits(), 0.0f32.to_bits());
}

#[test]
fn static_set_with_a_hole_and_no_triangle_keeps_the_layered_rules() {
    let grid = flat_grid(0.0);
    let params = LayeredGroundParams::default();
    let hole = vec![vec![[-10.0, -10.0], [10.0, -10.0], [10.0, 10.0], [-10.0, 10.0]]];
    let hole_only = StaticTriSet::build(&[], &[], &hole, params).expect("hole");
    let ground = LayeredGround::new(&grid, Some(&hole_only), params);
    let none = LayeredGround::terrain_only(&grid, params);
    // Inside the hole the terrain is cut away: free fall instead of the terrain floor.
    assert!(ground.floor_under([0.0, 0.0], 1.0).is_none());
    assert!(none.floor_under([0.0, 0.0], 1.0).is_some());
    // Outside the hole the terrain answers.
    let outside = ground
        .floor_under([40.0, 40.0], 1.0)
        .expect("terrain outside the hole");
    assert_eq!(outside.y.to_bits(), 0.0f32.to_bits());
    assert_eq!(outside.rule, FloorRule::TerrainInReach);
    // A ray aimed down through the hole finds no ground.
    assert_eq!(ground.solid_entry([0.0, 5.0, 0.0], [0.0, -10.0, 0.0]), None);
    assert!(none.solid_entry([0.0, 5.0, 0.0], [0.0, -10.0, 0.0]).is_some());
    // The set is "empty" by triangle count only: its hole is static geometry.
    assert!(hole_only.is_empty());
    assert_eq!(hole_only.hole_count(), 1);
}
