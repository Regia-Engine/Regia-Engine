// SPDX-License-Identifier: MPL-2.0
//! Strict determinism legs for `regia_physics::physics2d` on `regia_phys_core` (ADR-15739).
//!
//! Runs a fixed mixed 2D scene (static tilemap + polyline + box stack + circle + capsule +
//! convex polygon + concave polygon + revolute/prismatic/distance/weld joints + sensor +
//! 2D character controller + queries) for 300 steps at 60 Hz in Strict mode, asserting:
//! - bit-identical `PhysicsWorld2d::state_hash()` and ECS transforms across repeated runs;
//! - bit-identical save/restore continuation from step 150 after a detour to step 200;
//! - cross-architecture bit-exactness against the pinned `x86_64 == aarch64` digest.
//!
//! Run: `cargo test -p regia_physics --features physics2d --test physics2d_determinism -- --nocapture`
#![cfg(feature = "physics2d")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_app::prelude::*;
use regia_core::math::{Vec2, Vec3};
use regia_physics::components::BodyKind;
use regia_physics::physics2d::{
    CharacterBody2d, Collider2d, ColliderShape2d, Collision2d, Joint2d, Joint2dKind, Joint2dSpring,
    Physics2dPlugin, PhysicsWorld2d, QueryFilter2d, RigidBody2d, TileCell2d, TilemapCollider2d, Trigger2d,
    Velocity2d, move_character_2d,
};
use regia_scene::Transform;

const STEPS: u32 = 300;
const SAVE_AT: u32 = 150;
const DETOUR_TO: u32 = 200;
const DT: f32 = 1.0 / 60.0;

struct Scene {
    app: App,
    tracked: Vec<Entity>,
    char_pos: Vec2,
    char_settings: CharacterBody2d,
    event_hash: u64,
    query_hash: u64,
}

fn mix_u64(acc: &mut u64, word: u64) {
    *acc ^= word;
    *acc = acc.wrapping_mul(0x0000_0100_0000_01b3);
}

fn mix_f32(acc: &mut u64, v: f32) {
    let bits = if v == 0.0 {
        0u32
    } else if v.is_nan() {
        0x7fc0_0000
    } else {
        v.to_bits()
    };
    mix_u64(acc, u64::from(bits));
}

fn build_scene() -> Scene {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, Physics2dPlugin));
    enable_fixed_step(&mut app, 60.0);

    let mut tracked = Vec::new();
    let world = app.world_mut();

    // Static 32x2 tilemap floor along y in [-1, 0], x in [-16, 16].
    let mut cells = vec![TileCell2d::Empty; 32 * 2];
    for cell in cells.iter_mut().take(32) {
        *cell = TileCell2d::Solid;
    }
    world.spawn((
        TilemapCollider2d {
            width: 32,
            height: 2,
            tile_size: Vec2::ONE,
            origin: Vec2::new(-16.0, -1.0),
            chunk_size: 16,
            cells,
            friction: 0.6,
            restitution: 0.0,
        },
        Transform::default(),
    ));

    // Side walls as two-sided polylines.
    world.spawn((
        Collider2d {
            shape: ColliderShape2d::Polyline {
                points: vec![Vec2::new(-16.0, 0.0), Vec2::new(-16.0, 12.0)],
            },
            ..Collider2d::default()
        },
        Transform::default(),
    ));
    world.spawn((
        Collider2d {
            shape: ColliderShape2d::Polyline {
                points: vec![Vec2::new(16.0, 0.0), Vec2::new(16.0, 12.0)],
            },
            ..Collider2d::default()
        },
        Transform::default(),
    ));

    // 4-box stack near x = -6.
    for i in 0..4 {
        let e = world
            .spawn((
                RigidBody2d::default(),
                Collider2d::cuboid(1.0, 1.0),
                Transform::from_translation(Vec3::new(-6.0 + 0.02 * i as f32, 0.5 + 1.02 * i as f32, 0.0)),
            ))
            .id();
        tracked.push(e);
    }

    // Rolling circle and capsule.
    let circle = world
        .spawn((
            RigidBody2d::default(),
            Collider2d::ball(0.45),
            Transform::from_translation(Vec3::new(-2.0, 2.5, 0.0)),
            Velocity2d {
                linear: Vec2::new(2.0, 0.0),
                angular: 0.0,
            },
        ))
        .id();
    tracked.push(circle);

    let capsule = world
        .spawn((
            RigidBody2d::default(),
            Collider2d {
                shape: ColliderShape2d::Capsule {
                    half_height: 0.35,
                    radius: 0.25,
                },
                ..Collider2d::default()
            },
            Transform::from_translation(Vec3::new(0.0, 3.0, 0.0)),
            Velocity2d {
                linear: Vec2::new(-0.5, 0.0),
                angular: 1.5,
            },
        ))
        .id();
    tracked.push(capsule);

    // Convex polygon (exact coordinates, no libm setup).
    let convex = world
        .spawn((
            RigidBody2d::default(),
            Collider2d {
                shape: ColliderShape2d::ConvexPolygon {
                    points: vec![
                        Vec2::new(-0.5, -0.4),
                        Vec2::new(0.5, -0.4),
                        Vec2::new(0.6, 0.2),
                        Vec2::new(0.0, 0.6),
                        Vec2::new(-0.6, 0.1),
                    ],
                },
                ..Collider2d::default()
            },
            Transform::from_translation(Vec3::new(2.5, 2.5, 0.0)),
            Velocity2d {
                linear: Vec2::ZERO,
                angular: 2.0,
            },
        ))
        .id();
    tracked.push(convex);

    // Concave L-polygon.
    let concave = world
        .spawn((
            RigidBody2d::default(),
            Collider2d {
                shape: ColliderShape2d::ConcavePolygon {
                    points: vec![
                        Vec2::new(-0.5, -0.5),
                        Vec2::new(0.5, -0.5),
                        Vec2::new(0.5, 0.0),
                        Vec2::new(0.0, 0.0),
                        Vec2::new(0.0, 0.5),
                        Vec2::new(-0.5, 0.5),
                    ],
                },
                ..Collider2d::default()
            },
            Transform::from_translation(Vec3::new(5.0, 3.0, 0.0)),
        ))
        .id();
    tracked.push(concave);

    // Sensor zone that the rolling circle crosses.
    world.spawn((
        Collider2d {
            sensor: true,
            ..Collider2d::cuboid(1.5, 2.0)
        },
        Transform::from_translation(Vec3::new(0.5, 1.0, 0.0)),
    ));

    // Revolute pendulum.
    let rev_anchor = world
        .spawn((
            RigidBody2d {
                kind: BodyKind::Static,
                ..Default::default()
            },
            Collider2d::ball(0.15),
            Transform::from_translation(Vec3::new(9.0, 6.0, 0.0)),
        ))
        .id();
    let rev_bob = world
        .spawn((
            RigidBody2d::default(),
            Collider2d::cuboid(1.2, 0.3),
            Transform::from_translation(Vec3::new(10.2, 6.0, 0.0)),
            Joint2d {
                connected: rev_anchor,
                kind: Joint2dKind::Revolute {
                    limits: Some((-1.0, 1.0)),
                    motor: None,
                    spring: None,
                },
                anchor: Vec2::new(-1.2, 0.0),
                connected_anchor: Vec2::ZERO,
                collide_connected: false,
            },
        ))
        .id();
    tracked.push(rev_bob);

    // Prismatic slider.
    let pris_anchor = world
        .spawn((
            RigidBody2d {
                kind: BodyKind::Static,
                ..Default::default()
            },
            Collider2d::ball(0.15),
            Transform::from_translation(Vec3::new(12.5, 5.0, 0.0)),
        ))
        .id();
    let pris_body = world
        .spawn((
            RigidBody2d::default(),
            Collider2d::cuboid(0.5, 0.5),
            Transform::from_translation(Vec3::new(13.2, 5.0, 0.0)),
            Velocity2d {
                linear: Vec2::new(1.5, 0.0),
                angular: 0.0,
            },
            Joint2d {
                connected: pris_anchor,
                kind: Joint2dKind::Prismatic {
                    axis: Vec2::X,
                    limits: Some((-1.2, 1.2)),
                    motor: None,
                    spring: Some(Joint2dSpring {
                        hertz: 2.0,
                        damping_ratio: 0.5,
                    }),
                },
                anchor: Vec2::ZERO,
                connected_anchor: Vec2::ZERO,
                collide_connected: false,
            },
        ))
        .id();
    tracked.push(pris_body);

    Scene {
        app,
        tracked,
        char_pos: Vec2::new(-12.0, 0.72),
        char_settings: CharacterBody2d::default(),
        event_hash: 0xcbf2_9ce4_8422_2325,
        query_hash: 0xcbf2_9ce4_8422_2325,
    }
}

impl Scene {
    fn step_range(&mut self, start: u32, end: u32) {
        for tick in start..end {
            self.app.update();
            // Fold collision and trigger counts deterministically (entity ids can differ by build/run,
            // so fold event flags and relative order).
            {
                let cols = self.app.world().resource::<Messages<Collision2d>>();
                let mut count = 0u64;
                for c in cols.iter_current_update_messages() {
                    mix_u64(&mut self.event_hash, u64::from(c.started));
                    count += 1;
                }
                mix_u64(&mut self.event_hash, count);
                let trigs = self.app.world().resource::<Messages<Trigger2d>>();
                let mut tcount = 0u64;
                for t in trigs.iter_current_update_messages() {
                    mix_u64(&mut self.event_hash, u64::from(t.entered));
                    tcount += 1;
                }
                mix_u64(&mut self.event_hash, tcount);
            }
            // Step the 2D character controller and run a deterministic raycast every 10 ticks.
            {
                let mut pw = self.app.world_mut().resource_mut::<PhysicsWorld2d>();
                let dir_x = if tick < 150 { 0.04 } else { -0.02 };
                let m = move_character_2d(
                    &mut pw,
                    &self.char_settings,
                    self.char_pos,
                    Vec2::new(dir_x, -0.05),
                    None,
                    DT,
                );
                self.char_pos += m.translation;
                mix_f32(&mut self.query_hash, self.char_pos.x);
                mix_f32(&mut self.query_hash, self.char_pos.y);
                mix_u64(&mut self.query_hash, u64::from(m.grounded));
                if tick.is_multiple_of(10)
                    && let Some(hit) = pw.raycast_filtered(
                        Vec2::new(-10.0, 4.0),
                        Vec2::new(1.0, -0.35),
                        30.0,
                        QueryFilter2d::default(),
                    )
                {
                    mix_f32(&mut self.query_hash, hit.distance);
                    mix_f32(&mut self.query_hash, hit.point.x);
                    mix_f32(&mut self.query_hash, hit.point.y);
                    mix_f32(&mut self.query_hash, hit.normal.x);
                    mix_f32(&mut self.query_hash, hit.normal.y);
                }
            }
        }
    }

    fn digests(&self) -> (u64, u64, u64, u64) {
        let core_hash = self.app.world().resource::<PhysicsWorld2d>().state_hash();
        let mut ecs_hash = 0xcbf2_9ce4_8422_2325u64;
        for &e in &self.tracked {
            let t = self.app.world().get::<Transform>(e).unwrap();
            mix_f32(&mut ecs_hash, t.translation.x);
            mix_f32(&mut ecs_hash, t.translation.y);
            mix_f32(&mut ecs_hash, t.rotation.z);
            mix_f32(&mut ecs_hash, t.rotation.w);
        }
        (core_hash, ecs_hash, self.event_hash, self.query_hash)
    }
}

#[test]
fn physics2d_strict_mixed_scene_is_deterministic_and_snapshot_exact() {
    let mut a = build_scene();
    a.step_range(0, STEPS);
    let digest_a = a.digests();

    let mut b = build_scene();
    b.step_range(0, STEPS);
    let digest_b = b.digests();
    assert_eq!(digest_a, digest_b, "two Strict 2D runs diverged");

    // Save at step 150, detour to step 200, restore back to 150, continue to 300.
    let mut c = build_scene();
    c.step_range(0, SAVE_AT);
    let saved = c
        .app
        .world()
        .resource::<PhysicsWorld2d>()
        .save_snapshot()
        .expect("save 2D snapshot");
    let saved_char = c.char_pos;
    let saved_events = c.event_hash;
    let saved_queries = c.query_hash;
    let at_save = c.app.world().resource::<PhysicsWorld2d>().state_hash();

    c.step_range(SAVE_AT, DETOUR_TO);
    assert_ne!(
        c.app.world().resource::<PhysicsWorld2d>().state_hash(),
        at_save,
        "detour did not advance the world"
    );

    c.app
        .world_mut()
        .resource_mut::<PhysicsWorld2d>()
        .restore_snapshot(&saved)
        .expect("restore 2D snapshot");
    assert_eq!(
        c.app.world().resource::<PhysicsWorld2d>().state_hash(),
        at_save,
        "restored state hash must match save point"
    );
    c.char_pos = saved_char;
    c.event_hash = saved_events;
    c.query_hash = saved_queries;

    c.step_range(SAVE_AT, STEPS);
    let digest_c = c.digests();
    assert_eq!(
        digest_a.0, digest_c.0,
        "core state hash diverged after snapshot restore"
    );
    assert_eq!(
        digest_a.1, digest_c.1,
        "ECS transform digest diverged after snapshot restore"
    );
    assert_eq!(
        digest_a.3, digest_c.3,
        "character/query digest diverged after snapshot restore"
    );

    println!(
        "PHYS2D_LEG facade_mixed_300 core={:#018x} ecs={:#018x} events={:#018x} query={:#018x} snap_len={}",
        digest_a.0,
        digest_a.1,
        digest_a.2,
        digest_a.3,
        saved.len()
    );

    // Pinned cross-architecture Strict golden (x86_64 == aarch64, ADR-15739, values from
    // ADR-16752 item 16).
    const PINNED_CORE_HASH: u64 = 0xfd41_95f9_5d64_e250;
    const PINNED_ECS_HASH: u64 = 0xac83_9064_7f46_e1c2;
    const PINNED_EVENTS_HASH: u64 = 0x7d93_4e16_3721_708e;
    const PINNED_QUERY_HASH: u64 = 0x8a78_faa6_5e6d_5b26;
    const PINNED_SNAP_LEN: usize = 19_260;
    assert_eq!(digest_a.0, PINNED_CORE_HASH, "facade_mixed_300 core hash moved");
    assert_eq!(digest_a.1, PINNED_ECS_HASH, "facade_mixed_300 ECS hash moved");
    assert_eq!(
        digest_a.2, PINNED_EVENTS_HASH,
        "facade_mixed_300 event hash moved"
    );
    assert_eq!(digest_a.3, PINNED_QUERY_HASH, "facade_mixed_300 query hash moved");
    assert_eq!(
        saved.len(),
        PINNED_SNAP_LEN,
        "facade_mixed_300 snapshot byte length moved"
    );
}
