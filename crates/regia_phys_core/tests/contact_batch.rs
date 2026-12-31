// SPDX-License-Identifier: MPL-2.0
//! Reusable contact batches match single queries and never change simulation state.
use regia_phys_core::linalg::Transform;
use regia_phys_core::query::contacts::{ContactBatch, ContactQuery, ContactScratch};
use regia_phys_core::query::unified::{EmptyBodyBackend, QueryFilter, StaticScene, UnifiedQueryWorld};
use regia_phys_core::{Mode, Shape, Vec3};

#[test]
fn sphere_depth_batch_equals_single() {
    let shape = Shape::sphere(Vec3::ZERO, 1.0);
    let mut scene = StaticScene::new();
    scene.push_shape(9, Transform::IDENTITY, &shape);
    let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
    let mut query = ContactQuery::new(&shape, Transform::IDENTITY, QueryFilter::ALL);
    query.pose.p.x = 1.5;
    let mut batch = ContactBatch::default();
    world.overlap_contacts_batch_into(&[query], Mode::Strict, &mut batch);
    let contacts = batch
        .query(0)
        .expect("valid contact fixture")
        .expect("valid contact fixture");
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].stable_id, 9);
    assert_eq!(contacts[0].points()[0].depth().to_bits(), 0.5_f32.to_bits());
    let mut single = Vec::new();
    world
        .overlap_contacts_into(&query, Mode::Strict, &mut single, &mut ContactScratch::default())
        .expect("valid contact fixture");
    assert_eq!(contacts, single);
}

fn pose(x: f32, y: f32, z: f32) -> Transform {
    Transform {
        p: Vec3::new(x, y, z),
        ..Transform::IDENTITY
    }
}

fn convex_shapes() -> Vec<Shape> {
    use regia_phys_core::narrow::hull::Hull;
    let points = [
        Vec3::new(-0.5, -0.5, -0.5),
        Vec3::new(0.5, -0.5, -0.5),
        Vec3::new(0.5, 0.5, -0.5),
        Vec3::new(-0.5, 0.5, -0.5),
        Vec3::new(-0.5, -0.5, 0.5),
        Vec3::new(0.5, -0.5, 0.5),
        Vec3::new(0.5, 0.5, 0.5),
        Vec3::new(-0.5, 0.5, 0.5),
    ];
    let triangles = [
        [0, 2, 1],
        [0, 3, 2],
        [4, 5, 6],
        [4, 6, 7],
        [0, 1, 5],
        [0, 5, 4],
        [3, 7, 6],
        [3, 6, 2],
        [0, 4, 7],
        [0, 7, 3],
        [1, 2, 6],
        [1, 6, 5],
    ];
    vec![
        Shape::sphere(Vec3::ZERO, 0.5),
        Shape::capsule(Vec3::new(0.0, -0.5, 0.0), Vec3::new(0.0, 0.5, 0.0), 0.5),
        Shape::cuboid(0.5, 0.5, 0.5),
        Shape::Hull(Hull::from_triangles(&points, &triangles).expect("valid hull")),
        Shape::capsule(Vec3::ZERO, Vec3::ZERO, 0.5),
    ]
}

#[test]
fn convex_pair_matrix_has_analytic_quarter_meter_depth() {
    let shapes = convex_shapes();
    for (qi, q) in shapes.iter().enumerate() {
        for (ti, t) in shapes.iter().enumerate() {
            let mut scene = StaticScene::new();
            scene.push_shape(17, Transform::IDENTITY, t);
            let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
            let query = ContactQuery::new(q, pose(0.75, 0.0, 0.0), QueryFilter::ALL);
            let mut batch = ContactBatch::default();
            world.overlap_contacts_batch_into(&[query], Mode::Strict, &mut batch);
            let answer = batch
                .query(0)
                .expect("valid contact fixture")
                .expect("valid contact fixture");
            assert!(!answer.is_empty(), "pair {qi}/{ti}");
            let deepest = answer
                .iter()
                .flat_map(|m| m.points())
                .map(|p| p.depth())
                .fold(0.0, regia_phys_core::float::det_max);
            assert!((deepest - 0.25).abs() < 1e-5, "pair {qi}/{ti}: {deepest}");
            for m in answer {
                for p in m.points() {
                    let delta = p.on_other - p.on_query - m.normal.scale(p.separation);
                    assert!(delta.length_squared() < 1e-10, "witnesses {qi}/{ti}: {p:?}");
                }
            }
        }
    }
}

fn surfaces() -> Vec<Shape> {
    use regia_phys_core::geom::height::{Diagonal, GridFrame, HeightGrid, HeightInterp};
    use regia_phys_core::geom::mesh::{Mesh, MeshData};
    use regia_phys_core::geom::tri_source::HeightField;
    use std::sync::Arc;
    let mesh = Mesh::from_data(Arc::new(
        MeshData::create_grid(1, 1, 8.0, 0, true).expect("valid contact fixture"),
    ));
    let grid = HeightGrid::new(
        GridFrame {
            origin: [-4.0, -4.0],
            spacing: 8.0,
            ..GridFrame::default()
        },
        HeightInterp::two_triangle(Diagonal::Rising),
        2,
        2,
        vec![0.0; 4],
    )
    .expect("valid contact fixture");
    vec![
        Shape::Mesh(mesh),
        Shape::HeightField(HeightField::from_grid(grid).expect("valid contact fixture")),
    ]
}

#[test]
fn convex_mesh_and_heightfield_depths_are_geometric() {
    for target in surfaces() {
        let mut scene = StaticScene::new();
        scene.push_shape(3, Transform::IDENTITY, &target);
        let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
        for (i, q) in convex_shapes().iter().enumerate() {
            let y = if i == 1 { 0.75 } else { 0.25 };
            let query = ContactQuery::new(q, pose(0.8, y, 0.1), QueryFilter::ALL);
            let mut batch = ContactBatch::default();
            world.overlap_contacts_batch_into(&[query], Mode::Strict, &mut batch);
            let answer = batch
                .query(0)
                .expect("valid contact fixture")
                .expect("valid contact fixture");
            let deepest = answer
                .iter()
                .flat_map(|m| m.points())
                .map(|p| p.depth())
                .fold(0.0, regia_phys_core::float::det_max);
            assert!((deepest - 0.25).abs() < 1e-5, "shape {i}: {deepest}, {answer:?}");
            assert!(
                answer
                    .iter()
                    .all(|m| m.points().iter().all(|p| p.triangle_index.is_some()))
            );
            for m in answer {
                for point in m.points() {
                    assert!(point.on_other.y.abs() < 1e-5, "surface witness {i}: {point:?}");
                }
            }
        }
    }
}

#[test]
fn rotated_translated_pairs_keep_analytic_depths_and_world_witnesses() {
    use regia_phys_core::linalg::Quaternion;
    use regia_phys_core::narrow::vec_math::{inv_transform_point, mul_transforms};
    let rotation_component = core::f32::consts::FRAC_1_SQRT_2;
    let frame = Transform {
        p: Vec3::new(3.0, -2.0, 1.0),
        q: Quaternion {
            v: Vec3::new(0.0, 0.0, rotation_component),
            s: rotation_component,
        },
    };
    let shapes = convex_shapes();
    let mut targets = shapes.clone();
    targets.extend(surfaces());
    for (ti, target) in targets.iter().enumerate() {
        let mut scene = StaticScene::new();
        scene.push_shape(31, frame, target);
        let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
        for (qi, shape) in shapes.iter().enumerate() {
            let local = if ti < shapes.len() {
                pose(0.75, 0.0, 0.0)
            } else {
                pose(0.8, if qi == 1 { 0.75 } else { 0.25 }, 0.1)
            };
            let query = ContactQuery::new(shape, mul_transforms(frame, local), QueryFilter::ALL);
            let mut result = ContactBatch::default();
            world.overlap_contacts_batch_into(&[query], Mode::Strict, &mut result);
            let contacts = result.query(0).expect("query index").expect("valid pair");
            assert!(!contacts.is_empty(), "rotated pair {qi}/{ti}");
            let deepest = contacts
                .iter()
                .flat_map(|m| m.points())
                .map(|p| p.depth())
                .fold(0.0, regia_phys_core::float::det_max);
            assert!((deepest - 0.25).abs() < 1e-5, "rotated pair {qi}/{ti}: {deepest}");
            for m in contacts {
                assert!((m.normal.length_squared() - 1.0).abs() < 1e-5);
                for point in m.points() {
                    let error = point.on_other - point.on_query - m.normal.scale(point.separation);
                    assert!(error.length_squared() < 1e-10, "rotated witnesses {qi}/{ti}");
                    if ti >= shapes.len() {
                        let local_other = inv_transform_point(frame, point.on_other);
                        assert!(local_other.y.abs() < 1e-5, "rotated surface witness {qi}/{ti}");
                    }
                }
            }
        }
    }
}

#[test]
fn speculative_hull_mesh_face_and_edge_witnesses_stay_on_surfaces() {
    use regia_phys_core::geom::mesh::{Mesh, MeshData, MeshDef};
    use std::sync::Arc;
    let vertices = [
        Vec3::new(-2.0, 0.0, -2.0),
        Vec3::new(-2.0, 0.0, 2.0),
        Vec3::new(2.0, 0.0, -2.0),
    ];
    let mesh = Shape::Mesh(Mesh::from_data(Arc::new(
        MeshData::build(&MeshDef::new(&vertices, &[0, 1, 2])).expect("upward triangle"),
    )));
    let shape = Shape::cuboid(0.5, 0.5, 0.5);
    let mut scene = StaticScene::new();
    scene.push_shape(1, Transform::IDENTITY, &mesh);
    let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
    for position in [Vec3::new(-0.5, 0.505, -0.5), Vec3::new(0.505, 0.5, 0.505)] {
        let mut input = ContactQuery::new(&shape, pose(position.x, position.y, position.z), QueryFilter::ALL);
        input.margin = 0.02;
        let mut contacts = Vec::new();
        world
            .overlap_contacts_into(
                &input,
                Mode::Strict,
                &mut contacts,
                &mut ContactScratch::default(),
            )
            .expect("speculative mesh contact");
        assert!(!contacts.is_empty(), "position {position:?}");
        for manifold in contacts {
            for point in manifold.points() {
                assert!(point.separation > 0.0, "{point:?}");
                assert!(point.on_other.y.abs() < 1e-5, "{point:?}");
                assert!(point.on_other.x + point.on_other.z <= 1e-5, "{point:?}");
                assert!(
                    point.on_other.x >= -2.00001 && point.on_other.z >= -2.00001,
                    "{point:?}"
                );
                let local = point.on_query - position;
                let components = [local.x.abs(), local.y.abs(), local.z.abs()];
                assert!(components.iter().all(|&v| v <= 0.50001), "{point:?}");
                assert!(components.iter().any(|&v| (v - 0.5).abs() < 1e-5), "{point:?}");
            }
        }
    }
}

fn bits(contacts: &[regia_phys_core::query::contacts::ContactManifold]) -> Vec<u64> {
    let mut out = Vec::new();
    for m in contacts {
        out.extend([
            m.source as u64,
            m.stable_id,
            u64::from(m.query_part),
            u64::from(m.other_part),
            m.points().len() as u64,
        ]);
        out.extend([
            u64::from(m.normal.x.to_bits()),
            u64::from(m.normal.y.to_bits()),
            u64::from(m.normal.z.to_bits()),
        ]);
        for p in m.points() {
            for v in [p.point, p.on_query, p.on_other] {
                out.extend([v.x.to_bits() as u64, v.y.to_bits() as u64, v.z.to_bits() as u64]);
            }
            out.extend([
                u64::from(p.separation.to_bits()),
                u64::from(p.feature_id),
                p.triangle_index.map(u64::from).unwrap_or(u64::MAX),
            ]);
        }
    }
    out
}

#[test]
fn mixed_surface_and_compound_answers_match_at_all_worker_counts() {
    use regia_phys_core::geom::compound::{Compound, CompoundChild};
    let targets = surfaces();
    let convex = convex_shapes();
    let compound = Shape::Compound(
        Compound::new(vec![
            CompoundChild::new(convex[0].clone(), Transform::IDENTITY),
            CompoundChild::new(convex[2].clone(), pose(0.7, 0.0, 0.0)),
        ])
        .expect("valid compound"),
    );
    let mut scene = StaticScene::new();
    scene.push_shape(21, Transform::IDENTITY, &targets[0]);
    scene.push_shape(4, Transform::IDENTITY, &targets[1]);
    scene.push_shape(15, Transform::IDENTITY, &compound);
    let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
    let inputs: Vec<_> = (0usize..137)
        .map(|i| {
            ContactQuery::new(
                if i % 6 == 5 {
                    &compound
                } else {
                    &convex[i % convex.len()]
                },
                pose(0.75, 0.25, 0.1),
                QueryFilter::ALL,
            )
        })
        .collect();
    let mut baseline = ContactBatch::default();
    world.overlap_contacts_batch_into(&inputs, Mode::Strict, &mut baseline);
    let mut batch = ContactBatch::default();
    for n in [1, 2, 4, 8, 1] {
        world.overlap_contacts_batch_with_executor(&inputs, Mode::Fast, &Threads(n), &mut batch);
        assert_eq!(baseline.ranges(), batch.ranges());
        assert_eq!(bits(baseline.contacts()), bits(batch.contacts()));
        for (i, q) in inputs.iter().enumerate() {
            let mut single = Vec::new();
            world
                .overlap_contacts_into(q, Mode::Strict, &mut single, &mut ContactScratch::default())
                .expect("valid contacts");
            assert_eq!(
                bits(&single),
                bits(batch.query(i).expect("query index").expect("valid contacts"))
            );
        }
    }
}

struct Threads(usize);
impl regia_phys_core::TaskExecutor for Threads {
    fn max_concurrency(&self) -> usize {
        self.0
    }
    fn run_workers(&self, count: usize, f: &(dyn Fn(usize) + Sync)) {
        std::thread::scope(|s| {
            for i in 1..count {
                s.spawn(move || f(i));
            }
            f(0);
        });
    }
}

#[test]
fn mixed_filters_workers_and_single_answers_match_bits() {
    use regia_phys_core::BodyType;
    use regia_phys_core::query::unified::{BodyEntry, SliceBodyBackend};
    let shape = Shape::sphere(Vec3::ZERO, 1.0);
    let mut scene = StaticScene::new();
    scene.push_shape_with_layer(9, 1, Transform::IDENTITY, &shape);
    let entries = [BodyEntry {
        stable_id: 9,
        body_type: BodyType::Dynamic,
        layer_mask: 2,
        transform: pose(0.1, 0.0, 0.0),
        shape: &shape,
    }];
    let bodies = SliceBodyBackend(&entries);
    let world = UnifiedQueryWorld::new(&scene, &bodies);
    let queries: Vec<_> = (0usize..137)
        .map(|i| {
            ContactQuery::new(
                &shape,
                pose(i as f32 * 0.01, 0.0, 0.0),
                QueryFilter {
                    layer_mask: if i.is_multiple_of(3) { 1 } else { 2 },
                    exclude_body: if i.is_multiple_of(5) { Some(9) } else { None },
                    ..QueryFilter::ALL
                },
            )
        })
        .collect();
    let mut reference = ContactBatch::default();
    world.overlap_contacts_batch_into(&queries, Mode::Strict, &mut reference);
    for n in [1, 2, 4, 8] {
        let mut batch = ContactBatch::default();
        world.overlap_contacts_batch_with_executor(&queries, Mode::Fast, &Threads(n), &mut batch);
        assert_eq!(reference.ranges(), batch.ranges());
        assert_eq!(bits(reference.contacts()), bits(batch.contacts()));
        for (i, q) in queries.iter().enumerate() {
            let mut single = Vec::new();
            world
                .overlap_contacts_into(q, Mode::Strict, &mut single, &mut ContactScratch::default())
                .expect("valid contact fixture");
            assert_eq!(
                batch
                    .query(i)
                    .expect("valid contact fixture")
                    .expect("valid contact fixture"),
                single
            );
            for (a, b) in batch
                .query(i)
                .expect("valid contact fixture")
                .expect("valid contact fixture")
                .iter()
                .zip(&single)
            {
                assert_eq!(a.normal.x.to_bits(), b.normal.x.to_bits());
                for (a, b) in a.points().iter().zip(b.points()) {
                    assert_eq!(a.separation.to_bits(), b.separation.to_bits());
                    assert_eq!(a.point.x.to_bits(), b.point.x.to_bits());
                }
            }
        }
    }
}

/// A zero-extent box clamps to a thin positive hull, so it stays a valid convex query shape rather
/// than being rejected. Its single and batch answers must be bit-identical for every convex pair
/// the singles support (the degenerate-input requirement), including coincident poses.
#[test]
fn zero_extent_box_batch_matches_single_bits() {
    let thin = Shape::cuboid(0.0, 0.0, 0.0);
    let mut shapes = convex_shapes();
    shapes.push(thin.clone());
    let mut scene = StaticScene::new();
    for (i, target) in shapes.iter().enumerate() {
        scene.push_shape(500 + i as u64, Transform::IDENTITY, target);
    }
    let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
    // Coincident and offset poses, plus the zero-length capsule's own degenerate axis.
    let poses = [Transform::IDENTITY, pose(0.75, 0.0, 0.0), pose(0.75, 0.75, 0.0)];
    for (qi, query_shape) in shapes.iter().enumerate() {
        for (pi, at) in poses.iter().enumerate() {
            let query = ContactQuery::new(query_shape, *at, QueryFilter::ALL);
            query.validate().expect("valid convex query shape");
            let mut single = Vec::new();
            world
                .overlap_contacts_into(&query, Mode::Strict, &mut single, &mut ContactScratch::default())
                .expect("valid contact query");
            let mut batch = ContactBatch::default();
            world.overlap_contacts_batch_into(&[query], Mode::Strict, &mut batch);
            let answer = batch.query(0).expect("query index").expect("valid contacts");
            assert_eq!(
                bits(&single),
                bits(answer),
                "zero-extent-box pair qi={qi} pose={pi}"
            );
        }
    }
}

#[test]
fn invalid_query_is_isolated_and_empty_batch_clears_answers() {
    use regia_phys_core::query::contacts::ContactQueryError;
    let shape = Shape::sphere(Vec3::ZERO, 1.0);
    let mut scene = StaticScene::new();
    scene.push_shape(1, Transform::IDENTITY, &shape);
    let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
    let good = ContactQuery::new(&shape, pose(1.5, 0.0, 0.0), QueryFilter::ALL);
    let mut bad = good;
    bad.pose.p.x = f32::NAN;
    let mut batch = ContactBatch::default();
    world.overlap_contacts_batch_into(&[good, bad, good], Mode::Strict, &mut batch);
    assert_eq!(
        batch.query(1).expect("valid contact fixture"),
        Err(ContactQueryError::InvalidInput)
    );
    assert_eq!(batch.query(0), batch.query(2));
    let mut bad_rotation = good;
    bad_rotation.pose.q.s = 0.0;
    world.overlap_contacts_batch_into(&[bad_rotation], Mode::Strict, &mut batch);
    assert_eq!(
        batch.query(0).expect("query index"),
        Err(ContactQueryError::InvalidInput)
    );
    world.overlap_contacts_batch_into(&[], Mode::Strict, &mut batch);
    assert!(batch.contacts().is_empty());
    assert!(batch.ranges().is_empty());
}

#[test]
fn queries_preserve_world_hash_and_future_steps() {
    use regia_phys_core::query::unified::{BruteForceBodyBackend, EmptyStaticBackend};
    use regia_phys_core::{BodyDef, BodyType, ShapeDef, StateHash, World, WorldDef};
    let mut world = World::new(WorldDef::default());
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 1.0)),
        ))
        .expect("valid contact fixture");
    let mut control = world.clone();
    let shape = Shape::sphere(Vec3::ZERO, 0.75);
    let inputs = [ContactQuery::new(&shape, pose(0.5, 0.0, 0.0), QueryFilter::ALL); 33];
    let mut batch = ContactBatch::default();
    for _ in 0..20 {
        let hash = world.state_hash();
        UnifiedQueryWorld::new(&EmptyStaticBackend, &BruteForceBodyBackend::new(&world))
            .overlap_contacts_batch_with_executor(&inputs, Mode::Strict, &Threads(8), &mut batch);
        assert_eq!(world.state_hash(), hash);
        world.step(1.0 / 60.0);
        control.step(1.0 / 60.0);
        assert_eq!(world.state_hash(), control.state_hash());
    }
}

#[test]
fn rounded_shape_edge_depths_match_euclidean_distance() {
    let target = Shape::cuboid(0.5, 0.5, 0.5);
    let probes = [
        Shape::sphere(Vec3::ZERO, 0.5),
        Shape::capsule(Vec3::new(0.0, 0.0, -0.25), Vec3::new(0.0, 0.0, 0.25), 0.5),
    ];
    let mut scene = StaticScene::new();
    scene.push_shape(1, Transform::IDENTITY, &target);
    let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
    for shape in &probes {
        let query = ContactQuery::new(shape, pose(0.7, 0.7, 0.0), QueryFilter::ALL);
        let mut out = Vec::new();
        world
            .overlap_contacts_into(&query, Mode::Strict, &mut out, &mut ContactScratch::default())
            .expect("edge contact");
        let expected = 0.5 - regia_phys_core::linalg::sqrt(0.2 * 0.2 + 0.2 * 0.2);
        assert!(!out.is_empty());
        for m in out {
            for p in m.points() {
                assert!((p.depth() - expected).abs() < 1e-5, "{p:?} vs {expected}");
            }
        }
    }
}

#[test]
fn non_box_hull_face_depth_is_analytic() {
    use regia_phys_core::narrow::hull::Hull;
    let vertices = [
        Vec3::new(0.5, -1.0, -1.0),
        Vec3::new(0.5, 1.0, -1.0),
        Vec3::new(0.5, 0.0, 1.0),
        Vec3::new(-1.0, 0.0, 0.0),
    ];
    let target = Shape::Hull(
        Hull::from_triangles(&vertices, &[[0, 1, 2], [0, 3, 1], [1, 3, 2], [2, 3, 0]]).expect("tetrahedron"),
    );
    let sphere = Shape::sphere(Vec3::ZERO, 0.5);
    let query = ContactQuery::new(&sphere, pose(0.75, 0.0, 0.0), QueryFilter::ALL);
    let mut scene = StaticScene::new();
    scene.push_shape(11, Transform::IDENTITY, &target);
    let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
    let mut out = Vec::new();
    world
        .overlap_contacts_into(&query, Mode::Strict, &mut out, &mut ContactScratch::default())
        .expect("hull face contact");
    assert_eq!(out.len(), 1);
    assert!((out[0].points()[0].depth() - 0.25).abs() < 1e-5);
}

#[test]
fn margin_keeps_geometric_gap_and_invalid_margin_clears_output() {
    use regia_phys_core::query::contacts::ContactQueryError;
    let shape = Shape::sphere(Vec3::ZERO, 1.0);
    let mut scene = StaticScene::new();
    scene.push_shape(1, Transform::IDENTITY, &shape);
    let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
    let mut query = ContactQuery::new(&shape, pose(2.005, 0.0, 0.0), QueryFilter::ALL);
    let mut out = Vec::new();
    let mut scratch = ContactScratch::default();
    world
        .overlap_contacts_into(&query, Mode::Strict, &mut out, &mut scratch)
        .expect("valid query");
    assert!(out.is_empty());
    query.margin = 0.01;
    world
        .overlap_contacts_into(&query, Mode::Strict, &mut out, &mut scratch)
        .expect("valid query");
    assert_eq!(out.len(), 1);
    let point = &out[0].points()[0];
    assert!((point.separation - 0.005).abs() < 1e-6);
    assert_eq!(point.depth(), 0.0);
    query.margin = f32::NAN;
    assert_eq!(
        world.overlap_contacts_into(&query, Mode::Strict, &mut out, &mut scratch),
        Err(ContactQueryError::InvalidInput)
    );
    assert!(out.is_empty());
}

#[test]
fn unsupported_backend_discards_only_its_query_answer() {
    use regia_phys_core::query::contacts::ContactQueryError;
    use regia_phys_core::query::unified::{
        BodyQueryBackend, ClosestPointInput, OverlapQuery, QueryHit, RayInput, ShapeCastInput,
    };
    struct Legacy;
    impl BodyQueryBackend for Legacy {
        fn ray_cast(&self, _: RayInput, _: &QueryFilter, _: Mode, _: &mut Vec<QueryHit>) {}
        fn shape_cast(&self, _: &ShapeCastInput<'_>, _: &QueryFilter, _: Mode, _: &mut Vec<QueryHit>) {}
        fn overlap(&self, _: &OverlapQuery<'_>, _: &QueryFilter, _: Mode, _: &mut Vec<QueryHit>) {}
        fn closest_point(&self, _: ClosestPointInput, _: &QueryFilter, _: Mode, _: &mut Vec<QueryHit>) {}
    }
    let shape = Shape::sphere(Vec3::ZERO, 1.0);
    let mut scene = StaticScene::new();
    scene.push_shape(1, Transform::IDENTITY, &shape);
    let world = UnifiedQueryWorld::new(&scene, &Legacy);
    let inputs = [
        ContactQuery::new(&shape, pose(1.5, 0.0, 0.0), QueryFilter::ALL),
        ContactQuery::new(&shape, pose(1.5, 0.0, 0.0), QueryFilter::STATICS_ONLY),
    ];
    let mut batch = ContactBatch::default();
    world.overlap_contacts_batch_into(&inputs, Mode::Strict, &mut batch);
    assert_eq!(
        batch.query(0).expect("query index"),
        Err(ContactQueryError::Unsupported)
    );
    assert_eq!(
        batch
            .query(1)
            .expect("query index")
            .expect("static backend")
            .len(),
        1
    );
    assert_eq!(batch.contacts().len(), 1);
}

#[test]
fn contained_sphere_hull_witnesses_lie_on_both_surfaces() {
    let sphere = Shape::sphere(Vec3::ZERO, 0.5);
    let hull = Shape::cuboid(1.0, 1.0, 1.0);
    for center in [Vec3::ZERO, Vec3::new(3.0, 2.0, -4.0)] {
        for sphere_is_query in [true, false] {
            let (query_shape, target) = if sphere_is_query {
                (&sphere, &hull)
            } else {
                (&hull, &sphere)
            };
            let transform = Transform {
                p: center,
                ..Transform::IDENTITY
            };
            let mut scene = StaticScene::new();
            scene.push_shape(1, transform, target);
            let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
            let query = ContactQuery::new(query_shape, transform, QueryFilter::ALL);
            let mut out = Vec::new();
            world
                .overlap_contacts_into(&query, Mode::Strict, &mut out, &mut ContactScratch::default())
                .expect("contained pair");
            assert_eq!(out.len(), 1);
            let m = &out[0];
            let p = &m.points()[0];
            assert!((p.depth() - 1.5).abs() < 1e-6);
            let (query_radius, target_radius) = if sphere_is_query { (0.5, 1.0) } else { (1.0, 0.5) };
            let expected_query = center + m.normal.scale(query_radius);
            let expected_other = center - m.normal.scale(target_radius);
            assert!(
                (p.on_query - expected_query).length_squared() < 1e-10,
                "query witness {p:?} expected {expected_query:?}"
            );
            assert!(
                (p.on_other - expected_other).length_squared() < 1e-10,
                "target witness {p:?} expected {expected_other:?}"
            );
            assert!((p.point - (expected_query + expected_other).scale(0.5)).length_squared() < 1e-10);
        }
    }
}

#[test]
fn coincident_capsule_axes_still_report_geometric_contacts() {
    let query_shape = Shape::capsule(Vec3::new(0.0, -0.5, 0.0), Vec3::new(0.0, 0.5, 0.0), 0.4);
    for target in [
        Shape::capsule(Vec3::new(0.0, -0.75, 0.0), Vec3::new(0.0, 0.75, 0.0), 0.25),
        Shape::capsule(Vec3::new(-0.75, 0.0, 0.0), Vec3::new(0.75, 0.0, 0.0), 0.25),
        Shape::capsule(Vec3::ZERO, Vec3::ZERO, 0.25),
    ] {
        let mut scene = StaticScene::new();
        scene.push_shape(1, Transform::IDENTITY, &target);
        let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
        let query = ContactQuery::new(&query_shape, Transform::IDENTITY, QueryFilter::ALL);
        let mut out = Vec::new();
        world
            .overlap_contacts_into(&query, Mode::Strict, &mut out, &mut ContactScratch::default())
            .expect("capsule overlap");
        assert!(!out.is_empty(), "coincident axes overlap: {target:?}");
        for m in out {
            for p in m.points() {
                assert!((p.depth() - (0.4 + 0.25)).abs() < 1e-6);
                assert!(m.normal.y.abs() < 1e-6);
                assert!((m.normal.length_squared() - 1.0).abs() < 1e-6);
            }
        }
    }
}

#[test]
fn sphere_on_capsule_axis_has_a_perpendicular_separating_normal() {
    let capsule = Shape::capsule(Vec3::new(0.0, -0.5, 0.0), Vec3::new(0.0, 0.5, 0.0), 0.4);
    let sphere = Shape::sphere(Vec3::ZERO, 0.25);
    for sphere_is_query in [true, false] {
        let (shape, target) = if sphere_is_query {
            (&sphere, &capsule)
        } else {
            (&capsule, &sphere)
        };
        let mut scene = StaticScene::new();
        scene.push_shape(1, Transform::IDENTITY, target);
        let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
        let query = ContactQuery::new(shape, Transform::IDENTITY, QueryFilter::ALL);
        let mut out = Vec::new();
        world
            .overlap_contacts_into(&query, Mode::Strict, &mut out, &mut ContactScratch::default())
            .expect("axis overlap");
        assert_eq!(out.len(), 1);
        let m = &out[0];
        assert!(m.normal.y.abs() < 1e-6, "axis normal: {:?}", m.normal);
        let p = &m.points()[0];
        assert!((p.depth() - (0.4 + 0.25)).abs() < 1e-6);
        let (a, b) = if sphere_is_query { (0.25, 0.4) } else { (0.4, 0.25) };
        assert!((p.on_query - m.normal.scale(a)).length_squared() < 1e-10);
        assert!((p.on_other + m.normal.scale(b)).length_squared() < 1e-10);
    }
}
