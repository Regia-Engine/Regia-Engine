// SPDX-License-Identifier: MPL-2.0
//! Contact batches retain output, geometry and broad-phase buffers without changing simulation.
#![cfg(all(feature = "phys_v2", not(feature = "rapier")))]
use regia_app::{App, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_phys_core::SerialExecutor;
use regia_physics::{
    Collider, ColliderShape, ContactBatch, ContactBatchQuery, ContactQueryOptions, PhysicsPlugin,
    PhysicsWorld, QueryFilter, RigidBody, ShapeAxis, WorldQueries,
};
use regia_scene::Transform;
use regia_test_utils::alloc_counter::{self, CountingAlloc};
use std::time::Duration;

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc::new();

fn fixture() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.add_plugins(PhysicsPlugin);
    for x in 0..8 {
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(x as f32, 0.0, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.5 },
                sensor: x == 0,
                ..Collider::default()
            },
        ));
    }
    app.update();
    app.update();
    app
}

fn move_facade_queries(inputs: &mut [ContactBatchQuery<'_>], frame: usize) {
    let shift = (frame % 3) as f32 * 0.25;
    for (i, input) in inputs.iter_mut().enumerate() {
        input.pose.translation.x = (i % 8) as f32 + 0.25 + shift;
    }
}

fn move_core_queries(inputs: &mut [regia_phys_core::query::contacts::ContactQuery<'_>], frame: usize) {
    let phase = (frame % 3) as f32;
    for (i, input) in inputs.iter_mut().enumerate() {
        input.pose.p.x = if i.is_multiple_of(2) {
            0.8 + 0.05 * phase
        } else {
            0.1 * phase
        };
    }
}

#[test]
fn facade_per_query_filters_equal_single_and_reuse_allocates_nothing() {
    let app = fixture();
    let q = WorldQueries {
        world: app.world().resource::<PhysicsWorld>(),
        layers: None,
    };
    let hashes = (q.world.backend_state_hash(), q.world.state_digest());
    let shapes = [
        ColliderShape::Sphere { radius: 0.75 },
        ColliderShape::Box {
            half_extents: Vec3::splat(0.5),
        },
        ColliderShape::Capsule {
            half_height: 0.5,
            radius: 0.4,
            axis: ShapeAxis::Y,
        },
        ColliderShape::ConvexHull {
            points: vec![
                Vec3::new(-0.4, -0.4, -0.4),
                Vec3::new(0.4, -0.4, -0.4),
                Vec3::new(-0.4, 0.4, -0.4),
                Vec3::new(0.4, 0.4, -0.4),
                Vec3::new(-0.4, -0.4, 0.4),
                Vec3::new(0.4, -0.4, 0.4),
                Vec3::new(-0.4, 0.4, 0.4),
                Vec3::new(0.4, 0.4, 0.4),
            ],
        },
    ];
    let mut batch = ContactBatch::default();
    let options = ContactQueryOptions::default();
    for _ in 0..4 {
        let inputs: Vec<_> = (0..65)
            .map(|i| ContactBatchQuery {
                shape: &shapes[i % shapes.len()],
                pose: Transform::from_translation(Vec3::new((i % 8) as f32 + 0.25, 0.0, 0.0)),
                filter: if i.is_multiple_of(2) {
                    QueryFilter::new().exclude_sensors()
                } else {
                    QueryFilter::new()
                },
            })
            .collect();
        q.overlap_contacts_batch_into(&inputs, options, &SerialExecutor, &mut batch);
    }
    let mut inputs: Vec<_> = (0..65)
        .map(|i| ContactBatchQuery {
            shape: &shapes[i % shapes.len()],
            pose: Transform::from_translation(Vec3::new((i % 8) as f32 + 0.25, 0.0, 0.0)),
            filter: if i.is_multiple_of(2) {
                QueryFilter::new().exclude_sensors()
            } else {
                QueryFilter::new()
            },
        })
        .collect();
    for (i, input) in inputs.iter().enumerate() {
        let filter = if i.is_multiple_of(2) {
            QueryFilter::new().exclude_sensors()
        } else {
            QueryFilter::new()
        };
        let single = q
            .overlap_contacts(input.shape, input.pose, options, filter)
            .expect("valid contact fixture");
        assert_eq!(
            batch
                .query(i)
                .expect("valid contact fixture")
                .expect("valid contact fixture"),
            single
        );
    }
    for frame in 0..6 {
        move_facade_queries(&mut inputs, frame);
        q.overlap_contacts_batch_into(&inputs, options, &SerialExecutor, &mut batch);
    }
    let ((), stats) = alloc_counter::measure(|| {
        for frame in 0..10 {
            move_facade_queries(&mut inputs, frame);
            q.overlap_contacts_batch_into(&inputs, options, &SerialExecutor, &mut batch);
        }
    });
    assert_eq!(stats.allocs, 0, "steady facade batch allocations: {stats:?}");
    assert_eq!((q.world.backend_state_hash(), q.world.state_digest()), hashes);
    q.overlap_contacts_batch_into(&[], options, &SerialExecutor, &mut batch);
    assert!(batch.contacts().is_empty());
    assert!(batch.ranges().is_empty());
}

#[test]
fn core_convex_and_surface_batches_allocate_nothing_after_warmup() {
    use regia_phys_core::geom::mesh::{Mesh, MeshData};
    use regia_phys_core::linalg::Transform as T;
    use regia_phys_core::query::contacts::{ContactBatch as Batch, ContactQuery};
    use regia_phys_core::query::unified::{
        EmptyBodyBackend, QueryFilter as Filter, StaticScene, UnifiedQueryWorld,
    };
    use regia_phys_core::{Mode, Shape, Vec3 as V};
    use std::sync::Arc;
    let mesh = Shape::Mesh(Mesh::from_data(Arc::new(
        MeshData::create_grid(2, 2, 4.0, 0, true).expect("valid contact fixture"),
    )));
    use regia_phys_core::geom::height::{Diagonal, GridFrame, HeightGrid, HeightInterp};
    use regia_phys_core::geom::tri_source::HeightField;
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
    .expect("valid height grid");
    let heightfield = Shape::HeightField(HeightField::from_grid(grid).expect("valid height field"));
    let sphere = Shape::sphere(V::ZERO, 0.5);
    let boxed = Shape::cuboid(0.5, 0.5, 0.5);
    let mut scene = StaticScene::new();
    scene.push_shape(2, T::IDENTITY, &mesh);
    scene.push_shape(1, T::IDENTITY, &boxed);
    scene.push_shape(3, T::IDENTITY, &heightfield);
    let target_capsule = Shape::capsule(V::new(0.0, -0.5, 0.0), V::new(0.0, 0.5, 0.0), 0.4);
    let query_capsule = Shape::capsule(V::new(0.0, -0.5, 0.0), V::new(0.0, 0.5, 0.0), 0.25);
    scene.push_shape(4, T::IDENTITY, &target_capsule);
    let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
    let mut queries: Vec<_> = (0usize..65)
        .map(|i| {
            if i.is_multiple_of(2) {
                ContactQuery::new(
                    &sphere,
                    T {
                        p: V::new(0.8, 0.25, 0.1),
                        ..T::IDENTITY
                    },
                    Filter::ALL,
                )
            } else {
                ContactQuery::new(&query_capsule, T::IDENTITY, Filter::ALL)
            }
        })
        .collect();
    let mut batch = Batch::default();
    for frame in 0..6 {
        move_core_queries(&mut queries, frame);
        world.overlap_contacts_batch_into(&queries, Mode::Strict, &mut batch);
    }
    let ((), stats) = alloc_counter::measure(|| {
        for frame in 0..10 {
            move_core_queries(&mut queries, frame);
            world.overlap_contacts_batch_into(&queries, Mode::Strict, &mut batch);
        }
    });
    assert_eq!(stats.allocs, 0, "steady core mesh batch allocations: {stats:?}");
}

#[test]
fn capped_mesh_clusters_reuse_reduction_storage() {
    use regia_phys_core::geom::mesh::{Mesh, MeshData, MeshDef};
    use regia_phys_core::linalg::Transform as T;
    use regia_phys_core::narrow::vec_math::normalize;
    use regia_phys_core::query::contacts::{ContactBatch as Batch, ContactQuery};
    use regia_phys_core::query::unified::{
        EmptyBodyBackend, QueryFilter as Filter, StaticScene, UnifiedQueryWorld,
    };
    use regia_phys_core::{Mode, Shape, Vec3 as V};
    use std::sync::Arc;
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for zero_axis in 0..3 {
        for a in [-1.0, 1.0] {
            for b in [-1.0, 1.0] {
                let direction = normalize(match zero_axis {
                    0 => V::new(0.0, a, b),
                    1 => V::new(a, 0.0, b),
                    _ => V::new(a, b, 0.0),
                });
                let normal = -direction;
                let tangent = normalize(normal.cross(if zero_axis == 0 { V::X } else { V::Y }));
                let bitangent = normal.cross(tangent);
                let start = vertices.len() as u32;
                vertices.extend([
                    direction + tangent.scale(4.0),
                    direction - tangent.scale(2.0) + bitangent.scale(4.0),
                    direction - tangent.scale(2.0) - bitangent.scale(4.0),
                ]);
                indices.extend([start, start + 1, start + 2]);
            }
        }
    }
    let mesh = Shape::Mesh(Mesh::from_data(Arc::new(
        MeshData::build(&MeshDef::new(&vertices, &indices)).expect("twelve inward-facing planes"),
    )));
    let sphere = Shape::sphere(V::ZERO, 1.25);
    let mut scene = StaticScene::new();
    scene.push_shape(1, T::IDENTITY, &mesh);
    let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
    let inputs = [ContactQuery::new(&sphere, T::IDENTITY, Filter::ALL); 17];
    let mut result = Batch::default();
    for _ in 0..4 {
        world.overlap_contacts_batch_into(&inputs, Mode::Strict, &mut result);
    }
    assert_eq!(
        result
            .query(0)
            .expect("query index")
            .expect("mesh contacts")
            .len(),
        8
    );
    let ((), stats) = alloc_counter::measure(|| {
        for _ in 0..4 {
            world.overlap_contacts_batch_into(&inputs, Mode::Strict, &mut result);
        }
    });
    assert_eq!(stats.allocs, 0, "capped mesh cluster allocations: {stats:?}");
}
