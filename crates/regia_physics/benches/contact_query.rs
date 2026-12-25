// SPDX-License-Identifier: MPL-2.0
//! Contact query bench (ADR-16082): 200 query shapes per tick against a height field and 300
//! static colliders, on the compiled backend.
//!
//! ```text
//! cargo bench -p regia_physics --bench contact_query -- [--ticks N] [--queries N]
//! ```
//!
//! Each tick moves every query shape a little, then times, as separate passes: the batch overlap
//! with manifolds, the same overlaps one call at a time, the batch sweep with manifolds at impact,
//! the batch signed distance, and for reference the entity-only `overlap` and the `shapecast`
//! without manifolds that the facade had before. It prints the mean, median and 95th percentile
//! milliseconds per tick of each pass, and the mean number of manifolds per tick.

use std::time::{Duration, Instant};

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_physics::{
    Collider, ColliderShape, ContactQueryOptions, PhysicsPlugin, PhysicsWorld, QueryFilter, RigidBody,
    ShapeAtPose, SweepInput, SweepOptions, WorldQueries,
};
use regia_scene::Transform;

/// Height-field side in samples and meters.
const FIELD_SAMPLES: usize = 129;
const FIELD_SIZE: f32 = 256.0;
const STATICS: u32 = 300;

fn ground_height(x: f32, z: f32) -> f32 {
    1.5 * (x * 0.05).sin() + 1.0 * (z * 0.07).cos() + 0.3 * ((x + z) * 0.2).sin()
}

/// Deterministic hash in [0, 1).
fn unit(k: u32, salt: u32) -> f32 {
    let mut h = k.wrapping_mul(0x9E37_79B9) ^ salt.wrapping_mul(0x85EB_CA6B);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    (h >> 8) as f32 / (1u32 << 24) as f32
}

fn scene() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);

    let n = FIELD_SAMPLES;
    let step = FIELD_SIZE / (n - 1) as f32;
    let mut heights = vec![0.0; n * n];
    for j in 0..n {
        for i in 0..n {
            let x = -0.5 * FIELD_SIZE + j as f32 * step;
            let z = -0.5 * FIELD_SIZE + i as f32 * step;
            heights[i + j * n] = ground_height(x, z);
        }
    }
    app.world_mut().spawn((
        Transform::default(),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::HeightField {
                nx: n,
                nz: n,
                heights,
                scale: Vec3::new(FIELD_SIZE, 1.0, FIELD_SIZE),
            },
            ..Collider::default()
        },
    ));
    for k in 0..STATICS {
        let x = (unit(k, 1) - 0.5) * 120.0;
        let z = (unit(k, 2) - 0.5) * 120.0;
        let size = 0.5 + 2.0 * unit(k, 3);
        let shape = match k % 3 {
            0 => ColliderShape::Box {
                half_extents: Vec3::new(size, size * 0.7, size * 1.3),
            },
            1 => ColliderShape::Sphere { radius: size },
            _ => ColliderShape::ConvexHull {
                points: (0..12)
                    .map(|v| {
                        Vec3::new(
                            unit(k * 16 + v, 4) - 0.5,
                            unit(k * 16 + v, 5) - 0.5,
                            unit(k * 16 + v, 6) - 0.5,
                        ) * (2.0 * size)
                    })
                    .collect(),
            },
        };
        app.world_mut().spawn((
            Transform {
                translation: Vec3::new(x, ground_height(x, z) + 0.5 * size, z),
                rotation: Quat::from_rotation_y(unit(k, 7) * 6.0),
                ..Transform::default()
            },
            RigidBody::static_body(),
            Collider {
                shape,
                ..Collider::default()
            },
        ));
    }
    for _ in 0..2 {
        app.update();
    }
    app
}

fn query_shapes(count: u32, tick: u32) -> Vec<ShapeAtPose> {
    (0..count)
        .map(|k| {
            let phase = tick as f32 * 0.02;
            let x = (unit(k, 11) - 0.5) * 120.0 + phase.sin() * 2.0;
            let z = (unit(k, 12) - 0.5) * 120.0 + phase.cos() * 2.0;
            let shape = match k % 3 {
                0 => ColliderShape::Capsule {
                    half_height: 0.6,
                    radius: 0.4,
                    axis: Default::default(),
                },
                1 => ColliderShape::Sphere { radius: 0.5 },
                _ => ColliderShape::Box {
                    half_extents: Vec3::new(1.2, 0.6, 2.0),
                },
            };
            ShapeAtPose {
                shape,
                pose: Transform {
                    translation: Vec3::new(x, ground_height(x, z) + 0.8, z),
                    rotation: Quat::from_rotation_y(unit(k, 13) * 6.0 + phase),
                    ..Transform::default()
                },
            }
        })
        .collect()
}

struct Pass {
    name: &'static str,
    samples: Vec<f64>,
}

impl Pass {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            samples: Vec::new(),
        }
    }

    fn time<R>(&mut self, f: impl FnOnce() -> R) -> R {
        let start = Instant::now();
        let out = f();
        self.samples.push(start.elapsed().as_secs_f64() * 1000.0);
        out
    }

    fn report(&self) {
        let mut s = self.samples.clone();
        s.sort_by(f64::total_cmp);
        let mean = s.iter().sum::<f64>() / s.len().max(1) as f64;
        let pick = |q: f64| {
            s.get(((s.len() as f64 - 1.0) * q).round() as usize)
                .copied()
                .unwrap_or(0.0)
        };
        println!(
            "{:<28} mean {:>8.4} ms  p50 {:>8.4} ms  p95 {:>8.4} ms",
            self.name,
            mean,
            pick(0.5),
            pick(0.95)
        );
    }
}

fn arg(args: &[String], name: &str, default: u32) -> u32 {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let ticks = arg(&args, "--ticks", 200);
    let count = arg(&args, "--queries", 200);
    let app = scene();
    let q = WorldQueries {
        world: app.world().resource::<PhysicsWorld>(),
        layers: None,
    };
    let options = ContactQueryOptions::default();
    let mut passes = [
        Pass::new("overlap_contacts_batch"),
        Pass::new("overlap_contacts serial"),
        Pass::new("sweep_contacts_batch"),
        Pass::new("signed_distance_batch"),
        Pass::new("ref: overlap (entities)"),
        Pass::new("ref: shapecast"),
    ];
    let mut manifolds = 0usize;
    let warmup = (ticks / 10).max(1);
    for tick in 0..warmup + ticks {
        let shapes = query_shapes(count, tick);
        let sweeps: Vec<SweepInput> = shapes
            .iter()
            .map(|s| SweepInput {
                shape: s.shape.clone(),
                from: Transform {
                    translation: s.pose.translation + Vec3::new(0.0, 1.5, 0.0),
                    ..s.pose
                },
                direction: Vec3::new(0.3, -1.0, 0.1),
                max_distance: 3.0,
            })
            .collect();
        let timed = tick >= warmup;
        let mut run = |i: usize, f: &mut dyn FnMut() -> usize| {
            let n = if timed { passes[i].time(&mut *f) } else { f() };
            if timed && i == 0 {
                manifolds += n;
            }
        };
        run(0, &mut || {
            q.overlap_contacts_batch(&shapes, options, QueryFilter::new())
                .iter()
                .map(|r| r.as_ref().map_or(0, Vec::len))
                .sum()
        });
        run(1, &mut || {
            shapes
                .iter()
                .map(|s| {
                    q.overlap_contacts(&s.shape, s.pose, options, QueryFilter::new())
                        .map_or(0, |m| m.len())
                })
                .sum()
        });
        run(2, &mut || {
            q.sweep_contacts_batch(&sweeps, SweepOptions::default(), QueryFilter::new())
                .iter()
                .map(|r| r.as_ref().map_or(0, Vec::len))
                .sum()
        });
        run(3, &mut || {
            q.signed_distance_batch(&shapes, 0.5, QueryFilter::new())
                .iter()
                .map(|r| r.as_ref().map_or(0, Vec::len))
                .sum()
        });
        run(4, &mut || {
            shapes
                .iter()
                .map(|s| q.overlap(&s.shape, s.pose, QueryFilter::new()).len())
                .sum()
        });
        run(5, &mut || {
            sweeps
                .iter()
                .filter(|s| {
                    q.shapecast(&s.shape, s.from, s.direction, s.max_distance, QueryFilter::new())
                        .is_some()
                })
                .count()
        });
    }
    println!(
        "contact_query: {count} query shapes, height field {FIELD_SAMPLES}x{FIELD_SAMPLES} + {STATICS} statics, {ticks} ticks, {} manifolds/tick",
        manifolds / ticks.max(1) as usize
    );
    for pass in &passes {
        pass.report();
    }
}
