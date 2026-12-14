// SPDX-License-Identifier: MPL-2.0
//! Simple and complex query geometry: complex queries test a shape's query geometry, fall back to
//! the simple geometry without it, cull with the union of both boxes, and never reach the simulation.

use regia_phys_core::body::{QueryGeometry, ShapeRole};
use regia_phys_core::geom::mesh::{Mesh, MeshDef};
use regia_phys_core::linalg::{Quaternion, Transform};
use regia_phys_core::query::unified::{
    BruteForceBodyBackend, ClosestPointInput, EmptyStaticBackend, OverlapQuery, QueryFilter, QueryHit,
    RayInput, UnifiedQueryWorld,
};
use regia_phys_core::{BodyDef, BodyError, BodyId, BodyType, Mode, Shape, ShapeDef, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

const SIMPLE: QueryFilter = QueryFilter::ALL;
const COMPLEX: QueryFilter = QueryFilter {
    geometry: QueryGeometry::Complex,
    ..QueryFilter::ALL
};

/// A flat square frame in the plane `y = 0`: outer half width `outer`, a square opening of half
/// width `inner`, triangles facing +Y.
fn frame(outer: f32, inner: f32) -> Shape {
    let vertices = [
        Vec3::new(-outer, 0.0, -outer),
        Vec3::new(-outer, 0.0, outer),
        Vec3::new(outer, 0.0, outer),
        Vec3::new(outer, 0.0, -outer),
        Vec3::new(-inner, 0.0, -inner),
        Vec3::new(-inner, 0.0, inner),
        Vec3::new(inner, 0.0, inner),
        Vec3::new(inner, 0.0, -inner),
    ];
    let mut indices = Vec::new();
    for k in 0..4u32 {
        let (o0, o1) = (k, (k + 1) % 4);
        let (i0, i1) = (4 + k, 4 + (k + 1) % 4);
        indices.extend_from_slice(&[o0, o1, i1, o0, i1, i0]);
    }
    Shape::mesh(Mesh::build(&MeshDef::new(&vertices, &indices)).expect("valid frame mesh"))
}

fn world() -> World {
    World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    })
}

fn slab(world: &mut World, simple: Shape, complex: Option<Shape>) -> BodyId {
    let mut def = BodyDef::new(BodyType::Static, Vec3::ZERO, ShapeDef::new(simple));
    def.shape.query_geometry = complex;
    world.create_body(&def).expect("valid query-geometry fixture")
}

fn ray_hits(world: &World, ray: RayInput, filter: &QueryFilter) -> Vec<QueryHit> {
    let statics = EmptyStaticBackend;
    let bodies = BruteForceBodyBackend::new(world);
    let strict = UnifiedQueryWorld::new(&statics, &bodies).ray_cast_all(ray, filter, Mode::Strict);
    let fast = UnifiedQueryWorld::new(&statics, &bodies).ray_cast_all(ray, filter, Mode::Fast);
    assert_eq!(strict.len(), fast.len());
    for (a, b) in strict.iter().zip(&fast) {
        assert_eq!(
            a.fraction.to_bits(),
            b.fraction.to_bits(),
            "Strict and Fast differ"
        );
    }
    strict
}

fn down(x: f32) -> RayInput {
    RayInput::segment(Vec3::new(x, 5.0, 0.0), Vec3::new(x, -5.0, 0.0))
}

#[test]
fn complex_ray_passes_opening() {
    let mut w = world();
    let id = slab(&mut w, Shape::cuboid(1.0, 0.25, 1.0), Some(frame(1.0, 0.5)));
    assert!(w.has_query_geometry(id));
    assert_eq!(w.complex_query_shape_count(), 1);

    // Through the opening: the simple slab stops the ray at its top face, the frame lets it pass.
    let simple = ray_hits(&w, down(0.0), &SIMPLE);
    assert_eq!(simple.len(), 1);
    assert_eq!(
        simple[0].fraction.to_bits(),
        0.475f32.to_bits(),
        "simple fraction {}",
        simple[0].fraction
    );
    assert_eq!(simple[0].point.y.to_bits(), 0.25f32.to_bits());
    assert!(
        ray_hits(&w, down(0.0), &COMPLEX).is_empty(),
        "complex ray must pass the opening"
    );

    // Through the frame: the complex hit is on the frame plane.
    let complex = ray_hits(&w, down(0.75), &COMPLEX);
    assert_eq!(complex.len(), 1);
    assert_eq!(complex[0].stable_id, id.index() as u64);
    assert_eq!(
        complex[0].fraction.to_bits(),
        0.5f32.to_bits(),
        "complex fraction {}",
        complex[0].fraction
    );
    assert_eq!(complex[0].point.y.to_bits(), 0.0f32.to_bits());
}

#[test]
fn complex_falls_back_to_simple() {
    let mut w = world();
    slab(&mut w, Shape::cuboid(1.0, 0.25, 1.0), None);
    for x in [0.0, 0.75] {
        let simple = ray_hits(&w, down(x), &SIMPLE);
        let complex = ray_hits(&w, down(x), &COMPLEX);
        assert_eq!(simple.len(), 1);
        assert_eq!(
            simple, complex,
            "a shape without query geometry answers complex queries simply"
        );
    }
    let statics = EmptyStaticBackend;
    let bodies = BruteForceBodyBackend::new(&w);
    let q = UnifiedQueryWorld::new(&statics, &bodies);
    let probe = Shape::sphere(Vec3::ZERO, 0.3);
    let overlap = OverlapQuery {
        shape: &probe,
        transform: Transform::new(Vec3::new(0.0, 0.4, 0.0), Quaternion::IDENTITY),
    };
    assert_eq!(
        q.overlap_all(&overlap, &SIMPLE, Mode::Strict),
        q.overlap_all(&overlap, &COMPLEX, Mode::Strict)
    );
    let input = ClosestPointInput {
        point: Vec3::new(0.0, 2.0, 0.0),
        max_distance: 5.0,
    };
    assert_eq!(
        q.closest_point_all(input, &SIMPLE, Mode::Strict),
        q.closest_point_all(input, &COMPLEX, Mode::Strict)
    );
}

#[test]
fn complex_not_culled() {
    // The frame reaches past the simple box, so the complex cull box is the union of both.
    let mut w = world();
    let id = slab(&mut w, Shape::cuboid(0.5, 0.25, 0.5), Some(frame(1.25, 0.5)));
    assert!(
        ray_hits(&w, down(1.0), &SIMPLE).is_empty(),
        "the simple box does not reach x = 1"
    );
    let complex = ray_hits(&w, down(1.0), &COMPLEX);
    assert_eq!(complex.len(), 1, "complex ray culled by the simple box");
    assert_eq!(complex[0].stable_id, id.index() as u64);
    assert_eq!(complex[0].fraction.to_bits(), 0.5f32.to_bits());

    // Closest point and overlap cull with the union box too.
    let statics = EmptyStaticBackend;
    let bodies = BruteForceBodyBackend::new(&w);
    let q = UnifiedQueryWorld::new(&statics, &bodies);
    let input = ClosestPointInput {
        point: Vec3::new(1.0, 0.1, 0.0),
        max_distance: 0.2,
    };
    assert!(q.closest_point_all(input, &SIMPLE, Mode::Strict).is_empty());
    let near = q.closest_point_all(input, &COMPLEX, Mode::Strict);
    assert_eq!(near.len(), 1);
    assert!(
        (near[0].fraction - 0.1).abs() < 1e-6,
        "closest distance {}",
        near[0].fraction
    );
    let probe = Shape::sphere(Vec3::ZERO, 0.2);
    let overlap = OverlapQuery {
        shape: &probe,
        transform: Transform::new(Vec3::new(1.0, 0.1, 0.0), Quaternion::IDENTITY),
    };
    assert!(q.overlap_all(&overlap, &SIMPLE, Mode::Strict).is_empty());
    assert_eq!(q.overlap_all(&overlap, &COMPLEX, Mode::Strict).len(), 1);
}

#[test]
fn query_geometry_bounds_checked() {
    let mut w = world();
    let mut def = BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::cuboid(0.5, 0.25, 0.5)),
    );
    // 1.25 m past a 0.5 m half width is within the 1 m overhang; 2.0 m is not.
    def.shape.query_geometry = Some(frame(2.0, 0.5));
    assert_eq!(w.create_body(&def), Err(BodyError::QueryGeometryOutOfBounds));
    def.shape.query_geometry = Some(Shape::half_space(Vec3::new(0.0, 1.0, 0.0), 0.0));
    assert_eq!(w.create_body(&def), Err(BodyError::QueryGeometryOutOfBounds));
    def.shape.query_geometry = Some(frame(1.25, 0.5));
    let id = w.create_body(&def).expect("query geometry within the overhang");
    assert_eq!(w.shape_role(id), ShapeRole::Solid);
    assert!(w.has_query_geometry(id));
}

/// A ball dropped over the frame's opening, with or without the frame as query geometry.
fn drop_scene(with_complex: bool) -> (World, BodyId) {
    let mut w = world();
    slab(
        &mut w,
        Shape::cuboid(1.0, 0.25, 1.0),
        with_complex.then(|| frame(1.0, 0.5)),
    );
    let ball = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 1.5, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.2)),
    );
    let id = w.create_body(&ball).expect("valid ball");
    (w, id)
}

#[test]
fn sim_ignores_complex() {
    let (mut with, a) = drop_scene(true);
    let (mut without, b) = drop_scene(false);
    for step in 0..180 {
        with.step(DT);
        without.step(DT);
        let (pa, pb) = (with.position(a), without.position(b));
        assert_eq!(
            (pa.x.to_bits(), pa.y.to_bits(), pa.z.to_bits()),
            (pb.x.to_bits(), pb.y.to_bits(), pb.z.to_bits()),
            "step {step}: query geometry changed the simulation"
        );
        assert_eq!(with.contact_count(), without.contact_count());
    }
    // The ball rests on the simple slab, not in the frame's opening.
    assert!(with.position(a).y > 0.4, "ball at {:?}", with.position(a));
    assert_eq!(with.mass(a).to_bits(), without.mass(b).to_bits());
}
