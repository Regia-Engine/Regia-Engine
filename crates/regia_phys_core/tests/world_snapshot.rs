// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for solver-world snapshots, state hashing, rollback, cross-platform byte
//! identity, bit-flip sensitivity, hostile-input robustness, validating recording and command-log
//! capture (ADR-14304).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::mesh::{Mesh, MeshData};
use regia_phys_core::linalg::Transform;
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::narrow::{Capsule, Sphere};
use regia_phys_core::snap;
use regia_phys_core::state::{self, DetReadLimits, DetStateError, SnapshotRing, SnapshotRingSettings};
use regia_phys_core::world_snapshot::{
    RecordedWorld, SECTION_TAGS, TAG_BODIES, TAG_CONTACTS, TAG_GRAPH, TAG_ISLANDS, TAG_PAIRS,
    TAG_SOLVER_SETS, TAG_STEP, TAG_WORLD_DEF, WORLD_SNAPSHOT_VERSION, WorldCapture, WorldRecorder,
    parse_sections,
};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Mode, Quaternion, Shape, ShapeDef, StateHash, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

// -------------------------------------------------------------------------------------------------
// Deterministic helpers and the four acceptance scenes
// -------------------------------------------------------------------------------------------------

struct Lcg(u64);

impl Lcg {
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn unit_f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32)
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit_f32()
    }
}

/// An octahedron hull (6 vertices, 8 triangular faces), exercising non-box half-edge hulls.
fn make_octahedron(r: f32) -> Hull {
    let points = [
        Vec3::new(r, 0.0, 0.0),
        Vec3::new(-r, 0.0, 0.0),
        Vec3::new(0.0, r, 0.0),
        Vec3::new(0.0, -r, 0.0),
        Vec3::new(0.0, 0.0, r),
        Vec3::new(0.0, 0.0, -r),
    ];
    let tris: [[u32; 3]; 8] = [
        [0, 2, 4],
        [4, 2, 1],
        [1, 2, 5],
        [5, 2, 0],
        [4, 3, 0],
        [1, 3, 4],
        [5, 3, 1],
        [0, 3, 5],
    ];
    Hull::from_triangles(&points, &tris).expect("valid octahedron hull")
}

fn add_ground_plane(world: &mut World) -> BodyId {
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap()
}

/// Scene 1: the 20-box stack (static ground box + 20 dynamic unit cubes, sleeping off so contacts
/// stay active through step 600).
fn scene_box_stack(mode: Mode) -> World {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });
    let mut ys = vec![-0.5f32];
    for i in 0..20 {
        ys.push(0.5 + i as f32 * 0.999 - 0.001);
    }
    for (i, y) in ys.into_iter().enumerate() {
        let body_type = if i == 0 {
            BodyType::Static
        } else {
            BodyType::Dynamic
        };
        let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
        shape.density = 1000.0;
        shape.material.friction = 0.6;
        world
            .create_body(&BodyDef::new(body_type, Vec3::new(0.0, y, 0.0), shape))
            .unwrap();
    }
    world
}

/// Scene 2: a 100-body pile of mixed shapes (spheres, capsules, cuboids, convex octahedron hulls,
/// plus a kinematic pusher) falling onto a static plane.
fn scene_mixed_pile_100(mode: Mode) -> World {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    });
    add_ground_plane(&mut world);
    let mut rng = Lcg(0x0001_0002_0003_0004);
    let octa = make_octahedron(0.45);
    for k in 0..100usize {
        let layer = k / 10;
        let ix = (k % 10) % 5;
        let iz = (k % 10) / 5;
        let x = (ix as f32 - 2.0) * 1.15 + rng.range(-0.1, 0.1);
        let z = (iz as f32 - 0.5) * 1.15 + rng.range(-0.1, 0.1);
        let y = 0.6 + layer as f32 * 1.15;
        let geom = match k % 4 {
            0 => Shape::Sphere(Sphere {
                center: Vec3::ZERO,
                radius: 0.42,
            }),
            1 => Shape::Capsule(Capsule {
                center1: Vec3::new(0.0, -0.25, 0.0),
                center2: Vec3::new(0.0, 0.25, 0.0),
                radius: 0.28,
            }),
            2 => Shape::cuboid(0.4, 0.35, 0.45),
            _ => Shape::Hull(octa.clone()),
        };
        let mut shape = ShapeDef::new(geom);
        shape.material.friction = 0.5;
        shape.material.restitution = if k.is_multiple_of(5) { 0.3 } else { 0.0 };
        shape.material.rolling_resistance = 0.15;
        let mut def = BodyDef::new(BodyType::Dynamic, Vec3::new(x, y, z), shape);
        def.rotation = Quaternion::new(
            Vec3::new(rng.range(-0.2, 0.2), rng.range(-0.2, 0.2), rng.range(-0.2, 0.2)),
            1.0,
        )
        .normalize();
        def.linear_velocity = Vec3::new(rng.range(-0.4, 0.4), 0.0, rng.range(-0.4, 0.4));
        world.create_body(&def).unwrap();
    }
    // One kinematic body sweeping gently beside the pile.
    let mut kin = BodyDef::new(
        BodyType::Kinematic,
        Vec3::new(-5.0, 0.5, 0.0),
        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
    );
    kin.linear_velocity = Vec3::new(0.5, 0.0, 0.0);
    world.create_body(&kin).unwrap();
    world
}

/// Scene 3: islands fall asleep (two separate resting stacks) and are woken mid-run by a moving
/// probe body.
fn scene_sleep_and_wake(mode: Mode) -> World {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    });
    add_ground_plane(&mut world);
    for stack_x in [-2.5f32, 2.5] {
        for i in 0..4 {
            let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
            shape.material.friction = 0.6;
            world
                .create_body(&BodyDef::new(
                    BodyType::Dynamic,
                    Vec3::new(stack_x, 0.5 + i as f32 * 0.999, 0.0),
                    shape,
                ))
                .unwrap();
        }
    }
    world
}

/// Scripted action hook for Scene 3: after islands sleep (~step 100), launch a probe at step 180
/// to wake the left stack, and wake the right stack with an impulse at step 360.
fn scene_sleep_and_wake_action(world: &mut World, step: u64) {
    if step == 180 {
        let mut shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.45));
        shape.material.rolling_resistance = 0.2;
        let mut probe = BodyDef::new(BodyType::Dynamic, Vec3::new(-6.0, 0.5, 0.0), shape);
        probe.linear_velocity = Vec3::new(4.5, 0.0, 0.0);
        world.create_body(&probe).unwrap();
    } else if step == 360 {
        // Body 5 is the base box of the second stack (index 0 is ground, 1..=4 stack 1, 5..=8 stack 2).
        let base_right = (0..world.body_count()).nth(5).unwrap();
        // Trigger wake by creating a fast body hitting stack 2.
        let _ = base_right;
        let mut shape = ShapeDef::new(Shape::cuboid(0.4, 0.4, 0.4));
        shape.material.friction = 0.6;
        let mut hitter = BodyDef::new(BodyType::Dynamic, Vec3::new(5.5, 0.6, 0.0), shape);
        hitter.linear_velocity = Vec3::new(-4.0, 0.0, 0.0);
        world.create_body(&hitter).unwrap();
    }
}

/// Scene 4: dynamic body creation during the run.
fn scene_dynamic_creation(mode: Mode) -> World {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    });
    add_ground_plane(&mut world);
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.5, 0.0),
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        ))
        .unwrap();
    world
}

fn scene_dynamic_creation_action(world: &mut World, step: u64) {
    if matches!(step, 1 | 3 | 7 | 15 | 50 | 120 | 250 | 305 | 400 | 520) {
        let idx = (step % 7) as f32;
        let geom = match step % 3 {
            0 => Shape::cuboid(0.4, 0.4, 0.4),
            1 => Shape::sphere(Vec3::ZERO, 0.4),
            _ => Shape::capsule(Vec3::new(0.0, -0.25, 0.0), Vec3::new(0.0, 0.25, 0.0), 0.25),
        };
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new((idx - 3.0) * 0.45, 3.5 + 0.2 * idx, (idx - 3.0) * 0.2),
            ShapeDef::new(geom),
        );
        def.linear_velocity = Vec3::new(0.3 * (idx - 3.0), -1.0, 0.0);
        world.create_body(&def).unwrap();
    }
}

/// Run a scene straight for `total_steps`, recording `(step, state_hash)` after every step and
/// capturing snapshots at `snapshot_steps`. Then verify restore into (a) the same world and (b) a
/// fresh world for `re_steps` steps from every snapshot, plus save-restore-save byte identity.
fn verify_restore_and_restep(
    name: &str,
    build: fn(Mode) -> World,
    action: fn(&mut World, u64),
    snapshot_steps: &[u64],
    re_steps: u64,
) {
    let max_snap = snapshot_steps.iter().copied().max().unwrap_or(0);
    let total_steps = max_snap + re_steps;

    let mut straight = build(Mode::Strict);
    let mut hashes = Vec::with_capacity(total_steps as usize + 1);
    hashes.push(straight.state_hash());

    let mut saved: Vec<(u64, Vec<u8>)> = Vec::new();
    // Also verify step 0 save-restore-save identity.
    let s0 = straight.save_snapshot().expect("save step 0");
    let (_, w0): (u64, World) = state::restore(&s0).expect("restore step 0");
    assert_eq!(
        w0.save_snapshot().expect("resave step 0"),
        s0,
        "{name} step 0 bytes"
    );

    for step in 1..=total_steps {
        action(&mut straight, step);
        straight.step(DT);
        hashes.push(straight.state_hash());
        if snapshot_steps.contains(&step) {
            let bytes = straight.save_snapshot().expect("save snapshot");
            saved.push((step, bytes));
        }
    }
    straight.validate().expect("straight validate");

    // Reuse one world across restores for part (a) ("restore into the same world").
    let mut reused = build(Mode::Strict);
    for _ in 0..5 {
        reused.step(DT);
    }

    for (snap_step, bytes) in saved {
        // Acceptance #3: save -> restore -> save gives identical bytes (framed and unframed).
        let (tick_b, mut fresh): (u64, World) = state::restore(&bytes).expect("restore fresh");
        assert_eq!(tick_b, snap_step, "{name} fresh tick");
        assert_eq!(fresh.step_count(), snap_step, "{name} fresh step_count");
        assert_eq!(
            fresh.state_hash(),
            hashes[snap_step as usize],
            "{name} fresh hash at {snap_step}"
        );
        fresh.validate().expect("fresh validate");
        assert_eq!(
            fresh.save_snapshot().expect("resave fresh"),
            bytes,
            "{name} step {snap_step}: save->restore->save framed bytes differ"
        );
        let raw1 = state::to_bytes(&fresh).expect("raw 1");
        let raw_loaded: World = state::from_bytes(&raw1, DetReadLimits::DEFAULT).expect("raw load");
        assert_eq!(
            state::to_bytes(&raw_loaded).expect("raw 2"),
            raw1,
            "{name} step {snap_step}: save->restore->save raw bytes differ"
        );

        // Part (a): restore into the same (already-stepped) world.
        let tick_a = reused.restore_snapshot(&bytes).expect("restore into same world");
        assert_eq!(tick_a, snap_step, "{name} reused tick");
        assert_eq!(
            reused.state_hash(),
            hashes[snap_step as usize],
            "{name} reused hash at {snap_step}"
        );
        reused.validate().expect("reused validate");
        assert_eq!(
            reused.save_snapshot().expect("resave reused"),
            bytes,
            "{name} step {snap_step}: reused save bytes differ"
        );

        // Re-step both restored worlds for `re_steps` and compare every single step's hash.
        for offset in 1..=re_steps {
            let step = snap_step + offset;
            action(&mut reused, step);
            reused.step(DT);
            action(&mut fresh, step);
            fresh.step(DT);
            let expected = hashes[step as usize];
            assert_eq!(
                reused.state_hash(),
                expected,
                "{name}: same-world restore from step {snap_step} diverged at step {step}"
            );
            assert_eq!(
                fresh.state_hash(),
                expected,
                "{name}: fresh-world restore from step {snap_step} diverged at step {step}"
            );
        }
        reused.validate().expect("reused final validate");
        fresh.validate().expect("fresh final validate");
    }
}

// -------------------------------------------------------------------------------------------------
// Acceptance #1 & #3: Restore and re-step across 4 scenes + save-restore-save byte identity
// -------------------------------------------------------------------------------------------------

#[test]
fn acceptance_1_restore_and_restep_20_box_stack() {
    verify_restore_and_restep("20-box-stack", scene_box_stack, |_, _| {}, &[1, 7, 300], 300);
}

#[test]
fn acceptance_1_restore_and_restep_100_mixed_pile() {
    verify_restore_and_restep(
        "100-mixed-pile",
        scene_mixed_pile_100,
        |_, _| {},
        &[1, 7, 300],
        300,
    );
}

#[test]
fn acceptance_1_restore_and_restep_sleep_and_wake() {
    // Verify the scene actually sleeps and wakes before checking restore parity.
    let mut probe = scene_sleep_and_wake(Mode::Strict);
    let mut saw_sleep = false;
    let mut saw_wake = false;
    for step in 1..=450 {
        scene_sleep_and_wake_action(&mut probe, step);
        probe.step(DT);
        if step < 180 && probe.awake_body_count() == 0 {
            saw_sleep = true;
        }
        if step > 180 && step < 260 && probe.awake_body_count() > 1 {
            saw_wake = true;
        }
    }
    assert!(
        saw_sleep,
        "sleep-and-wake scene must put islands to sleep before step 180"
    );
    assert!(
        saw_wake,
        "sleep-and-wake scene must wake sleeping islands after probe launch"
    );

    verify_restore_and_restep(
        "sleep-and-wake",
        scene_sleep_and_wake,
        scene_sleep_and_wake_action,
        &[1, 7, 300],
        300,
    );
}

#[test]
fn acceptance_1_restore_and_restep_dynamic_creation() {
    verify_restore_and_restep(
        "dynamic-creation",
        scene_dynamic_creation,
        scene_dynamic_creation_action,
        &[1, 7, 300],
        300,
    );
}

/// Scene 5: mesh and compound state. A static 12 x 12 m grid mesh carries a dynamic three-box L
/// compound, a box and a sphere; a static compound (a grid-mesh child and a box child) carries a
/// second sphere and a box. Snapshots then hold child-indexed contacts, multi-manifold mesh pairs
/// and mesh contact caches.
fn scene_mesh_and_compound(mode: Mode) -> World {
    scene_mesh_and_compound_ids(mode).0
}

/// [`scene_mesh_and_compound`] plus its body ids in creation order: mesh ground, static compound,
/// L compound, box, sphere, sphere on the compound's mesh child, box on its box child.
fn scene_mesh_and_compound_ids(mode: Mode) -> (World, Vec<BodyId>) {
    let mut ids = Vec::new();
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });
    let grid = MeshData::create_grid(12, 12, 1.0, 1, true).expect("flat 1 m mesh");
    let grid = Arc::new(grid);
    ids.push(
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::mesh(Mesh::from_data(Arc::clone(&grid)))),
            ))
            .unwrap(),
    );
    let static_compound = Compound::new(vec![
        CompoundChild::new(
            Shape::cuboid(0.5, 0.5, 0.5),
            Transform::from_translation(Vec3::new(-2.0, 0.5, 0.0)),
        ),
        CompoundChild::new(
            Shape::mesh(Mesh::from_data(Arc::clone(&grid))),
            Transform::from_translation(Vec3::new(0.0, 0.25, 0.0)),
        ),
    ])
    .expect("static compound");
    ids.push(
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::new(0.0, 0.0, 20.0),
                ShapeDef::new(Shape::compound(static_compound)),
            ))
            .unwrap(),
    );
    let l_shape = Compound::new(vec![
        CompoundChild::new(Shape::cuboid(0.5, 0.5, 0.5), Transform::IDENTITY),
        CompoundChild::new(
            Shape::cuboid(0.5, 0.5, 0.5),
            Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
        ),
        CompoundChild::new(
            Shape::cuboid(0.5, 0.5, 0.5),
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
        ),
    ])
    .expect("L compound");
    let mut l_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-1.0, 0.9, 0.0),
        ShapeDef::new(Shape::compound(l_shape)),
    );
    l_def.angular_velocity = Vec3::new(0.0, 0.4, 0.0);
    ids.push(world.create_body(&l_def).unwrap());
    let dynamics = [
        (
            Vec3::new(2.5, 0.7, 1.0),
            Shape::cuboid(0.5, 0.5, 0.5),
            Vec3::new(0.6, 0.0, 0.0),
        ),
        (
            Vec3::new(1.0, 0.6, -2.0),
            Shape::sphere(Vec3::ZERO, 0.4),
            Vec3::new(1.2, 0.0, 0.3),
        ),
        (
            Vec3::new(1.5, 0.9, 20.0),
            Shape::sphere(Vec3::ZERO, 0.4),
            Vec3::new(-0.8, 0.0, 0.0),
        ),
        (
            Vec3::new(-2.0, 1.7, 20.0),
            Shape::cuboid(0.4, 0.4, 0.4),
            Vec3::ZERO,
        ),
    ];
    for (pos, shape, vel) in dynamics {
        let mut def = BodyDef::new(BodyType::Dynamic, pos, ShapeDef::new(shape));
        def.linear_velocity = vel;
        ids.push(world.create_body(&def).unwrap());
    }
    (world, ids)
}

#[test]
fn acceptance_1_restore_and_restep_mesh_and_compound() {
    // The scene must reach compound child contacts and mesh contacts before the checked steps.
    let (mut probe, ids) = scene_mesh_and_compound_ids(Mode::Strict);
    for _ in 0..20 {
        probe.step(DT);
    }
    let l_contacts = probe.contacts_between(ids[2], ids[0]);
    assert!(
        l_contacts
            .iter()
            .any(|(child, _, m)| *child >= 0 && !m.is_empty()),
        "L compound must touch the mesh ground through child contacts"
    );
    let on_mesh_child = probe.contacts_between(ids[5], ids[1]);
    assert!(
        on_mesh_child
            .iter()
            .any(|(_, child, m)| *child == 1 && !m.is_empty()),
        "sphere must touch the static compound's mesh child"
    );

    verify_restore_and_restep(
        "mesh-and-compound",
        scene_mesh_and_compound,
        |_, _| {},
        &[1, 20, 45],
        60,
    );
}

// -------------------------------------------------------------------------------------------------
// Acceptance #2: Rollback loop (100 rollbacks of 10 ticks each, then finish scene)
// -------------------------------------------------------------------------------------------------

#[test]
fn acceptance_2_rollback_loop_100_times() {
    const ROLLBACKS: u64 = 100;
    const DEPTH: u64 = 10;
    const END_STEP: u64 = 250;

    let mut straight = scene_mixed_pile_100(Mode::Strict);
    let mut straight_hashes = Vec::with_capacity(END_STEP as usize + 1);
    straight_hashes.push(straight.state_hash());
    for _ in 1..=END_STEP {
        straight.step(DT);
        straight_hashes.push(straight.state_hash());
    }

    let mut ring = SnapshotRing::new(SnapshotRingSettings {
        capacity_ticks: 32,
        every: 1,
        max_bytes: 32 << 20,
    })
    .unwrap();
    let mut world = scene_mixed_pile_100(Mode::Strict);
    ring.record(0, &world).unwrap();

    // Advance to step 10 first so N - 10 exists.
    for step in 1..=DEPTH {
        world.step(DT);
        assert_eq!(world.state_hash(), straight_hashes[step as usize]);
        ring.record(step, &world).unwrap();
    }

    // 100 consecutive rollbacks: at step N (11..=110), restore N - 10, re-step 10, verify hash.
    for n in (DEPTH + 1)..=(DEPTH + ROLLBACKS) {
        world.step(DT);
        let hash_before_rb = world.state_hash();
        assert_eq!(
            hash_before_rb, straight_hashes[n as usize],
            "pre-rollback step {n}"
        );
        ring.record(n, &world).unwrap();

        let target_tick = n - DEPTH;
        let snap = ring.at(target_tick).expect("checkpoint in ring").to_vec();
        let restored_tick = world.restore_snapshot(&snap).expect("rollback restore");
        assert_eq!(restored_tick, target_tick);
        assert_eq!(world.state_hash(), straight_hashes[target_tick as usize]);

        for k in 1..=DEPTH {
            world.step(DT);
            assert_eq!(
                world.state_hash(),
                straight_hashes[(target_tick + k) as usize],
                "rollback #{n} diverged at step {}",
                target_tick + k
            );
        }
        assert_eq!(world.state_hash(), hash_before_rb);
    }

    // Continue from step 110 to END_STEP and verify every hash matches the straight run.
    for step in (DEPTH + ROLLBACKS + 1)..=END_STEP {
        world.step(DT);
        assert_eq!(
            world.state_hash(),
            straight_hashes[step as usize],
            "post-rollback continuation diverged at step {step}"
        );
    }
    world.validate().unwrap();
}

// -------------------------------------------------------------------------------------------------
// Acceptance #4: Cross-platform snapshot fixture (x86_64 <-> aarch64 under qemu-user)
// -------------------------------------------------------------------------------------------------

/// Small deterministic mixed-shape scene for cross-platform snapshot verification.
fn cross_platform_scene(mode: Mode) -> World {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    });
    add_ground_plane(&mut world);
    // Box resting on ground.
    let mut box_shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
    box_shape.density = 1000.0;
    box_shape.material.friction = 0.6;
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.5, 0.0),
            box_shape.clone(),
        ))
        .unwrap();
    // Second box on top of the first.
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.05, 1.5, 0.0),
            box_shape,
        ))
        .unwrap();
    // Sphere rolling toward the boxes.
    let mut sph = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4));
    sph.material.rolling_resistance = 0.15;
    let mut sph_def = BodyDef::new(BodyType::Dynamic, Vec3::new(-1.4, 0.4, 0.0), sph);
    sph_def.linear_velocity = Vec3::new(2.0, 0.0, 0.0);
    world.create_body(&sph_def).unwrap();
    // Tilted capsule nearby.
    let cap = ShapeDef::new(Shape::capsule(
        Vec3::new(0.0, -0.3, 0.0),
        Vec3::new(0.0, 0.3, 0.0),
        0.25,
    ));
    let mut cap_def = BodyDef::new(BodyType::Dynamic, Vec3::new(1.2, 0.7, 0.2), cap);
    cap_def.rotation = Quaternion::new(Vec3::new(0.0, 0.0, 0.25), 0.968_245_8).normalize();
    world.create_body(&cap_def).unwrap();
    // Non-box convex hull (octahedron).
    let hull_shape = ShapeDef::new(Shape::Hull(make_octahedron(0.4)));
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.6, 1.3),
            hull_shape,
        ))
        .unwrap();
    world
}

/// Checked-in snapshot written on x86_64 at step 30 of `cross_platform_scene`, format version 4.
/// `REGIA_BLESS_WORLD_SNAPSHOT=1` rewrites it; only an intended format or solver-order change may do so.
const X86_SNAPSHOT_FIXTURE: &[u8] = include_bytes!("data/world_snapshot_v4.bin");

/// The same scene at step 30 in format version 3 (no mesh-cache source pose), kept to prove the
/// previous layout is refused rather than misread.
const X86_SNAPSHOT_FIXTURE_V3: &[u8] = include_bytes!("data/world_snapshot_v3.bin");
const XPLAT_SNAPSHOT_V3_FNV1A: u64 = 0x7a1b_fc33_d90e_3820;

/// The same scene at step 30 in format version 2, kept to prove an older snapshot is refused.
const X86_SNAPSHOT_FIXTURE_V2: &[u8] = include_bytes!("data/world_snapshot_v1.bin");
const XPLAT_SNAPSHOT_V2_FNV1A: u64 = 0xcdbf_5e54_b9d1_e086;

// Locked cross-platform goldens for `cross_platform_scene` (written on x86_64, verified on aarch64).
// ADR-15062: the fixture is the `(R * I) * Rᵀ` world inertia order (ADR-14732). The previous
// byte pin matched the other association. The previous state-hash constants did not match
// that fixture.
const XPLAT_SNAPSHOT_FNV1A: u64 = 0x0be7_a651_9101_42ae;
const XPLAT_HASH_30: u64 = 0x92ff_8bd8_aaa4_e8f8;
const XPLAT_HASH_31: u64 = 0xc463_1475_298c_1f49;
const XPLAT_HASH_60: u64 = 0x389c_0d57_9c49_b72f;
const XPLAT_HASH_90: u64 = 0xbf16_5b77_101a_3597;

#[test]
fn acceptance_4_cross_platform_snapshot_restore_and_byte_identity() {
    // Build fresh on this architecture and step to 30.
    let mut local = cross_platform_scene(Mode::Strict);
    for _ in 0..30 {
        local.step(DT);
    }
    let local_bytes = local.save_snapshot().expect("save local");
    let local_fnv = snap::fnv1a(&local_bytes);
    let h30_local = local.state_hash();
    // The bless switch only rewrites the checked-in fixture; it never feeds simulation input.
    #[allow(clippy::disallowed_methods)]
    let bless = std::env::var_os("REGIA_BLESS_WORLD_SNAPSHOT").as_deref() == Some(std::ffi::OsStr::new("1"));
    if bless {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/world_snapshot_v4.bin");
        std::fs::write(path, &local_bytes).expect("write blessed fixture");
        println!("BLESSED {path} fnv={local_fnv:#018x} len={}", local_bytes.len());
        return;
    }

    // Restore the checked-in x86_64 snapshot fixture and continue to step 90.
    let (tick, mut restored): (u64, World) =
        state::restore(X86_SNAPSHOT_FIXTURE).expect("restore x86_64 fixture");
    assert_eq!(tick, 30);
    restored.validate().expect("validate restored fixture");
    let h30_restored = restored.state_hash();
    restored.step(DT);
    let h31 = restored.state_hash();
    for _ in 32..=60 {
        restored.step(DT);
    }
    let h60 = restored.state_hash();
    for _ in 61..=90 {
        restored.step(DT);
    }
    let h90 = restored.state_hash();

    println!(
        "PLATFORM LEGS: world_snapshot_cross_platform fnv={local_fnv:#018x} len={} h30={h30_restored:#018x} h31={h31:#018x} h60={h60:#018x} h90={h90:#018x}",
        local_bytes.len()
    );

    assert_eq!(
        local_bytes, X86_SNAPSHOT_FIXTURE,
        "snapshot bytes differ from x86_64 fixture"
    );
    assert_eq!(
        local_fnv, XPLAT_SNAPSHOT_FNV1A,
        "snapshot byte hash moved: {local_fnv:#018x}"
    );
    assert_eq!(h30_local, h30_restored);
    assert_eq!(h30_restored, XPLAT_HASH_30, "h30 moved: {h30_restored:#018x}");
    assert_eq!(h31, XPLAT_HASH_31, "h31 moved: {h31:#018x}");
    assert_eq!(h60, XPLAT_HASH_60, "h60 moved: {h60:#018x}");
    assert_eq!(h90, XPLAT_HASH_90, "h90 moved: {h90:#018x}");
}

#[test]
fn format_version_2_snapshot_is_refused() {
    assert_eq!(
        snap::fnv1a(X86_SNAPSHOT_FIXTURE_V2),
        XPLAT_SNAPSHOT_V2_FNV1A,
        "the version 2 fixture must stay byte-identical"
    );
    assert!(matches!(
        state::restore::<World>(X86_SNAPSHOT_FIXTURE_V2),
        Err(DetStateError::BadVersion { .. })
    ));
}

#[test]
fn format_version_3_snapshot_is_refused() {
    assert_eq!(
        snap::fnv1a(X86_SNAPSHOT_FIXTURE_V3),
        XPLAT_SNAPSHOT_V3_FNV1A,
        "the version 3 fixture must stay byte-identical"
    );
    assert!(matches!(
        state::restore::<World>(X86_SNAPSHOT_FIXTURE_V3),
        Err(DetStateError::BadVersion { .. })
    ));
}

// -------------------------------------------------------------------------------------------------
// Acceptance #5: The hash sees every saved field (bit flip in every byte of every section)
// -------------------------------------------------------------------------------------------------

/// Builds a world that populates all 8 sections richly: sleeping and awake sets, freed contact,
/// island and solver-set ids, touching and non-touching contacts, multi-point manifolds, SAT and
/// simplex caches, and all 4 shape kinds.
fn rich_world_all_sections() -> World {
    let mut world = scene_sleep_and_wake(Mode::Strict);
    // Add a capsule, sphere, octahedron hull and kinematic body so every shape & body type exists.
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.5, 2.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4)),
        ))
        .unwrap();
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 1.3, 2.0),
            ShapeDef::new(Shape::capsule(
                Vec3::new(0.0, -0.25, 0.0),
                Vec3::new(0.0, 0.25, 0.0),
                0.25,
            )),
        ))
        .unwrap();
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.6, -2.0),
            ShapeDef::new(Shape::Hull(make_octahedron(0.45))),
        ))
        .unwrap();
    let mut kin = BodyDef::new(
        BodyType::Kinematic,
        Vec3::new(-4.0, 0.5, 2.0),
        ShapeDef::new(Shape::cuboid(0.4, 0.4, 0.4)),
    );
    kin.linear_velocity = Vec3::new(0.5, 0.0, 0.0);
    world.create_body(&kin).unwrap();

    // Step until stacks fall asleep, then launch the probe so we have BOTH awake and sleeping
    // solver sets AND freed ids in contact/island/set pools.
    for step in 1..=215 {
        scene_sleep_and_wake_action(&mut world, step);
        world.step(DT);
    }
    world.validate().unwrap();
    assert!(world.sleeping_set_count() >= 1, "need at least one sleeping set");
    assert!(world.awake_body_count() >= 1, "need awake bodies");
    assert!(world.touching_contact_count() >= 1, "need touching contacts");
    world
}

#[test]
fn acceptance_5_hash_sees_every_saved_field_in_every_section() {
    let world = rich_world_all_sections();
    let original_hash = world.state_hash();
    let body = state::to_bytes(&world).expect("to_bytes");
    let (version, sections) = parse_sections(&body).expect("parse_sections");
    assert_eq!(version, WORLD_SNAPSHOT_VERSION);
    let tags: Vec<[u8; 4]> = sections.iter().map(|s| s.tag).collect();
    assert_eq!(tags.as_slice(), SECTION_TAGS.as_slice());

    // Flip bit 0 of EVERY byte in the body (header + every section header + every section payload).
    // Bit 0 never maps +0.0 to -0.0 (the f32 sign bit is bit 7 of byte 3), so every saved field
    // must either change StateHash or cause load() to return an error.
    let mut errors_by_section = [0usize; 8];
    let mut hash_changes_by_section = [0usize; 8];

    for byte_idx in 0..body.len() {
        let mut mutated = body.clone();
        mutated[byte_idx] ^= 0x01;
        let sec_idx = sections
            .iter()
            .position(|s| byte_idx >= s.header_offset && byte_idx < s.payload_end());
        match state::from_bytes::<World>(&mutated, DetReadLimits::DEFAULT) {
            Err(_) => {
                if let Some(i) = sec_idx {
                    errors_by_section[i] += 1;
                }
            }
            Ok(loaded) => {
                assert_ne!(
                    loaded.state_hash(),
                    original_hash,
                    "bit 0 flip at byte {byte_idx} (section {:?}) loaded cleanly with UNCHANGED StateHash!",
                    sec_idx.map(|i| std::str::from_utf8(&SECTION_TAGS[i]).unwrap())
                );
                if let Some(i) = sec_idx {
                    hash_changes_by_section[i] += 1;
                }
            }
        }
    }

    // Verify every single one of the 8 sections had non-empty coverage.
    for (i, sec) in sections.iter().enumerate() {
        assert!(sec.payload_len > 0, "section {:?} is empty", sec.tag);
        assert_eq!(
            errors_by_section[i] + hash_changes_by_section[i],
            8 + sec.payload_len,
            "every byte of section {:?} must be accounted for",
            sec.tag
        );
    }
}

// -------------------------------------------------------------------------------------------------
// Acceptance #6: Robustness (truncation, oversized, unknown versions, out-of-range indices, fuzz)
// -------------------------------------------------------------------------------------------------

#[test]
fn acceptance_6_truncation_trailing_oversized_and_bad_versions() {
    let world = cross_platform_scene(Mode::Strict);
    let framed = world.save_snapshot().expect("save");
    let raw = state::to_bytes(&world).expect("raw");

    // Every prefix truncation of both framed and raw fails without panicking.
    for cut in 0..framed.len() {
        assert!(
            state::restore::<World>(&framed[..cut]).is_err(),
            "framed prefix {cut} unexpectedly loaded"
        );
    }
    for cut in 0..raw.len() {
        assert!(
            state::from_bytes::<World>(&raw[..cut], DetReadLimits::DEFAULT).is_err(),
            "raw prefix {cut} unexpectedly loaded"
        );
    }

    // Trailing bytes refused.
    let mut with_extra = framed.clone();
    with_extra.push(0);
    assert!(matches!(
        state::restore::<World>(&with_extra),
        Err(DetStateError::TrailingBytes { left: 1 })
    ));
    let mut raw_extra = raw.clone();
    raw_extra.push(0);
    assert!(matches!(
        state::from_bytes::<World>(&raw_extra, DetReadLimits::DEFAULT),
        Err(DetStateError::TrailingBytes { left: 1 })
    ));

    // Oversized buffer rejected by limits without reading.
    let tight = DetReadLimits {
        max_bytes: framed.len() - 1,
        max_len: 1024,
    };
    assert!(matches!(
        state::restore_with::<World>(&framed, tight),
        Err(DetStateError::LengthLimit { .. })
    ));

    // Unknown inner version rejected with BadVersion.
    let mut bad_ver = raw.clone();
    bad_ver[0..4].copy_from_slice(&99u32.to_le_bytes());
    assert!(matches!(
        state::from_bytes::<World>(&bad_ver, DetReadLimits::DEFAULT),
        Err(DetStateError::BadVersion {
            found: 99,
            expected: WORLD_SNAPSHOT_VERSION
        })
    ));

    // Unknown outer frame version rejected with BadVersion.
    let mut bad_outer = framed.clone();
    bad_outer[16..20].copy_from_slice(&99u32.to_le_bytes());
    assert!(matches!(
        state::restore::<World>(&bad_outer),
        Err(DetStateError::BadVersion { .. }) | Err(DetStateError::BadHash { .. })
    ));

    // Forged huge lengths in every section must fail cleanly with zero large allocation.
    let (_, sections) = parse_sections(&raw).unwrap();
    for sec in &sections {
        // Forge a u32::MAX payload length in section header.
        let mut forged = raw.clone();
        forged[sec.header_offset + 4..sec.header_offset + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(
            state::from_bytes::<World>(&forged, DetReadLimits::DEFAULT).is_err(),
            "forged payload_len u32::MAX in {:?} loaded",
            sec.tag
        );
        // Forge a u32::MAX sequence count at the start of array sections.
        if matches!(
            sec.tag,
            TAG_BODIES | TAG_CONTACTS | TAG_PAIRS | TAG_ISLANDS | TAG_SOLVER_SETS
        ) && sec.payload_len >= 4
        {
            let mut forged_seq = raw.clone();
            forged_seq[sec.payload_offset..sec.payload_offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(
                state::from_bytes::<World>(&forged_seq, DetReadLimits::DEFAULT).is_err(),
                "forged seq count u32::MAX in {:?} loaded",
                sec.tag
            );
        }
    }

    // Wrong section tag rejected.
    let mut bad_tag = raw.clone();
    bad_tag[sections[2].header_offset..sections[2].header_offset + 4].copy_from_slice(b"XXXX");
    assert!(state::from_bytes::<World>(&bad_tag, DetReadLimits::DEFAULT).is_err());

    // Wrong section count rejected.
    let mut bad_count = raw.clone();
    bad_count[4..8].copy_from_slice(&7u32.to_le_bytes());
    assert!(state::from_bytes::<World>(&bad_count, DetReadLimits::DEFAULT).is_err());

    // Restore failure into an existing world leaves that world completely untouched.
    let mut untouched = cross_platform_scene(Mode::Strict);
    untouched.step(DT);
    let before_hash = untouched.state_hash();
    assert!(untouched.restore_snapshot(&framed[..10]).is_err());
    assert_eq!(untouched.state_hash(), before_hash);
}

#[test]
fn acceptance_6_seeded_random_and_mutated_buffers_never_panic() {
    let mut world = cross_platform_scene(Mode::Strict);
    for _ in 0..20 {
        world.step(DT);
    }
    let raw = state::to_bytes(&world).expect("raw");
    let framed = world.save_snapshot().expect("framed");
    let mut rng = Lcg(0x5eed_f00d_cafe_babe);

    // 2,000 completely random buffers.
    for _ in 0..2000 {
        let len = (rng.next_u64() as usize) % 256;
        let buf: Vec<u8> = (0..len).map(|_| (rng.next_u64() >> 56) as u8).collect();
        let _ = state::restore::<World>(&buf);
        let _ = state::from_bytes::<World>(&buf, DetReadLimits::DEFAULT);
    }

    // 3,000 targeted mutations of valid raw and framed snapshots (corrupting fields, indices,
    // tags, lengths, floats). Any mutation that passes load MUST validate, step without panicking,
    // and round-trip identically.
    for iter in 0..3000 {
        let base = if iter % 3 == 0 { &framed } else { &raw };
        let mut buf = base.clone();
        let ops = 1 + (rng.next_u64() as usize) % 4;
        for _ in 0..ops {
            if buf.is_empty() {
                break;
            }
            let pos = (rng.next_u64() as usize) % buf.len();
            match rng.next_u64() % 5 {
                0 => buf[pos] ^= 1u8 << ((rng.next_u64() % 8) as u8),
                1 => buf[pos] = 0xff,
                2 => buf[pos] = 0x00,
                3 => {
                    let end = (pos + 4).min(buf.len());
                    for b in &mut buf[pos..end] {
                        *b = (rng.next_u64() >> 56) as u8;
                    }
                }
                _ => {
                    buf.truncate(pos);
                }
            }
        }
        if iter % 3 == 0 {
            if let Ok((tick, mut w)) = state::restore::<World>(&buf) {
                w.validate().expect("loaded framed mutation must be valid");
                let re = state::snapshot(&w, tick).expect("resave");
                let (_, w2): (u64, World) = state::restore(&re).expect("reload");
                assert_eq!(state::snapshot(&w2, tick).unwrap(), re);
                w.step(DT);
            }
        } else if let Ok(mut w) = state::from_bytes::<World>(&buf, DetReadLimits::DEFAULT) {
            w.validate().expect("loaded raw mutation must be valid");
            let re = state::to_bytes(&w).expect("resave");
            let w2: World = state::from_bytes(&re, DetReadLimits::DEFAULT).expect("reload");
            assert_eq!(state::to_bytes(&w2).unwrap(), re);
            w.step(DT);
        }
    }
}

#[test]
fn acceptance_6_explicit_out_of_range_indices_and_cycles_refused() {
    let mut world = cross_platform_scene(Mode::Strict);
    for _ in 0..20 {
        world.step(DT);
    }
    let raw = state::to_bytes(&world).expect("raw");
    let (_, sections) = parse_sections(&raw).unwrap();

    // Helper: replace section payload bytes and test load returns Err.
    let expect_err = |tag: [u8; 4], patch: &dyn Fn(&mut Vec<u8>)| {
        let sec = sections.iter().find(|s| s.tag == tag).unwrap();
        let mut payload = raw[sec.payload_offset..sec.payload_end()].to_vec();
        patch(&mut payload);
        let mut out = Vec::with_capacity(raw.len());
        out.extend_from_slice(&raw[..sec.header_offset]);
        out.extend_from_slice(&tag);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        out.extend_from_slice(&raw[sec.payload_end()..]);
        assert!(
            state::from_bytes::<World>(&out, DetReadLimits::DEFAULT).is_err(),
            "corrupted section {:?} unexpectedly loaded",
            std::str::from_utf8(&tag).unwrap()
        );
    };

    // STEP: out-of-range split_island_id (bytes 8..12 of STEP payload).
    expect_err(TAG_STEP, &|p| p[8..12].copy_from_slice(&999i32.to_le_bytes()));

    // WDEF: NaN gravity and excessive substeps.
    expect_err(TAG_WORLD_DEF, &|p| {
        p[0..4].copy_from_slice(&f32::NAN.to_bits().to_le_bytes());
    });
    expect_err(TAG_WORLD_DEF, &|p| {
        let len = p.len();
        p[len - 5..len - 1].copy_from_slice(&100_000u32.to_le_bytes());
    });

    // PAIR: duplicate / unsorted pair key.
    expect_err(TAG_PAIRS, &|p| {
        if p.len() >= 20 {
            let first = p[4..12].to_vec();
            p[12..20].copy_from_slice(&first);
        }
    });

    // SSET: delete all solver sets (violates mandatory sets 0..3).
    expect_err(TAG_SOLVER_SETS, &|p| {
        p.clear();
        p.extend_from_slice(&0u32.to_le_bytes()); // 0 sets
        p.extend_from_slice(&0u32.to_le_bytes()); // 0 free
        p.extend_from_slice(&0i32.to_le_bytes()); // next 0
    });

    // GRPH: inject an untrimmed trailing 0 word in color 0 bitset.
    expect_err(TAG_GRAPH, &|p| {
        // Byte 0 is force_overflow; bytes 1..5 are color 0 bitset word count.
        let mut rebuilt = vec![p[0]];
        let word_count = u32::from_le_bytes([p[1], p[2], p[3], p[4]]);
        rebuilt.extend_from_slice(&(word_count + 1).to_le_bytes());
        let end_words = 5 + (word_count as usize) * 8;
        rebuilt.extend_from_slice(&p[5..end_words]);
        rebuilt.extend_from_slice(&0u64.to_le_bytes());
        rebuilt.extend_from_slice(&p[end_words..]);
        *p = rebuilt;
    });

    // BODY: corrupt first body's set_index to 9999.
    expect_err(TAG_BODIES, &|p| {
        // Payload: body_count (4), alive (1), type_tag (4), set_index (4) at offset 9.
        p[9..13].copy_from_slice(&9999i32.to_le_bytes());
    });

    // CONT: corrupt first contact's body_a id to 9999.
    expect_err(TAG_CONTACTS, &|p| {
        // Payload: count (4), alive (1), set_index (4), color_index (4), local_index (4), edge0.body_id (4) at offset 17.
        p[17..21].copy_from_slice(&9999i32.to_le_bytes());
    });

    // ISLD: corrupt first island's set_index to 9999.
    expect_err(TAG_ISLANDS, &|p| {
        // Payload: count (4), alive (1), set_index (4) at offset 5.
        p[5..9].copy_from_slice(&9999i32.to_le_bytes());
    });
}

// -------------------------------------------------------------------------------------------------
// Acceptance #8: Mode::Fast restores a Mode::Strict snapshot and continues with Strict hashes
// -------------------------------------------------------------------------------------------------

#[test]
fn acceptance_8_fast_restores_strict_snapshot_and_matches_strict_hashes() {
    let mut strict = scene_mixed_pile_100(Mode::Strict);
    let mut snaps = Vec::new();
    let mut hashes = Vec::new();
    for step in 1..=600u64 {
        strict.step(DT);
        hashes.push(strict.state_hash());
        if matches!(step, 1 | 7 | 300) {
            snaps.push((step, strict.save_snapshot().expect("strict save")));
        }
    }

    // Verify Strict and Fast also produce identical snapshot bytes.
    let mut fast_fresh_run = scene_mixed_pile_100(Mode::Fast);
    for _ in 0..7 {
        fast_fresh_run.step(DT);
    }
    assert_eq!(
        fast_fresh_run.save_snapshot().unwrap(),
        snaps[1].1,
        "Mode::Fast and Mode::Strict must write identical snapshot bytes"
    );

    let mut fast_reused = World::new(WorldDef {
        mode: Mode::Fast,
        ..WorldDef::default()
    });

    for (snap_step, bytes) in snaps {
        let (tick, mut fast_from_strict) =
            World::restore_with_mode(&bytes, Mode::Fast).expect("restore_with_mode Fast");
        assert_eq!(tick, snap_step);
        assert_eq!(fast_from_strict.def().mode, Mode::Fast);
        assert_eq!(fast_from_strict.state_hash(), hashes[(snap_step - 1) as usize]);

        let tick2 = fast_reused
            .restore_snapshot(&bytes)
            .expect("restore into existing Fast world");
        assert_eq!(tick2, snap_step);
        assert_eq!(fast_reused.def().mode, Mode::Fast);
        assert_eq!(fast_reused.state_hash(), hashes[(snap_step - 1) as usize]);

        for offset in 1..=300u64 {
            let step = snap_step + offset;
            fast_from_strict.step(DT);
            fast_reused.step(DT);
            let expected = hashes[(step - 1) as usize];
            assert_eq!(
                fast_from_strict.state_hash(),
                expected,
                "Mode::Fast fresh restore from {snap_step} diverged at {step}"
            );
            assert_eq!(
                fast_reused.state_hash(),
                expected,
                "Mode::Fast reused restore from {snap_step} diverged at {step}"
            );
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Validating recorder (Jolt StateRecorder shape) + Acceptance #9: Ordered command log & capture
// -------------------------------------------------------------------------------------------------

#[test]
fn validating_recorder_passes_on_replay_and_pinpoints_divergence_section() {
    let mut world = cross_platform_scene(Mode::Strict);
    let snap0 = world.save_snapshot().unwrap();
    let mut recorder = WorldRecorder::new();
    for _ in 0..30 {
        world.step(DT);
        recorder.capture(&world).unwrap();
    }
    assert_eq!(recorder.len(), 30);

    // Rewind and validate: every step matches byte for byte.
    recorder.set_validating(true);
    let (_, mut replay): (u64, World) = state::restore(&snap0).unwrap();
    for _ in 0..30 {
        replay.step(DT);
        recorder.capture(&replay).expect("validating replay must match");
    }

    // Now plant a velocity perturbation on step 10 and verify the recorder pinpoints the BODY section.
    recorder.set_validating(true);
    let (_, mut diverged): (u64, World) = state::restore(&snap0).unwrap();
    for step in 1..=30 {
        if step == 10 {
            diverged.set_linear_velocity(
                {
                    let mut tmp = World::new(WorldDef::default());
                    let id = tmp
                        .create_body(&BodyDef::new(
                            BodyType::Dynamic,
                            Vec3::ZERO,
                            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
                        ))
                        .unwrap();
                    // Body index 1 is the first dynamic box; create a dummy body 0 + 1 to obtain id 1.
                    let _ = id;
                    tmp.create_body(&BodyDef::new(
                        BodyType::Dynamic,
                        Vec3::new(10.0, 0.0, 0.0),
                        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
                    ))
                    .unwrap()
                },
                Vec3::new(0.0, 1.0, 0.0),
            );
        }
        diverged.step(DT);
        if step < 10 {
            recorder.validate_world(&diverged).expect("clean before step 10");
        } else {
            let mismatch = recorder
                .validate_world(&diverged)
                .expect_err("must report mismatch at step 10");
            assert_eq!(mismatch.entry_index, 9);
            assert_eq!(mismatch.expected_tick, 10);
            assert_eq!(mismatch.found_tick, 10);
            assert_eq!(mismatch.section, Some(TAG_BODIES));
            break;
        }
    }
}

#[test]
fn acceptance_9_command_log_and_capture_replay_to_identical_hashes() {
    let base = World::new(WorldDef::default());
    let mut rec = RecordedWorld::start(base).expect("start recording");
    rec.checkpoint();

    let _ground = rec
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    let box_id = rec
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.5, 0.0),
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        ))
        .unwrap();
    let kin_id = rec
        .create_body(&BodyDef::new(
            BodyType::Kinematic,
            Vec3::new(-3.0, 0.5, 0.0),
            ShapeDef::new(Shape::cuboid(0.4, 0.4, 0.4)),
        ))
        .unwrap();
    rec.checkpoint();

    for step in 1..=120u64 {
        if step == 40 {
            rec.set_linear_velocity(box_id, Vec3::new(1.5, 2.0, 0.0)).unwrap();
            rec.set_angular_velocity(box_id, Vec3::new(0.0, 0.5, -0.3))
                .unwrap();
        }
        if step == 50 {
            rec.set_target_transform(
                kin_id,
                Transform::from_translation(Vec3::new(-2.8, 0.5, 0.0)),
                DT,
                true,
            )
            .unwrap();
        }
        if step == 70 {
            rec.wake_body(box_id).unwrap();
        }
        if step == 80 {
            let mut drop = BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(0.0, 3.0, 0.0),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4)),
            );
            drop.linear_velocity = Vec3::new(0.0, -1.0, 0.0);
            rec.create_body(&drop).unwrap();
        }
        rec.step(DT).unwrap();
        if matches!(step, 1 | 40 | 80 | 120) {
            rec.checkpoint();
        }
    }

    let final_hash = rec.world().state_hash();
    let capture = rec.into_capture();

    // Serialize and reload the capture bundle via DetState.
    let capture_bytes = state::snapshot(&capture, 120).expect("save capture");
    let (tick, loaded_capture): (u64, WorldCapture) =
        state::restore(&capture_bytes).expect("restore capture");
    assert_eq!(tick, 120);
    assert_eq!(loaded_capture, capture);
    assert_eq!(state::snapshot(&loaded_capture, 120).unwrap(), capture_bytes);

    // Replay in both Mode::Strict and Mode::Fast: both must verify all checkpoints and match.
    let replayed_strict = loaded_capture.replay(Mode::Strict).expect("replay strict");
    let replayed_fast = loaded_capture.replay(Mode::Fast).expect("replay fast");
    assert_eq!(replayed_strict.state_hash(), final_hash);
    assert_eq!(replayed_fast.state_hash(), final_hash);
    replayed_strict.validate().unwrap();
    replayed_fast.validate().unwrap();

    // Tampering with a checkpoint hash must fail replay cleanly.
    let mut bad_cp = loaded_capture;
    bad_cp.checkpoints.last_mut().unwrap().state_hash ^= 1;
    assert!(bad_cp.replay(Mode::Strict).is_err());
}
