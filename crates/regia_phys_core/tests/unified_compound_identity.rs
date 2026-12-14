// SPDX-License-Identifier: MPL-2.0
//! Canonical hit identity for compound shapes: hits from different mesh children of one compound,
//! and contacts from different children of a compound query shape, must never compare `Equal`
//! under [`QueryHit::cmp_order`], so the sorted result does not depend on traversal order.

use core::cmp::Ordering;

use regia_phys_core::Mode;
use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::mesh::{Mesh, MeshDef};
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::linalg::{Quaternion, Transform, Vec3};
use regia_phys_core::query::unified::{
    ClosestPointInput, EmptyBodyBackend, OverlapQuery, QueryFilter, QueryHit, RayInput, ShapeCastInput,
    StaticScene, UnifiedQueryWorld, sort_hits,
};

/// One triangle on the plane `y = 0.5 x`, covering the origin, front face toward +Y.
fn sloped_triangle() -> Mesh {
    let vertices = [
        Vec3::new(-1.0, -0.5, -1.0),
        Vec3::new(1.0, 0.5, -1.0),
        Vec3::new(0.0, 0.0, 1.0),
    ];
    let indices = [0, 2, 1];
    Mesh::build(&MeshDef::new(&vertices, &indices)).expect("sloped triangle")
}

/// One large flat triangle at `y = 0`, front face toward +Y.
fn flat_triangle() -> Mesh {
    let vertices = [
        Vec3::new(-4.0, 0.0, -4.0),
        Vec3::new(0.0, 0.0, 4.0),
        Vec3::new(4.0, 0.0, -4.0),
    ];
    let indices = [0, 1, 2];
    Mesh::build(&MeshDef::new(&vertices, &indices)).expect("flat triangle")
}

/// Compound of two copies of the same sloped triangle, the second turned 180 degrees about +Y.
///
/// A query on the Y axis maps to the same child-local query in both children (the half-turn is
/// exact on the axis), so both children report the same fraction and the same local triangle id
/// while their world normals differ: the hits tie on every key except the child.
fn mirrored_mesh_compound() -> Shape {
    let half_turn = Quaternion::new(Vec3::new(0.0, 1.0, 0.0), 0.0);
    Shape::compound(
        Compound::new(vec![
            CompoundChild::new(Shape::mesh(sloped_triangle()), Transform::IDENTITY),
            CompoundChild::new(
                Shape::mesh(sloped_triangle()),
                Transform::new(Vec3::ZERO, half_turn),
            ),
        ])
        .expect("mesh compound"),
    )
}

fn hit_bits(h: &QueryHit) -> [u32; 7] {
    [
        h.fraction.to_bits(),
        h.point.x.to_bits(),
        h.point.y.to_bits(),
        h.point.z.to_bits(),
        h.normal.x.to_bits(),
        h.normal.y.to_bits(),
        h.normal.z.to_bits(),
    ]
}

/// The sorted output must be identical whatever order the producer emitted the hits in, and no
/// two hits with different geometry may compare `Equal`.
fn assert_total_order(hits: &[QueryHit], ctx: &str) {
    assert!(hits.len() >= 2, "{ctx}: expected at least two hits, got {hits:?}");
    for (i, a) in hits.iter().enumerate() {
        for b in &hits[i + 1..] {
            if hit_bits(a) != hit_bits(b) {
                assert_ne!(
                    a.cmp_order(b),
                    Ordering::Equal,
                    "{ctx}: distinct hits tie under cmp_order: {a:?} vs {b:?}"
                );
            }
        }
    }
    let mut forward = hits.to_vec();
    let mut reversed: Vec<QueryHit> = hits.iter().rev().copied().collect();
    sort_hits(&mut forward);
    sort_hits(&mut reversed);
    let fwd: Vec<_> = forward.iter().map(hit_bits).collect();
    let rev: Vec<_> = reversed.iter().map(hit_bits).collect();
    assert_eq!(fwd, rev, "{ctx}: sorted output depends on emission order");
}

#[test]
fn ray_over_mirrored_mesh_children_has_a_total_order() {
    let comp = mirrored_mesh_compound();
    let mut statics = StaticScene::new();
    statics.push_shape(10, Transform::IDENTITY, &comp);
    let world = UnifiedQueryWorld::new(&statics, &EmptyBodyBackend);
    let ray = RayInput::segment(Vec3::new(0.0, 2.0, 0.0), Vec3::new(0.0, -2.0, 0.0));
    let hits = world.ray_cast_all(ray, &QueryFilter::ALL, Mode::Strict);
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert_eq!(hits[0].fraction.to_bits(), hits[1].fraction.to_bits());
    assert_ne!(hits[0].normal.x.to_bits(), hits[1].normal.x.to_bits());
    assert_total_order(&hits, "ray");
}

#[test]
fn shape_cast_over_mirrored_mesh_children_has_a_total_order() {
    let comp = mirrored_mesh_compound();
    let mut statics = StaticScene::new();
    statics.push_shape(10, Transform::IDENTITY, &comp);
    let world = UnifiedQueryWorld::new(&statics, &EmptyBodyBackend);
    let ball = Shape::sphere(Vec3::ZERO, 0.1);
    let cast = ShapeCastInput {
        shape: &ball,
        transform: Transform::new(Vec3::new(0.0, 2.0, 0.0), Quaternion::IDENTITY),
        translation: Vec3::new(0.0, -4.0, 0.0),
        max_fraction: 1.0,
    };
    let hits = world.shape_cast_all(&cast, &QueryFilter::ALL, Mode::Strict);
    assert_total_order(&hits, "shape cast");
}

#[test]
fn overlap_over_mirrored_mesh_children_has_a_total_order() {
    let comp = mirrored_mesh_compound();
    let mut statics = StaticScene::new();
    statics.push_shape(10, Transform::IDENTITY, &comp);
    let world = UnifiedQueryWorld::new(&statics, &EmptyBodyBackend);
    let ball = Shape::sphere(Vec3::ZERO, 0.2);
    let query = OverlapQuery {
        shape: &ball,
        transform: Transform::new(Vec3::new(0.0, 0.05, 0.0), Quaternion::IDENTITY),
    };
    let hits = world.overlap_all(&query, &QueryFilter::ALL, Mode::Strict);
    assert_total_order(&hits, "overlap");
}

#[test]
fn closest_point_over_mirrored_mesh_children_has_a_total_order() {
    let comp = mirrored_mesh_compound();
    let mut statics = StaticScene::new();
    statics.push_shape(10, Transform::IDENTITY, &comp);
    let world = UnifiedQueryWorld::new(&statics, &EmptyBodyBackend);
    let input = ClosestPointInput {
        point: Vec3::new(0.0, 1.0, 0.0),
        max_distance: 5.0,
    };
    let hits = world.closest_point_all(input, &QueryFilter::ALL, Mode::Strict);
    assert_total_order(&hits, "closest point");
}

/// Two spheres side by side in one compound query shape.
fn twin_sphere_query() -> Shape {
    Shape::compound(
        Compound::new(vec![
            CompoundChild::new(
                Shape::sphere(Vec3::ZERO, 0.25),
                Transform::new(Vec3::new(-0.5, 0.0, 0.0), Quaternion::IDENTITY),
            ),
            CompoundChild::new(
                Shape::sphere(Vec3::ZERO, 0.25),
                Transform::new(Vec3::new(0.5, 0.0, 0.0), Quaternion::IDENTITY),
            ),
        ])
        .expect("twin spheres"),
    )
}

#[test]
fn compound_query_shape_cast_distinguishes_query_children() {
    let floor = Shape::mesh(flat_triangle());
    let mut statics = StaticScene::new();
    statics.push_shape(7, Transform::IDENTITY, &floor);
    let world = UnifiedQueryWorld::new(&statics, &EmptyBodyBackend);
    let twins = twin_sphere_query();
    let cast = ShapeCastInput {
        shape: &twins,
        transform: Transform::new(Vec3::new(0.0, 1.0, 0.0), Quaternion::IDENTITY),
        translation: Vec3::new(0.0, -2.0, 0.0),
        max_fraction: 1.0,
    };
    let hits = world.shape_cast_all(&cast, &QueryFilter::ALL, Mode::Strict);
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert_eq!(hits[0].fraction.to_bits(), hits[1].fraction.to_bits());
    assert_total_order(&hits, "compound query shape cast");
}

#[test]
fn compound_query_overlap_distinguishes_query_children() {
    let floor = Shape::mesh(flat_triangle());
    let mut statics = StaticScene::new();
    statics.push_shape(7, Transform::IDENTITY, &floor);
    let world = UnifiedQueryWorld::new(&statics, &EmptyBodyBackend);
    let twins = twin_sphere_query();
    let query = OverlapQuery {
        shape: &twins,
        transform: Transform::new(Vec3::new(0.0, 0.1, 0.0), Quaternion::IDENTITY),
    };
    let hits = world.overlap_all(&query, &QueryFilter::ALL, Mode::Strict);
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert_total_order(&hits, "compound query overlap");
}

#[test]
fn mesh_child_hits_carry_the_child_index() {
    use regia_phys_core::query::unified::NO_CHILD_ID;
    let comp = mirrored_mesh_compound();
    let mut statics = StaticScene::new();
    statics.push_shape(10, Transform::IDENTITY, &comp);
    let world = UnifiedQueryWorld::new(&statics, &EmptyBodyBackend);
    let ray = RayInput::segment(Vec3::new(0.0, 2.0, 0.0), Vec3::new(0.0, -2.0, 0.0));
    let hits = world.ray_cast_all(ray, &QueryFilter::ALL, Mode::Strict);
    let ids: Vec<_> = hits
        .iter()
        .map(|h| (h.child_id, h.feature_id, h.query_child_id))
        .collect();
    assert_eq!(ids, vec![(0, 0, NO_CHILD_ID), (1, 0, NO_CHILD_ID)]);
}

#[test]
fn compound_query_hits_carry_the_query_child_index() {
    use regia_phys_core::query::unified::NO_CHILD_ID;
    let floor = Shape::mesh(flat_triangle());
    let mut statics = StaticScene::new();
    statics.push_shape(7, Transform::IDENTITY, &floor);
    let world = UnifiedQueryWorld::new(&statics, &EmptyBodyBackend);
    let twins = twin_sphere_query();
    let query = OverlapQuery {
        shape: &twins,
        transform: Transform::new(Vec3::new(0.0, 0.1, 0.0), Quaternion::IDENTITY),
    };
    let hits = world.overlap_all(&query, &QueryFilter::ALL, Mode::Strict);
    let ids: Vec<_> = hits.iter().map(|h| (h.child_id, h.query_child_id)).collect();
    assert_eq!(ids, vec![(NO_CHILD_ID, 0), (NO_CHILD_ID, 1)]);
}

#[test]
fn query_hit_child_keys_survive_a_snapshot_round_trip() {
    use regia_phys_core::hash::StateHash;
    use regia_phys_core::state;
    let comp = mirrored_mesh_compound();
    let mut statics = StaticScene::new();
    statics.push_shape(10, Transform::IDENTITY, &comp);
    let world = UnifiedQueryWorld::new(&statics, &EmptyBodyBackend);
    let ray = RayInput::segment(Vec3::new(0.0, 2.0, 0.0), Vec3::new(0.0, -2.0, 0.0));
    let hits = world.ray_cast_all(ray, &QueryFilter::ALL, Mode::Strict);
    for hit in &hits {
        let bytes = state::snapshot(hit, 1).expect("snapshot");
        let (_, back): (u64, QueryHit) = state::restore(&bytes).expect("restore");
        assert_eq!(back, *hit);
        assert_eq!(back.state_hash(), hit.state_hash());
    }
    assert_ne!(hits[0].state_hash(), hits[1].state_hash());
}

#[test]
fn checked_static_insertion_rejects_duplicate_ids() {
    use regia_phys_core::query::unified::StaticSceneError;
    let a = Shape::sphere(Vec3::ZERO, 1.0);
    let b = Shape::sphere(Vec3::new(3.0, 0.0, 0.0), 1.0);
    let mut statics = StaticScene::new();
    statics
        .try_push_shape_with_layer(5, u32::MAX, Transform::IDENTITY, &a)
        .expect("first id");
    assert_eq!(
        statics
            .try_push_shape_with_layer(5, u32::MAX, Transform::IDENTITY, &b)
            .err(),
        Some(StaticSceneError::DuplicateId(5))
    );
    let tri = flat_triangle();
    assert_eq!(
        statics
            .try_push_triangle_source_with(5, u32::MAX, Transform::IDENTITY, false, &tri)
            .err(),
        Some(StaticSceneError::DuplicateId(5))
    );
    assert!(statics.contains_id(5));
    assert!(!statics.contains_id(6));
    let world = UnifiedQueryWorld::new(&statics, &EmptyBodyBackend);
    let ray = RayInput::segment(Vec3::new(-5.0, 0.0, 0.0), Vec3::new(5.0, 0.0, 0.0));
    assert_eq!(world.ray_cast_all(ray, &QueryFilter::ALL, Mode::Strict).len(), 1);
}
