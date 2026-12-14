// SPDX-License-Identifier: MPL-2.0
//! Unit and acceptance tests for `regia_phys_core::collide` geometry, SAT caches, hull pool,
//! bounding-ball culling, edge-edge axes, configurable up axis, and ordered-pairs broadphases.

#[path = "support/rng.rs"]
mod rng;

use std::sync::Arc;

use regia_phys_core::arena::EntityId;
use regia_phys_core::broadphase::{AllPairs, BroadBody, BroadphaseConfig, DetBroadphase};
use regia_phys_core::collide::broad::{CellBounds, OrderedPairs, SortedCellBroadphase};
use regia_phys_core::collide::pair::{sphere_part, sphere_sphere, stack_dir};
use regia_phys_core::collide::pool::{
    Apart, Ball, Geom, GeomPool, Skips, WorldPart, balls_meet, balls_meet_along, box_part, world_parts,
};
use regia_phys_core::collide::sat::{
    DEFAULT_MAX_SEPARATORS, DEFAULT_MAX_SUPPORT_PAIRS, SeparatorMemo, Supports, part_part, part_part_memo,
    part_part_supported,
};
use regia_phys_core::collide::shape::{ColliderShape, convex_part_to_solver_hull};
use regia_phys_core::collide::{CollideBody, CollisionStats, ContactLimits, ContactParams};
use regia_phys_core::float::{det_max, det_min_f64};
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::linalg::{Vec3, sqrt};
use regia_phys_core::portable::sin_cos_small;
use regia_phys_core::types::Basis3;
use regia_phys_core::{DetMath, PinnedLibm};
use rng::Rng;

fn bits(contact: Option<(Vec3, f32)>) -> Option<[u32; 4]> {
    contact.map(|(n, d)| [n.x.to_bits(), n.y.to_bits(), n.z.to_bits(), d.to_bits()])
}

#[test]
fn a_separating_face_keeps_repeated_hull_checks_within_the_axis_budget() {
    let x = box_part(&Basis3::IDENTITY, [0.0; 3], [1.0; 3]);
    let y = box_part(&Basis3::IDENTITY, [0.0; 3], [1.0; 3]);
    let mut memo = SeparatorMemo::with_enabled(true);
    let mut stats = CollisionStats::default();
    for i in 0..100 {
        let rel = Vec3::new(0.0, 0.0, -5.0 - i as f32 * 0.01);
        assert_eq!(
            part_part_memo(&x, &y, rel, (0, 0), &mut memo, &mut stats, false),
            None
        );
    }
    assert!(
        stats.axis_tests <= 110,
        "repeated separation used {} axes",
        stats.axis_tests
    );
    assert_eq!(stats.axis_reused, 99);
}

#[test]
fn stale_separators_preserve_ordered_contact_bits_through_motion_and_rotation() {
    for turn in 0..12 {
        let angle = turn as f32 * 0.3;
        let (mut s, mut c) = sin_cos_small(angle * 0.125);
        for _ in 0..3 {
            (s, c) = (2.0 * s * c, c * c - s * s);
        }
        let rotation = Basis3 {
            right: Vec3::new(c, 0.0, -s),
            up: Vec3::new(0.0, 1.0, 0.0),
            front: Vec3::new(s, 0.0, c),
        };
        let x = box_part(&rotation, [0.25, -0.5, 0.75], [1.0, 2.0, 3.0]);
        let y = box_part(&Basis3::IDENTITY, [-0.5, 0.25, -0.25], [2.0, 1.0, 2.0]);
        let mut memo = SeparatorMemo::with_enabled(true);
        let mut stats = CollisionStats::default();
        for step in -100..=100 {
            for side in [-1.0, 0.0, 1.0] {
                let rel = Vec3::new(side * 5.0, side, step as f32 * 0.1);
                assert_eq!(
                    bits(part_part_memo(&x, &y, rel, (0, 0), &mut memo, &mut stats, false)),
                    bits(part_part(&x, &y, rel, false)),
                    "turn {turn}, step {step}, side {side}"
                );
            }
        }
    }
}

#[test]
fn the_separator_cache_stays_bounded_and_part_indices_do_not_alias() {
    let x = box_part(&Basis3::IDENTITY, [0.0; 3], [1.0; 3]);
    let y = box_part(&Basis3::IDENTITY, [0.0; 3], [1.0; 3]);
    let mut memo = SeparatorMemo::with_enabled(true);
    let mut stats = CollisionStats::default();
    for i in 0..100 {
        let rel = Vec3::new(0.0, 0.0, -5.0);
        assert_eq!(
            bits(part_part_memo(&x, &y, rel, (i, 0), &mut memo, &mut stats, false)),
            bits(part_part(&x, &y, rel, false))
        );
        assert!(memo.entries().len() <= DEFAULT_MAX_SEPARATORS);
    }
}

#[test]
fn separating_axis_reuse_cuts_axis_work_without_changing_results() {
    let x = box_part(&Basis3::IDENTITY, [0.0; 3], [1.0; 3]);
    let y = box_part(&Basis3::IDENTITY, [0.0; 3], [1.0; 3]);
    let mut uncached_memo = SeparatorMemo::with_enabled(false);
    let mut cached_memo = SeparatorMemo::with_enabled(true);
    let mut uncached_stats = CollisionStats::default();
    let mut cached_stats = CollisionStats::default();
    for i in 0..10_000usize {
        let rel = Vec3::new(0.0, 0.0, -5.0 - (i % 101) as f32 * 0.01);
        let a = part_part_memo(
            &x,
            &y,
            rel,
            (0, 0),
            &mut uncached_memo,
            &mut uncached_stats,
            false,
        );
        let b = part_part_memo(&x, &y, rel, (0, 0), &mut cached_memo, &mut cached_stats, false);
        assert_eq!(bits(a), bits(b));
    }
    assert_eq!(cached_stats.axis_reused, 9_999);
    assert!(
        cached_stats.axis_tests * 4 < uncached_stats.axis_tests,
        "cached {} vs uncached {}",
        cached_stats.axis_tests,
        uncached_stats.axis_tests
    );
}

/// Turned boxes and positions, some far out, some zero of either sign, some not finite.
fn support_cases(seed: u64) -> (Vec<WorldPart>, Vec<Vec3>) {
    let mut s = seed;
    let mut next = move || {
        s = s
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((s >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    };
    let mut parts = Vec::new();
    for _ in 0..12 {
        let (sn, cs) = sin_cos_small(next() * 0.7);
        let rotation = Basis3 {
            right: Vec3::new(cs, 0.0, -sn),
            up: Vec3::new(0.0, 1.0, 0.0),
            front: Vec3::new(sn, 0.0, cs),
        };
        let centre = [next() * 3.0, next() * 3.0, next() * 3.0];
        let half = [
            1.0 + next().abs() * 2.0,
            0.5 + next().abs(),
            1.0 + next().abs() * 3.0,
        ];
        parts.push(box_part(&rotation, centre, half));
    }
    let mut rels = vec![
        Vec3::ZERO,
        Vec3::new(-0.0, -0.0, -0.0),
        Vec3::new(f32::NAN, 0.0, 0.0),
        Vec3::new(f32::INFINITY, 1.0, 0.0),
        Vec3::new(0.0, f32::NEG_INFINITY, 0.0),
        Vec3::new(1e30, -1e30, 1e30),
    ];
    for _ in 0..400 {
        rels.push(Vec3::new(next() * 8.0, next() * 4.0, next() * 8.0));
    }
    (parts, rels)
}

#[test]
fn kept_supports_give_the_hull_tests_bit_for_bit_what_the_vertex_loops_give() {
    for seed in 1..4 {
        let (parts, rels) = support_cases(seed);
        for (ix, x) in parts.iter().enumerate() {
            for (iy, y) in parts.iter().enumerate() {
                let mut supports = Supports::default();
                let (mut memo, mut kept) = (SeparatorMemo::default(), SeparatorMemo::default());
                let (mut stats, mut kept_stats) = (CollisionStats::default(), CollisionStats::default());
                for &rel in &rels {
                    let sup = supports.of((ix, iy), x.planes.len() + y.planes.len());
                    assert_eq!(
                        bits(part_part_supported(
                            (x, y),
                            rel,
                            (ix, iy),
                            &mut kept,
                            sup,
                            &mut kept_stats,
                            false,
                        )),
                        bits(part_part_memo(x, y, rel, (ix, iy), &mut memo, &mut stats, false,)),
                        "seed {seed}, parts {ix} {iy}, rel {rel:?}"
                    );
                }
                assert_eq!(kept_stats.axis_tests, stats.axis_tests);
            }
        }
    }
}

#[test]
fn the_supports_stay_bounded_and_part_pairs_do_not_alias() {
    let mut supports = Supports::default();
    for i in 0..DEFAULT_MAX_SUPPORT_PAIRS {
        supports.of((i, 1), 3)[0] = i as f32;
    }
    for i in 0..DEFAULT_MAX_SUPPORT_PAIRS {
        assert_eq!(supports.of((i, 1), 3)[0], i as f32);
        assert!(supports.of((i, 1), 3)[1].is_nan());
    }
    assert!(
        supports.of((1, 0), 3).is_empty(),
        "a pair past the bound keeps nothing"
    );
    supports.clear();
    assert!(supports.of((0, 1), 3)[0].is_nan());
}

#[test]
fn the_skipped_pieces_are_those_that_hold_the_point_past_the_first_64_too() {
    let parts: Vec<WorldPart> = (0..70)
        .map(|i| box_part(&Basis3::IDENTITY, [i as f32 * 0.5, 0.0, 0.0], [1.0; 3]))
        .collect();
    for point in [
        None,
        Some(Vec3::new(10.0, 0.0, 0.0)),
        Some(Vec3::new(33.2, 0.5, 0.0)),
        Some(Vec3::ZERO),
    ] {
        let position = Vec3::new(0.0, 0.0, 0.0);
        let skips = Skips::new(&parts, point, position);
        let order = (0..70).rev().step_by(3).chain(0..70).chain((0..70).step_by(7));
        for i in order {
            assert_eq!(
                skips.has(i),
                point.is_some_and(|s| parts[i].contains(s - position)),
                "piece {i}, {point:?}"
            );
        }
    }
}

fn model_of(parts: &[WorldPart]) -> CollisionModel {
    let conv: Vec<ConvexPart> = parts
        .iter()
        .enumerate()
        .map(|(i, p)| ConvexPart {
            name: format!("p{i}"),
            vertices: p.verts.iter().map(|v| [v.x, v.y, v.z]).collect(),
            planes: p.planes.iter().map(|&(n, w)| [n.x, n.y, n.z, w]).collect(),
            edges: p.edges.clone(),
            centre: [p.centre.x, p.centre.y, p.centre.z],
            radius: p.radius,
        })
        .collect();
    CollisionModel::from_parts(conv).expect("non-empty model")
}

fn part_bits(parts: &[WorldPart]) -> Vec<u32> {
    let mut out = Vec::new();
    for p in parts {
        for v in p.verts.iter().chain([&p.centre]) {
            out.extend([v.x, v.y, v.z].map(f32::to_bits));
        }
        for (n, w) in &p.planes {
            out.extend([n.x, n.y, n.z, *w].map(f32::to_bits));
        }
        out.extend(p.edges.iter().flat_map(|e| e.map(u32::from)));
        out.push(p.radius.to_bits());
    }
    out
}

#[test]
fn a_hull_kept_from_the_tick_before_is_the_hull_turned_again() {
    let model = Arc::new(model_of(&[
        box_part(&Basis3::IDENTITY, [0.5, 0.0, -1.0], [1.0, 2.0, 0.5]),
        box_part(&Basis3::IDENTITY, [-1.0, 1.0, 0.0], [0.5, 0.5, 2.0]),
    ]));
    let twin = Arc::new(model_of(&[
        box_part(&Basis3::IDENTITY, [0.5, 0.0, -1.0], [1.0, 2.0, 0.5]),
        box_part(&Basis3::IDENTITY, [-1.0, 1.0, 0.0], [0.5, 0.5, 2.0]),
    ]));
    let turned = |a: f32| {
        let (s, c) = sin_cos_small(a);
        Basis3 {
            right: Vec3::new(c, 0.0, -s),
            up: Vec3::new(0.0, 1.0, 0.0),
            front: Vec3::new(s, 0.0, c),
        }
    };
    let id = EntityId {
        index: 3,
        generation: 0,
    };
    let mut pool = GeomPool::default();
    let ticks = [
        (Some(&model), 0.25, false),
        (Some(&model), 0.25, true),
        (Some(&model), 0.25, true),
        (Some(&model), 0.5, false),
        (Some(&twin), 0.5, false),
        (None, 0.5, false),
        (Some(&twin), 0.5, false),
        (Some(&twin), 0.5, true),
    ];
    for (tick, (m, a, kept)) in ticks.into_iter().enumerate() {
        let mut geoms: Vec<Option<Geom>> = vec![None, None];
        let mut stats = CollisionStats::default();
        if let Some(m) = m {
            let parts = pool.hull(1, id, m, &turned(a), &mut stats);
            let fresh = world_parts(m, &turned(a), &mut GeomPool::default());
            assert_eq!(part_bits(&parts), part_bits(&fresh), "tick {tick}");
            assert_eq!(
                (stats.hulls, stats.hulls_kept),
                (1, usize::from(kept)),
                "tick {tick}"
            );
            geoms[1] = Some(Geom::parts(parts));
        }
        pool.recycle(&mut geoms);
    }
}

fn turned_boxes(n: usize, far: f32, next: &mut impl FnMut() -> f32) -> Vec<WorldPart> {
    (0..n)
        .map(|_| {
            let (sn, cs) = sin_cos_small(next() * 0.7);
            let rotation = Basis3 {
                right: Vec3::new(cs, 0.0, -sn),
                up: Vec3::new(0.0, 1.0, 0.0),
                front: Vec3::new(sn, 0.0, cs),
            };
            let centre = [far + next() * 4.0, next() * 2.0, next() * 4.0];
            let half = [
                0.3 + next().abs() * 2.0,
                0.3 + next().abs(),
                0.3 + next().abs() * 3.0,
            ];
            box_part(&rotation, centre, half)
        })
        .collect()
}

#[test]
fn the_body_balls_pass_over_only_piece_pairs_whose_ball_tests_fail() {
    let mut s = 7u64;
    let mut next = move || {
        s = s
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((s >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    };
    let (mut bodies_culled, mut pieces_culled, mut closest) = (0usize, 0usize, f64::MAX);
    for far in [0.0f32, 600.0, -2500.0] {
        for _ in 0..6 {
            let (pa, pb) = (turned_boxes(7, far, &mut next), turned_boxes(5, far, &mut next));
            let (ba, bb) = (Ball::of(&pa), Ball::of(&pb));
            assert!(ba.radius.is_finite() && bb.radius.is_finite());
            for k in 0..600 {
                let (ux, uy, uz) = (next(), next() * 0.5, next());
                let len = det_max(sqrt(ux * ux + uy * uy + uz * uz), 1e-3);
                let reach = (ba.radius + bb.radius) as f32 * (0.6 + 0.6 * (k as f32 / 600.0));
                let gap = Vec3::new(ux / len * reach, uy / len * reach, uz / len * reach);
                let centres = Vec3::new(ba.centre[0] as f32, ba.centre[1] as f32, ba.centre[2] as f32)
                    - Vec3::new(bb.centre[0] as f32, bb.centre[1] as f32, bb.centre[2] as f32);
                let rel = centres + gap;
                let d = Vec3::new(next() * 3.0, next(), next() * 3.0);
                for d in [Vec3::ZERO, d] {
                    let meet = |x: &WorldPart, y: &WorldPart| {
                        if d == Vec3::ZERO {
                            balls_meet(x, y, rel)
                        } else {
                            balls_meet_along(x, y, rel, d)
                        }
                    };
                    let apart = Apart::new(ba, bb, rel, d).expect("finite");
                    if apart.bodies() {
                        bodies_culled += 1;
                        assert!(
                            pa.iter().all(|x| pb.iter().all(|y| !meet(x, y))),
                            "rel {rel:?} d {d:?}"
                        );
                    }
                    for x in &pa {
                        if apart.piece(x) {
                            pieces_culled += 1;
                            assert!(pb.iter().all(|y| !meet(x, y)), "rel {rel:?} d {d:?}");
                            if far == 0.0 && d == Vec3::ZERO {
                                let c = [
                                    f64::from(rel.x) + bb.centre[0] - f64::from(x.centre.x),
                                    f64::from(rel.y) + bb.centre[1] - f64::from(x.centre.y),
                                    f64::from(rel.z) + bb.centre[2] - f64::from(x.centre.z),
                                ];
                                let gap =
                                    DetMath::sqrt_f64(&PinnedLibm, c[0] * c[0] + c[1] * c[1] + c[2] * c[2])
                                        - (f64::from(x.radius) + bb.radius);
                                closest = det_min_f64(closest, gap);
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(
        bodies_culled > 1000 && pieces_culled > 10_000,
        "{bodies_culled} {pieces_culled}"
    );
    assert!(
        closest < 0.1,
        "the nearest piece passed over was {closest} m past its reach"
    );
    let mut odd = box_part(&Basis3::IDENTITY, [0.0; 3], [1.0; 3]);
    let ball = Ball::of(std::slice::from_ref(&odd));
    assert!(Apart::new(ball, ball, Vec3::new(f32::NAN, 0.0, 0.0), Vec3::ZERO).is_none());
    odd.centre.x = f32::NAN;
    let nan = Ball::of(std::slice::from_ref(&odd));
    assert!(Apart::new(nan, ball, Vec3::new(100.0, 0.0, 0.0), Vec3::ZERO).is_none());
    odd.centre.x = 0.0;
    odd.radius = -1.0;
    assert!(Ball::of(&[odd]).radius.is_infinite());
}

#[test]
fn edge_axes_separates_corner_crossing_rotated_boxes() {
    // Skew-edge SAT configuration: a bar along X rotated 45 deg around X and a bar along Z
    // rotated 45 deg around Z, offset purely along Y just past their combined diamond height
    // (sqrt(2) = 1.4142). None of the 6 face normals equals +/-Y, so every face axis overlaps
    // heavily while the edge-edge cross product (X x Z = +/-Y) separates them cleanly.
    let s = 0.707_106_77f32;
    let rot_a = Basis3 {
        right: Vec3::new(1.0, 0.0, 0.0),
        up: Vec3::new(0.0, s, s),
        front: Vec3::new(0.0, -s, s),
    };
    let rot_b = Basis3 {
        right: Vec3::new(s, s, 0.0),
        up: Vec3::new(-s, s, 0.0),
        front: Vec3::new(0.0, 0.0, 1.0),
    };
    let a = box_part(&rot_a, [0.0; 3], [4.0, 0.5, 0.5]);
    let b = box_part(&rot_b, [0.0; 3], [0.5, 0.5, 4.0]);
    let rel = Vec3::new(0.0, 1.5, 0.0);

    assert!(
        part_part(&a, &b, rel, false).is_some(),
        "face normals alone miss the Y separation"
    );
    assert_eq!(
        part_part(&a, &b, rel, true),
        None,
        "edge-edge cross-product axis separates the skew bars along Y"
    );

    // Verify the edge separator caches and reuses on a second query with identical result.
    let mut memo = SeparatorMemo::with_enabled(true);
    let mut stats = CollisionStats::default();
    assert_eq!(
        part_part_memo(&a, &b, rel, (0, 0), &mut memo, &mut stats, true),
        None
    );
    assert_eq!(
        part_part_memo(&a, &b, rel, (0, 0), &mut memo, &mut stats, true),
        None
    );
    assert_eq!(stats.axis_reused, 1);

    // Closer than sqrt(2) = 1.4142: both face and edge-enabled SAT detect overlap.
    let overlap_rel = Vec3::new(0.0, 1.2, 0.0);
    let hit = part_part(&a, &b, overlap_rel, true).expect("overlapping bars");
    assert!(
        (hit.0.y - 1.0).abs() < 1e-5,
        "edge-edge normal along +Y: {:?}",
        hit.0
    );
    assert!(
        (hit.1 - (2.0 * s - 1.2)).abs() < 1e-4,
        "depth should equal sqrt(2) - 1.2: {}",
        hit.1
    );
}

#[test]
fn up_axis_parameter_rotates_stack_dirs_and_broadphase_plane() {
    for up in [Vec3::Y, Vec3::Z, Vec3::X] {
        for salt in 0..8 {
            let dir = stack_dir(salt, up);
            assert!(
                (dir.length() - 1.0).abs() < 1e-5,
                "stack_dir({salt}, {up:?}) not unit: {dir:?}"
            );
            assert!(
                dir.dot(up).abs() < 1e-5,
                "stack_dir({salt}, {up:?}) not orthogonal to up: dot = {}",
                dir.dot(up)
            );
            let hit = sphere_sphere(Vec3::ZERO, 1.0, Vec3::ZERO, 1.5, salt, up).expect("overlap");
            assert_eq!(hit.0, dir);
            assert_eq!(hit.1, 2.5);
        }
    }
    // Broadphase in Z-up mode projects cells onto XY and still checks full 3D overlap.
    let mut bp = SortedCellBroadphase::new(4.0, Vec3::Z, ContactLimits::default());
    let bounds = vec![
        CellBounds {
            lo: [0.0, 0.0, 0.0],
            hi: [2.0, 2.0, 2.0],
            moving: true,
        },
        CellBounds {
            lo: [1.0, 1.0, 1.0],
            hi: [3.0, 3.0, 3.0],
            moving: true,
        },
        CellBounds {
            lo: [1.0, 1.0, 10.0],
            hi: [3.0, 3.0, 12.0],
            moving: true,
        },
    ];
    let mut pairs = Vec::new();
    bp.ordered_pairs(&bounds, &mut pairs);
    assert_eq!(pairs, vec![(0, 1)]);
}

#[test]
fn ordered_pairs_contract_holds_for_sorted_cell_and_det_broadphase() {
    let mut rng = Rng::new(0x0606_0001);
    let mut cell_bodies = Vec::new();
    let mut disc_bodies = Vec::new();
    for i in 0..80u32 {
        let x = (rng.f32() * 2.0 - 1.0) * 30.0;
        let y = (rng.f32() * 2.0 - 1.0) * 2.0;
        let z = (rng.f32() * 2.0 - 1.0) * 30.0;
        let r = 0.5 + rng.f32() * 2.5;
        let id = EntityId {
            index: i,
            generation: 0,
        };
        cell_bodies.push(CollideBody::new(
            id,
            Vec3::new(x, y, z),
            Basis3::IDENTITY,
            ColliderShape::Sphere { radius: r },
            1.0,
            i % 3 != 0,
            (),
        ));
        disc_bodies.push(BroadBody::new([x, y, z], r, [y - r, y + r]));
    }

    let assert_strictly_ordered = |pairs: &[(u32, u32)]| {
        for &(a, b) in pairs {
            assert!(a < b, "pair ({a}, {b}) violates a < b");
        }
        for w in pairs.windows(2) {
            assert!(
                w[0] < w[1],
                "pairs not strictly ascending: {:?} >= {:?}",
                w[0],
                w[1]
            );
        }
    };

    let mut scb = SortedCellBroadphase::from_params(&ContactParams::default());
    let mut sc_pairs = Vec::new();
    scb.ordered_pairs(&cell_bodies, &mut sc_pairs);
    assert!(!sc_pairs.is_empty());
    assert_strictly_ordered(&sc_pairs);

    let mut det_bp = DetBroadphase::new(BroadphaseConfig::default());
    let mut det_pairs = Vec::new();
    det_bp.ordered_pairs(&disc_bodies, &mut det_pairs);
    assert!(!det_pairs.is_empty());
    assert_strictly_ordered(&det_pairs);

    let mut all_pairs = AllPairs::default();
    let mut ref_pairs = Vec::new();
    all_pairs.ordered_pairs(&disc_bodies, &mut ref_pairs);
    assert_eq!(det_pairs, ref_pairs);
}

#[test]
fn sphere_part_and_convex_part_to_solver_hull_adapter() {
    let part = box_part(&Basis3::IDENTITY, [0.0; 3], [2.0, 1.0, 3.0]);
    // Outside face normal +X: sphere at x = 2.5, radius 1.0 -> depth 0.5, normal (-1, 0, 0).
    let (n, d) = sphere_part(Vec3::new(2.5, 0.0, 0.0), 1.0, &part).expect("face hit");
    assert_eq!(n, Vec3::new(-1.0, 0.0, 0.0));
    assert!((d - 0.5).abs() < 1e-6);

    // Adapter converts a ConvexPart into a closed solver Hull.
    let corners = [
        [-1.0, -1.0, -1.0],
        [1.0, -1.0, -1.0],
        [-1.0, 1.0, -1.0],
        [1.0, 1.0, -1.0],
        [-1.0, -1.0, 1.0],
        [1.0, -1.0, 1.0],
        [-1.0, 1.0, 1.0],
        [1.0, 1.0, 1.0],
    ];
    let cp = ConvexPart::from_points("cube", &corners, &HullParams::default()).expect("cube");
    let hull = convex_part_to_solver_hull(&cp).expect("converts to solver Hull");
    assert_eq!(hull.points.len(), 8);
    assert_eq!(hull.faces.len(), 6);
    assert!((hull.volume - 8.0).abs() < 1e-4);
}

#[test]
fn memo_overlap_reuses_exact_positions_and_recomputes_on_motion() {
    use regia_phys_core::collide::pool::geom_of;
    use regia_phys_core::collide::sat::{PairMemo, memo_overlap};

    let params = ContactParams::default();
    let mut pool = GeomPool::default();
    let mut bodies = vec![
        CollideBody::new(
            EntityId {
                index: 0,
                generation: 0,
            },
            Vec3::new(0.0, 0.0, 0.0),
            Basis3::IDENTITY,
            ColliderShape::Sphere { radius: 1.5 },
            1.0,
            true,
            (),
        ),
        CollideBody::new(
            EntityId {
                index: 1,
                generation: 0,
            },
            Vec3::new(2.0, 0.0, 0.0),
            Basis3::IDENTITY,
            ColliderShape::Sphere { radius: 1.5 },
            1.0,
            true,
            (),
        ),
    ];
    let geoms = vec![
        Some(geom_of(&bodies[0], None, &mut pool)),
        Some(geom_of(&bodies[1], None, &mut pool)),
    ];
    let mut memo = PairMemo::default();
    memo.reset(&params);
    let mut stats = CollisionStats::default();

    let first = memo_overlap(&bodies, &geoms, 0, 1, &params, &mut memo, &mut stats);
    let second = memo_overlap(&bodies, &geoms, 0, 1, &params, &mut memo, &mut stats);
    assert_eq!(bits(first), bits(second));
    assert_eq!((stats.narrow_tests, stats.narrow_reused), (2, 1));

    bodies[1].position.x = 5.0;
    let third = memo_overlap(&bodies, &geoms, 0, 1, &params, &mut memo, &mut stats);
    assert_eq!(third, None);
    assert_eq!((stats.narrow_tests, stats.narrow_reused), (3, 1));
}

#[test]
fn broadphase_limits_report_diagnostic_flag_and_params_round_trip() {
    use regia_phys_core::hash::StateHash;
    use regia_phys_core::state;

    let limits = ContactLimits {
        max_body_cells: 64,
        max_grid_cells: 4,
        max_candidate_pairs: 2,
        max_separators: 8,
        max_support_pairs: 16,
    };
    let params = ContactParams {
        cell: 4.0,
        separator_cache: true,
        edge_axes: true,
        up: Vec3::Z,
        collided_speed2: 2.5,
        limits,
        sphere_face_slack: 0.0002,
    };
    let bytes = state::snapshot(&params, 7).expect("snapshot params");
    let (tick, back): (u64, ContactParams) = state::restore(&bytes).expect("restore params");
    assert_eq!((tick, back), (7, params));
    assert_eq!(back.state_hash(), params.state_hash());

    // 10 overlapping bodies exceed max_grid_cells = 4 -> sets broadphase_limited cleanly.
    let bounds: Vec<CellBounds> = (0..10)
        .map(|_| CellBounds {
            lo: [0.0, 0.0, 0.0],
            hi: [1.0, 1.0, 1.0],
            moving: true,
        })
        .collect();
    let mut bp = SortedCellBroadphase::from_params(&params);
    let mut pairs = Vec::new();
    let mut stats = CollisionStats::default();
    bp.collect_bounds_pairs(&bounds, &mut pairs, &mut stats);
    assert!(stats.broadphase_limited);
    assert!(bp.was_limited());
    assert!(pairs.len() <= limits.max_candidate_pairs);
}
