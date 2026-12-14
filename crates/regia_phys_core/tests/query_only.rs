// SPDX-License-Identifier: MPL-2.0
//! Query-only shapes: no contacts, events, mass or broadphase pairs, but found by every scene query,
//! with the one-way filter rule of `QueryFilter::accepts_role`.

use regia_phys_core::body::{QueryGeometry, ShapeRole};
use regia_phys_core::constants::LINEAR_SLOP;
use regia_phys_core::linalg::{Aabb, Quaternion, Transform};
use regia_phys_core::pairs::{BroadPhasePairs, PairFilter, ProxyKind};
use regia_phys_core::query::unified::{
    BruteForceBodyBackend, ClosestPointInput, EmptyStaticBackend, OverlapQuery, QueryFilter, RayInput,
    ShapeCastInput, UnifiedQueryWorld,
};
use regia_phys_core::query::world::{
    self as wq, Capsule, MoverPlane, QueryShape, ShapeCastInput as WqShapeCastInput, ShapeHit, ShapeLookup,
};
use regia_phys_core::{BodyDef, BodyError, BodyId, BodyType, Mode, Shape, ShapeDef, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn world() -> World {
    World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    })
}

fn body(kind: BodyType, position: Vec3, shape: Shape, role: ShapeRole) -> BodyDef {
    let mut def = BodyDef::new(kind, position, ShapeDef::new(shape));
    def.shape.role = role;
    def
}

fn add(world: &mut World, def: &BodyDef) -> BodyId {
    world.create_body(def).expect("valid query-only fixture")
}

/// A falling solid sphere and an optional query-only slab in its path.
fn falling_scene(with_query_only: bool) -> (World, BodyId) {
    let mut w = world();
    if with_query_only {
        let mut slab = body(
            BodyType::Static,
            Vec3::new(0.0, 0.0, 0.0),
            Shape::cuboid(2.0, 0.25, 2.0),
            ShapeRole::QueryOnly,
        );
        slab.shape.enable_sensor_events = true;
        slab.shape.enable_pre_solve_events = true;
        add(&mut w, &slab);
    }
    let mut ball = body(
        BodyType::Dynamic,
        Vec3::new(0.0, 2.0, 0.0),
        Shape::sphere(Vec3::ZERO, 0.25),
        ShapeRole::Solid,
    );
    ball.shape.enable_sensor_events = true;
    ball.is_bullet = true;
    ball.linear_velocity = Vec3::new(0.0, -40.0, 0.0);
    let id = add(&mut w, &ball);
    (w, id)
}

#[test]
fn query_only_no_contacts() {
    let (mut with, ball_with) = falling_scene(true);
    let (mut without, ball_without) = falling_scene(false);
    for step in 0..60 {
        with.step(DT);
        without.step(DT);
        assert_eq!(
            with.contact_count(),
            0,
            "step {step}: query-only slab made a contact"
        );
        assert!(
            with.continuous_sensor_hits().is_empty(),
            "step {step}: sensor hit"
        );
        assert!(with.continuous_hit_events().is_empty(), "step {step}: hit event");
        let (a, b) = (with.position(ball_with), without.position(ball_without));
        assert_eq!(
            (a.x.to_bits(), a.y.to_bits(), a.z.to_bits()),
            (b.x.to_bits(), b.y.to_bits(), b.z.to_bits()),
            "step {step}: the query-only slab changed the ball's motion"
        );
    }
    assert!(
        with.position(ball_with).y < -0.25,
        "ball should have fallen through the query-only slab"
    );
}

#[test]
fn query_only_found_by_queries() {
    let mut w = world();
    let id = add(
        &mut w,
        &body(
            BodyType::Static,
            Vec3::ZERO,
            Shape::cuboid(1.0, 1.0, 1.0),
            ShapeRole::QueryOnly,
        ),
    );
    w.step(DT);
    assert_eq!(w.shape_role(id), ShapeRole::QueryOnly);
    assert_eq!(w.query_only_shape_count(), 1);
    let statics = EmptyStaticBackend;
    let bodies = BruteForceBodyBackend::new(&w);
    let q = UnifiedQueryWorld::new(&statics, &bodies);
    let filter = QueryFilter::ALL;
    let stable = id.index() as u64;

    let ray = RayInput::segment(Vec3::new(0.0, 5.0, 0.0), Vec3::new(0.0, -5.0, 0.0));
    let hit = q
        .ray_cast_first(ray, &filter, Mode::Strict)
        .expect("ray finds query-only box");
    assert_eq!(hit.stable_id, stable);
    assert!((hit.fraction - 0.4).abs() < 1e-6, "ray fraction {}", hit.fraction);

    let probe = Shape::sphere(Vec3::ZERO, 0.25);
    let cast = ShapeCastInput {
        shape: &probe,
        transform: Transform::new(Vec3::new(5.0, 0.0, 0.0), Quaternion::IDENTITY),
        translation: Vec3::new(-10.0, 0.0, 0.0),
        max_fraction: 1.0,
    };
    let hit = q
        .shape_cast_first(&cast, &filter, Mode::Strict)
        .expect("shape cast finds query-only box");
    assert_eq!(hit.stable_id, stable);
    // The cast stops when the sphere is LINEAR_SLOP inside the box face at x = 1: the sphere centre
    // travels 5 - 1 - (0.25 - LINEAR_SLOP) of the 10 m translation.
    let want = (5.0 - 1.0 - (0.25 - LINEAR_SLOP)) / 10.0;
    assert!(
        (hit.fraction - want).abs() < 1e-5,
        "cast fraction {} want {want}",
        hit.fraction
    );

    let overlap = OverlapQuery {
        shape: &probe,
        transform: Transform::new(Vec3::new(0.0, 1.1, 0.0), Quaternion::IDENTITY),
    };
    let hits = q.overlap_all(&overlap, &filter, Mode::Strict);
    assert_eq!(hits.len(), 1, "overlap finds query-only box");
    assert_eq!(hits[0].stable_id, stable);

    let input = ClosestPointInput {
        point: Vec3::new(0.0, 3.0, 0.0),
        max_distance: 10.0,
    };
    let hit = q
        .closest_point_first(input, &filter, Mode::Strict)
        .expect("closest point finds query-only box");
    assert_eq!(hit.stable_id, stable);
    assert!(
        (hit.fraction - 2.0).abs() < 1e-5,
        "closest distance {}",
        hit.fraction
    );
}

#[test]
fn query_only_no_mass() {
    let mut w = world();
    let mut def = body(
        BodyType::Dynamic,
        Vec3::ZERO,
        Shape::sphere(Vec3::ZERO, 0.5),
        ShapeRole::QueryOnly,
    );
    let id = add(&mut w, &def);
    assert_eq!(
        w.mass(id).to_bits(),
        0.0f32.to_bits(),
        "query-only shape carried mass"
    );
    // A query-only dynamic shape may also have zero density: it never contributes mass.
    def.shape.density = 0.0;
    let id = add(&mut w, &def);
    assert_eq!(w.mass(id).to_bits(), 0.0f32.to_bits());
    // The same solid shape does carry mass.
    def.shape.role = ShapeRole::Solid;
    def.shape.density = 1.0;
    let id = add(&mut w, &def);
    assert!(w.mass(id) > 0.0);
}

/// Shapes for the broadphase-level filter test: every proxy is a unit box at its fat box, and
/// `query_only` lists the query-only ids.
struct Boxes {
    query_only: Vec<u32>,
}

impl ShapeLookup for Boxes {
    fn ray_cast(&self, _id: u32, _origin: Vec3, _translation: Vec3, _max: f32) -> Option<ShapeHit> {
        None
    }
    fn shape_cast(&self, _id: u32, _input: &WqShapeCastInput<'_>) -> Option<ShapeHit> {
        None
    }
    fn overlap(&self, _id: u32, _shape: &QueryShape<'_>) -> bool {
        true
    }
    fn closest_point(&self, _id: u32, _point: Vec3) -> Option<(Vec3, f32)> {
        None
    }
    fn collide_mover(&self, _id: u32, _mover: &Capsule, _out: &mut Vec<MoverPlane>) {}
    fn is_query_only(&self, id: u32) -> bool {
        self.query_only.contains(&id)
    }
}

#[test]
fn query_only_filter_rule() {
    // A shape that collides with nothing (mask 0) in category 2.
    let shape = PairFilter {
        category_bits: 2,
        mask_bits: 0,
        group_index: 0,
    };
    let query = wq::QueryFilter {
        category_bits: 1,
        mask_bits: 2,
        geometry: QueryGeometry::Simple,
    };
    // Solid and sensor shapes take the two-way test: the shape's mask must see the query.
    assert!(!query.accepts_role(shape, ShapeRole::Solid));
    assert!(!query.accepts_role(shape, ShapeRole::Sensor));
    // A query-only shape ignores its own mask: only its category is tested.
    assert!(query.accepts_role(shape, ShapeRole::QueryOnly));
    let blind = wq::QueryFilter {
        mask_bits: 4,
        ..query
    };
    assert!(!blind.accepts_role(shape, ShapeRole::QueryOnly));

    let mut bp = BroadPhasePairs::new();
    let unit = Aabb {
        lower: Vec3::new(-1.0, -1.0, -1.0),
        upper: Vec3::new(1.0, 1.0, 1.0),
    };
    for id in 0..2 {
        bp.create_proxy(id, unit, ProxyKind::Static, shape, id)
            .expect("proxy");
    }
    bp.update_pairs(&mut Vec::new());
    let boxes = Boxes { query_only: vec![1] };
    let mut out = Vec::new();
    wq::overlap_aabb_lookup(&bp, &boxes, unit, query, &mut out);
    assert_eq!(out, vec![1], "only the query-only proxy passes the one-way test");
    out.clear();
    wq::overlap_aabb(&bp, unit, query, &mut out);
    assert!(
        out.is_empty(),
        "without a lookup every proxy takes the two-way test"
    );
    out.clear();
    let sphere = [Vec3::ZERO];
    let probe = QueryShape {
        points: &sphere,
        radius: 0.5,
    };
    wq::overlap_shape(&bp, &boxes, &probe, query, &mut out);
    assert_eq!(out, vec![1]);
}

#[test]
fn sensor_and_query_only_rejected() {
    let mut w = world();
    let mut def = body(
        BodyType::Static,
        Vec3::ZERO,
        Shape::cuboid(1.0, 1.0, 1.0),
        ShapeRole::QueryOnly,
    );
    def.shape.is_sensor = true;
    assert_eq!(w.create_body(&def), Err(BodyError::SensorAndQueryOnly));
    // `is_sensor` with the default role is the sensor role.
    def.shape.role = ShapeRole::Solid;
    let id = add(&mut w, &def);
    assert_eq!(w.shape_role(id), ShapeRole::Sensor);
    def.shape.is_sensor = false;
    def.shape.role = ShapeRole::Sensor;
    let id = add(&mut w, &def);
    assert_eq!(w.shape_role(id), ShapeRole::Sensor);
    assert!(w.is_sensor(id));
    assert_eq!(w.body_count(), 2, "the rejected body was not created");
}

#[test]
fn query_only_not_in_pairs() {
    let mut w = world();
    add(
        &mut w,
        &body(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            Shape::cuboid(20.0, 0.5, 20.0),
            ShapeRole::Solid,
        ),
    );
    for i in 0..8 {
        let x = -7.0 + 2.0 * i as f32;
        add(
            &mut w,
            &body(
                BodyType::Dynamic,
                Vec3::new(x, 0.45, 0.0),
                Shape::sphere(Vec3::ZERO, 0.5),
                ShapeRole::Solid,
            ),
        );
    }
    w.step(DT);
    let before = w.contact_count();
    assert!(before > 0, "the fixture should touch");
    // 1,000 query-only shapes (static, kinematic and dynamic) overlapping the whole fixture.
    for i in 0..1000 {
        let kind = match i % 3 {
            0 => BodyType::Static,
            1 => BodyType::Kinematic,
            _ => BodyType::Dynamic,
        };
        let x = -8.0 + 16.0 * (i as f32 / 1000.0);
        add(
            &mut w,
            &body(
                kind,
                Vec3::new(x, 0.0, 0.0),
                Shape::cuboid(1.0, 1.0, 1.0),
                ShapeRole::QueryOnly,
            ),
        );
    }
    assert_eq!(w.query_only_shape_count(), 1000);
    for _ in 0..5 {
        w.step(DT);
        assert_eq!(w.contact_count(), before, "query-only shapes created contacts");
    }
}
