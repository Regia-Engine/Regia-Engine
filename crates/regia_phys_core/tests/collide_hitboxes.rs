// SPDX-License-Identifier: MPL-2.0
//! Multi-part hull, L-corner, hull-registry and crowd snapshot-resume tests for
//! `regia_phys_core::collide`.

use std::sync::Arc;

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::broad::SortedCellBroadphase;
use regia_phys_core::collide::pool::{Geom, GeomPool, geom_of, segment_part};
use regia_phys_core::collide::sat::{PairMemo, narrow};
use regia_phys_core::collide::shape::{ColliderShape, HullRegistry};
use regia_phys_core::collide::{CollideBody, CollisionStats, ContactLimits, ContactParams};
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::hash::StateHash;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::state::{self, DetReader, DetState, DetStateError, DetWriter};
use regia_phys_core::types::Basis3;

fn corners(lo: [f32; 3], hi: [f32; 3]) -> Vec<[f32; 3]> {
    let mut v = Vec::new();
    for x in [lo[0], hi[0]] {
        for y in [lo[1], hi[1]] {
            for z in [lo[2], hi[2]] {
                v.push([x, y, z]);
            }
        }
    }
    v
}

/// Multi-part craft model: main hull spanning x ±1.5, y -2..2, z ±3 and a wing spanning
/// x 3.5..5.5, y 1..1.3, z ±1, with a 2 m gap between them (x 1.5..3.5).
fn craft_model() -> CollisionModel {
    let params = HullParams::default();
    let hull = ConvexPart::from_points("hull", &corners([-1.5, -2.0, -3.0], [1.5, 2.0, 3.0]), &params)
        .expect("hull");
    let wing =
        ConvexPart::from_points("wing", &corners([3.5, 1.0, -1.0], [5.5, 1.3, 1.0]), &params).expect("wing");
    CollisionModel::from_parts(vec![hull, wing]).expect("model")
}

/// L-shaped two-part structure: block a spans x 0..10, z 0..4; block b spans x 0..4, z 4..10;
/// both 6 m high.
fn l_wall_model() -> CollisionModel {
    let params = HullParams::default();
    let a = ConvexPart::from_points("a", &corners([0.0, 0.0, 0.0], [10.0, 6.0, 4.0]), &params).expect("a");
    let b = ConvexPart::from_points("b", &corners([0.0, 0.0, 4.0], [4.0, 6.0, 10.0]), &params).expect("b");
    CollisionModel::from_parts(vec![a, b]).expect("model")
}

fn hull_body(id: u32, pos: Vec3, rot: Basis3, model: &CollisionModel, moving: bool) -> CollideBody<u8> {
    CollideBody::new(
        EntityId {
            index: id,
            generation: 0,
        },
        pos,
        rot,
        ColliderShape::Hull {
            centre: model.centre,
            radius: model.radius,
            wall: 5.0,
        },
        1.0,
        moving,
        0,
    )
}

#[test]
fn multi_part_hull_keeps_bounding_sphere_and_registry_fingerprint() {
    let model = craft_model();
    let mut registry = HullRegistry::new();
    assert_eq!(registry.fingerprint(), Ok(0));

    registry.register("craft", model.clone());
    assert_eq!(
        registry.get("CRAFT").map(CollisionModel::fingerprint),
        Some(model.fingerprint())
    );
    let fp_one = registry.fingerprint().expect("fingerprint");
    assert_ne!(fp_one, 0);

    registry.register("wall", l_wall_model());
    let keys: Vec<&str> = registry.keys().collect();
    assert_eq!(keys, vec!["craft", "wall"]);
    assert_ne!(registry.fingerprint().expect("fingerprint"), fp_one);

    // Registration order does not affect the fingerprint (BTreeMap ascending key order).
    let mut reversed = HullRegistry::new();
    reversed.register("WALL", l_wall_model());
    reversed.register("CRAFT", model.clone());
    assert_eq!(reversed.fingerprint(), registry.fingerprint());

    let b = hull_body(0, Vec3::new(640.0, 2.0, 640.0), Basis3::IDENTITY, &model, true);
    let ColliderShape::Hull { centre, radius, wall } = b.shape else {
        panic!("expected Hull shape");
    };
    assert_eq!((centre, radius, wall), (model.centre, model.radius, 5.0));
}

#[test]
fn multi_part_wing_gap_and_side_by_side_and_nose_to_tail_contacts() {
    let model = craft_model();
    let params = ContactParams {
        edge_axes: false,
        ..ContactParams::default()
    };
    let mut pool = GeomPool::default();
    let mut memo = PairMemo::default();
    let mut stats = CollisionStats::default();

    // A segment swept through the 2 m gap between hull (x <= 1.5) and wing (x >= 3.5) misses both
    // parts; segments aimed into the hull (x = 0) or wing (x = 4.5) hit.
    let body_pos = Vec3::new(100.0, 2.0, 100.0);
    let a = hull_body(0, body_pos, Basis3::IDENTITY, &model, true);
    let ga = geom_of(&a, Some(&model), &mut pool);
    let Geom::Parts(ref parts, _) = ga else {
        panic!("expected multi-part geom");
    };
    let shot_hits = |dx: f32| {
        let start = Vec3::new(body_pos.x + dx, body_pos.y + 1.15, body_pos.z - 10.0);
        let travel = Vec3::new(0.0, 0.0, 20.0);
        parts
            .iter()
            .filter_map(|p| segment_part(start, travel, body_pos, p, 0.5))
            .next()
            .is_some()
    };
    assert!(shot_hits(0.0), "shot into hull hits");
    assert!(
        !shot_hits(2.5),
        "shot through 2 m gap between hull and wing misses"
    );
    assert!(shot_hits(4.5), "shot into wing hits");

    // Side by side: A's wing reaches x = 5.5, B's hull starts at -1.5 from B's center.
    // At 8 m apart (1 m clear), bounding spheres overlap (radius > 4.3 m each) yet hulls do not touch.
    let b_clear = hull_body(
        1,
        body_pos + Vec3::new(8.0, 0.0, 0.0),
        Basis3::IDENTITY,
        &model,
        true,
    );
    let gb_clear = geom_of(&b_clear, Some(&model), &mut pool);
    memo.reset(&params);
    assert_eq!(
        narrow(
            (&a, &ga),
            (&b_clear, &gb_clear),
            1,
            (None, None),
            &params,
            &mut memo,
            &mut stats
        ),
        None,
        "1 m clear of wing tip: hulls must not touch even though bounding spheres overlap"
    );

    // Move B to 6.8 m apart: 0.2 m overlap between A's wing (5.5) and B's hull (6.8 - 1.5 = 5.3).
    let b_touch = hull_body(
        1,
        body_pos + Vec3::new(6.8, 0.0, 0.0),
        Basis3::IDENTITY,
        &model,
        true,
    );
    let gb_touch = geom_of(&b_touch, Some(&model), &mut pool);
    memo.reset(&params);
    let (n, depth) = narrow(
        (&a, &ga),
        (&b_touch, &gb_touch),
        1,
        (None, None),
        &params,
        &mut memo,
        &mut stats,
    )
    .expect("wing meets hull");
    assert!((n.x - 1.0).abs() < 1e-5, "normal from A to B along +X: {n:?}");
    assert!((depth - 0.2).abs() < 1e-4, "depth 0.2 m: {depth}");

    // Nose to tail: hulls are 6 m long (z -3..3). At dz = 5.7 m, overlap is 0.3 m along +Z.
    let b_nose = hull_body(
        2,
        body_pos + Vec3::new(0.0, 0.0, 5.7),
        Basis3::IDENTITY,
        &model,
        true,
    );
    let gb_nose = geom_of(&b_nose, Some(&model), &mut pool);
    memo.reset(&params);
    let (n, depth) = narrow(
        (&a, &ga),
        (&b_nose, &gb_nose),
        2,
        (None, None),
        &params,
        &mut memo,
        &mut stats,
    )
    .expect("nose to tail touch");
    assert!((n.z - 1.0).abs() < 1e-5, "normal along +Z: {n:?}");
    assert!((depth - 0.3).abs() < 1e-4, "depth 0.3 m: {depth}");
}

#[test]
fn multi_part_body_meets_inner_corner_of_l_shaped_building() {
    let craft = craft_model();
    let wall = l_wall_model();
    let params = ContactParams {
        edge_axes: false,
        ..ContactParams::default()
    };
    let mut pool = GeomPool::default();
    let mut memo = PairMemo::default();
    let mut stats = CollisionStats::default();

    let wall_body = hull_body(0, Vec3::new(600.0, 0.0, 600.0), Basis3::IDENTITY, &wall, false);
    let g_wall = geom_of(&wall_body, Some(&wall), &mut pool);

    // Facing south (right = -X, front = -Z): wing sits at x in [605..607] (clear of block b at
    // x 600..604) while the hull (x 609..612, z pos-3..pos+3) advances toward block a (z 600..604).
    let south = Basis3 {
        right: Vec3::new(-1.0, 0.0, 0.0),
        up: Vec3::new(0.0, 1.0, 0.0),
        front: Vec3::new(0.0, 0.0, -1.0),
    };

    // At z = 608.0 (nose at 605.0, 1 m clear of block a at z = 604.0): inside the L's outer AABB
    // and bounding sphere, yet completely clear of both parts!
    let clear = hull_body(1, Vec3::new(610.5, 2.0, 608.0), south, &craft, true);
    let g_clear = geom_of(&clear, Some(&craft), &mut pool);
    memo.reset(&params);
    assert_eq!(
        narrow(
            (&wall_body, &g_wall),
            (&clear, &g_clear),
            1,
            (None, None),
            &params,
            &mut memo,
            &mut stats
        ),
        None,
        "inside the L-corner pocket, clear of both blocks"
    );

    // At z = 606.8 (nose at 603.8, 0.2 m into block a's z = 604 face): contacts block a along +Z.
    let hit = hull_body(1, Vec3::new(610.5, 2.0, 606.8), south, &craft, true);
    let g_hit = geom_of(&hit, Some(&craft), &mut pool);
    memo.reset(&params);
    let (n, depth) = narrow(
        (&wall_body, &g_wall),
        (&hit, &g_hit),
        1,
        (None, None),
        &params,
        &mut memo,
        &mut stats,
    )
    .expect("nose hits block a");
    assert!((n.z - 1.0).abs() < 1e-5, "pushed out of block a along +Z: {n:?}");
    assert!((depth - 0.2).abs() < 1e-4, "expected 0.2 m penetration: {depth}");
}

/// Minimal deterministic multi-part crowd state for snapshot-resume and fallback verification.
#[derive(Clone, Debug, PartialEq)]
struct CrowdState {
    bodies: Vec<CollideBody<u8>>,
    tick: u32,
}

impl StateHash for CrowdState {
    fn hash_into(&self, mix: &mut regia_phys_core::hash::Mix) {
        self.tick.hash_into(mix);
        self.bodies.as_slice().hash_into(mix);
    }
}

impl DetState for CrowdState {
    const STATE_TAG: [u8; 8] = *b"RGCLCRWD";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u32(self.tick);
        w.u32(self.bodies.len() as u32);
        for b in &self.bodies {
            b.save(w);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let tick = r.u32()?;
        let n = r.u32()? as usize;
        let mut bodies = Vec::with_capacity(n.min(256));
        for _ in 0..n {
            bodies.push(CollideBody::load(r)?);
        }
        Ok(Self { bodies, tick })
    }
}

fn make_crowd(model: &CollisionModel) -> CrowdState {
    let mut bodies = Vec::new();
    for row in 0..4u32 {
        for col in 0..4u32 {
            let idx = row * 4 + col;
            let x = col as f32 * 7.5;
            let z = row as f32 * 6.8;
            bodies.push(hull_body(
                idx,
                Vec3::new(x, 2.0, z),
                Basis3::IDENTITY,
                model,
                true,
            ));
        }
    }
    CrowdState { bodies, tick: 0 }
}

fn step_crowd(
    state: &mut CrowdState,
    registry: &HullRegistry,
    broad: &mut SortedCellBroadphase,
    pool: &mut GeomPool,
    params: &ContactParams,
) -> CollisionStats {
    // Nudge bodies toward the crowd center so multi-part hulls meet and separate deterministically.
    let centre = Vec3::new(11.25, 2.0, 10.2);
    for (i, b) in state.bodies.iter_mut().enumerate() {
        let to_c = centre - b.position;
        let step_dir = Vec3::new(to_c.x * 0.02, 0.0, to_c.z * 0.02);
        b.start = b.position;
        b.position += step_dir;
        if (state.tick as usize + i).is_multiple_of(5) {
            b.position.x += 0.05;
        }
        b.update_bounds();
    }

    let mut stats = CollisionStats {
        bodies: state.bodies.len(),
        ..CollisionStats::default()
    };
    let mut pairs = Vec::new();
    broad.collect_pairs(&state.bodies, &mut pairs, &mut stats);

    let mut geoms = pool.take_slots(state.bodies.len());
    for &(a, b) in &pairs {
        for i in [a as usize, b as usize] {
            if geoms[i].is_none() {
                let body = &state.bodies[i];
                let g = match (body.shape, registry.get_arc("craft")) {
                    (ColliderShape::Hull { .. }, Some(model)) => {
                        let parts = pool.hull(i, body.id, model, &body.rotation, &mut stats);
                        Geom::parts(parts)
                    }
                    _ => geom_of(body, None, pool),
                };
                geoms[i] = Some(g);
            }
        }
    }

    let mut memo = PairMemo::default();
    for &(a, b) in &pairs {
        let (ia, ib) = (a as usize, b as usize);
        memo.reset(params);
        let (Some(ga), Some(gb)) = (&geoms[ia], &geoms[ib]) else {
            continue;
        };
        if let Some((n, depth)) = narrow(
            (&state.bodies[ia], ga),
            (&state.bodies[ib], gb),
            ia + ib,
            (None, None),
            params,
            &mut memo,
            &mut stats,
        ) {
            stats.contacts += 1;
            if depth > stats.max_depth {
                stats.max_depth = depth;
            }
            let half = n.scale(depth * 0.5);
            state.bodies[ia].position -= half;
            state.bodies[ib].position += half;
            state.bodies[ia].update_bounds();
            state.bodies[ib].update_bounds();
        }
    }

    pool.recycle(&mut geoms);
    pool.put_slots(geoms);
    state.tick += 1;
    stats
}

#[test]
fn crowd_of_multi_part_hull_bodies_is_deterministic_and_resumes_from_snapshot() {
    let model = craft_model();
    let mut registry = HullRegistry::new();
    registry.register("craft", model.clone());
    let params = ContactParams {
        cell: 16.0,
        separator_cache: true,
        edge_axes: false,
        up: Vec3::Y,
        collided_speed2: 0.0,
        limits: ContactLimits::default(),
        sphere_face_slack: 0.0,
    };

    let mut a = make_crowd(&model);
    let mut b = make_crowd(&model);
    let mut broad_a = SortedCellBroadphase::from_params(&params);
    let mut broad_b = SortedCellBroadphase::from_params(&params);
    let mut pool_a = GeomPool::default();
    let mut pool_b = GeomPool::default();

    let mut saved = None;
    let mut total_contacts = 0usize;
    let mut total_hulls_kept = 0usize;
    for tick in 0..80u32 {
        let sa = step_crowd(&mut a, &registry, &mut broad_a, &mut pool_a, &params);
        let _sb = step_crowd(&mut b, &registry, &mut broad_b, &mut pool_b, &params);
        total_contacts += sa.contacts;
        total_hulls_kept += sa.hulls_kept;
        assert_eq!(a.state_hash(), b.state_hash(), "tick {tick}");
        if tick == 40 {
            saved = Some(state::snapshot(&a, u64::from(tick)).expect("snapshot"));
        }
    }
    assert!(total_contacts > 100, "crowd touched {total_contacts} times");
    assert!(total_hulls_kept > 0, "GeomPool reused hulls across ticks");

    // Resume from the mid-run snapshot with fresh scratch (new GeomPool, new broadphase):
    // must match the live run's final StateHash bit for bit.
    let bytes = saved.expect("saved");
    let (saved_tick, mut resumed): (u64, CrowdState) = state::restore(&bytes).expect("restore");
    assert_eq!(saved_tick, 40);
    assert_eq!(state::snapshot(&resumed, saved_tick).expect("re-encode"), bytes);

    let mut fresh_broad = SortedCellBroadphase::from_params(&params);
    let mut fresh_pool = GeomPool::default();
    for _ in 41..80 {
        step_crowd(
            &mut resumed,
            &registry,
            &mut fresh_broad,
            &mut fresh_pool,
            &params,
        );
    }
    assert_eq!(resumed.state_hash(), a.state_hash());

    // Restoring without hulls falls back to bounding spheres and stays finite.
    let empty_reg = HullRegistry::new();
    let (_, mut bare): (u64, CrowdState) = state::restore(&bytes).expect("restore");
    let mut bare_broad = SortedCellBroadphase::from_params(&params);
    let mut bare_pool = GeomPool::default();
    for _ in 41..60 {
        step_crowd(&mut bare, &empty_reg, &mut bare_broad, &mut bare_pool, &params);
    }
    assert!(bare.bodies.iter().all(|b| b.position.is_finite()));
    assert_ne!(bare.state_hash(), a.state_hash());
    let _ = Arc::new(model);
}
