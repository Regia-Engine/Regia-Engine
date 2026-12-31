// SPDX-License-Identifier: MPL-2.0
//! Cross-target probe of the default (`phys_v2`) step through the ECS facade, pinned to one
//! constant on every target.
//!
//! The scene is a small copy of what a many-unit battle puts in the physics world: a heightfield
//! ground, static box props, dynamic convex-hull wedges and two-box compounds (the cabin child
//! turned) driven by a `Velocity` written every tick and kicked by a torque impulse now and then,
//! and a few loose spheres and capsules. Every input is an integer
//! pattern or a literal (rotations are quaternion literals), so the setup calls no platform
//! transcendental: a difference between targets comes from the engine.
//!
//! Each tick folds four values into one FNV-1a digest: the core world's state hash
//! ([`PhysicsWorld::backend_state_hash`]), the facade digest ([`PhysicsWorld::state_digest`]),
//! the active contact-pair count and the bits of every body's stepped pose ([`PhysicsPose`], the
//! pose the step writes back). The final digest is one constant for every target (not a
//! per-target pin): an Apple libm, a fused multiply-add or a SIMD reduction order that changes one
//! bit anywhere in the step moves it.
//!
//! The rendered `Transform` is not in the digest: `interpolate_transforms` blends it between the
//! last two stepped poses with glam's `slerp`, whose SIMD sine and blend fuse multiply-adds on
//! aarch64 and not on x86-64. Those bits are presentation and still differ between the two
//! targets (the core and facade digests stay equal while they do); the trace prints their digest
//! so the difference stays visible.
//!
//! `REGIA_PROBE_TRACE=1` prints the values of every tick (`regia-probe <tick> core facade pairs
//! poses rendered`), so two targets' traces can be compared to find the first tick and stage that
//! differs.
//!
//! Provenance: elementary geometry built here; FNV-1a (public domain).

#![allow(clippy::expect_used)]

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_physics::{
    Collider, ColliderShape, ExternalImpulse, PhysicsPlugin, PhysicsPose, PhysicsWorld, RigidBody, ShapeAxis,
    Velocity,
};
use regia_scene::Transform;

/// Ticks the probe runs (five seconds at 60 Hz).
const TICKS: u32 = 300;
/// Driven units (half hull wedges, half compounds).
const UNITS: u32 = 16;
/// Ground samples per side.
const GROUND_SAMPLES: usize = 33;
/// Ground size per side (m).
const GROUND_SPAN: f32 = 64.0;
/// The digest after [`TICKS`] ticks in a default build (glam's SIMD path), equal on every target.
const PINNED: u64 = 0xa18b_ccfc_2311_0c4a;
/// The digest with `physics-cross-platform-determinism` (glam's scalar path), equal on every
/// target. Equal to the default build's value: the store's quaternion products go through
/// `regia_core::math::det`, whose operation order does not depend on the path glam takes.
const PINNED_SCALAR_PATH: u64 = 0xa18b_ccfc_2311_0c4a;

/// A rotation of 90 degrees about +Y, as a literal.
const YAW_90: Quat = Quat::from_xyzw(0.0, 0.707_106_77, 0.0, 0.707_106_77);
/// A rotation of 30 degrees about +Y, as a literal.
const YAW_30: Quat = Quat::from_xyzw(0.0, 0.258_819_04, 0.0, 0.965_925_8);
/// A rotation of 40 degrees about +X, as a literal.
const PITCH_40: Quat = Quat::from_xyzw(0.342_020_15, 0.0, 0.0, 0.939_692_6);

/// FNV-1a, 64-bit.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn u64(&mut self, value: u64) {
        for byte in value.to_le_bytes() {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn f32(&mut self, value: f32) {
        self.u64(u64::from(value.to_bits()));
    }
}

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.add_plugins(PhysicsPlugin);
    app
}

fn collider(shape: ColliderShape, friction: f32) -> Collider {
    Collider {
        shape,
        friction,
        ..Collider::default()
    }
}

/// Ground height sample `(i, j)` (`i` along Z, `j` along X): a ridge pattern in quarter metres.
fn ground_height(i: usize, j: usize) -> f32 {
    ((i * 7 + j * 13) % 11) as f32 * 0.25
}

/// A wedge hull (type 0) or a body-and-cabin compound (type 1, the cabin turned 30 degrees so the
/// compound child pose composes two rotations), as the battle sample builds them.
fn chassis(kind: u32) -> ColliderShape {
    let half = Vec3::new(1.5, 0.55, 2.4);
    if kind == 0 {
        let deck = Vec3::new(half.x * 0.8, half.y, half.z * 0.7);
        let mut points = Vec::with_capacity(8);
        for (ring, y) in [(half, -half.y), (deck, half.y)] {
            for (x, z) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                points.push(Vec3::new(ring.x * x, y, ring.z * z));
            }
        }
        return ColliderShape::ConvexHull { points };
    }
    let cabin = Vec3::new(half.x * 0.7, half.y * 0.5, half.z * 0.5);
    ColliderShape::Compound {
        shapes: vec![
            (Transform::default(), ColliderShape::Box { half_extents: half }),
            (
                Transform {
                    translation: Vec3::new(0.0, half.y + cabin.y, 0.0),
                    rotation: YAW_30,
                    ..Transform::IDENTITY
                },
                ColliderShape::Box { half_extents: cabin },
            ),
        ],
    }
}

/// The probe scene: returns the app, every body entity in spawn order, and the driven units.
fn scene() -> (App, Vec<Entity>, Vec<Entity>) {
    let mut app = app();
    let world = app.world_mut();
    let mut bodies = Vec::new();
    let mut units = Vec::new();

    let mut heights = Vec::with_capacity(GROUND_SAMPLES * GROUND_SAMPLES);
    for j in 0..GROUND_SAMPLES {
        for i in 0..GROUND_SAMPLES {
            heights.push(ground_height(i, j));
        }
    }
    bodies.push(
        world
            .spawn((
                Transform::default(),
                RigidBody::static_body(),
                collider(
                    ColliderShape::HeightField {
                        nx: GROUND_SAMPLES,
                        nz: GROUND_SAMPLES,
                        heights,
                        scale: Vec3::new(GROUND_SPAN, 1.0, GROUND_SPAN),
                    },
                    0.4,
                ),
            ))
            .id(),
    );

    for p in 0..6u8 {
        let x = -20.0 + 8.0 * f32::from(p);
        bodies.push(
            world
                .spawn((
                    Transform {
                        translation: Vec3::new(x, 3.0, 18.0),
                        rotation: if p % 2 == 0 { YAW_30 } else { Quat::IDENTITY },
                        ..Transform::IDENTITY
                    },
                    RigidBody::static_body(),
                    collider(
                        ColliderShape::Box {
                            half_extents: Vec3::new(1.0 + 0.25 * f32::from(p), 1.5, 1.0),
                        },
                        0.6,
                    ),
                ))
                .id(),
        );
    }

    for u in 0..UNITS {
        let column = (u % 4) as f32;
        let row = (u / 4) as f32;
        let entity = world
            .spawn((
                Transform {
                    translation: Vec3::new(-15.0 + 10.0 * column, 5.0 + 0.25 * row, -15.0 + 8.0 * row),
                    rotation: if u % 3 == 0 { YAW_90 } else { Quat::IDENTITY },
                    ..Transform::IDENTITY
                },
                RigidBody::dynamic(),
                collider(chassis(u % 2), 0.2),
                Velocity::default(),
            ))
            .id();
        bodies.push(entity);
        units.push(entity);
    }

    for s in 0..6u8 {
        let x = -12.0 + 5.0 * f32::from(s);
        let shape = if s % 2 == 0 {
            ColliderShape::Sphere { radius: 0.4 }
        } else {
            ColliderShape::Capsule {
                half_height: 0.5,
                radius: 0.3,
                axis: ShapeAxis::Y,
            }
        };
        bodies.push(
            world
                .spawn((
                    Transform {
                        translation: Vec3::new(x, 8.0, 4.0),
                        rotation: if s % 2 == 0 { Quat::IDENTITY } else { PITCH_40 },
                        ..Transform::IDENTITY
                    },
                    RigidBody::dynamic(),
                    collider(shape, 0.5),
                ))
                .id(),
        );
    }
    (app, bodies, units)
}

/// The planar velocity unit `u` is driven with on `tick`: a direction that turns every 40 ticks,
/// from an integer pattern, at 6 m/s.
fn drive(u: u32, tick: u32) -> (f32, f32) {
    const DIRS: [(f32, f32); 8] = [
        (1.0, 0.0),
        (0.6, 0.8),
        (0.0, 1.0),
        (-0.6, 0.8),
        (-1.0, 0.0),
        (-0.6, -0.8),
        (0.0, -1.0),
        (0.6, -0.8),
    ];
    let (x, z) = DIRS[((u * 3 + tick / 40) % 8) as usize];
    (6.0 * x, 6.0 * z)
}

/// Ticks between two torque kicks on one unit.
const KICK_EVERY: u32 = 25;

/// The angular impulse unit `u` gets every [`KICK_EVERY`] ticks: about a tilted axis, so the
/// step maps it through the body's rotated inertia frame.
fn kick(u: u32) -> ExternalImpulse {
    let sign = if u.is_multiple_of(2) { 1.0 } else { -1.0 };
    ExternalImpulse {
        impulse: Vec3::ZERO,
        torque_impulse: Vec3::new(40.0 * sign, 150.0, -25.0 * sign),
    }
}

/// Runs the probe; returns the final digest, printing the per-tick values when `trace` is set.
fn run(trace: bool) -> u64 {
    let (mut app, bodies, units) = scene();
    let mut digest = Fnv::new();
    for tick in 0..TICKS {
        {
            let world = app.world_mut();
            for (u, &entity) in (0u32..).zip(&units) {
                let (x, z) = drive(u, tick);
                let mut velocity = world
                    .get_mut::<Velocity>(entity)
                    .expect("a unit keeps its Velocity");
                let y = velocity.linear.y;
                velocity.linear = Vec3::new(x, y, z);
                if (tick + u) % KICK_EVERY == 0 {
                    world.entity_mut(entity).insert(kick(u));
                }
            }
        }
        app.update();
        let world = app.world();
        let physics = world.resource::<PhysicsWorld>();
        let core = physics
            .backend_state_hash()
            .expect("phys_v2 reports a core state hash");
        let facade = physics.state_digest();
        let pairs = physics.stats().contact_pairs as u64;
        let mut poses = Fnv::new();
        let mut rendered = Fnv::new();
        for &entity in &bodies {
            // A static body has no stepped pose; its `Transform` is never written.
            let (translation, rotation) = match world.get::<PhysicsPose>(entity) {
                Some(pose) => (pose.translation, pose.rotation),
                None => {
                    let transform = world
                        .get::<Transform>(entity)
                        .expect("a body keeps its Transform");
                    (transform.translation, transform.rotation)
                }
            };
            for value in translation.to_array().into_iter().chain(rotation.to_array()) {
                poses.f32(value);
            }
            let transform = world
                .get::<Transform>(entity)
                .expect("a body keeps its Transform");
            for value in transform
                .translation
                .to_array()
                .into_iter()
                .chain(transform.rotation.to_array())
            {
                rendered.f32(value);
            }
        }
        if trace {
            println!(
                "regia-probe {tick} core 0x{core:016x} facade 0x{facade:016x} pairs {pairs} \
                 poses 0x{:016x} rendered 0x{:016x}",
                poses.0, rendered.0
            );
        }
        digest.u64(core);
        digest.u64(facade);
        digest.u64(pairs);
        digest.u64(poses.0);
    }
    digest.0
}

#[test]
fn phys_v2_probe_is_one_constant_on_every_target() {
    let trace = std::env::var_os("REGIA_PROBE_TRACE").is_some();
    let first = run(trace);
    let second = run(false);
    assert_eq!(first, second, "two runs of the probe diverged on this target");
    println!("regia-probe final 0x{first:016x}");
    let pinned = if cfg!(feature = "physics-cross-platform-determinism") {
        PINNED_SCALAR_PATH
    } else {
        PINNED
    };
    assert_eq!(
        first, pinned,
        "the phys_v2 probe digest is 0x{first:016x}, pinned 0x{pinned:016x} on every target: a \
         platform difference in the step (rerun with REGIA_PROBE_TRACE=1 on both targets and \
         compare the first differing tick)"
    );
}
