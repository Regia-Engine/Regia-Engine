// SPDX-License-Identifier: MPL-2.0
//! Independent collision geometry regressions at cell, feature, and numeric boundaries.

use regia_phys_core::collide::broad::body_cells;
use regia_phys_core::collide::pair::{sphere_part, sphere_sphere, stack_dir};
use regia_phys_core::collide::pool::box_part;
use regia_phys_core::collide::sat::{first_axis_gap, first_axis_gap_from, part_part, part_part_memo};
use regia_phys_core::collide::{
    CellBounds, CollisionStats, ContactLimits, SeparatingAxis, SeparatorMemo, SortedCellBroadphase,
};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::types::Basis3;

#[test]
fn oversized_body_reports_incomplete_broadphase() {
    let limits = ContactLimits {
        max_body_cells: 1,
        ..ContactLimits::default()
    };
    let mut broad = SortedCellBroadphase::new(1.0, Vec3::Y, limits);
    let bounds = [CellBounds {
        lo: [0.0; 3],
        hi: [2.0; 3],
        moving: true,
    }; 2];
    let mut pairs = Vec::new();
    let mut stats = CollisionStats::default();
    broad.collect_bounds_pairs(&bounds, &mut pairs, &mut stats);
    assert!(stats.broadphase_limited);
    assert!(broad.was_limited());
    broad.collect_bounds_pairs(&[], &mut pairs, &mut stats);
    assert!(!stats.broadphase_limited);
    assert!(!broad.was_limited());
}

#[test]
fn candidate_cap_counts_unique_pairs_across_shared_cells() {
    let limits = ContactLimits {
        max_candidate_pairs: 3,
        ..ContactLimits::default()
    };
    let mut broad = SortedCellBroadphase::new(1.0, Vec3::Y, limits);
    let bounds = [CellBounds {
        lo: [0.0; 3],
        hi: [2.0; 3],
        moving: true,
    }; 3];
    let mut pairs = Vec::new();
    let mut stats = CollisionStats::default();
    broad.collect_bounds_pairs(&bounds, &mut pairs, &mut stats);
    assert_eq!(pairs, [(0, 1), (0, 2), (1, 2)]);
    assert!(!stats.broadphase_limited);
}

#[test]
fn body_cell_bounds_reject_inversion_on_every_axis() {
    for axis in 0..3 {
        let mut hi = [1.0; 3];
        hi[axis] = -0.5;
        assert_eq!(body_cells([0.0; 3], hi, 1.0, Vec3::Y, 4096), None);
    }
}

#[test]
fn edge_separators_survive_uniform_small_scale() {
    let s = 0.707_106_77;
    let ra = Basis3 {
        right: Vec3::X,
        up: Vec3::new(0.0, s, s),
        front: Vec3::new(0.0, -s, s),
    };
    let rb = Basis3 {
        right: Vec3::new(s, s, 0.0),
        up: Vec3::new(-s, s, 0.0),
        front: Vec3::Z,
    };
    for scale in [1.0, 0.001, 1e-8] {
        let a = box_part(&ra, [0.0; 3], [4.0 * scale, 0.5 * scale, 0.5 * scale]);
        let b = box_part(&rb, [0.0; 3], [0.5 * scale, 0.5 * scale, 4.0 * scale]);
        let rel = Vec3::new(0.0, 1.5 * scale, 0.0);
        assert!(part_part(&a, &b, rel, false).is_some());
        assert_eq!(part_part(&a, &b, rel, true), None, "scale {scale}");
    }
}

#[test]
fn sphere_near_box_edge_uses_euclidean_distance() {
    let part = box_part(&Basis3::IDENTITY, [0.0; 3], [1.0; 3]);
    let q = Vec3::new(1.0001, 1.0001, 0.0);
    assert_eq!(sphere_part(q, 0.00011, &part), None);
    let (normal, depth) = sphere_part(q, 0.0002, &part).expect("edge overlap");
    assert!((normal.x + 0.707_106_77).abs() < 1e-6);
    assert!((normal.y + 0.707_106_77).abs() < 1e-6);
    let expected = 0.0002 - (q.x - 1.0) * core::f32::consts::SQRT_2;
    assert!((depth - expected).abs() < 1e-9);
}

#[test]
fn cached_support_matches_scan_when_projection_addition_overflows() {
    let x = box_part(&Basis3::IDENTITY, [0.0; 3], [1.0; 3]);
    let mut y = x.clone();
    y.verts.fill(Vec3::new(f32::MAX * 0.5, 0.0, 0.0));
    let rel = Vec3::new(f32::MAX, 0.0, 0.0);
    let expected = first_axis_gap(&x, &y, rel, 0);
    let mut sup = [f32::NAN; 12];
    let actual = first_axis_gap_from(&x, &y, rel, 0, &mut sup);
    assert_eq!(actual.to_bits(), expected.to_bits());
}

#[test]
fn support_keys_do_not_truncate_part_indices() {
    use regia_phys_core::collide::Supports;

    let Ok(large) = usize::try_from(1u64 << 32) else {
        return;
    };
    let mut supports = Supports::default();
    supports.of((0, 0), 1)[0] = 3.0;
    assert!(supports.of((large, 0), 1)[0].is_nan());
    supports.of((large, 0), 1)[0] = 5.0;
    assert!(supports.of((0, large), 1)[0].is_nan());
    assert_eq!(supports.of((0, 0), 1)[0], 3.0);
    assert_eq!(supports.of((large, 0), 1)[0], 5.0);
}

#[test]
fn stale_face_index_falls_back_to_current_geometry() {
    let x = box_part(&Basis3::IDENTITY, [0.0; 3], [1.0; 3]);
    let mut memo = SeparatorMemo::with_enabled(true);
    memo.remember((0, 0), SeparatingAxis::First(6));
    let mut stats = CollisionStats::default();
    let actual = part_part_memo(&x, &x, Vec3::ZERO, (0, 0), &mut memo, &mut stats, true);
    assert_eq!(actual, part_part(&x, &x, Vec3::ZERO, true));
    memo.remember((0, 0), SeparatingAxis::Second(6));
    let actual = part_part_memo(&x, &x, Vec3::ZERO, (0, 0), &mut memo, &mut stats, true);
    assert_eq!(actual, part_part(&x, &x, Vec3::ZERO, true));
}

#[test]
fn stack_directions_accept_small_and_large_finite_up_axes() {
    for magnitude in [1e-30, 1.0, 1e30] {
        for salt in 0..8 {
            let dir = stack_dir(salt, Vec3::new(0.0, 0.0, magnitude));
            assert!((dir.length() - 1.0).abs() < 1e-6, "{magnitude} {salt} {dir:?}");
            assert_eq!(dir.z, 0.0, "{magnitude} {salt} {dir:?}");
        }
    }
}

#[test]
fn sorted_cells_match_all_pairs_at_positive_and_negative_borders() {
    let mut bounds = Vec::new();
    for x in [-16.0, -8.0, -0.01, 0.0, 7.99, 8.0, 16.0] {
        for width in [0.0, 0.01, 8.0] {
            bounds.push(CellBounds {
                lo: [x, -width, -x],
                hi: [x + width, width, -x + width],
                moving: !bounds.len().is_multiple_of(3),
            });
        }
    }
    let mut expected = Vec::new();
    for (i, a) in bounds.iter().enumerate() {
        for (j, b) in bounds.iter().enumerate().skip(i + 1) {
            if (a.moving || b.moving) && (0..3).all(|k| a.lo[k] <= b.hi[k] && b.lo[k] <= a.hi[k]) {
                expected.push((i as u32, j as u32));
            }
        }
    }
    assert!(!expected.is_empty());
    for up in [Vec3::X, Vec3::Y, Vec3::Z] {
        let mut broad = SortedCellBroadphase::new(8.0, up, ContactLimits::default());
        let mut pairs = vec![(u32::MAX, u32::MAX)];
        let mut stats = CollisionStats::default();
        for _ in 0..2 {
            broad.collect_bounds_pairs(&bounds, &mut pairs, &mut stats);
            assert_eq!(pairs, expected, "{up:?}");
            assert!(!stats.broadphase_limited);
        }
    }
}

#[test]
fn body_state_excludes_derived_bounds_and_preserves_every_persistent_field() {
    use regia_phys_core::arena::EntityId;
    use regia_phys_core::collide::{CollideBody, ColliderShape};
    use regia_phys_core::hash::StateHash;
    use regia_phys_core::state;

    let body = CollideBody::new(
        EntityId {
            index: 3,
            generation: 7,
        },
        Vec3::X,
        Basis3::IDENTITY,
        ColliderShape::Sphere { radius: 2.0 },
        4.0,
        true,
        9u8,
    );
    let original_hash = body.state_hash();
    let original_bytes = state::snapshot(&body, 11).expect("body snapshot");
    let mut derived = body.clone();
    derived.lo = [-100.0; 3];
    derived.hi = [100.0; 3];
    assert_eq!(derived.state_hash(), original_hash);
    assert_eq!(
        state::snapshot(&derived, 11).expect("derived bounds omitted"),
        original_bytes
    );
    let (_, restored): (u64, CollideBody<u8>) = state::restore(&original_bytes).expect("body restore");
    assert_eq!(restored, body);

    let mutations: [fn(&mut CollideBody<u8>); 13] = [
        |b| b.id.index += 1,
        |b| b.id.generation += 1,
        |b| b.position.x += 1.0,
        |b| b.start.y += 1.0,
        |b| b.velocity.z += 1.0,
        |b| b.rotation.right.z += 0.5,
        |b| b.rotation.up.x += 0.5,
        |b| b.rotation.front.y += 0.5,
        |b| b.shape = ColliderShape::Sphere { radius: 3.0 },
        |b| b.mass += 1.0,
        |b| b.inv_mass += 1.0,
        |b| b.moving = false,
        |b| b.user += 1,
    ];
    for mutate in mutations {
        let mut changed = body.clone();
        mutate(&mut changed);
        changed.update_bounds();
        assert_ne!(changed.state_hash(), original_hash);
        let bytes = state::snapshot(&changed, 11).expect("changed snapshot");
        assert_ne!(bytes, original_bytes);
        let (_, restored): (u64, CollideBody<u8>) = state::restore(&bytes).expect("changed restore");
        assert_eq!(restored, changed);
    }
}

#[test]
fn pair_normals_and_depths_match_analytic_faces_edges_and_corners() {
    assert_eq!(
        sphere_sphere(Vec3::ZERO, 1.0, Vec3::new(1.5, 0.0, 0.0), 1.0, 0, Vec3::Y),
        Some((Vec3::X, 0.5))
    );
    assert_eq!(
        sphere_sphere(Vec3::ZERO, 1.0, Vec3::new(3.0, 0.0, 0.0), 1.0, 0, Vec3::Y),
        None
    );
    let part = box_part(&Basis3::IDENTITY, [0.0; 3], [1.0; 3]);
    assert_eq!(sphere_part(Vec3::ZERO, 0.5, &part), Some((-Vec3::X, 1.5)));
    assert_eq!(
        sphere_part(Vec3::new(1.5, 0.0, 0.0), 1.0, &part),
        Some((-Vec3::X, 0.5))
    );
    for q in [Vec3::new(1.5, 1.5, 0.0), Vec3::new(1.5, 1.5, 1.5)] {
        let to_hull = Vec3::new(1.0, 1.0, if q.z == 0.0 { 0.0 } else { 1.0 }) - q;
        let distance = to_hull.length();
        let (n, depth) = sphere_part(q, 1.0, &part).expect("feature overlap");
        assert!((n - to_hull.scale(1.0 / distance)).length() < 1e-6);
        assert!((depth - (1.0 - distance)).abs() < 1e-6);
    }
}

#[test]
fn box_face_contacts_ignore_zero_length_and_invalid_edges() {
    let a = box_part(&Basis3::IDENTITY, [0.0; 3], [1.0; 3]);
    let mut b = a.clone();
    b.edges.extend([[0, 0], [0, 1], [u16::MAX, 0]]);
    for rel in [
        Vec3::ZERO,
        Vec3::new(1.5, 0.0, 0.0),
        Vec3::new(-1.5, 0.0, 0.0),
        Vec3::new(3.0, 0.0, 0.0),
    ] {
        assert_eq!(part_part(&a, &a, rel, true), part_part(&a, &b, rel, true));
    }
    assert_eq!(
        part_part(&a, &b, Vec3::new(1.5, 0.0, 0.0), true),
        Some((Vec3::X, 0.5))
    );
    assert_eq!(
        part_part(&a, &b, Vec3::new(-1.5, 0.0, 0.0), true),
        Some((-Vec3::X, 0.5))
    );
    assert_eq!(part_part(&a, &b, Vec3::new(3.0, 0.0, 0.0), true), None);
}

#[test]
fn disabled_shapes_never_emit_pairs_or_contacts() {
    use regia_phys_core::arena::EntityId;
    use regia_phys_core::collide::pool::{GeomPool, geom_of};
    use regia_phys_core::collide::sat::{PairMemo, narrow};
    use regia_phys_core::collide::{CollideBody, ColliderShape, ContactParams};

    let bodies = [ColliderShape::None, ColliderShape::Sphere { radius: 1.0 }]
        .into_iter()
        .enumerate()
        .map(|(i, shape)| {
            CollideBody::new(
                EntityId {
                    index: i as u32,
                    generation: 0,
                },
                Vec3::ZERO,
                Basis3::IDENTITY,
                shape,
                1.0,
                true,
                (),
            )
        })
        .collect::<Vec<_>>();
    let params = ContactParams::default();
    let mut broad = SortedCellBroadphase::from_params(&params);
    let mut pairs = Vec::new();
    let mut stats = CollisionStats::default();
    broad.collect_pairs(&bodies, &mut pairs, &mut stats);
    assert!(pairs.is_empty());
    assert!(!stats.broadphase_limited);
    let mut pool = GeomPool::default();
    let ga = geom_of(&bodies[0], None, &mut pool);
    let gb = geom_of(&bodies[1], None, &mut pool);
    let mut memo = PairMemo::default();
    memo.reset(&params);
    assert_eq!(
        narrow(
            (&bodies[0], &ga),
            (&bodies[1], &gb),
            0,
            (None, None),
            &params,
            &mut memo,
            &mut stats
        ),
        None
    );
    assert_eq!(
        narrow(
            (&bodies[1], &gb),
            (&bodies[0], &ga),
            0,
            (None, None),
            &params,
            &mut memo,
            &mut stats
        ),
        None
    );
}

#[test]
fn disabled_shape_rejects_narrow_contacts_even_with_cached_geometry() {
    use regia_phys_core::arena::EntityId;
    use regia_phys_core::collide::sat::{PairMemo, narrow};
    use regia_phys_core::collide::{CollideBody, ColliderShape, ContactParams, Geom};

    let live = CollideBody::new(
        EntityId {
            index: 0,
            generation: 0,
        },
        Vec3::ZERO,
        Basis3::IDENTITY,
        ColliderShape::Sphere { radius: 1.0 },
        1.0,
        true,
        (),
    );
    let mut disabled = live.clone();
    disabled.id.index = 1;
    disabled.shape = ColliderShape::None;
    let geom = Geom::Sphere {
        offset: Vec3::ZERO,
        radius: 1.0,
    };
    let params = ContactParams::default();
    let mut memo = PairMemo::default();
    memo.reset(&params);
    let mut stats = CollisionStats::default();
    assert_eq!(
        narrow(
            (&disabled, &geom),
            (&live, &geom),
            0,
            (None, None),
            &params,
            &mut memo,
            &mut stats
        ),
        None
    );
    assert_eq!(
        narrow(
            (&live, &geom),
            (&disabled, &geom),
            0,
            (None, None),
            &params,
            &mut memo,
            &mut stats
        ),
        None
    );
}

#[test]
fn sphere_face_slack_is_explicit_and_exact_by_default() {
    use regia_phys_core::arena::EntityId;
    use regia_phys_core::collide::pair::sphere_part_with_face_slack;
    use regia_phys_core::collide::pool::{Geom, GeomPool, geom_of};
    use regia_phys_core::collide::sat::{PairMemo, narrow};
    use regia_phys_core::collide::{CollideBody, ColliderShape, ContactParams};

    let part = box_part(&Basis3::IDENTITY, [0.0; 3], [1.0; 3]);
    let q = Vec3::new(1.0001, 1.0001, 0.0);
    let radius = 0.00011;
    let face = Some((-Vec3::X, radius - (q.x - 1.0)));
    assert_eq!(sphere_part(q, radius, &part), None);
    assert_eq!(sphere_part_with_face_slack(q, radius, &part, 1e-4), face);
    for slack in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        assert_eq!(sphere_part_with_face_slack(q, radius, &part, slack), None);
    }
    let sphere = CollideBody::new(
        EntityId {
            index: 0,
            generation: 0,
        },
        q,
        Basis3::IDENTITY,
        ColliderShape::Sphere { radius },
        1.0,
        true,
        (),
    );
    let cube = CollideBody::new(
        EntityId {
            index: 1,
            generation: 0,
        },
        Vec3::ZERO,
        Basis3::IDENTITY,
        ColliderShape::Box {
            centre: [0.0; 3],
            half: [1.0; 3],
        },
        1.0,
        true,
        (),
    );
    let mut pool = GeomPool::default();
    let ga = geom_of(&sphere, None, &mut pool);
    let gb = Geom::parts(vec![part]);
    let mut memo = PairMemo::default();
    let mut stats = CollisionStats::default();
    let mut params = ContactParams::default();
    assert_eq!(params.sphere_face_slack, 0.0);
    memo.reset(&params);
    assert_eq!(
        narrow(
            (&sphere, &ga),
            (&cube, &gb),
            0,
            (None, None),
            &params,
            &mut memo,
            &mut stats
        ),
        None
    );
    params.sphere_face_slack = 1e-4;
    memo.reset(&params);
    assert_eq!(
        narrow(
            (&sphere, &ga),
            (&cube, &gb),
            0,
            (None, None),
            &params,
            &mut memo,
            &mut stats
        ),
        face
    );
}

#[test]
fn parameter_snapshot_upgrade_preserves_v1_behavior_and_rejects_bad_frames() {
    use regia_phys_core::collide::{ContactParams, upgrade_contact_params_snapshot};
    use regia_phys_core::hash::StateHash;
    use regia_phys_core::state::{self, DetReader, DetState, DetStateError, DetWriter};

    struct V1Fixture;
    impl DetState for V1Fixture {
        const STATE_TAG: [u8; 8] = *b"RGCOLPRM";
        const STATE_VERSION: u32 = 1;
        fn save(&self, w: &mut DetWriter) {
            w.f32(4.0);
            w.bool(true);
            w.bool(false);
            for component in [0.0, 0.0, 1.0] {
                w.f32(component);
            }
            w.f32(2.5);
            for limit in [7, 200, 300, 5, 9] {
                w.u64(limit);
            }
        }
        fn load(_: &mut DetReader<'_>) -> Result<Self, DetStateError> {
            Err(DetStateError::bad_value("write-only fixture"))
        }
    }
    let old = state::snapshot(&V1Fixture, 123).expect("version 1 frame");
    assert!(matches!(
        state::restore::<ContactParams>(&old),
        Err(DetStateError::BadVersion {
            found: 1,
            expected: 2
        })
    ));
    let upgraded = upgrade_contact_params_snapshot(&old).expect("upgrade version 1");
    let (tick, params): (u64, ContactParams) = state::restore(&upgraded).expect("version 2 frame");
    assert_eq!(tick, 123);
    assert_eq!(params.cell, 4.0);
    assert!(params.separator_cache);
    assert!(!params.edge_axes);
    assert_eq!(params.up, Vec3::Z);
    assert_eq!(params.collided_speed2, 2.5);
    assert_eq!(
        params.limits,
        ContactLimits {
            max_body_cells: 7,
            max_grid_cells: 200,
            max_candidate_pairs: 300,
            max_separators: 5,
            max_support_pairs: 9,
        }
    );
    assert_eq!(params.sphere_face_slack.to_bits(), 1e-4f32.to_bits());
    assert_eq!(
        upgrade_contact_params_snapshot(&upgraded).expect("idempotent upgrade"),
        upgraded
    );
    let mut exact = params;
    exact.sphere_face_slack = 0.0;
    assert_ne!(params.state_hash(), exact.state_hash());
    assert_ne!(
        state::snapshot(&params, tick).expect("slack bytes"),
        state::snapshot(&exact, tick).expect("exact bytes")
    );
    let mut damaged = old.clone();
    *damaged.last_mut().expect("nonempty frame") ^= 1;
    assert!(upgrade_contact_params_snapshot(&damaged).is_err());
    assert!(upgrade_contact_params_snapshot(&old[..old.len() - 1]).is_err());
    let mut wrong_magic = old;
    wrong_magic[0] ^= 1;
    assert!(upgrade_contact_params_snapshot(&wrong_magic).is_err());
}
