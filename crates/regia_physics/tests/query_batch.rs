// SPDX-License-Identifier: MPL-2.0
//! Batched scene queries (`WorldQueries::{raycast, shapecast, overlap}_batch`, ADR-16072) against
//! the single calls: the same bits in input order for every filter, on 1, 2, 4 and 8 workers and on
//! the compute pool, right after an edit, from several threads at once and from inside a pool task.
//!
//! Provenance: the scene is an original test fixture; positions come from an integer hash.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_physics::{
    BatchOptions, Collider, ColliderShape, CollisionLayer, ComputeExecutor, OverlapQuery, PhysicsLayers,
    PhysicsPlugin, PhysicsWorld, QUERY_BATCH_CHUNK, QueryFilter, QueryGeometry, RayHit, RayQuery, RigidBody,
    SerialExecutor, ShapeAxis, ShapeCastQuery, ShapeHit, TaskExecutor, WorldQueries,
};
use regia_scene::Transform;

/// Enough queries for many chunks, and not a multiple of the chunk size.
const QUERIES: usize = 203;

/// Runs each worker on its own thread, whatever the machine has.
struct Threads(usize);

impl TaskExecutor for Threads {
    fn max_concurrency(&self) -> usize {
        self.0
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        std::thread::scope(|scope| {
            for worker in 1..worker_count {
                scope.spawn(move || f(worker));
            }
            f(0);
        });
    }
}

fn unit(n: u32, salt: u32) -> f32 {
    let mixed = (n ^ salt.wrapping_mul(0x9E37_79B9)).wrapping_mul(0x85EB_CA6B);
    ((mixed ^ (mixed >> 13)).wrapping_mul(0xC2B2_AE35) >> 16) as f32 / 65_536.0
}

fn spread(n: u32, salt: u32, half: f32) -> f32 {
    (unit(n, salt) * 2.0 - 1.0) * half
}

fn heightfield() -> ColliderShape {
    let samples = 33;
    let heights = (0..samples * samples)
        .map(|i| spread(i as u32, 77, 0.5))
        .collect();
    ColliderShape::HeightField {
        nx: samples,
        nz: samples,
        heights,
        scale: Vec3::new(120.0, 2.0, 120.0),
    }
}

fn prop_shape(n: u32) -> ColliderShape {
    let size = 0.4 + unit(n, 4) * 1.2;
    match n % 6 {
        0 => ColliderShape::Box {
            half_extents: Vec3::new(size, size * 1.5, size * 0.5),
        },
        1 => ColliderShape::Sphere { radius: size },
        2 => ColliderShape::Capsule {
            half_height: size,
            radius: size * 0.5,
            axis: ShapeAxis::Y,
        },
        3 => ColliderShape::Cylinder {
            half_height: size,
            radius: size * 0.6,
            axis: ShapeAxis::X,
        },
        4 => ColliderShape::ConvexHull {
            points: vec![
                Vec3::new(-size, -size, -size),
                Vec3::new(size, -size, -size),
                Vec3::new(0.0, -size, size),
                Vec3::new(0.0, size, 0.0),
            ],
        },
        _ => ColliderShape::Compound {
            shapes: vec![
                (
                    Transform::from_translation(Vec3::new(size, 0.0, 0.0)),
                    ColliderShape::Sphere { radius: size * 0.5 },
                ),
                (
                    Transform::from_translation(Vec3::new(-size, 0.0, 0.0)),
                    ColliderShape::Box {
                        half_extents: Vec3::splat(size * 0.4),
                    },
                ),
            ],
        },
    }
}

fn prop_position(n: u32) -> Vec3 {
    Vec3::new(spread(n, 1, 50.0), 0.5 + unit(n, 2) * 2.0, spread(n, 3, 50.0))
}

/// Terrain, 240 static props on three layers (some sensors, some with a detailed query shape) and 24
/// falling boxes, stepped twice.
fn scene() -> (App, Vec<Entity>) {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    let defaults = PhysicsLayers::default();
    let mut query_rows = defaults.query_rows;
    query_rows[1] = 0b101;
    // A query passes a collider only when the collider's own filter is not empty, so a prop
    // layer that collides with nothing could never be hit: each prop layer collides with itself.
    let mut collision_rows = defaults.collision_rows;
    collision_rows[1] = 0b010;
    collision_rows[2] = 0b100;
    app.insert_resource(PhysicsLayers {
        names: vec!["default".into(), "unit".into(), "prop".into()],
        collision_rows,
        query_rows,
    });

    let world = app.world_mut();
    let mut entities = vec![
        world
            .spawn((
                Transform::default(),
                RigidBody::static_body(),
                Collider {
                    shape: heightfield(),
                    ..Collider::default()
                },
            ))
            .id(),
    ];
    for n in 0..240u32 {
        let shape = prop_shape(n);
        let query_shape =
            (n.is_multiple_of(6) && n.is_multiple_of(4)).then_some(ColliderShape::Sphere { radius: 0.2 });
        let pose = Transform {
            translation: prop_position(n),
            rotation: Quat::from_rotation_y(unit(n, 5) * 6.0),
            ..Transform::default()
        };
        entities.push(
            world
                .spawn((
                    pose,
                    RigidBody::static_body(),
                    Collider {
                        shape,
                        query_shape,
                        sensor: n % 11 == 3,
                        layer: CollisionLayer {
                            index: (n % 3) as u16,
                        },
                        ..Collider::default()
                    },
                ))
                .id(),
        );
    }
    for n in 0..24u32 {
        entities.push(
            world
                .spawn((
                    Transform::from_translation(Vec3::new(spread(n, 8, 40.0), 8.0, spread(n, 9, 40.0))),
                    RigidBody::dynamic(),
                    Collider {
                        shape: ColliderShape::Box {
                            half_extents: Vec3::splat(0.5),
                        },
                        ..Collider::default()
                    },
                ))
                .id(),
        );
    }
    for _ in 0..2 {
        app.update();
    }
    (app, entities)
}

fn queries(app: &App) -> WorldQueries<'_> {
    WorldQueries {
        world: app.world().resource::<PhysicsWorld>(),
        layers: Some(app.world().resource::<PhysicsLayers>()),
    }
}

fn rays(entities: &[Entity]) -> Vec<RayQuery> {
    (0..QUERIES as u32)
        .map(|n| {
            let from = Vec3::new(spread(n, 20, 55.0), 1.0 + unit(n, 21) * 3.0, spread(n, 22, 55.0));
            let to = Vec3::new(spread(n, 23, 55.0), unit(n, 24) * 3.0, spread(n, 25, 55.0));
            let ray = match n % 41 {
                // Rays a single call refuses: they must refuse here too and keep their place.
                7 => RayQuery::between(from, from),
                9 => RayQuery::new(from, Vec3::new(f32::NAN, 0.0, 0.0), 10.0),
                11 => RayQuery::new(from, Vec3::NEG_Y, -1.0),
                _ => RayQuery::between(from, to),
            };
            if n.is_multiple_of(4) {
                ray.excluding(entities[n as usize % entities.len()])
            } else {
                ray
            }
        })
        .collect()
}

fn cast_shapes() -> [ColliderShape; 4] {
    [
        ColliderShape::Sphere { radius: 0.3 },
        ColliderShape::Box {
            half_extents: Vec3::new(0.5, 0.3, 0.8),
        },
        ColliderShape::Capsule {
            half_height: 0.6,
            radius: 0.3,
            axis: ShapeAxis::Y,
        },
        // Not a shape a query can use.
        ColliderShape::Sphere { radius: -1.0 },
    ]
}

/// One filter in both spellings: the options of a batch and the filter of a single call. The
/// predicate sees the query's index and the entity.
#[derive(Clone, Copy)]
struct Case {
    name: &'static str,
    from_layer: Option<CollisionLayer>,
    mask: Option<u32>,
    skip_sensors: bool,
    excluded: bool,
    predicate: bool,
    geometry: QueryGeometry,
}

const PLAIN: Case = Case {
    name: "plain",
    from_layer: None,
    mask: None,
    skip_sensors: false,
    excluded: false,
    predicate: false,
    geometry: QueryGeometry::Simple,
};

fn cases() -> [Case; 6] {
    [
        PLAIN,
        Case {
            name: "layers",
            from_layer: Some(CollisionLayer { index: 1 }),
            mask: Some(0b111),
            ..PLAIN
        },
        Case {
            name: "mask and no sensors",
            mask: Some(0b110),
            skip_sensors: true,
            ..PLAIN
        },
        Case {
            name: "excluded terrain",
            excluded: true,
            ..PLAIN
        },
        Case {
            name: "predicate",
            predicate: true,
            ..PLAIN
        },
        Case {
            name: "complex",
            geometry: QueryGeometry::Complex,
            skip_sensors: true,
            ..PLAIN
        },
    ]
}

fn allowed(query: usize, entity: Entity) -> bool {
    !(entity.index().index() as usize + query).is_multiple_of(3)
}

impl Case {
    fn options<'a>(&self, terrain: &'a [Entity], executor: &'a dyn TaskExecutor) -> BatchOptions<'a> {
        let mut options = BatchOptions::new().geometry(self.geometry).executor(executor);
        if let Some(layer) = self.from_layer {
            options = options.from_layer(layer);
        }
        if let Some(mask) = self.mask {
            options = options.layers(mask);
        }
        if self.skip_sensors {
            options = options.exclude_sensors();
        }
        if self.excluded {
            options = options.exclude_entities(terrain);
        }
        if self.predicate {
            options = options.predicate(&allowed);
        }
        options
    }

    /// Calls `single` with the filter query `index` has in a batch of this case.
    fn single<R>(
        &self,
        terrain: &[Entity],
        index: usize,
        own: Option<Entity>,
        single: impl FnOnce(QueryFilter<'_>) -> R,
    ) -> R {
        let use_predicate = self.predicate;
        let allow = move |entity: Entity| own != Some(entity) && (!use_predicate || allowed(index, entity));
        let mut filter = QueryFilter::new().geometry(self.geometry).predicate(&allow);
        if let Some(layer) = self.from_layer {
            filter = filter.from_layer(layer);
        }
        if let Some(mask) = self.mask {
            filter = filter.layers(mask);
        }
        if self.skip_sensors {
            filter = filter.exclude_sensors();
        }
        if self.excluded {
            filter = filter.exclude_entities(terrain);
        }
        single(filter)
    }
}

fn ray_bits(hits: &[Option<RayHit>]) -> Vec<Option<(Entity, [u32; 7])>> {
    let bits = |h: &RayHit| {
        let [px, py, pz] = h.point.to_array();
        let [nx, ny, nz] = h.normal.to_array();
        (h.entity, [px, py, pz, nx, ny, nz, h.distance].map(f32::to_bits))
    };
    hits.iter().map(|hit| hit.as_ref().map(bits)).collect()
}

fn cast_bits(hits: &[Option<ShapeHit>]) -> Vec<Option<(Entity, [u32; 7])>> {
    let bits = |h: &ShapeHit| {
        let [px, py, pz] = h.point.to_array();
        let [nx, ny, nz] = h.normal.to_array();
        (
            h.entity,
            [px, py, pz, nx, ny, nz, h.time_of_impact].map(f32::to_bits),
        )
    };
    hits.iter().map(|hit| hit.as_ref().map(bits)).collect()
}

/// Checks the three batch calls against loops of single calls, for every case and executor.
fn check_all(app: &App, entities: &[Entity], executors: &[(&str, &dyn TaskExecutor)]) {
    let q = queries(app);
    let terrain = &entities[..1];
    let rays = rays(entities);
    let shapes = cast_shapes();
    let casts: Vec<ShapeCastQuery<'_>> = rays
        .iter()
        .enumerate()
        .map(|(i, ray)| {
            let from = Transform {
                translation: ray.origin,
                rotation: Quat::from_rotation_x(i as f32 * 0.1),
                ..Transform::default()
            };
            let cast = ShapeCastQuery::new(&shapes[i % 4], from, ray.direction, ray.max_distance);
            match ray.exclude {
                Some(entity) => cast.excluding(entity),
                None => cast,
            }
        })
        .collect();
    // The first four tests of every eight sit on prop `i - 1`, which is `entities[i]`: the entity a test with
    // an exclusion leaves out.
    let overlaps: Vec<OverlapQuery<'_>> = casts
        .iter()
        .enumerate()
        .map(|(i, cast)| {
            let mut pose = cast.from;
            if i % 8 < 4 && i > 0 {
                pose.translation = prop_position(i as u32 - 1);
            }
            let test = OverlapQuery::new(cast.shape, pose);
            match cast.exclude {
                Some(entity) => test.excluding(entity),
                None => test,
            }
        })
        .collect();

    for case in cases() {
        let ray_loop: Vec<Option<RayHit>> = rays
            .iter()
            .enumerate()
            .map(|(i, ray)| {
                case.single(terrain, i, ray.exclude, |filter| {
                    q.raycast(ray.origin, ray.direction, ray.max_distance, filter)
                })
            })
            .collect();
        let cast_loop: Vec<Option<ShapeHit>> = casts
            .iter()
            .enumerate()
            .map(|(i, cast)| {
                case.single(terrain, i, cast.exclude, |filter| {
                    q.shapecast(cast.shape, cast.from, cast.direction, cast.max_distance, filter)
                })
            })
            .collect();
        let overlap_loop: Vec<Vec<Entity>> = overlaps
            .iter()
            .enumerate()
            .map(|(i, test)| {
                case.single(terrain, i, test.exclude, |filter| {
                    q.overlap(test.shape, test.pose, filter)
                })
            })
            .collect();
        let name = case.name;
        assert!(ray_loop.iter().any(Option::is_some), "{name}: no ray hits");
        assert!(ray_loop.iter().any(Option::is_none), "{name}: every ray hits");
        assert!(cast_loop.iter().any(Option::is_some), "{name}: no cast hits");
        assert!(
            overlap_loop.iter().any(|found| !found.is_empty()),
            "{name}: no overlap"
        );
        for &(who, executor) in executors {
            let options = case.options(terrain, executor);
            assert_eq!(
                ray_bits(&q.raycast_batch(&rays, &options)),
                ray_bits(&ray_loop),
                "{name} rays on {who}"
            );
            assert_eq!(
                cast_bits(&q.shapecast_batch(&casts, &options)),
                cast_bits(&cast_loop),
                "{name} casts on {who}"
            );
            assert_eq!(
                q.overlap_batch(&overlaps, &options),
                overlap_loop,
                "{name} overlaps on {who}"
            );
        }
    }
}

#[test]
fn batches_answer_like_single_calls_on_every_executor() {
    let (app, entities) = scene();
    check_all(
        &app,
        &entities,
        &[
            ("the calling thread", &SerialExecutor),
            ("1 worker", &Threads(1)),
            ("2 workers", &Threads(2)),
            ("4 workers", &Threads(4)),
            ("8 workers", &Threads(8)),
            ("the compute pool", &ComputeExecutor),
        ],
    );
}

#[test]
fn a_batch_sees_edits_made_since_the_last_query() {
    let (mut app, entities) = scene();
    let down = [RayQuery::new(Vec3::new(0.0, 60.0, 0.0), Vec3::NEG_Y, 100.0); QUERY_BATCH_CHUNK + 1];
    let before = queries(&app).raycast_batch(&down, &BatchOptions::new());
    assert!(before.iter().all(Option::is_some), "the ray reaches the terrain");
    let roof = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 40.0, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(5.0, 1.0, 5.0),
                },
                ..Collider::default()
            },
        ))
        .id();
    app.update();
    // The batch is the first query after the edit, so it has to bring the index up to date itself.
    let after = queries(&app).raycast_batch(&down, &BatchOptions::new());
    for hit in &after {
        let hit = hit.as_ref().expect("the roof is in the way");
        assert_eq!(hit.entity, roof);
        assert!((hit.distance - 19.0).abs() < 1.0e-3, "distance {}", hit.distance);
    }
    check_all(&app, &entities, &[("4 workers", &Threads(4))]);
}

#[test]
fn batches_on_one_world_run_at_the_same_time() {
    let (app, entities) = scene();
    let rays = rays(&entities);
    let expected =
        ray_bits(&queries(&app).raycast_batch(&rays, &BatchOptions::new().executor(&SerialExecutor)));
    let world = app.world().resource::<PhysicsWorld>();
    let layers = app.world().resource::<PhysicsLayers>();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let q = WorldQueries {
                    world,
                    layers: Some(layers),
                };
                for _ in 0..5 {
                    assert_eq!(ray_bits(&q.raycast_batch(&rays, &BatchOptions::new())), expected);
                }
            });
        }
    });
}

/// Systems run as pool tasks under the multi-threaded executor, so a batch must finish when its
/// caller is itself a pool task and others like it compete for the same threads.
#[test]
fn batches_finish_inside_pool_tasks() {
    let (app, entities) = scene();
    let rays = rays(&entities);
    let q = queries(&app);
    let expected = ray_bits(&q.raycast_batch(&rays, &BatchOptions::new().executor(&SerialExecutor)));
    let done = AtomicUsize::new(0);
    regia_core::tasks::scope(|scope| {
        for _ in 0..16 {
            scope.spawn(async {
                assert_eq!(ray_bits(&q.raycast_batch(&rays, &BatchOptions::new())), expected);
                done.fetch_add(1, Ordering::Relaxed);
            });
        }
    });
    assert_eq!(done.load(Ordering::Relaxed), 16);
}

#[test]
fn empty_batches_and_batch_sizes_around_a_chunk() {
    let (app, entities) = scene();
    let q = queries(&app);
    let options = BatchOptions::new().executor(&Threads(4));
    assert!(q.raycast_batch(&[], &options).is_empty());
    assert!(q.shapecast_batch(&[], &options).is_empty());
    assert!(q.overlap_batch(&[], &options).is_empty());
    let rays = rays(&entities);
    let all = ray_bits(&q.raycast_batch(&rays, &options));
    for count in [
        1,
        QUERY_BATCH_CHUNK - 1,
        QUERY_BATCH_CHUNK,
        QUERY_BATCH_CHUNK + 1,
        2 * QUERY_BATCH_CHUNK,
    ] {
        assert_eq!(
            ray_bits(&q.raycast_batch(&rays[..count], &options)),
            all[..count],
            "the first {count} rays"
        );
    }
}

#[test]
fn query_stats_count_the_last_completed_frame() {
    let (mut app, entities) = scene();
    app.update();
    let world = app.world().resource::<PhysicsWorld>();
    let idle = world.query_stats();
    assert_eq!((idle.queries, idle.batches), (0, 0), "nothing queried that frame");
    let q = queries(&app);
    let rays = rays(&entities);
    let _ = q.raycast_batch(&rays, &BatchOptions::new());
    let _ = q.raycast(Vec3::Y, Vec3::X, 5.0, QueryFilter::new());
    let _ = q.overlap(&cast_shapes()[0], Transform::default(), QueryFilter::new());
    assert_eq!(world.query_stats(), idle, "the open frame is not reported");
    app.update();
    let stats = app.world().resource::<PhysicsWorld>().query_stats();
    assert_eq!((stats.queries, stats.batches), (QUERIES as u64 + 2, 1));
    assert!(stats.ms > 0.0, "time was measured");
    app.update();
    assert_eq!(app.world().resource::<PhysicsWorld>().query_stats().queries, 0);
}

#[test]
fn ordered_ray_buffers_match_scalar_bits_filters_and_dirty_edits() {
    use regia_detsim::par::{ChunkSize, ChunkWorkers, OrderedPar};
    use regia_physics::OrderedRayBatch;

    let (mut app, entities) = scene();
    let mut input = rays(&entities);
    let mut output = OrderedRayBatch::new();
    for edit in [false, true] {
        if edit {
            let mut world = app.world_mut().resource_mut::<PhysicsWorld>();
            for handle in world.collider_handles() {
                if let Some(snap) = world.collider_snapshot(handle) {
                    world.set_collider_pose(
                        handle,
                        snap.translation + Vec3::new(0.0, 0.25, 0.0),
                        snap.rotation,
                    );
                }
            }
        }
        for case in cases() {
            let single: Vec<_> = input
                .iter()
                .enumerate()
                .map(|(i, ray)| {
                    case.single(&entities[..1], i, ray.exclude, |filter| {
                        queries(&app).raycast(ray.origin, ray.direction, ray.max_distance, filter)
                    })
                })
                .collect();
            let expected = ray_bits(&single);
            for workers in [1, 2, 4, 8] {
                let pool = regia_core::tasks::dedicated_pool(workers, "ordered-ray-test");
                let exec = OrderedPar::new(ChunkSize::new(8).expect("nonzero"))
                    .with_workers(ChunkWorkers::Pool(&pool));
                let options = case.options(&entities[..1], &SerialExecutor);
                for len in [input.len(), 0, 1, 7, 8, 9, input.len()] {
                    queries(&app).raycast_batch_ordered(&input[..len], &options, exec, &mut output);
                    assert_eq!(
                        ray_bits(output.hits()),
                        expected[..len],
                        "{} / {workers} / {len}",
                        case.name
                    );
                    assert_eq!(output.fp_log().chunks(), len.div_ceil(8) as u64);
                    assert_eq!(output.fp_log().corrections(), 0);
                }
                let ptr = output.hits().as_ptr();
                queries(&app).raycast_batch_ordered(&input, &options, exec, &mut output);
                assert_eq!(ptr, output.hits().as_ptr());
            }
        }
        input.reverse();
    }
}

#[test]
fn ordered_ray_batches_report_query_and_batch_counts() {
    use regia_detsim::par::{ChunkSize, ChunkWorkers, OrderedPar};
    use regia_physics::OrderedRayBatch;
    let (mut app, entities) = scene();
    app.update();
    let input = rays(&entities);
    let mut output = OrderedRayBatch::new();
    let exec = OrderedPar::new(ChunkSize::new(8).expect("nonzero")).with_workers(ChunkWorkers::Serial);
    queries(&app).raycast_batch_ordered(&input, &BatchOptions::new(), exec, &mut output);
    queries(&app).raycast_batch_ordered(&[], &BatchOptions::new(), exec, &mut output);
    app.update();
    let stats = app.world().resource::<PhysicsWorld>().query_stats();
    assert_eq!((stats.queries, stats.batches), (input.len() as u64, 1));
}
