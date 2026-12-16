// SPDX-License-Identifier: MPL-2.0
//! Geometry, spatial-index, mesh-ground, snapshot and order-independence tests for
//! `geom::tri_index`, `geom::poly2` and `geom::tris` (spec 142 § 4.3).

use regia_phys_core::Snapshot;
use regia_phys_core::det_math::{DetMath, PortableTrig};
use regia_phys_core::float::{det_max, det_min};
use regia_phys_core::geom::TerrainHeight;
use regia_phys_core::geom::poly2::{
    clip_slab, closest_xz, polygon_contains, ride_axis, segment_polygon_distance,
};
use regia_phys_core::geom::tri_index::{TriIndex, aabb_overlaps};
use regia_phys_core::geom::tris::{
    GroundHit, LayeredGroundParams, MeshGroundError, MeshGroundParams, MeshGroundSet, PlacedTriangles,
    StaticTriSet, SurfaceLimits, SurfacesError, TriRole, area2, extend_placement_key, height_on_tri,
    outward_ny,
};
use regia_phys_core::hash::StateHash;
use regia_phys_core::query::floor::FloorQuery;
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::state;

fn partner_layered_fixture() -> LayeredGroundParams {
    LayeredGroundParams {
        walkable_ny: 0.7,
        step_up: 1.0,
        head_clearance: 1.5,
        wall_foot: 0.5,
        wall_radius_min: 0.3,
        wall_radius_max: 4.0,
        cell: 8.0,
        overhead_reach: 80.0,
        lost_depth: 50.0,
        ride_base: 2.0,
        ride_kink: 0.75,
        ride_fall: 500.0,
        shot_step: 2.5,
        shot_max_steps: 2048,
        shot_refine: 12,
        edge_slack: 1e-5,
        overhead_clearance_eps: 0.25,
        head_slop: 1e-3,
        roof_normal_epsilon: 1e-5,
        wall_passes: 2,
        limits: SurfaceLimits {
            max_triangles: 1 << 20,
            max_cells: 1 << 20,
            max_references: 1 << 22,
            max_axis_cells: 1 << 14,
            max_holes: 1 << 14,
            max_hole_vertices: 1 << 21,
        },
    }
}

fn partner_mesh_fixture() -> MeshGroundParams {
    MeshGroundParams {
        floor_ny: 0.7_f32 + 0.02_f32,
        max_classes: 256,
        max_class_floors: 4096,
        max_class_walls: 16_384,
        max_class_extent: 4096.0,
        max_placed_floors: 1 << 18,
        max_placed_walls: 1 << 18,
    }
}

fn quad(y: f32, x0: f32, x1: f32, z0: f32, z1: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[x0, y, z0], [x1, y, z0], [x1, y, z1]],
        [[x0, y, z0], [x1, y, z1], [x0, y, z1]],
    ]
}

const IDENTITY_BASIS: [[f32; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

fn deck() -> Vec<[[f32; 3]; 3]> {
    // A 10 x 10 slab from y = 4 to 5: top up, bottom down, one side wall.
    vec![
        [[-5.0, 5.0, -5.0], [-5.0, 5.0, 5.0], [5.0, 5.0, 5.0]],
        [[-5.0, 5.0, -5.0], [5.0, 5.0, 5.0], [5.0, 5.0, -5.0]],
        [[-5.0, 4.0, -5.0], [5.0, 4.0, 5.0], [-5.0, 4.0, 5.0]],
        [[5.0, 4.0, -5.0], [5.0, 5.0, -5.0], [5.0, 5.0, 5.0]],
    ]
}

#[test]
fn defaults_are_neutral_not_fixture_values() {
    let lp = LayeredGroundParams::default();
    let fp = partner_layered_fixture();
    assert_ne!(lp.step_up.to_bits(), fp.step_up.to_bits());
    assert_ne!(lp.walkable_ny.to_bits(), fp.walkable_ny.to_bits());
    assert_ne!(lp.head_clearance.to_bits(), fp.head_clearance.to_bits());
    assert_ne!(lp.overhead_reach.to_bits(), fp.overhead_reach.to_bits());
    assert_ne!(lp.lost_depth.to_bits(), fp.lost_depth.to_bits());

    let mp = MeshGroundParams::default();
    let fm = partner_mesh_fixture();
    assert_ne!(mp.floor_ny.to_bits(), fm.floor_ny.to_bits());
}

#[test]
fn hostile_surface_extents_and_reference_counts_are_refused_before_indexing() {
    let params = partner_layered_fixture();
    let distant = [
        quad(10.0, 0.0, 5.0, 0.0, 5.0),
        quad(10.0, 1_000_000.0, 1_000_005.0, 1_000_000.0, 1_000_005.0),
    ]
    .concat();
    // 131,005 m along x and 795 m along z each fit the per-axis cap of 16,384 cells, and
    // together need more than the 1M total cells.
    let wide = [
        quad(10.0, 0.0, 5.0, 0.0, 5.0),
        quad(10.0, 131_000.0, 131_005.0, 790.0, 795.0),
    ]
    .concat();
    assert!(matches!(
        StaticTriSet::new_with(&wide, &[], params),
        Err(SurfacesError::TooManyCells)
    ));
    // An extent past the per-axis cap is refused rather than clamped to it.
    assert!(matches!(
        StaticTriSet::new_with(&distant, &[], params),
        Err(SurfacesError::TooManyAxisCells(n)) if n > 1 << 14
    ));
    let extreme = quad(10.0, -f32::MAX, f32::MAX, -f32::MAX, f32::MAX);
    // Finite coordinates may still overflow their edge vectors; that is refused too.
    assert_eq!(
        StaticTriSet::new_with(&extreme, &[], params).err(),
        Some(SurfacesError::NormalOverflow)
    );
    let large = quad(10.0, 0.0, 8000.0, 0.0, 8000.0);
    let overlapping = [large[0]; 5];
    assert!(matches!(
        StaticTriSet::new_with(&overlapping, &[], params),
        Err(SurfacesError::TooManyReferences)
    ));
    let tiny_limits = LayeredGroundParams {
        limits: SurfaceLimits {
            max_triangles: 1,
            ..params.limits
        },
        ..params
    };
    assert_eq!(
        StaticTriSet::new_with(&quad(0.0, 0.0, 1.0, 0.0, 1.0), &[], tiny_limits).err(),
        Some(SurfacesError::TooManyTriangles(2))
    );
}

#[test]
fn floors_are_found_in_their_cells_and_holes_by_the_even_odd_rule() {
    let tris: Vec<_> = quad(10.0, 0.0, 20.0, 0.0, 20.0).into_iter().collect();
    let hole = vec![vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]]];
    let s = StaticTriSet::new_with(&tris, &hole, partner_layered_fixture()).expect("surfaces");
    assert_eq!((s.triangle_count(), s.hole_count()), (2, 1));
    assert_eq!(s.highest_floor(5.0, 5.0, 11.0).map(|f| f.0), Some(10.0));
    // The shared diagonal belongs to one of the two triangles.
    assert_eq!(s.highest_floor(7.0, 7.0, 11.0).map(|f| f.0), Some(10.0));
    assert_eq!(s.highest_floor(5.0, 5.0, 9.0), None, "out of reach");
    assert_eq!(s.highest_floor(25.0, 5.0, 11.0), None, "outside");
    assert!(s.in_hole(5.0, 5.0) && !s.in_hole(15.0, 5.0));
}

#[test]
fn solid_triangles_are_never_ground_and_ceilings_are_distinct_from_floors() {
    // A slab's bottom at y = 10, wound facing down (`quad` does): a solid ceiling.
    let params = partner_layered_fixture();
    let down = quad(10.0, 0.0, 20.0, 0.0, 20.0);
    let s = StaticTriSet::build(&[], &down, &[], params).expect("surfaces");
    assert_eq!(s.highest_floor(5.0, 5.0, 20.0), None, "solid, so never ground");
    assert_eq!(s.standing_floor(5.0, 5.0, 20.0), None);
    assert_eq!(s.overhead(5.0, 5.0, 5.0, 20.0), Some(10.0));
    assert!(s.roof_near([5.0, 5.0, 5.0], 6.0, 1.0));
    assert!(s.triangles().iter().all(|t| t.role() == TriRole::Ceiling));
    let mut floors = Vec::new();
    s.floors_at(5.0, 5.0, &mut floors);
    assert!(floors.is_empty());
    // Band queries see the ceiling in a band that reaches it, as they see a wall.
    assert!(s.wall_near((5.0, 5.0), (5.0, 5.0), 9.0, 12.0, 1.0));
    assert!(!s.wall_near((5.0, 5.0), (5.0, 5.0), 2.0, 5.0, 1.0));
    // The same slab given as floor triangles is a floor on both faces.
    let levels = StaticTriSet::new_with(&down, &[], params).expect("levels");
    assert_eq!(levels.highest_floor(5.0, 5.0, 20.0).map(|f| f.0), Some(10.0));
    assert!(levels.triangles().iter().all(|t| t.role() == TriRole::Floor));
    // Merging keeps every triangle's kind and preserves the base fingerprint.
    let merged = s.merged_with_holes(&[], &[], &[]).expect("merged");
    assert_eq!(merged.triangle_count(), 2);
    assert_eq!(merged.fingerprint(), s.fingerprint());
    assert_eq!(merged.highest_floor(5.0, 5.0, 20.0), None);
    assert_eq!(merged.overhead(5.0, 5.0, 5.0, 20.0), Some(10.0));
    assert!(merged.triangles().iter().all(|t| t.role() == TriRole::Ceiling));
}

#[test]
fn shots_hit_triangles_from_either_side() {
    let tris: Vec<_> = quad(10.0, -5.0, 5.0, -5.0, 5.0).into_iter().collect();
    let s = StaticTriSet::new_with(&tris, &[], partner_layered_fixture()).expect("surfaces");
    let mut scratch = Vec::new();
    let t = s.segment_hit([0.0, 20.0, 0.0], [0.0, -20.0, 0.0], &mut scratch);
    assert_eq!(t, Some(0.5));
    let t = s.segment_hit([0.0, 0.0, 0.0], [0.0, 20.0, 0.0], &mut scratch);
    assert_eq!(t, Some(0.5));
    assert_eq!(
        s.segment_hit([9.0, 0.0, 0.0], [0.0, 20.0, 0.0], &mut scratch),
        None
    );
}

#[test]
fn refuses_bad_input() {
    let params = partner_layered_fixture();
    assert_eq!(
        StaticTriSet::new_with(&[[[f32::NAN, 0.0, 0.0]; 3]], &[], params).err(),
        Some(SurfacesError::NotFinite)
    );
    assert_eq!(
        StaticTriSet::new_with(&[], &[vec![[0.0, 0.0]; 2]], params).err(),
        Some(SurfacesError::BadHole(0))
    );
    assert_eq!(
        StaticTriSet::new_with(&[], &[], LayeredGroundParams { cell: 0.0, ..params }).err(),
        Some(SurfacesError::InvalidParams)
    );
    let empty = StaticTriSet::new_with(&[], &[], params).expect("empty");
    assert_eq!(empty.highest_floor(0.0, 0.0, 10.0), None);
    assert_eq!(empty.standing_floor(0.0, 0.0, 10.0), None);
    assert_eq!(empty.overhead(0.0, 0.0, 0.0, 10.0), None);
    assert!(!empty.in_hole(0.0, 0.0));
}

#[test]
fn repeated_extreme_floors_remain_dirty_inputs() {
    let params = partner_layered_fixture();
    let floor = [[0.0, 1e20, 0.0], [10.0, 1e20, 10.0], [10.0, 1e20, 0.0]];
    let old = StaticTriSet::new_with(&[floor], &[], params).expect("old");
    let new = StaticTriSet::new_with(&[floor, floor], &[], params).expect("new");
    assert!(!new.changed_bounds(&old).is_empty());
}

#[test]
fn wall_near_matches_the_sorted_candidate_query() {
    let floor = [
        [[-16.0, 0.0, -16.0], [16.0, 0.0, 16.0], [16.0, 0.0, -16.0]],
        [[-16.0, 0.0, -16.0], [-16.0, 0.0, 16.0], [16.0, 0.0, 16.0]],
    ];
    let walls = [
        [[-16.0, 0.0, 0.0], [16.0, 0.0, 0.0], [16.0, 12.0, 0.0]],
        [[-16.0, 0.0, 0.0], [16.0, 12.0, 0.0], [-16.0, 12.0, 0.0]],
        [[-16.0, 8.0, -16.0], [16.0, 8.0, -16.0], [16.0, 8.0, 16.0]],
        [[-16.0, 8.0, -16.0], [16.0, 8.0, 16.0], [-16.0, 8.0, 16.0]],
    ];
    let s = StaticTriSet::build(&floor, &walls, &[], partner_layered_fixture()).expect("surfaces");
    let mut scratch = Vec::new();
    let (mut near, mut clear) = (0, 0);
    for ix in -12..=12 {
        for iz in -12..=12 {
            let a = (ix as f32 * 2.0, iz as f32 * 2.0);
            for b in [a, (a.0 + 19.0, a.1 - 11.0)] {
                for r in [0.0, 0.25, 1.0, 3.0, 10.0] {
                    for y0 in [-1.0, 0.0, 2.0, 6.0, 9.0, 15.0] {
                        let y1 = y0 + 4.0;
                        s.within(
                            det_min(a.0, b.0) - r,
                            det_min(a.1, b.1) - r,
                            det_max(a.0, b.0) + r,
                            det_max(a.1, b.1) + r,
                            &mut scratch,
                        );
                        let expected = scratch.iter().any(|&i| {
                            let t = &s.triangles()[i as usize];
                            if t.is_floor() || t.hi()[1] < y0 || t.lo()[1] > y1 {
                                return false;
                            }
                            let poly = clip_slab(&t.corners(), y0, y1);
                            poly.len() >= 2 && segment_polygon_distance(&poly, a, b) < r
                        });
                        let actual = s.wall_near(a, b, y0, y1, r);
                        assert_eq!(actual, expected, "{a:?} {b:?} {y0} {r}");
                        if actual {
                            near += 1;
                        } else {
                            clear += 1;
                        }
                    }
                }
            }
        }
    }
    assert!(near > 0 && clear > 0);
}

#[test]
fn stack_clipping_and_projection_match_allocating_geometry_bit_for_bit() {
    let mut state_lcg = 19u32;
    let mut sample = || {
        state_lcg = state_lcg.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((state_lcg >> 16) as i16) as f32 / 2048.0
    };
    let bits = |p: &[f32; 3]| [p[0].to_bits(), p[1].to_bits(), p[2].to_bits()];
    for case in 0u32..128 {
        let mut tri = core::array::from_fn(|_| [sample(), sample(), sample()]);
        if case.is_multiple_of(4) {
            for p in &mut tri {
                p[1] = 0.0;
            }
        } else if case % 4 == 1 {
            tri[0][1] = -1.0;
            tri[1][1] = 0.0;
            tri[2][1] = 1.0;
        } else if case % 4 == 2 {
            tri[2] = tri[0];
        }
        for y0 in [-8.0, 0.0, 1.0, 8.0] {
            for width in [0.0, 0.25, 8.0] {
                let reference = clip_slab_reference(&tri, y0, y0 + width);
                let actual = clip_slab(&tri, y0, y0 + width);
                assert_eq!(
                    actual.iter().map(bits).collect::<Vec<_>>(),
                    reference.iter().map(bits).collect::<Vec<_>>()
                );
                for x in [-8.0, -0.0, 1.25, 8.0] {
                    for z in [-8.0, -0.0, 1.25, 8.0] {
                        let (d, (qx, qz)) = closest_xz(&actual, x, z);
                        let (rd, (rx, rz)) = closest_xz_reference(&reference, x, z);
                        assert_eq!(
                            [d.to_bits(), qx.to_bits(), qz.to_bits()],
                            [rd.to_bits(), rx.to_bits(), rz.to_bits()]
                        );
                    }
                }
            }
        }
    }
}

/// Allocating reference for slab clipping between heights `y0` and `y1`.
fn clip_slab_reference(poly: &[[f32; 3]], y0: f32, y1: f32) -> Vec<[f32; 3]> {
    let clip = |pts: &[[f32; 3]], keep: &dyn Fn(f32) -> f32| -> Vec<[f32; 3]> {
        let mut out = Vec::with_capacity(pts.len() + 2);
        for i in 0..pts.len() {
            let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
            let (da, db) = (keep(a[1]), keep(b[1]));
            if da >= 0.0 {
                out.push(a);
            }
            if (da >= 0.0) != (db >= 0.0) {
                let t = da / (da - db);
                out.push([
                    a[0] + (b[0] - a[0]) * t,
                    a[1] + (b[1] - a[1]) * t,
                    a[2] + (b[2] - a[2]) * t,
                ]);
            }
        }
        out
    };
    let lower = clip(poly, &|y| y - y0);
    if lower.is_empty() {
        return lower;
    }
    clip(&lower, &|y| y1 - y)
}

/// Two-comparison clamp matching `f32::clamp` without firing disallowed-method lints.
fn clamp_keep_sign(x: f32, lo: f32, hi: f32) -> f32 {
    let mut r = x;
    if r < lo {
        r = lo;
    }
    if r > hi {
        r = hi;
    }
    r
}

/// Allocating reference for closest point on a polygon in XZ.
fn closest_xz_reference(poly: &[[f32; 3]], x: f32, z: f32) -> (f32, (f32, f32)) {
    let pts: Vec<[f32; 2]> = poly.iter().map(|p| [p[0], p[2]]).collect();
    let mut area = 0.0;
    for i in 0..pts.len() {
        let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
        area += a[0] * b[1] - b[0] * a[1];
    }
    if area.abs() > 1e-6 && polygon_contains(&pts, x, z) {
        return (0.0, (x, z));
    }
    let mut best = (f32::MAX, (x, z));
    for i in 0..pts.len() {
        let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
        let (ex, ez) = (b[0] - a[0], b[1] - a[1]);
        let l2 = ex * ex + ez * ez;
        let t = if l2 > 0.0 {
            clamp_keep_sign(((x - a[0]) * ex + (z - a[1]) * ez) / l2, 0.0, 1.0)
        } else {
            0.0
        };
        let (qx, qz) = (a[0] + ex * t, a[1] + ez * t);
        let d = DetMath::sqrt(&PortableTrig, (x - qx) * (x - qx) + (z - qz) * (z - qz));
        if d < best.0 {
            best = (d, (qx, qz));
        }
    }
    best
}

#[test]
fn only_upward_faces_are_placed_and_turning_over_turns_them_away() {
    let params = partner_mesh_fixture();
    let og = MeshGroundSet::new_with(vec![("Bridge".into(), deck())], params).expect("ground");
    assert_eq!(og.index_of("BRIDGE"), Some(0));
    assert_eq!(og.index_of("other"), None);
    let mut out = PlacedTriangles::default();
    let pos = [100.0, 20.0, 50.0];
    assert_eq!(
        og.place(0, pos, IDENTITY_BASIS, usize::MAX, usize::MAX, &mut out),
        (2, 2)
    );
    assert!(
        out.floors.iter().flatten().all(|p| p[1] == 25.0),
        "{:?}",
        out.floors
    );
    // Upside down, the old bottom faces up.
    let flipped_basis = [[1.0, 0.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, -1.0]];
    let mut out = PlacedTriangles::default();
    assert_eq!(
        og.place(
            0,
            [0.0, 0.0, 0.0],
            flipped_basis,
            usize::MAX,
            usize::MAX,
            &mut out
        ),
        (1, 3)
    );
    assert!(
        out.floors.iter().flatten().all(|p| p[1] == -4.0),
        "{:?}",
        out.floors
    );
    let mut out = PlacedTriangles::default();
    assert_eq!(
        og.place(0, pos, IDENTITY_BASIS, 1, 1, &mut out),
        (1, 1),
        "room caps it"
    );
}

#[test]
fn walls_are_placed_wound_outward_even_through_a_mirror() {
    let params = partner_mesh_fixture();
    let og = MeshGroundSet::with_walls_and_params(
        vec![("slab".into(), deck()[..2].to_vec(), deck()[2..].to_vec())],
        params,
    )
    .expect("ground");
    assert_eq!((og.triangle_count(), og.wall_count()), (2, 2));
    assert_eq!(og.class_counts().collect::<Vec<_>>(), [("slab", 2, 2)]);
    let mirrored_basis = [[-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    for (pos, basis) in [
        ([3.0, 1.0, 2.0], IDENTITY_BASIS),
        ([0.0, 0.0, 0.0], mirrored_basis),
    ] {
        let mut out = PlacedTriangles::default();
        assert_eq!(og.place(0, pos, basis, usize::MAX, usize::MAX, &mut out), (2, 2));
        let bottom: Vec<f32> = out
            .walls
            .iter()
            .filter(|w| w.iter().all(|p| p[1] < 4.5 + pos[1]))
            .map(outward_ny)
            .collect();
        assert_eq!(bottom.len(), 1, "{:?}", out.walls);
        assert!(bottom[0] < -0.99, "{bottom:?}");
    }
}

#[test]
fn hostile_classes_are_refused() {
    let params = partner_mesh_fixture();
    let many = vec![deck()[0]; params.max_class_floors + 1];
    assert!(matches!(
        MeshGroundSet::new_with(vec![("big".into(), many)], params),
        Err(MeshGroundError::TooManyClassTriangles(_, n)) if n == params.max_class_floors + 1
    ));
    let walls = vec![deck()[3]; params.max_class_walls + 1];
    assert!(matches!(
        MeshGroundSet::with_walls_and_params(vec![("walls".into(), Vec::new(), walls)], params),
        Err(MeshGroundError::TooManyClassWalls(_, n)) if n == params.max_class_walls + 1
    ));
    let far = vec![[
        [0.0, 0.0, 0.0],
        [params.max_class_extent * 2.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
    ]];
    assert_eq!(
        MeshGroundSet::with_walls_and_params(vec![("far wall".into(), Vec::new(), far)], params),
        Err(MeshGroundError::NotFinite)
    );
    let classes = (0..=params.max_classes)
        .map(|i| (format!("c{i}"), Vec::new()))
        .collect();
    assert!(matches!(
        MeshGroundSet::new_with(classes, params),
        Err(MeshGroundError::TooManyClasses(_))
    ));
    let far = vec![[
        [0.0, 0.0, 0.0],
        [params.max_class_extent * 2.0, 0.0, 0.0],
        [0.0, 0.0, 1.0],
    ]];
    assert_eq!(
        MeshGroundSet::new_with(vec![("far".into(), far)], params),
        Err(MeshGroundError::NotFinite)
    );
    let nan = vec![[[f32::NAN, 0.0, 0.0]; 3]];
    assert_eq!(
        MeshGroundSet::new_with(vec![("nan".into(), nan)], params),
        Err(MeshGroundError::NotFinite)
    );
}

#[test]
fn the_fingerprint_follows_names_and_coordinates_not_order() {
    let params = partner_mesh_fixture();
    let a = MeshGroundSet::new_with(vec![("a".into(), deck()), ("b".into(), deck())], params).expect("a");
    let b = MeshGroundSet::new_with(vec![("B".into(), deck()), ("a".into(), deck())], params).expect("b");
    assert_eq!(a.fingerprint(), b.fingerprint());
    let mut moved = deck();
    moved[0][0][1] = 5.5;
    let c = MeshGroundSet::new_with(vec![("a".into(), moved), ("b".into(), deck())], params).expect("c");
    assert_ne!(a.fingerprint(), c.fingerprint());
    assert_eq!((a.class_count(), a.triangle_count()), (2, 8));
    // Walls are part of the identity.
    let d = MeshGroundSet::with_walls_and_params(
        vec![("a".into(), deck(), deck()), ("b".into(), deck(), Vec::new())],
        params,
    )
    .expect("d");
    assert_ne!(a.fingerprint(), d.fingerprint());
}

#[test]
fn place_batch_respects_total_caps_and_keys_are_stable() {
    let params = MeshGroundParams {
        max_placed_floors: 3,
        max_placed_walls: 3,
        ..partner_mesh_fixture()
    };
    let og = MeshGroundSet::new_with(vec![("slab".into(), deck())], params).expect("og");
    let placements = [
        (0usize, [0.0, 0.0, 0.0], IDENTITY_BASIS),
        (0usize, [20.0, 0.0, 0.0], IDENTITY_BASIS),
        (0usize, [40.0, 0.0, 0.0], IDENTITY_BASIS),
    ];
    let mut placed = PlacedTriangles::default();
    og.place_batch(&placements, &mut placed);
    assert_eq!(placed.floors.len(), 3);
    assert_eq!(placed.walls.len(), 3);

    let k1 = extend_placement_key(0xcbf2_9ce4_8422_2325, 0, 0, [1.0, 2.0, 3.0], IDENTITY_BASIS);
    let k2 = extend_placement_key(0xcbf2_9ce4_8422_2325, 0, 0, [1.0, 2.0, 3.0], IDENTITY_BASIS);
    let k3 = extend_placement_key(0xcbf2_9ce4_8422_2325, 1, 0, [1.0, 2.0, 3.0], IDENTITY_BASIS);
    assert_eq!(k1, k2);
    assert_ne!(k1, k3);
    assert!(area2(&deck()[0]) > 99.0);
}

/// Brute-force linear `TriIndex` returning exact AABB-overlapping triangle ids in ascending order.
struct LinearIndex<'a>(&'a StaticTriSet);

impl TriIndex for LinearIndex<'_> {
    fn query_box(&self, lo: [f32; 3], hi: [f32; 3], out: &mut Vec<u32>) {
        out.clear();
        if lo[0] > hi[0]
            || lo[1] > hi[1]
            || lo[2] > hi[2]
            || !lo.iter().all(|v| !v.is_nan())
            || !hi.iter().all(|v| !v.is_nan())
        {
            return;
        }
        for (id, t) in self.0.triangles().iter().enumerate() {
            if aabb_overlaps(t.lo(), t.hi(), lo, hi) {
                out.push(id as u32);
            }
        }
    }
}

/// Wrapper `TriIndex` that emits the exact same candidate set as `inner`, in reversed order.
struct ReversedIndex<'a, I>(&'a I);

impl<I: TriIndex> TriIndex for ReversedIndex<'_, I> {
    fn query_box(&self, lo: [f32; 3], hi: [f32; 3], out: &mut Vec<u32>) {
        self.0.query_box(lo, hi, out);
        out.reverse();
    }

    fn query_column(&self, x: f32, z: f32, out: &mut Vec<u32>) {
        self.0.query_column(x, z, out);
        out.reverse();
    }

    fn any_in_box(&self, lo: [f32; 3], hi: [f32; 3], visit: &mut dyn FnMut(u32) -> bool) -> bool {
        let mut scratch = Vec::new();
        self.query_box(lo, hi, &mut scratch);
        scratch.into_iter().any(visit)
    }
}

#[test]
fn tri_index_candidate_sets_match_linear_and_queries_are_order_independent() {
    // Include intentional tie cases: a flat floor and a sloped ramp meeting at y = 5 along x = 0,
    // two coplanar floors with opposite normals, a vertical wall, and an overhead solid ceiling.
    let floors = [
        // Two triangles sharing (0, 5, z) with different slopes (tie at x = 0!).
        [[-8.0, 5.0, -8.0], [0.0, 5.0, -8.0], [0.0, 5.0, 8.0]],
        [[0.0, 5.0, -8.0], [8.0, 7.0, -8.0], [0.0, 5.0, 8.0]],
        // Second identical-height floor at y = 5 with reversed winding (opposite normal).
        [[0.0, 5.0, 8.0], [0.0, 5.0, -8.0], [-8.0, 5.0, -8.0]],
        // Upper deck at y = 12.
        [[-6.0, 12.0, -6.0], [6.0, 12.0, -6.0], [6.0, 12.0, 6.0]],
        // Vertical wall in floor list (classified as wall).
        [[4.0, 0.0, -6.0], [4.0, 0.0, 6.0], [4.0, 10.0, 6.0]],
    ];
    let solid = [
        // Downward ceiling at y = 9.
        [[-10.0, 9.0, -10.0], [10.0, 9.0, -10.0], [10.0, 9.0, 10.0]],
        // Overlapping ceiling at y = 9 (tie).
        [[-10.0, 9.0, -10.0], [10.0, 9.0, 10.0], [-10.0, 9.0, 10.0]],
        // Solid wall.
        [[-5.0, 0.0, -5.0], [-5.0, 8.0, -5.0], [-5.0, 8.0, 5.0]],
    ];
    let s = StaticTriSet::build(&floors, &solid, &[], partner_layered_fixture()).expect("set");
    let linear = LinearIndex(&s);
    let reversed = ReversedIndex(&s);

    let mut a = Vec::new();
    let mut b = Vec::new();
    let mut c = Vec::new();

    for ix in -12..=12 {
        for iz in -12..=12 {
            let (x, z) = (ix as f32 * 1.0, iz as f32 * 1.0);
            s.query_column(x, z, &mut a);
            linear.query_column(x, z, &mut b);
            reversed.query_column(x, z, &mut c);
            assert_eq!(a, b, "column candidate set mismatch at ({x}, {z})");
            c.sort_unstable();
            assert_eq!(a, c, "reversed column candidate set mismatch at ({x}, {z})");

            for reach in [4.0, 5.0, 10.0, 15.0] {
                let hf_fwd = s.highest_floor_with(&s, x, z, reach, &mut a);
                let hf_rev = s.highest_floor_with(&reversed, x, z, reach, &mut b);
                assert_eq!(
                    hf_fwd.map(|(h, n)| (h.to_bits(), n.map(f32::to_bits))),
                    hf_rev.map(|(h, n)| (h.to_bits(), n.map(f32::to_bits))),
                    "highest_floor_with order dependence at ({x}, {z}, {reach})"
                );

                let sf_fwd = s.standing_floor_with(&s, x, z, reach, &mut a);
                let sf_rev = s.standing_floor_with(&reversed, x, z, reach, &mut b);
                assert_eq!(
                    sf_fwd.map(f32::to_bits),
                    sf_rev.map(f32::to_bits),
                    "standing_floor_with order dependence at ({x}, {z}, {reach})"
                );
            }

            for y in [0.0, 4.5, 8.5, 11.0] {
                let ov_fwd = s.overhead_with(&s, x, z, y, 20.0, &mut a);
                let ov_rev = s.overhead_with(&reversed, x, z, y, 20.0, &mut b);
                assert_eq!(
                    ov_fwd.map(f32::to_bits),
                    ov_rev.map(f32::to_bits),
                    "overhead_with order dependence at ({x}, {z}, {y})"
                );

                let rn_fwd = s.roof_near_with(&s, [x, y, z], 4.0, 1.5);
                let rn_rev = s.roof_near_with(&reversed, [x, y, z], 4.0, 1.5);
                assert_eq!(rn_fwd, rn_rev);
            }

            let mut fl_fwd = Vec::new();
            let mut fl_rev = Vec::new();
            s.floors_at_with(&s, x, z, &mut a, &mut fl_fwd);
            s.floors_at_with(&reversed, x, z, &mut b, &mut fl_rev);
            assert_eq!(
                fl_fwd.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                fl_rev.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                "floors_at_with order dependence at ({x}, {z})"
            );

            let wn_fwd = s.wall_near_with(&s, (x, z), (x + 3.0, z - 2.0), 1.0, 9.5, 1.0);
            let wn_rev = s.wall_near_with(&reversed, (x, z), (x + 3.0, z - 2.0), 1.0, 9.5, 1.0);
            assert_eq!(wn_fwd, wn_rev);

            let sh_fwd = s.segment_hit_with(&s, [x, 15.0, z], [0.0, -20.0, 0.0], &mut a);
            let sh_rev = s.segment_hit_with(&reversed, [x, 15.0, z], [0.0, -20.0, 0.0], &mut b);
            assert_eq!(
                sh_fwd.map(f32::to_bits),
                sh_rev.map(f32::to_bits),
                "segment_hit_with order dependence at ({x}, {z})"
            );
        }
    }

    // Box queries over several 3D boxes match linear scan identically.
    for lo in [[-10.0, 0.0, -10.0], [-2.0, 4.0, -2.0], [3.0, 8.5, -1.0]] {
        let hi = [lo[0] + 6.0, lo[1] + 6.0, lo[2] + 6.0];
        s.query_box(lo, hi, &mut a);
        linear.query_box(lo, hi, &mut b);
        reversed.query_box(lo, hi, &mut c);
        assert_eq!(a, b);
        c.sort_unstable();
        assert_eq!(a, c);
    }
}

#[test]
fn snapshot_and_state_hash_round_trip_rebuild_indexes() {
    let params = partner_layered_fixture();
    let tris = quad(6.0, -8.0, 8.0, -8.0, 8.0);
    let solid = quad(14.0, -4.0, 4.0, -4.0, 4.0);
    let holes = vec![vec![[-2.0, -2.0], [2.0, -2.0], [2.0, 2.0], [-2.0, 2.0]]];
    let set = StaticTriSet::build(&tris, &solid, &holes, params).expect("set");

    let bytes = state::snapshot(&set, 42).expect("snapshot StaticTriSet");
    let (tick, restored): (u64, StaticTriSet) = state::restore(&bytes).expect("restore StaticTriSet");
    assert_eq!(tick, 42);
    assert_eq!(set.state_hash(), restored.state_hash());
    assert_eq!(set.fingerprint(), restored.fingerprint());
    assert_eq!(set.csr_starts(), restored.csr_starts());
    assert_eq!(set.csr_items(), restored.csr_items());
    assert_eq!(set.triangle_count(), restored.triangle_count());
    assert_eq!(set.hole_count(), restored.hole_count());

    // Cell size is saved and rebuilds the CSR grid. The state hash leaves it out: it only
    // shapes that derived grid, so the same geometry hashes the same at another cell size.
    let alt = StaticTriSet::build(
        &tris,
        &solid,
        &holes,
        LayeredGroundParams { cell: 16.0, ..params },
    )
    .expect("alt");
    assert_eq!(set.fingerprint(), alt.fingerprint());
    assert_eq!(set.state_hash(), alt.state_hash());
    assert_ne!(set.grid_dims(), alt.grid_dims());

    let mg = MeshGroundSet::with_walls_and_params(
        vec![("ramp".into(), deck()[..2].to_vec(), deck()[2..].to_vec())],
        partner_mesh_fixture(),
    )
    .expect("mg");
    let mg_bytes = state::snapshot(&mg, 7).expect("snapshot MeshGroundSet");
    let (mg_tick, mg_restored): (u64, MeshGroundSet) =
        state::restore(&mg_bytes).expect("restore MeshGroundSet");
    assert_eq!(mg_tick, 7);
    assert_eq!(mg.state_hash(), mg_restored.state_hash());
    assert_eq!(mg.fingerprint(), mg_restored.fingerprint());

    let hit = GroundHit {
        height: 6.0,
        normal: [0.0, 1.0, 0.0],
        terrain: false,
    };
    let hit_bytes = state::snapshot(&hit, 9).expect("snapshot GroundHit");
    let (hit_tick, hit_restored): (u64, GroundHit) = state::restore(&hit_bytes).expect("restore GroundHit");
    assert_eq!((hit_tick, hit_restored), (9, hit));
    assert_eq!(hit.state_hash(), hit_restored.state_hash());
}

#[test]
fn shared_height_on_and_ride_axis_edge_cases() {
    let tri = [[0.0, 2.0, 0.0], [4.0, 6.0, 0.0], [0.0, 2.0, 4.0]];
    assert_eq!(height_on_tri(tri[0], tri[1], tri[2], 2.0, 1.0, 1e-5), Some(4.0));
    assert_eq!(height_on_tri(tri[0], tri[1], tri[2], -1.0, 1.0, 1e-5), None);
    // Degenerate vertical triangle returns None.
    assert_eq!(
        height_on_tri([0.0, 0.0, 0.0], [0.0, 5.0, 0.0], [0.0, 5.0, 4.0], 0.0, 1.0, 1e-5),
        None
    );
    // Ride axis: smooth grade uses central difference; kink picks gentler side; fall drops side.
    assert!((ride_axis(10.0, 12.0, 8.0, 10.0, 2.0, 0.75, 500.0) - 1.0).abs() < 1e-6);
    assert!((ride_axis(10.0, 16.0, 9.5, 10.0, 2.0, 0.75, 500.0) - 0.25).abs() < 1e-6);
    assert!((ride_axis(10.0, 12.0, -900.0, 10.0, 2.0, 0.75, 500.0) - 1.0).abs() < 1e-6);
}

#[test]
fn changed_bounds_handles_grid_shift_hole_edits_and_bounded_dedup() {
    let params = partner_layered_fixture();
    let base_tri = [[0.0, 5.0, 0.0], [8.0, 5.0, 0.0], [8.0, 5.0, 8.0]];
    let a = StaticTriSet::new_with(&[base_tri], &[], params).expect("a");
    let dup = StaticTriSet::new_with(&[base_tri, base_tri], &[], params).expect("dup");
    assert!(dup.same_query_grid(&a));
    assert!(dup.complete_query_grid());
    assert!(
        dup.changed_bounds(&a).is_empty(),
        "identical bounded floor duplicates produce no dirty rect"
    );

    // Shifting the grid origin marks the old triangle's box edges dirty as well as the new tri.
    let shifted_tri = [[-20.0, 5.0, -20.0], [-12.0, 5.0, -20.0], [-12.0, 5.0, -12.0]];
    let shifted = a.merged_with_holes(&[shifted_tri], &[], &[]).expect("shifted");
    assert!(!shifted.same_query_grid(&a));
    assert_eq!(shifted.changed_bounds(&a).len(), 5);

    // Changing only holes produces dirty rectangles for the hole bounds.
    let hole = vec![[1.0, 1.0], [4.0, 1.0], [4.0, 4.0]];
    let with_hole = a.merged_with_holes(&[], &[], &[hole]).expect("with_hole");
    assert_eq!(with_hole.changed_bounds(&a), vec![([1.0, 1.0], [4.0, 4.0])]);
}

#[test]
fn mesh_ground_accessors_skip_empty_and_duplicate_names() {
    let empty = MeshGroundSet::new(Vec::new()).expect("empty");
    assert!(empty.is_empty());
    assert_eq!(empty.class_count(), 0);
    let mut out = PlacedTriangles::default();
    assert_eq!(
        empty.place(99, [0.0; 3], IDENTITY_BASIS, 10, 10, &mut out),
        (0, 0),
        "out-of-range class index is a no-op"
    );

    let mg = MeshGroundSet::new(vec![
        ("   ".into(), deck()),
        ("Ramp".into(), deck()[..1].to_vec()),
        ("ramp".into(), deck()),
        ("Arch".into(), deck()[..2].to_vec()),
    ])
    .expect("mg");
    assert!(!mg.is_empty());
    assert!(mg.carries("RAMP"));
    assert!(mg.carries(" arch "));
    assert!(!mg.carries("unknown"));
    assert_eq!(mg.class_names().collect::<Vec<_>>(), ["arch", "ramp"]);
    // Duplicate name kept the first entry (1 triangle, not 4).
    assert_eq!(
        mg.class_counts().collect::<Vec<_>>(),
        [("arch", 2, 0), ("ramp", 1, 0)]
    );
}

#[test]
fn tri_index_ignores_inverted_and_nan_boxes_and_degenerate_tris() {
    let degen = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
    let real = [[0.0, 2.0, 0.0], [4.0, 2.0, 0.0], [0.0, 2.0, 4.0]];
    let s = StaticTriSet::new(&[degen, real], &[]).expect("set");
    assert_eq!(s.triangle_count(), 1);
    assert!(s.complete_query_grid());

    let mut out = Vec::new();
    s.query_box([5.0, 0.0, 0.0], [1.0, 5.0, 5.0], &mut out);
    assert!(out.is_empty(), "inverted box returns empty");
    s.query_box([f32::NAN, 0.0, 0.0], [5.0, 5.0, 5.0], &mut out);
    assert!(out.is_empty(), "NaN box returns empty");
    s.query_column(f32::NAN, 1.0, &mut out);
    assert!(out.is_empty(), "NaN column returns empty");
    assert!(!s.any_in_box([5.0, 0.0, 0.0], [1.0, 5.0, 5.0], &mut |_| true));
}

// ---------------------------------------------------------------------------------------------------------------
// Build refusals: axis cap, hole caps, non-finite normals
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn an_extent_past_the_axis_cap_is_refused_never_truncated() {
    // One floor 200 km long and 1 m wide. Cells of 8 m would need 25,001 along x, past the
    // 16,384-cell cap; clamping to the cap left the triangle in an index whose queries stopped
    // at 131,072 m.
    let long = [[0.0, 0.0, 0.0], [0.0, 0.0, 1.0], [200_000.0, 0.0, 0.0]];
    assert_eq!(
        StaticTriSet::new(&[long], &[]).err(),
        Some(SurfacesError::TooManyAxisCells(25_001))
    );
    // Cells that fit the extent build the same floor, and its whole length answers.
    let wide_cells = LayeredGroundParams {
        cell: 16.0,
        ..LayeredGroundParams::default()
    };
    let s = StaticTriSet::new_with(&[long], &[], wide_cells).expect("fits with larger cells");
    assert!(s.complete_query_grid());
    assert_eq!(s.highest_floor(150_000.0, 0.1, 1.0).map(|f| f.0), Some(0.0));
    assert_eq!(s.highest_floor(199_999.0, 0.0, 1.0).map(|f| f.0), Some(0.0));
    // Two finite triangles so far apart that the extent between them overflows.
    let far = [
        [
            [-f32::MAX, 0.0, 0.0],
            [-f32::MAX, 0.0, 1.0],
            [-f32::MAX, 1.0, 0.0],
        ],
        [[f32::MAX, 0.0, 0.0], [f32::MAX, 0.0, 1.0], [f32::MAX, 1.0, 0.0]],
    ];
    assert_eq!(
        StaticTriSet::new(&far, &[]).err(),
        Some(SurfacesError::TooManyAxisCells(usize::MAX))
    );
}

#[test]
fn finite_vertices_without_a_finite_normal_are_refused() {
    // Each vertex is finite; the cross product of the two legs overflows to infinity and so
    // does its length, so no unit normal exists.
    let huge = [[0.0, 0.0, 0.0], [0.0, 1e20, 0.0], [0.0, 0.0, 1e20]];
    assert_eq!(
        StaticTriSet::new(&[huge], &[]).err(),
        Some(SurfacesError::NormalOverflow)
    );
    assert_eq!(
        StaticTriSet::build(&[], &[huge], &[], partner_layered_fixture()).err(),
        Some(SurfacesError::NormalOverflow)
    );
    // The XZ extent fits one cell, so only the overflowing squared normal rejects this triangle.
    let tall = [[0.0, 0.0, 0.0], [0.0, 1e20, 0.0], [0.0, 0.0, 1.0]];
    assert_eq!(
        StaticTriSet::new(&[tall], &[]).err(),
        Some(SurfacesError::NormalOverflow)
    );
    // An edge vector that overflows is refused wherever it sits in the input.
    let wide = [[-f32::MAX, 0.0, 0.0], [f32::MAX, 0.0, 0.0], [0.0, 1.0, 0.0]];
    assert_eq!(
        StaticTriSet::new(&[deck()[0], wide], &[]).err(),
        Some(SurfacesError::NormalOverflow)
    );
    // Every triangle an accepted build holds has a finite unit normal, including a sheer one
    // whose cross product is large but representable.
    let sheer = [[0.0, 0.0, 0.0], [1.0, 1e9, 0.0], [0.0, 1e9, 1.0]];
    for params in [partner_layered_fixture(), LayeredGroundParams::default()] {
        let s = StaticTriSet::new_with(&[deck()[0], sheer], &[], params).expect("accepted");
        assert_eq!(s.triangle_count(), 2);
        assert!(
            s.triangles()
                .iter()
                .all(|t| t.normal().iter().all(|v| v.is_finite()))
        );
    }
}

#[test]
fn hole_and_merge_caps_are_refused_with_typed_errors() {
    let base = partner_layered_fixture();
    let square = vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]];
    let two = vec![square.clone(), square.clone()];
    let capped = |f: fn(SurfaceLimits) -> SurfaceLimits| LayeredGroundParams {
        limits: f(SurfaceLimits::REGIA),
        ..base
    };
    assert_eq!(
        StaticTriSet::new_with(&[], &two, capped(|l| SurfaceLimits { max_holes: 1, ..l })).err(),
        Some(SurfacesError::TooManyHoles(2))
    );
    assert_eq!(
        StaticTriSet::new_with(
            &[],
            std::slice::from_ref(&square),
            capped(|l| SurfaceLimits {
                max_hole_vertices: 2,
                ..l
            })
        )
        .err(),
        Some(SurfacesError::TooManyHoleVertices(3))
    );
    // Each hole fits alone; together they do not.
    assert_eq!(
        StaticTriSet::new_with(
            &[],
            &two,
            capped(|l| SurfaceLimits {
                max_hole_vertices: 5,
                ..l
            })
        )
        .err(),
        Some(SurfacesError::TooManyHoleVertices(6))
    );
    let fits = capped(|l| SurfaceLimits {
        max_holes: 2,
        max_hole_vertices: 6,
        ..l
    });
    assert_eq!(
        StaticTriSet::new_with(&[], &two, fits)
            .expect("fits")
            .hole_count(),
        2
    );

    // A merge checks the combined counts before it builds anything.
    let single = capped(|l| SurfaceLimits {
        max_triangles: 1,
        ..l
    });
    let s = StaticTriSet::new_with(&quad(0.0, 0.0, 1.0, 0.0, 1.0)[..1], &[], single).expect("one");
    let extra = [deck()[0]; 4];
    assert_eq!(
        s.merged_with_holes(&extra, &[], &[]).err(),
        Some(SurfacesError::TooManyTriangles(5))
    );
    let one_hole = capped(|l| SurfaceLimits { max_holes: 1, ..l });
    let s = StaticTriSet::new_with(&[], std::slice::from_ref(&square), one_hole).expect("holed");
    assert_eq!(
        s.merged_with_holes(&[], &[], &two).err(),
        Some(SurfacesError::TooManyHoles(3))
    );
    assert_eq!(
        s.merged_with_holes(&[], &[], std::slice::from_ref(&square)).err(),
        Some(SurfacesError::TooManyHoles(2))
    );
    let five_vertices = capped(|l| SurfaceLimits {
        max_hole_vertices: 5,
        ..l
    });
    let s = StaticTriSet::new_with(&[], std::slice::from_ref(&square), five_vertices).expect("holed");
    assert_eq!(
        s.merged_with_holes(&[], &[], std::slice::from_ref(&square)).err(),
        Some(SurfacesError::TooManyHoleVertices(6))
    );
    // A new hole is reported at its index in the merged list.
    assert_eq!(
        s.merged_with_holes(&[], &[], &[square[..2].to_vec()]).err(),
        Some(SurfacesError::BadHole(1))
    );
}

#[test]
fn state_hash_covers_every_parameter_that_changes_behavior() {
    let p = LayeredGroundParams::default();
    let tris = quad(2.0, 0.0, 8.0, 0.0, 8.0);
    let holes = vec![vec![[1.0, 1.0], [4.0, 1.0], [4.0, 4.0]]];
    let base = StaticTriSet::build(&tris, &[], &holes, p).expect("base");
    let cap = |f: fn(SurfaceLimits) -> SurfaceLimits| LayeredGroundParams {
        limits: f(SurfaceLimits::REGIA),
        ..p
    };
    let variants: Vec<(&str, LayeredGroundParams)> = vec![
        (
            "walkable_ny",
            LayeredGroundParams {
                walkable_ny: 0.6,
                ..p
            },
        ),
        ("step_up", LayeredGroundParams { step_up: 0.6, ..p }),
        (
            "head_clearance",
            LayeredGroundParams {
                head_clearance: 2.0,
                ..p
            },
        ),
        ("wall_foot", LayeredGroundParams { wall_foot: 0.5, ..p }),
        (
            "wall_radius_min",
            LayeredGroundParams {
                wall_radius_min: 0.2,
                ..p
            },
        ),
        (
            "wall_radius_max",
            LayeredGroundParams {
                wall_radius_max: 4.0,
                ..p
            },
        ),
        (
            "overhead_reach",
            LayeredGroundParams {
                overhead_reach: 48.0,
                ..p
            },
        ),
        (
            "lost_depth",
            LayeredGroundParams {
                lost_depth: 48.0,
                ..p
            },
        ),
        ("ride_base", LayeredGroundParams { ride_base: 2.0, ..p }),
        ("ride_kink", LayeredGroundParams { ride_kink: 0.25, ..p }),
        (
            "ride_fall",
            LayeredGroundParams {
                ride_fall: 300.0,
                ..p
            },
        ),
        ("shot_step", LayeredGroundParams { shot_step: 1.0, ..p }),
        (
            "shot_max_steps",
            LayeredGroundParams {
                shot_max_steps: 512,
                ..p
            },
        ),
        ("shot_refine", LayeredGroundParams { shot_refine: 8, ..p }),
        ("edge_slack", LayeredGroundParams { edge_slack: 0.0, ..p }),
        (
            "overhead_clearance_eps",
            LayeredGroundParams {
                overhead_clearance_eps: 3.0,
                ..p
            },
        ),
        ("head_slop", LayeredGroundParams { head_slop: 2e-3, ..p }),
        (
            "roof_normal_epsilon",
            LayeredGroundParams {
                roof_normal_epsilon: 1e-6,
                ..p
            },
        ),
        ("wall_passes", LayeredGroundParams { wall_passes: 3, ..p }),
        (
            "max_triangles",
            cap(|l| SurfaceLimits {
                max_triangles: 999,
                ..l
            }),
        ),
        (
            "max_cells",
            cap(|l| SurfaceLimits {
                max_cells: 1 << 10,
                ..l
            }),
        ),
        (
            "max_references",
            cap(|l| SurfaceLimits {
                max_references: 1 << 10,
                ..l
            }),
        ),
        (
            "max_axis_cells",
            cap(|l| SurfaceLimits {
                max_axis_cells: 1 << 13,
                ..l
            }),
        ),
        ("max_holes", cap(|l| SurfaceLimits { max_holes: 5, ..l })),
        (
            "max_hole_vertices",
            cap(|l| SurfaceLimits {
                max_hole_vertices: 64,
                ..l
            }),
        ),
    ];
    for (name, params) in &variants {
        let other = StaticTriSet::build(&tris, &[], &holes, *params).expect("variant builds");
        assert_ne!(
            base.state_hash(),
            other.state_hash(),
            "{name} must change the hash"
        );
    }
    // Two of them change an answer on identical geometry: the floor edge at x = 8 is tolerated
    // only with a slack, and the floor at y = 2 is overhead of y = 0 only while the clearance
    // epsilon stays below 2.
    let (x, z) = (8.000_001_f32, 4.0_f32);
    assert!(base.highest_floor(x, z, 3.0).is_some(), "the edge is tolerated");
    let tight =
        StaticTriSet::build(&tris, &[], &holes, LayeredGroundParams { edge_slack: 0.0, ..p }).expect("tight");
    assert!(tight.highest_floor(x, z, 3.0).is_none(), "no slack, no floor");
    assert_eq!(base.overhead(4.0, 4.0, 0.0, 3.0), Some(2.0));
    let high_eps = StaticTriSet::build(
        &tris,
        &[],
        &holes,
        LayeredGroundParams {
            overhead_clearance_eps: 3.0,
            ..p
        },
    )
    .expect("high eps");
    assert_eq!(high_eps.overhead(4.0, 4.0, 0.0, 3.0), None);
    // The cell size shapes only the derived grid: same hash, different CSR.
    let alt = StaticTriSet::build(&tris, &[], &holes, LayeredGroundParams { cell: 16.0, ..p }).expect("alt");
    assert_eq!(base.state_hash(), alt.state_hash());
    assert_ne!(base.csr_starts(), alt.csr_starts());

    let m = MeshGroundParams::default();
    let classes = vec![("slab".into(), deck()[..2].to_vec(), deck()[2..].to_vec())];
    let mesh = MeshGroundSet::with_walls_and_params(classes.clone(), m).expect("mesh base");
    let mesh_variants: Vec<(&str, MeshGroundParams)> = vec![
        ("floor_ny", MeshGroundParams { floor_ny: 0.5, ..m }),
        ("max_classes", MeshGroundParams { max_classes: 8, ..m }),
        (
            "max_class_floors",
            MeshGroundParams {
                max_class_floors: 4,
                ..m
            },
        ),
        (
            "max_class_walls",
            MeshGroundParams {
                max_class_walls: 4,
                ..m
            },
        ),
        (
            "max_class_extent",
            MeshGroundParams {
                max_class_extent: 16.0,
                ..m
            },
        ),
        (
            "max_placed_floors",
            MeshGroundParams {
                max_placed_floors: 2,
                ..m
            },
        ),
        (
            "max_placed_walls",
            MeshGroundParams {
                max_placed_walls: 2,
                ..m
            },
        ),
    ];
    for (name, params) in &mesh_variants {
        let other = MeshGroundSet::with_walls_and_params(classes.clone(), *params).expect("variant");
        assert_ne!(
            mesh.state_hash(),
            other.state_hash(),
            "{name} must change the mesh hash"
        );
    }
    // The placement caps change what a batch emits on the same classes.
    let capped = MeshGroundSet::with_walls_and_params(
        classes,
        MeshGroundParams {
            max_placed_floors: 3,
            max_placed_walls: 3,
            ..m
        },
    )
    .expect("capped");
    let placements = [
        (0usize, [0.0, 0.0, 0.0], IDENTITY_BASIS),
        (0, [20.0, 0.0, 0.0], IDENTITY_BASIS),
    ];
    let (mut full, mut few) = (PlacedTriangles::default(), PlacedTriangles::default());
    mesh.place_batch(&placements, &mut full);
    capped.place_batch(&placements, &mut few);
    assert_eq!((full.floors.len(), few.floors.len()), (4, 3));
}

// ---------------------------------------------------------------------------------------------------------------
// One candidate policy for the direct and the indexed queries
// ---------------------------------------------------------------------------------------------------------------

/// Every column, segment and band answer of the direct queries at `(x, z)`.
fn direct_answers(s: &StaticTriSet, x: f32, z: f32) -> Vec<String> {
    let mut out = Vec::new();
    let (mut scratch, mut floors, mut hits) = (Vec::new(), Vec::new(), Vec::new());
    for reach in [1.0, 2.0, 3.0] {
        out.push(format!("{:?}", s.highest_floor(x, z, reach)));
        out.push(format!("{:?}", s.highest_floor_hit(x, z, reach)));
        out.push(format!("{:?}", s.standing_floor(x, z, reach)));
    }
    for (y, reach) in [(0.0, 3.0), (0.0, 6.0), (2.0, 4.0)] {
        out.push(format!("{:?}", s.overhead(x, z, y, reach)));
    }
    s.floors_at(x, z, &mut floors);
    out.push(format!("{floors:?}"));
    s.floor_hits_at(x, z, &mut hits);
    out.push(format!("{hits:?}"));
    for (p0, d) in [
        ([x, 10.0, z], [0.0, -20.0, 0.0]),
        ([x, 0.0, z], [0.5, 3.0, 0.0]),
        ([x - 1.0, 5.0, z], [2.0, 0.0, 0.0]),
    ] {
        out.push(format!("{:?}", s.segment_hit(p0, d, &mut scratch)));
    }
    for radius in [0.0, 0.5] {
        out.push(format!("{}", s.roof_near([x, 0.0, z], 6.0, radius)));
        out.push(format!("{}", s.roof_near([x, 2.5, z], 4.0, radius)));
        out.push(format!("{}", s.wall_near((x, z), (x, z), 0.0, 3.0, radius)));
        out.push(format!("{}", s.wall_near((x, z), (x + 1.0, z), 0.5, 2.5, radius)));
    }
    out
}

/// The same answers through the `_with` queries of any [`TriIndex`], in the same order.
fn indexed_answers<I: TriIndex>(s: &StaticTriSet, index: &I, x: f32, z: f32) -> Vec<String> {
    let mut out = Vec::new();
    let (mut scratch, mut floors, mut hits) = (Vec::new(), Vec::new(), Vec::new());
    for reach in [1.0, 2.0, 3.0] {
        out.push(format!(
            "{:?}",
            s.highest_floor_with(index, x, z, reach, &mut scratch)
        ));
        out.push(format!(
            "{:?}",
            s.highest_floor_hit_with(index, x, z, reach, &mut scratch)
        ));
        out.push(format!(
            "{:?}",
            s.standing_floor_with(index, x, z, reach, &mut scratch)
        ));
    }
    for (y, reach) in [(0.0, 3.0), (0.0, 6.0), (2.0, 4.0)] {
        out.push(format!(
            "{:?}",
            s.overhead_with(index, x, z, y, reach, &mut scratch)
        ));
    }
    s.floors_at_with(index, x, z, &mut scratch, &mut floors);
    out.push(format!("{floors:?}"));
    s.floor_hits_at_with(index, x, z, &mut scratch, &mut hits);
    out.push(format!("{hits:?}"));
    for (p0, d) in [
        ([x, 10.0, z], [0.0, -20.0, 0.0]),
        ([x, 0.0, z], [0.5, 3.0, 0.0]),
        ([x - 1.0, 5.0, z], [2.0, 0.0, 0.0]),
    ] {
        out.push(format!("{:?}", s.segment_hit_with(index, p0, d, &mut scratch)));
    }
    for radius in [0.0, 0.5] {
        out.push(format!("{}", s.roof_near_with(index, [x, 0.0, z], 6.0, radius)));
        out.push(format!("{}", s.roof_near_with(index, [x, 2.5, z], 4.0, radius)));
        out.push(format!(
            "{}",
            s.wall_near_with(index, (x, z), (x, z), 0.0, 3.0, radius)
        ));
        out.push(format!(
            "{}",
            s.wall_near_with(index, (x, z), (x + 1.0, z), 0.5, 2.5, radius)
        ));
    }
    out
}

#[test]
fn direct_and_indexed_queries_agree_along_tolerated_edges() {
    // Upper floor: the right triangle (1, 1), (1, 3), (3, 1) at y = 2. A lower floor lies under
    // it, a solid ceiling at y = 5 covers a larger square and a vertical wall stands on x = 3.
    let floors = [
        [[1.0, 2.0, 1.0], [1.0, 2.0, 3.0], [3.0, 2.0, 1.0]],
        [[0.0, 0.0, 0.0], [0.0, 0.0, 4.0], [4.0, 0.0, 0.0]],
        [[0.0, 0.0, 0.0], [4.0, 0.0, 0.0], [4.0, 0.0, 4.0]],
    ];
    let solid = [
        [[1.0, 5.0, 1.0], [4.0, 5.0, 1.0], [4.0, 5.0, 4.0]],
        [[1.0, 5.0, 1.0], [4.0, 5.0, 4.0], [1.0, 5.0, 4.0]],
        [[3.0, 0.0, 1.0], [3.0, 0.0, 3.0], [3.0, 3.0, 1.0]],
    ];
    let coarse =
        StaticTriSet::build(&floors, &solid, &[], LayeredGroundParams::default()).expect("coarse cells");
    // Cell boundaries every 0.25 m from the grid origin cut through the edges swept below, so
    // the same points take the multi-cell path of the direct column queries.
    let fine = StaticTriSet::build(
        &floors,
        &solid,
        &[],
        LayeredGroundParams {
            cell: 0.25,
            ..LayeredGroundParams::default()
        },
    )
    .expect("fine cells");
    let upper_only = StaticTriSet::new(&floors[..1], &[]).expect("upper floor");
    let bvh = coarse.build_bvh_index();
    let linear = LinearIndex(&coarse);
    let reversed = ReversedIndex(&linear);
    assert!(coarse.slack_margin() > 0.0 && coarse.slack_margin() < 1e-3);
    assert_eq!(coarse.slack_margin().to_bits(), fine.slack_margin().to_bits());

    // The point sits just past the upper floor's XZ box and one lower triangle's diagonal.
    // Barycentric slack includes those two; the other lower triangle contains the point.
    let (x, z) = (3.000_001_f32, 1.0_f32);
    let (upper, _) = coarse.highest_floor(x, z, 3.0).expect("tolerated by the slack");
    assert!((upper - 2.0).abs() < 1e-4, "the upper floor answers: {upper}");
    let mut floors = Vec::new();
    coarse.floors_at(x, z, &mut floors);
    assert_eq!(floors.len(), 3, "every level is listed: {floors:?}");
    assert!(
        floors[0] > 1.0 && floors[1] < 1.0 && floors[2] < 1.0,
        "ids ascend: {floors:?}"
    );
    assert!(
        upper_only.highest_floor(3.001, 1.0, 3.0).is_none(),
        "past the upper floor's slack"
    );
    assert_eq!(
        coarse.highest_floor(3.001, 1.0, 3.0).map(|(y, _)| y),
        Some(0.0),
        "the lower floor still covers the point"
    );
    // The exact column of the `TriIndex` contract does not hold the upper floor there (its XZ
    // box ends at x = 3); only the slack column does.
    let mut column = Vec::new();
    coarse.query_column(x, z, &mut column);
    assert!(
        column.iter().all(|&id| id != 0),
        "the exact column must miss the upper floor: {column:?}"
    );

    let mut compared = 0;
    for (cx, cz) in [
        (3.0f32, 1.0f32),
        (3.0, 3.0),
        (1.0, 3.0),
        (4.0, 2.5),
        (1.5, 2.5),
        (3.0, 2.0),
        (4.0, 4.0),
    ] {
        for delta in [
            0.0, 1e-6, -1e-6, 4e-6, -4e-6, 1e-5, -1e-5, 3e-5, -3e-5, 1e-4, -1e-4,
        ] {
            for (px, pz) in [(cx + delta, cz), (cx, cz + delta)] {
                let direct = direct_answers(&coarse, px, pz);
                assert_eq!(
                    indexed_answers(&coarse, &coarse, px, pz),
                    direct,
                    "self index at ({px}, {pz})"
                );
                assert_eq!(
                    indexed_answers(&coarse, &linear, px, pz),
                    direct,
                    "linear index at ({px}, {pz})"
                );
                assert_eq!(
                    indexed_answers(&coarse, &reversed, px, pz),
                    direct,
                    "reversed index at ({px}, {pz})"
                );
                assert_eq!(
                    indexed_answers(&coarse, &bvh, px, pz),
                    direct,
                    "BVH at ({px}, {pz})"
                );
                // The cell size never changes an answer.
                assert_eq!(direct_answers(&fine, px, pz), direct, "cell size at ({px}, {pz})");
                compared += 1;
            }
        }
    }
    assert_eq!(compared, 7 * 11 * 2);
}

#[test]
fn placed_triangles_without_a_finite_normal_are_not_emitted() {
    let og = MeshGroundSet::new_with(vec![("slab".into(), deck())], partner_mesh_fixture()).expect("ground");
    let mut out = PlacedTriangles::default();
    // The basis scales the 10 m deck to 1e21 m, so every cross product of the transformed
    // triangles overflows and no face normal exists.
    let huge = [[1e20, 0.0, 0.0], [0.0, 1e20, 0.0], [0.0, 0.0, 1e20]];
    assert_eq!(
        og.place(0, [0.0; 3], huge, usize::MAX, usize::MAX, &mut out),
        (0, 0)
    );
    assert!(out.floors.is_empty() && out.walls.is_empty());
    // A basis whose triangles keep finite normals still places.
    let big = [[1e8, 0.0, 0.0], [0.0, 1e8, 0.0], [0.0, 0.0, 1e8]];
    assert_eq!(
        og.place(0, [0.0; 3], big, usize::MAX, usize::MAX, &mut out),
        (2, 2)
    );
}

// ---------------------------------------------------------------------------------------------------------------
// Snapshot restore
// ---------------------------------------------------------------------------------------------------------------

fn write_params(w: &mut state::DetWriter, p: &LayeredGroundParams) {
    w.f32(p.walkable_ny);
    w.f32(p.step_up);
    w.f32(p.head_clearance);
    w.f32(p.wall_foot);
    w.f32(p.wall_radius_min);
    w.f32(p.wall_radius_max);
    w.f32(p.cell);
    w.f32(p.overhead_reach);
    w.f32(p.lost_depth);
    w.f32(p.ride_base);
    w.f32(p.ride_kink);
    w.f32(p.ride_fall);
    w.f32(p.shot_step);
    w.u32(p.shot_max_steps);
    w.u32(p.shot_refine);
    w.f32(p.edge_slack);
    w.f32(p.overhead_clearance_eps);
    w.f32(p.head_slop);
    w.f32(p.roof_normal_epsilon);
    w.u32(p.wall_passes);
    w.u64(p.limits.max_triangles as u64);
    w.u64(p.limits.max_cells as u64);
    w.u64(p.limits.max_references as u64);
    w.u64(p.limits.max_axis_cells as u64);
    w.u64(p.limits.max_holes as u64);
    w.u64(p.limits.max_hole_vertices as u64);
}

fn write_tris(w: &mut state::DetWriter, tris: &[[[f32; 3]; 3]]) {
    w.length(tris.len());
    for t in tris {
        for v in t {
            for c in v {
                w.f32(*c);
            }
        }
        w.bool(true);
    }
}

/// Frame a version 2 body that holds `params`, `tris` and the given holes. `Some(3)` writes a
/// whole triangle hole; any other count only announces that many points, and the body ends there.
fn framed(params: &LayeredGroundParams, tris: &[[[f32; 3]; 3]], holes: &[usize]) -> Vec<u8> {
    let mut w = state::DetWriter::new();
    write_params(&mut w, params);
    w.u64(7);
    write_tris(&mut w, tris);
    w.length(holes.len());
    for &hole in holes {
        w.length(hole);
        if hole == 3 {
            for pt in [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]] {
                w.f32(pt[0]);
                w.f32(pt[1]);
            }
        }
    }
    state::frame(
        state::SnapshotKind::State,
        <StaticTriSet as Snapshot>::STATE_TAG,
        2,
        3,
        w,
    )
    .expect("frame")
}

#[test]
fn snapshot_restore_refuses_what_a_build_refuses_and_names_the_old_version() {
    let p = LayeredGroundParams::default();
    let restore = |bytes: &[u8]| {
        state::restore::<StaticTriSet>(bytes)
            .map(|(tick, s)| (tick, s.triangle_count()))
            .map_err(|e| e.code().to_owned())
    };
    assert_eq!(restore(&framed(&p, &deck()[..2], &[3])), Ok((3, 2)));

    let huge = [[0.0, 0.0, 0.0], [0.0, 1e20, 0.0], [0.0, 0.0, 1e20]];
    assert_eq!(restore(&framed(&p, &[huge], &[])), Err("bad_value".into()));
    // A small XZ footprint prevents an axis-limit error from masking normal overflow.
    let tall = [[0.0, 0.0, 0.0], [0.0, 1e20, 0.0], [0.0, 0.0, 1.0]];
    assert_eq!(restore(&framed(&p, &[tall], &[])), Err("bad_value".into()));
    let long = [[0.0, 0.0, 0.0], [0.0, 0.0, 1.0], [200_000.0, 0.0, 0.0]];
    assert_eq!(restore(&framed(&p, &[long], &[])), Err("bad_value".into()));
    // The hole caps the stream carries itself bound what it may announce.
    let with_limits = |f: fn(SurfaceLimits) -> SurfaceLimits| LayeredGroundParams {
        limits: f(SurfaceLimits::REGIA),
        ..p
    };
    let tiny = with_limits(|l| SurfaceLimits {
        max_holes: 2,
        max_hole_vertices: 8,
        ..l
    });
    assert_eq!(restore(&framed(&tiny, &[], &[3, 3])), Ok((3, 0)));
    assert_eq!(restore(&framed(&tiny, &[], &[3, 3, 3])), Err("bad_value".into()));
    assert_eq!(
        restore(&framed(&tiny, &[], &[1_000_000])),
        Err("bad_value".into())
    );
    let five = with_limits(|l| SurfaceLimits {
        max_hole_vertices: 5,
        ..l
    });
    assert_eq!(restore(&framed(&five, &[], &[3, 3])), Err("bad_value".into()));

    // A version 1 body (no hole limits in its parameters) is refused by version, whatever it holds.
    let mut old = state::DetWriter::new();
    for value in [
        p.walkable_ny,
        p.step_up,
        p.head_clearance,
        p.wall_foot,
        p.wall_radius_min,
        p.wall_radius_max,
        p.cell,
        p.overhead_reach,
        p.lost_depth,
        p.ride_base,
        p.ride_kink,
        p.ride_fall,
        p.shot_step,
    ] {
        old.f32(value);
    }
    old.u32(p.shot_max_steps);
    old.u32(p.shot_refine);
    for value in [
        p.edge_slack,
        p.overhead_clearance_eps,
        p.head_slop,
        p.roof_normal_epsilon,
    ] {
        old.f32(value);
    }
    old.u32(p.wall_passes);
    old.u64(p.limits.max_triangles as u64);
    old.u64(p.limits.max_cells as u64);
    old.u64(p.limits.max_references as u64);
    old.u64(p.limits.max_axis_cells as u64);
    old.u64(7);
    write_tris(&mut old, &deck()[..2]);
    old.length(0);
    let bytes = state::frame(
        state::SnapshotKind::State,
        <StaticTriSet as Snapshot>::STATE_TAG,
        1,
        3,
        old,
    )
    .expect("frame");
    assert_eq!(restore(&bytes), Err("bad_version".into()));

    // The hole limits round-trip, so a restored set keeps refusing what it refused.
    let set = StaticTriSet::new_with(&[], &[], tiny).expect("tiny");
    let bytes = state::snapshot(&set, 11).expect("snapshot");
    let (tick, back): (u64, StaticTriSet) = state::restore(&bytes).expect("restore");
    assert_eq!(tick, 11);
    assert_eq!(back.params(), set.params());
    assert_eq!(back.slack_margin(), set.slack_margin());
    let holes = vec![vec![[0.0, 0.0]; 3]; 3];
    assert_eq!(
        back.merged_with_holes(&[], &[], &holes).err(),
        Some(SurfacesError::TooManyHoles(3))
    );
}

/// Terrain that is nowhere: every height lookup is `None`.
struct NoTerrain;

impl TerrainHeight for NoTerrain {
    fn height(&self, _: f32, _: f32) -> Option<f32> {
        None
    }

    fn base_height(&self, _: f32, _: f32) -> Option<f32> {
        None
    }

    fn gradient(&self, _: f32, _: f32) -> Option<[f32; 2]> {
        None
    }
}

#[test]
fn layered_ground_answers_the_same_through_the_grid_and_a_bvh_at_tolerated_edges() {
    // The scene of the edge sweep above, queried the way the layered ground does: once through
    // the set's own grid and once through a BVH.
    let floors = [
        [[1.0, 2.0, 1.0], [1.0, 2.0, 3.0], [3.0, 2.0, 1.0]],
        [[0.0, 0.0, 0.0], [0.0, 0.0, 4.0], [4.0, 0.0, 0.0]],
        [[0.0, 0.0, 0.0], [4.0, 0.0, 0.0], [4.0, 0.0, 4.0]],
    ];
    let solid = [
        [[1.0, 5.0, 1.0], [4.0, 5.0, 1.0], [4.0, 5.0, 4.0]],
        [[1.0, 5.0, 1.0], [4.0, 5.0, 4.0], [1.0, 5.0, 4.0]],
        [[3.0, 0.0, 1.0], [3.0, 0.0, 3.0], [3.0, 3.0, 1.0]],
    ];
    let params = LayeredGroundParams::default();
    let set = StaticTriSet::build(&floors, &solid, &[], params).expect("set");
    let bvh = set.build_bvh_index();
    let grid = LayeredGround::new(&NoTerrain, Some(&set), params);
    let indexed = LayeredGround::with_index(&NoTerrain, &set, &bvh, params);

    // A body a hair past the upper floor's corner, above the lower floor, stands on the upper
    // floor: through the grid and through a BVH alike, since only the slack reaches it.
    let p = [3.000_001_f32, 3.0_f32, 1.0_f32];
    assert!(
        (grid.floor_hit(p).height - 2.0).abs() < 1e-4,
        "{:?}",
        grid.floor_hit(p)
    );
    assert_eq!(indexed.floor_hit(p).state_hash(), grid.floor_hit(p).state_hash());

    let mut compared = 0;
    for (cx, cz) in [
        (3.0f32, 1.0f32),
        (3.0, 3.0),
        (1.0, 3.0),
        (4.0, 2.5),
        (1.5, 2.5),
        (4.0, 4.0),
    ] {
        for delta in [0.0, 1e-6, -1e-6, 1e-5, -1e-5, 1e-4, -1e-4] {
            for y in [0.5, 3.0, 4.5] {
                let at = [cx + delta, y, cz];
                let xz = [at[0], at[2]];
                assert_eq!(
                    indexed.floor_hit(at).state_hash(),
                    grid.floor_hit(at).state_hash()
                );
                assert_eq!(
                    indexed.floor_under(xz, y).map(|s| s.state_hash()),
                    grid.floor_under(xz, y).map(|s| s.state_hash())
                );
                assert_eq!(
                    indexed.nearest_floor(xz, y).map(|s| s.state_hash()),
                    grid.nearest_floor(xz, y).map(|s| s.state_hash())
                );
                assert_eq!(
                    indexed.rest_floor(xz, y, 2.0).map(|s| s.state_hash()),
                    grid.rest_floor(xz, y, 2.0).map(|s| s.state_hash())
                );
                assert_eq!(
                    indexed.ceiling_over(xz, y).map(f32::to_bits),
                    grid.ceiling_over(xz, y).map(f32::to_bits)
                );
                let (ha, ga) = grid.floor(at);
                let (hb, gb) = indexed.floor(at);
                assert_eq!(
                    (ha.to_bits(), ga.map(f32::to_bits)),
                    (hb.to_bits(), gb.map(f32::to_bits))
                );
                let (va, ca) = grid.view_span(at, 2.0);
                let (vb, cb) = indexed.view_span(at, 2.0);
                assert_eq!(
                    (va.to_bits(), ca.map(f32::to_bits)),
                    (vb.to_bits(), cb.map(f32::to_bits))
                );
                compared += 1;
            }
        }
    }
    assert_eq!(compared, 6 * 7 * 3);
}

#[test]
fn invalid_placements_preserve_existing_output() {
    let set = MeshGroundSet::new(vec![("slab".into(), deck())]).expect("mesh ground");
    let retained = PlacedTriangles {
        floors: vec![deck()[0]],
        walls: vec![deck()[3]],
    };
    let mut transforms = vec![([0.0; 3], [[0.0; 3]; 3])];
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        for axis in 0..3 {
            let mut position = [0.0; 3];
            position[axis] = value;
            transforms.push((position, IDENTITY_BASIS));
            for component in 0..3 {
                let mut basis = IDENTITY_BASIS;
                basis[axis][component] = value;
                transforms.push(([0.0; 3], basis));
            }
        }
    }
    for (position, basis) in transforms {
        let mut output = retained.clone();
        assert_eq!(set.place(0, position, basis, 8, 8, &mut output), (0, 0));
        assert_eq!(output, retained);
    }
}

#[test]
fn column_candidates_agree_when_thin_triangle_barycentrics_cancel() {
    let thin = [
        [0.0, 1.0, 0.0],
        [2.0, 1.0, f32::from_bits(2.0_f32.to_bits() + 1)],
        [1.0, 1.0, 1.0],
    ];
    // Subtracting a distant point loses the one-ulp separation of the almost collinear edges.
    assert_eq!(
        height_on_tri(thin[0], thin[1], thin[2], 8.0, 8.0, 1e-5),
        Some(1.0)
    );
    for cell in [8.0, 0.25] {
        let set = StaticTriSet::new_with(
            &[thin],
            &[],
            LayeredGroundParams {
                cell,
                ..LayeredGroundParams::default()
            },
        )
        .expect("finite thin triangle");
        let bvh = set.build_bvh_index();
        let linear = LinearIndex(&set);
        let reversed = ReversedIndex(&linear);
        for (x, z) in [(1.0, 1.0), (8.0, 8.0), (16.0, 16.0), (-8.0, -8.0)] {
            let direct = direct_answers(&set, x, z);
            assert_eq!(direct, indexed_answers(&set, &set, x, z), "grid, cell={cell}");
            assert_eq!(direct, indexed_answers(&set, &bvh, x, z), "BVH, cell={cell}");
            assert_eq!(
                direct,
                indexed_answers(&set, &linear, x, z),
                "linear, cell={cell}"
            );
            assert_eq!(
                direct,
                indexed_answers(&set, &reversed, x, z),
                "reversed, cell={cell}"
            );
        }
        assert_eq!(set.highest_floor(8.0, 8.0, 2.0), None);
        assert_eq!(
            set.highest_floor(1.0, 1.0, 2.0).map(|(height, _)| height),
            Some(1.0)
        );
    }
}

#[test]
fn height_on_tri_and_geom_siblings_reject_nan_inputs() {
    use regia_phys_core::geom::height::{HeightPatchView, sample_patch_slice};

    let tri = [[0.0, 40.0, 0.0], [80.0, 40.0, 0.0], [0.0, 40.0, 80.0]];
    assert_eq!(
        height_on_tri(tri[0], tri[1], tri[2], 10.0, 10.0, 1e-5),
        Some(40.0)
    );
    assert_eq!(height_on_tri(tri[0], tri[1], tri[2], f32::NAN, 10.0, 1e-5), None);
    assert_eq!(height_on_tri(tri[0], tri[1], tri[2], 10.0, f32::NAN, 1e-5), None);
    assert_eq!(height_on_tri(tri[0], tri[1], tri[2], 10.0, 10.0, f32::NAN), None);

    // A NaN x or z in any triangle corner must return None.
    for corner in 0..3 {
        for axis in [0usize, 2] {
            let mut bad = tri;
            bad[corner][axis] = f32::NAN;
            assert_eq!(
                height_on_tri(bad[0], bad[1], bad[2], 10.0, 10.0, 1e-5),
                None,
                "corner {corner} axis {axis} NaN"
            );
        }
    }

    // Sibling: sample_patch_slice must return None for NaN query or origin coordinates.
    let samples = [1.0f32, 2.0, 3.0, 4.0];
    let view = HeightPatchView {
        origin: [0.0, 0.0],
        spacing: 2.0,
        cols: 2,
        rows: 2,
        samples: &samples,
        unset_sentinel: -1.0e9,
        edge_radius_sq: 0.25,
    };
    assert!(sample_patch_slice(&view, 1.0, 1.0).is_some());
    assert_eq!(sample_patch_slice(&view, f32::NAN, 1.0), None);
    assert_eq!(sample_patch_slice(&view, 1.0, f32::NAN), None);

    // Sibling: StaticTriSet::segment_hit_with rejects NaN ray direction even with a custom index.
    let set = StaticTriSet::new(&[tri], &[]).expect("valid triangle");
    let linear = LinearIndex(&set);
    let mut scratch = Vec::new();
    assert_eq!(
        set.segment_hit_with(&linear, [10.0, 50.0, 10.0], [f32::NAN, -20.0, 0.0], &mut scratch),
        None
    );

    // Sibling: HeightGrid::is_in_vertex_cone rejects NaN normals and NaN tolerance.
    use regia_phys_core::geom::height::{Diagonal, GridFrame, HeightGrid, HeightInterp};
    use regia_phys_core::geom::tri_source::TriangleSource;
    use regia_phys_core::linalg::Vec3;
    let hg = HeightGrid::new(
        GridFrame::default(),
        HeightInterp::two_triangle(Diagonal::Rising),
        2,
        2,
        vec![0.0; 4],
    )
    .expect("flat height grid");
    assert!(hg.is_in_vertex_cone(0, 0, Vec3::new(0.0, 1.0, 0.0), 0.1));
    assert!(!hg.is_in_vertex_cone(0, 0, Vec3::new(f32::NAN, 1.0, 0.0), 0.1));
    assert!(!hg.is_in_vertex_cone(0, 0, Vec3::new(0.0, 1.0, 0.0), f32::NAN));
}
