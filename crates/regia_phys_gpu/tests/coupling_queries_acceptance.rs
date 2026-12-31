// SPDX-License-Identifier: MPL-2.0
//! Tier-1 GPU physics coupling and batched query acceptance tests 1–8
//! (`docs/specs/146-gpu-physics.md` §§ 5, 6, 8; ADR-15690, ADR-16922).
//!
//! Fixed steps and counters only: no wall-clock assertions, no sleep synchronization, and no
//! golden images.

use std::sync::Mutex;

use regia_phys_core::linalg::Vec3;
use regia_phys_core::state::{DetState, DetWriter};
use regia_phys_core::{BodyDef, BodyId, BodyType, Mode, Shape, ShapeDef, World, WorldDef};
use regia_phys_gpu::agent;
use regia_phys_gpu::gpu::GpuPhysicsDevice;
use regia_phys_gpu::{
    BODY_TYPE_KINEMATIC, BroadphaseConfig, CpuImpulse, GpuPhysicsError, GpuPhysicsMode, GpuPhysicsTier,
    OverlapQuery, OverlapVolume, PickerConfig, QueryHitSource, QueryResults, QueryShape, QueryToken,
    REASON_LOCKSTEP_REFUSED, RayQuery, RequestedMode, ShapeCastQuery, SolverConfig, WorldAuthority,
    overlap_batch_oracle, ray_batch_oracle, shape_cast_batch_oracle,
};
use serde_json::json;

/// Serialize GPU device tests so concurrent Vulkan instance/device churn does not contend.
static GPU_LOCK: Mutex<()> = Mutex::new(());

fn fast_world(gravity: Vec3) -> World {
    World::new(WorldDef {
        mode: Mode::Fast,
        gravity,
        substeps: 1,
        ..WorldDef::default()
    })
}

fn snapshot_bytes(world: &World) -> Vec<u8> {
    let mut writer = DetWriter::new();
    DetState::save(world, &mut writer);
    match writer.into_bytes() {
        Ok(bytes) => bytes,
        Err(err) => panic!("DetWriter::into_bytes failed: {err}"),
    }
}

fn open_forced_gpu_tier(world: &World, picker: PickerConfig) -> GpuPhysicsTier {
    let dev = match GpuPhysicsDevice::open() {
        Ok(dev) => dev,
        Err(err) => panic!("GpuPhysicsDevice::open failed: {err}"),
    };
    let mut tier = GpuPhysicsTier::with_gpu_device(WorldAuthority::for_core_world(world), picker, dev);
    if let Err(err) = tier.set_mode(world, RequestedMode::Gpu) {
        panic!("set_mode(Gpu) failed: {err}");
    }
    tier
}

/// Acceptance test 1: Kinematic obstacle from the core store.
///
/// - A CPU body with a nonzero velocity uploaded as a kinematic obstacle keeps its uploaded pose
///   after GPU integrate (`flags.body_type == BODY_TYPE_KINEMATIC`, `inv_mass == 0`, `move_counts == 0`).
/// - A GPU dynamic sphere overlapping it gains a velocity away from it.
/// - The CPU body's velocity in `regia_phys_core::World` is unchanged in that same step.
/// - A body already simulated by the GPU tier is not uploaded twice as an obstacle.
/// - A GPU dynamic sphere dropped onto a kinematic CPU box settles and rests on top of it.
#[test]
fn gpu_body_rests_on_kinematic_cpu_obstacle() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    // Part A: overlapping kinematic CPU body with nonzero velocity + no double upload.
    let mut world = fast_world(Vec3::ZERO);
    let mut cpu_obs_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    );
    cpu_obs_def.linear_velocity = Vec3::new(3.0, 0.0, 0.0);
    let cpu_obs_id = match world.create_body(&cpu_obs_def) {
        Ok(id) => id,
        Err(err) => panic!("create cpu obstacle: {err:?}"),
    };
    let cpu_obs_gen = world.body_generation(cpu_obs_id).unwrap_or(0);

    let gpu_sphere_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.75, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    );
    let gpu_sphere_id = match world.create_body(&gpu_sphere_def) {
        Ok(id) => id,
        Err(err) => panic!("create gpu sphere: {err:?}"),
    };
    let gpu_sphere_gen = world.body_generation(gpu_sphere_id).unwrap_or(0);

    let mut tier = open_forced_gpu_tier(&world, PickerConfig::discrete_default());
    let s_dyn = match tier.tag_body(&world, gpu_sphere_id, gpu_sphere_gen) {
        Ok(s) => s,
        Err(err) => panic!("tag gpu sphere: {err}"),
    };

    // Syncing both the GPU-owned sphere and the CPU obstacle must NOT upload the GPU sphere twice.
    let sync_report = match tier.sync_cpu_obstacles(
        &world,
        &[(gpu_sphere_id, gpu_sphere_gen), (cpu_obs_id, cpu_obs_gen)],
    ) {
        Ok(r) => r,
        Err(err) => panic!("sync_cpu_obstacles: {err}"),
    };
    assert_eq!(
        sync_report.skipped_gpu_owned, 1,
        "GPU-simulated body must not upload twice"
    );
    assert_eq!(sync_report.uploaded, 1);
    assert_eq!(
        tier.occupied_slot_count(),
        2,
        "must have exactly 2 slots (no duplicate)"
    );

    let s_obs = tier.host().side_table.slot_of(cpu_obs_id, cpu_obs_gen);
    assert_eq!(tier.host().flags[s_obs as usize].body_type, BODY_TYPE_KINEMATIC);
    assert_eq!(tier.host().inv_mass_inertia[s_obs as usize].data, [0.0; 4]);

    let cpu_vel_before = world.linear_velocity(cpu_obs_id);
    let solver_cfg = SolverConfig {
        iterations: 6,
        compliance: 0.0,
        friction: 0.0,
        ..SolverConfig::default()
    };
    if let Err(err) = tier.step_gpu_frame(&world, 1.0 / 60.0, 1, BroadphaseConfig::default(), solver_cfg) {
        panic!("step_gpu_frame: {err}");
    }

    let soa = match tier.readback_soa(&world) {
        Ok(s) => s,
        Err(err) => panic!("readback_soa: {err}"),
    };
    assert_eq!(
        soa.move_counts[s_obs as usize], 0,
        "kinematic obstacle must skip GPU integrate"
    );
    assert_eq!(
        soa.position[s_obs as usize].data,
        [0.0, 0.0, 0.0, 0.0],
        "kinematic obstacle must keep uploaded pose after GPU integrate"
    );
    assert_eq!(
        soa.inv_mass_inertia[s_obs as usize].data, [0.0; 4],
        "kinematic obstacle inverse mass must be zero"
    );
    assert!(
        soa.linear_velocity[s_dyn as usize].data[1] > 0.1,
        "overlapping GPU sphere must gain +Y velocity away from obstacle, got {:?}",
        soa.linear_velocity[s_dyn as usize].data
    );
    assert_eq!(
        world.linear_velocity(cpu_obs_id),
        cpu_vel_before,
        "CPU obstacle velocity must be unchanged in the producing step"
    );

    // Part B: GPU dynamic sphere settles and rests on top of a kinematic CPU box under gravity.
    let mut rest_world = fast_world(Vec3::new(0.0, -9.81, 0.0));
    let platform_id = match rest_world.create_body(&BodyDef::new(
        BodyType::Kinematic,
        Vec3::new(0.0, 0.0, 0.0),
        ShapeDef::new(Shape::cuboid(3.0, 0.5, 3.0)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create platform: {err:?}"),
    };
    let platform_gen = rest_world.body_generation(platform_id).unwrap_or(0);
    let ball_id = match rest_world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 1.25, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create ball: {err:?}"),
    };
    let ball_gen = rest_world.body_generation(ball_id).unwrap_or(0);

    let mut rest_tier = open_forced_gpu_tier(&rest_world, PickerConfig::discrete_default());
    let s_ball = match rest_tier.tag_body(&rest_world, ball_id, ball_gen) {
        Ok(s) => s,
        Err(err) => panic!("tag ball: {err}"),
    };
    if let Err(err) = rest_tier.register_cpu_obstacle(&rest_world, platform_id, platform_gen) {
        panic!("register platform obstacle: {err}");
    }
    let rest_solver = SolverConfig {
        iterations: 8,
        compliance: 0.0,
        friction: 0.5,
        ..SolverConfig::default()
    };
    for _ in 0..90 {
        if let Err(err) = rest_tier.upload_cpu_obstacles(&rest_world) {
            panic!("upload_cpu_obstacles: {err}");
        }
        if let Err(err) = rest_tier.step_gpu_frame(
            &rest_world,
            1.0 / 60.0,
            2,
            BroadphaseConfig::default(),
            rest_solver,
        ) {
            panic!("step_gpu_frame: {err}");
        }
    }
    let rest_soa = match rest_tier.readback_soa(&rest_world) {
        Ok(s) => s,
        Err(err) => panic!("readback_soa: {err}"),
    };
    let ball_y = rest_soa.position[s_ball as usize].data[1];
    assert!(
        (ball_y - 1.0).abs() < 0.08,
        "GPU sphere must rest on kinematic CPU box top (y=0.5 + r=0.5 = 1.0), got y={ball_y}"
    );
}

/// Acceptance test 2: Impulses arrive one frame late via the impulse ring and `take_impulses`.
///
/// Calling `apply_gpu_impulses` inside the producing step returns `ResultsNotReady` and leaves
/// the CPU body velocity unchanged; after advancing one step, `take_impulses` returns the record
/// stamped with the producing frame, and applying it updates the CPU body's velocity.
#[test]
fn gpu_impulses_arrive_one_frame_late() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut world = fast_world(Vec3::ZERO);
    let cpu_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create cpu body: {err:?}"),
    };
    let cpu_gen = world.body_generation(cpu_id).unwrap_or(0);

    let mut gpu_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.75, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    );
    gpu_def.linear_velocity = Vec3::new(0.0, -4.0, 0.0);
    let gpu_id = match world.create_body(&gpu_def) {
        Ok(id) => id,
        Err(err) => panic!("create gpu body: {err:?}"),
    };
    let gpu_gen = world.body_generation(gpu_id).unwrap_or(0);

    let mut tier = open_forced_gpu_tier(&world, PickerConfig::discrete_default());
    if let Err(err) = tier.tag_body(&world, gpu_id, gpu_gen) {
        panic!("tag gpu body: {err}");
    }
    if let Err(err) = tier.register_cpu_obstacle(&world, cpu_id, cpu_gen) {
        panic!("register cpu obstacle: {err}");
    }

    let solver_cfg = SolverConfig {
        iterations: 6,
        compliance: 0.0,
        friction: 0.0,
        ..SolverConfig::default()
    };
    // Step 0 (producing step): contact occurs on frame 0.
    let producing_frame = tier.frame_counter();
    assert_eq!(producing_frame, 0);
    if let Err(err) = tier.step_gpu_frame(&world, 1.0 / 60.0, 1, BroadphaseConfig::default(), solver_cfg) {
        panic!("step 0: {err}");
    }

    // Inside producing step: take_impulses has not delivered frame 0 yet.
    let same_frame_batch = match tier.take_impulses(&world) {
        Ok(b) => b,
        Err(err) => panic!("take_impulses on producing step: {err}"),
    };
    assert!(
        same_frame_batch.impulses.is_empty(),
        "impulses must not arrive during the producing step"
    );

    // Calling apply_gpu_impulses inside the producing step is rejected with ResultsNotReady
    // and leaves CPU velocity unchanged.
    let same_frame_rec = CpuImpulse {
        cpu_body: cpu_id,
        generation: cpu_gen,
        impulse: [0.0, -2.0, 0.0],
        point: [0.0, 0.5, 0.0],
        frame: producing_frame,
    };
    assert_eq!(
        tier.apply_gpu_impulses(&mut world, &[same_frame_rec]),
        Err(GpuPhysicsError::ResultsNotReady),
        "applying impulse inside producing step must be rejected with ResultsNotReady"
    );
    assert_eq!(
        world.linear_velocity(cpu_id),
        Vec3::ZERO,
        "CPU velocity must remain unchanged during producing step"
    );

    // Advance by one step (frame 1): frame 0's impulse batch becomes ready one frame late.
    if let Err(err) = tier.step_gpu_frame(&world, 1.0 / 60.0, 1, BroadphaseConfig::default(), solver_cfg) {
        panic!("step 1: {err}");
    }

    let batch = match tier.take_impulses(&world) {
        Ok(b) => b,
        Err(err) => panic!("take_impulses after step 1: {err}"),
    };
    assert_eq!(
        batch.frame, producing_frame,
        "batch.frame must match producing step"
    );
    assert!(
        !batch.impulses.is_empty(),
        "expected at least one kinematic impulse record one frame late"
    );
    for rec in &batch.impulses {
        assert_eq!(rec.cpu_body, cpu_id);
        assert_eq!(rec.generation, cpu_gen);
        assert_eq!(rec.frame, producing_frame);
        assert!(
            rec.impulse[1] < 0.0,
            "equal-and-opposite impulse on lower CPU obstacle must point -Y, got {:?}",
            rec.impulse
        );
    }

    // Applying is the game's choice: take_impulses alone does NOT mutate CPU velocity.
    assert_eq!(
        world.linear_velocity(cpu_id),
        Vec3::ZERO,
        "take_impulses must not mutate CPU world before explicit apply_gpu_impulses"
    );

    let report = match tier.apply_gpu_impulses(&mut world, &batch.impulses) {
        Ok(r) => r,
        Err(err) => panic!("apply_gpu_impulses on next frame: {err}"),
    };
    assert!(report.applied >= 1);
    assert_eq!(report.dropped_stale, 0);
    assert!(
        world.linear_velocity(cpu_id).y < -0.05,
        "CPU body velocity must reflect applied -Y impulse on following step, got {:?}",
        world.linear_velocity(cpu_id)
    );
}

/// Acceptance test 3: Strict, detsim, and partner-game sim worlds refuse coupling and queries
/// with `lockstep_refused`, leave CPU velocity unchanged, report status mode `off`, and allocate
/// zero GPU buffers.
#[test]
fn gpu_physics_refuses_lockstep_world_without_buffers() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let make_world = |mode: Mode| -> (World, BodyId, u32) {
        let mut w = World::new(WorldDef {
            mode,
            ..WorldDef::default()
        });
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 1.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        );
        def.linear_velocity = Vec3::new(1.5, -0.5, 0.25);
        let id = match w.create_body(&def) {
            Ok(id) => id,
            Err(err) => panic!("create body: {err:?}"),
        };
        let generation = w.body_generation(id).unwrap_or(0);
        (w, id, generation)
    };

    let authorities = [
        ("strict", Mode::Strict, WorldAuthority::Strict),
        ("detsim", Mode::Fast, WorldAuthority::detsim()),
        ("partner_game_sim", Mode::Fast, WorldAuthority::partner_game_sim()),
    ];

    for (label, mode, authority) in authorities {
        let (mut world, id, generation) = make_world(mode);
        let vel_before = world.linear_velocity(id);
        let dev = match GpuPhysicsDevice::open() {
            Ok(d) => d,
            Err(err) => panic!("{label}: open device: {err}"),
        };
        let mut tier = GpuPhysicsTier::with_gpu_device(authority, PickerConfig::discrete_default(), dev);

        let st = tier.status(&world);
        assert_eq!(st.mode, GpuPhysicsMode::Off, "{label}");
        assert_eq!(st.reason, REASON_LOCKSTEP_REFUSED, "{label}");
        assert_eq!(st.body_cap, 0, "{label}");

        assert_eq!(
            tier.register_cpu_obstacle(&world, id, generation),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}: register_cpu_obstacle"
        );
        assert_eq!(
            tier.take_impulses(&world),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}: take_impulses"
        );
        let rec = CpuImpulse {
            cpu_body: id,
            generation,
            impulse: [10.0, 0.0, 0.0],
            point: [0.0, 1.0, 0.0],
            frame: 0,
        };
        assert_eq!(
            tier.apply_gpu_impulses(&mut world, &[rec]),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}: apply_gpu_impulses"
        );
        let ray = RayQuery::new([0.0, 1.0, -5.0], [0.0, 0.0, 1.0], 10.0);
        assert_eq!(
            tier.cast_rays(&world, &[ray]),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}: cast_rays"
        );
        let cast = ShapeCastQuery::sphere(0.5, [0.0, 1.0, -5.0], [0.0, 0.0, 10.0]);
        assert_eq!(
            tier.shape_cast_batch(&world, &[cast]),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}: shape_cast_batch"
        );
        let overlap = OverlapQuery::sphere([0.0, 1.0, 0.0], 1.0, 16);
        assert_eq!(
            tier.overlap_batch(&world, &[overlap]),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}: overlap_batch"
        );
        assert_eq!(
            tier.take_results(&world, &QueryToken::from("q_1")),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}: take_results"
        );

        // Agent dispatch also refuses every coupling/query method while status stays mode off.
        let status_val = match agent::dispatch(&mut tier, &world, "gpu_physics.status", &json!({})) {
            Ok(v) => v,
            Err(err) => panic!("{label}: agent status errored: {err}"),
        };
        assert_eq!(status_val["mode"], json!("off"), "{label}");
        assert_eq!(status_val["reason"], json!("lockstep_refused"), "{label}");
        for (method, params) in [
            ("gpu_physics.take_impulses", json!({})),
            (
                "gpu_physics.cast_rays",
                json!({ "rays": [{ "origin": [0.0, 0.0, -5.0], "direction": [0.0, 0.0, 1.0], "max_distance": 10.0 }] }),
            ),
            (
                "gpu_physics.shape_cast_batch",
                json!({ "casts": [{ "shape": { "kind": "sphere", "radius": 0.5 }, "transform": { "position": [0.0, 0.0, -5.0] }, "displacement": [0.0, 0.0, 10.0] }] }),
            ),
            (
                "gpu_physics.overlap_batch",
                json!({ "queries": [{ "sphere": { "center": [0.0, 0.0, 0.0], "radius": 1.0 } }] }),
            ),
            ("gpu_physics.take_results", json!({ "token": "q_1" })),
        ] {
            assert_eq!(
                agent::dispatch(&mut tier, &world, method, &params).err(),
                Some(GpuPhysicsError::LockstepRefused),
                "{label}: agent {method} must refuse with lockstep_refused"
            );
        }

        assert_eq!(
            world.linear_velocity(id),
            vel_before,
            "{label}: CPU velocity must be unchanged"
        );
        assert_eq!(
            tier.buffer_creations(),
            0,
            "{label}: zero GPU buffers may be allocated"
        );
        assert_eq!(
            tier.gpu_query_count(),
            0,
            "{label}: GPU query counter must remain 0"
        );
    }
}

/// Acceptance test 4: Impulse stored for generation 1 is dropped when the body slot is destroyed
/// and recycled to generation 2; applied counter stays 0 and snapshot bytes stay identical.
#[test]
fn gpu_impulse_for_a_despawned_body_is_dropped() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut world = fast_world(Vec3::ZERO);
    // Create and destroy once so the body slot starts at generation 1.
    let gen0_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::ZERO,
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create gen0 body: {err:?}"),
    };
    assert!(world.destroy_body(gen0_id));

    let gen1_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::ZERO,
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create gen1 body: {err:?}"),
    };
    assert_eq!(gen1_id, gen0_id);
    assert_eq!(world.body_generation(gen1_id), Some(1));

    let mut gpu_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.75, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    );
    gpu_def.linear_velocity = Vec3::new(0.0, -3.0, 0.0);
    let gpu_id = match world.create_body(&gpu_def) {
        Ok(id) => id,
        Err(err) => panic!("create gpu body: {err:?}"),
    };
    let gpu_gen = world.body_generation(gpu_id).unwrap_or(0);

    let mut tier = open_forced_gpu_tier(&world, PickerConfig::discrete_default());
    if let Err(err) = tier.tag_body(&world, gpu_id, gpu_gen) {
        panic!("tag gpu body: {err}");
    }
    if let Err(err) = tier.register_cpu_obstacle(&world, gen1_id, 1) {
        panic!("register gen1 obstacle: {err}");
    }

    let solver_cfg = SolverConfig {
        iterations: 6,
        compliance: 0.0,
        friction: 0.0,
        ..SolverConfig::default()
    };
    // Frame 0 produces an impulse for (gen1_id, generation=1).
    if let Err(err) = tier.step_gpu_frame(&world, 1.0 / 60.0, 1, BroadphaseConfig::default(), solver_cfg) {
        panic!("step 0: {err}");
    }
    // Frame 1 advances so frame 0's impulse arrives in the ring.
    if let Err(err) = tier.advance_frame(&world) {
        panic!("advance_frame: {err}");
    }

    // Destroy generation 1 and recycle the exact same BodyId slot to generation 2.
    assert!(world.destroy_body(gen1_id));
    let gen2_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(5.0, 0.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create gen2 body: {err:?}"),
    };
    assert_eq!(gen2_id, gen1_id);
    assert_eq!(world.body_generation(gen2_id), Some(2));

    let snap_before = snapshot_bytes(&world);
    let batch = match tier.take_impulses(&world) {
        Ok(b) => b,
        Err(err) => panic!("take_impulses: {err}"),
    };
    assert!(!batch.impulses.is_empty());
    assert!(batch.impulses.iter().all(|r| r.generation == 1));

    let report = match tier.apply_gpu_impulses(&mut world, &batch.impulses) {
        Ok(r) => r,
        Err(err) => panic!("apply_gpu_impulses: {err}"),
    };
    assert_eq!(
        report.applied, 0,
        "stale generation 1 impulse must NOT be applied"
    );
    assert_eq!(report.dropped_stale as usize, batch.impulses.len());
    assert_eq!(tier.coupling_stats().total_impulses_applied, 0);
    assert_eq!(world.linear_velocity(gen2_id), Vec3::ZERO);
    assert_eq!(
        snapshot_bytes(&world),
        snap_before,
        "dropped stale impulse must not alter core snapshot bytes"
    );
}

/// Acceptance test 5: Core snapshot bytes are identical before and after a GPU contact step
/// (including while impulses sit unread in the ring) and equal with GPU physics on and off.
#[test]
fn core_snapshot_is_equal_with_gpu_physics_on_and_off() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let build_scene = || -> (World, BodyId, u32, BodyId, u32) {
        let mut world = fast_world(Vec3::new(0.0, -9.81, 0.0));
        let cpu_id = match world.create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        )) {
            Ok(id) => id,
            Err(err) => panic!("create cpu body: {err:?}"),
        };
        let cpu_gen = world.body_generation(cpu_id).unwrap_or(0);
        let mut gpu_def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.75, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        );
        gpu_def.linear_velocity = Vec3::new(0.0, -2.0, 0.0);
        let gpu_id = match world.create_body(&gpu_def) {
            Ok(id) => id,
            Err(err) => panic!("create gpu body: {err:?}"),
        };
        let gpu_gen = world.body_generation(gpu_id).unwrap_or(0);
        (world, cpu_id, cpu_gen, gpu_id, gpu_gen)
    };

    // World A: GPU physics OFF (never instantiated or stepped).
    let (world_off, _, _, _, _) = build_scene();
    let snap_off = snapshot_bytes(&world_off);

    // World B: GPU physics ON, contact produces impulses that sit in the ring.
    let (world_on, cpu_id, cpu_gen, gpu_id, gpu_gen) = build_scene();
    let snap_before_gpu = snapshot_bytes(&world_on);
    assert_eq!(snap_before_gpu, snap_off);

    let mut tier = open_forced_gpu_tier(&world_on, PickerConfig::discrete_default());
    if let Err(err) = tier.tag_body(&world_on, gpu_id, gpu_gen) {
        panic!("tag gpu body: {err}");
    }
    if let Err(err) = tier.register_cpu_obstacle(&world_on, cpu_id, cpu_gen) {
        panic!("register cpu obstacle: {err}");
    }

    let solver_cfg = SolverConfig {
        iterations: 6,
        compliance: 0.0,
        friction: 0.0,
        ..SolverConfig::default()
    };
    if let Err(err) = tier.step_gpu_frame(&world_on, 1.0 / 60.0, 1, BroadphaseConfig::default(), solver_cfg) {
        panic!("step 0: {err}");
    }
    assert_eq!(
        snapshot_bytes(&world_on),
        snap_before_gpu,
        "core snapshot must be unchanged right after GPU contact step"
    );

    if let Err(err) = tier.advance_frame(&world_on) {
        panic!("advance_frame: {err}");
    }
    // Impulses are now sitting ready in the ring, unread.
    let snap_with_ring = snapshot_bytes(&world_on);
    assert_eq!(
        snap_with_ring, snap_before_gpu,
        "core snapshot must stay byte-identical while impulses sit in the ring"
    );
    assert_eq!(snap_with_ring, snap_off);

    // Verify impulses really were sitting in the ring.
    let drained = match tier.take_impulses(&world_on) {
        Ok(b) => b,
        Err(err) => panic!("take_impulses: {err}"),
    };
    assert!(
        !drained.impulses.is_empty(),
        "expected impulses sitting in the ring"
    );
    assert_eq!(snapshot_bytes(&world_on), snap_off);
}

/// Acceptance test 6: Batched ray cast against GPU sphere (and mixed shapes) matches CPU oracle,
/// token from frame N is `results_not_ready` on frame N, readable on frame N+1, and a forged or
/// already-consumed token returns `unknown_token`.
#[test]
fn gpu_ray_batch_matches_cpu_oracle() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut world = fast_world(Vec3::ZERO);
    let sphere_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 1.0)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create sphere: {err:?}"),
    };
    let box_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(4.0, 0.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.5, 1.0, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create box: {err:?}"),
    };
    let capsule_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-4.0, 0.0, 0.0),
        ShapeDef::new(Shape::capsule(
            Vec3::new(0.0, -0.5, 0.0),
            Vec3::new(0.0, 0.5, 0.0),
            0.5,
        )),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create capsule: {err:?}"),
    };

    let mut tier = open_forced_gpu_tier(&world, PickerConfig::discrete_default());
    for id in [sphere_id, box_id, capsule_id] {
        let generation = world.body_generation(id).unwrap_or(0);
        if let Err(err) = tier.tag_body(&world, id, generation) {
            panic!("tag body {id:?}: {err}");
        }
    }

    // Run one zero-gravity step so the GPU LBVH is populated for frame N.
    if let Err(err) = tier.step_gpu_frame(
        &world,
        1.0 / 60.0,
        1,
        BroadphaseConfig::default(),
        SolverConfig::default(),
    ) {
        panic!("step_gpu_frame: {err}");
    }

    let rays = vec![
        // Ray 0: starts outside sphere at (0, 0, -5), points through center (0, 0, 0), max_distance 10 -> hits at t=4 (fraction 0.4), normal (0, 0, -1).
        RayQuery::new([0.0, 0.0, -5.0], [0.0, 0.0, 1.0], 10.0),
        // Ray 1: misses everything.
        RayQuery::new([0.0, 10.0, -5.0], [0.0, 0.0, 1.0], 10.0),
        // Ray 2: hits box at x=4 from z=-5 (hits z=-0.5 at t=4.5, fraction 0.45).
        RayQuery::new([4.0, 0.0, -5.0], [0.0, 0.0, 1.0], 10.0),
        // Ray 3: hits capsule at x=-4 from z=-5 (hits z=-0.5 at t=4.5, fraction 0.45).
        RayQuery::new([-4.0, 0.0, -5.0], [0.0, 0.0, 1.0], 10.0),
        // Ray 4: short ray that stops before reaching sphere (max_distance 3.0 < 4.0).
        RayQuery::new([0.0, 0.0, -5.0], [0.0, 0.0, 1.0], 3.0),
        // Ray 5: mask 0 excludes all bodies.
        RayQuery {
            origin: [0.0, 0.0, -5.0],
            direction: [0.0, 0.0, 1.0],
            max_distance: 10.0,
            mask: 0,
        },
    ];

    let token = match tier.cast_rays(&world, &rays) {
        Ok(t) => t,
        Err(err) => panic!("cast_rays: {err}"),
    };

    // Frame N: results are not ready yet.
    assert_eq!(
        tier.take_results(&world, &token),
        Err(GpuPhysicsError::ResultsNotReady),
        "take_results on submission frame must return results_not_ready"
    );
    // Forged token returns unknown_token.
    assert_eq!(
        tier.take_results(&world, &QueryToken::from("forged_token_999")),
        Err(GpuPhysicsError::UnknownToken),
        "forged token must return unknown_token"
    );

    // Advance to frame N+1.
    if let Err(err) = tier.advance_frame(&world) {
        panic!("advance_frame: {err}");
    }

    let results = match tier.take_results(&world, &token) {
        Ok(r) => r,
        Err(err) => panic!("take_results on frame N+1: {err}"),
    };
    let QueryResults::Rays(gpu_hits) = results else {
        panic!("expected QueryResults::Rays");
    };
    let oracle_hits = ray_batch_oracle(
        tier.host(),
        tier.static_bvh_host(),
        tier.static_prims_host(),
        &rays,
    );
    assert_eq!(gpu_hits.len(), oracle_hits.len());

    // Ray 0 specifically hits the GPU sphere at fraction 0.4 with normal (0, 0, -1).
    let hit0 = gpu_hits[0].expect("ray 0 must hit sphere");
    assert_eq!(hit0.source, QueryHitSource::GpuBody);
    assert_eq!(
        hit0.slot,
        Some(
            tier.host()
                .side_table
                .slot_of(sphere_id, world.body_generation(sphere_id).unwrap_or(0))
        )
    );
    assert!(
        (hit0.fraction - 0.4).abs() < 1e-4,
        "expected fraction 0.4, got {}",
        hit0.fraction
    );
    assert!(
        (hit0.normal[2] + 1.0).abs() < 1e-4,
        "expected normal (0,0,-1), got {:?}",
        hit0.normal
    );

    for (idx, (gpu_h, cpu_h)) in gpu_hits.iter().zip(oracle_hits.iter()).enumerate() {
        match (gpu_h, cpu_h) {
            (None, None) => {}
            (Some(g), Some(c)) => {
                assert_eq!(g.source, c.source, "ray {idx}: source mismatch");
                assert_eq!(g.slot, c.slot, "ray {idx}: slot mismatch");
                assert!(
                    (g.fraction - c.fraction).abs() < 1e-3,
                    "ray {idx}: fraction mismatch gpu={} cpu={}",
                    g.fraction,
                    c.fraction
                );
                for k in 0..3 {
                    assert!(
                        (g.normal[k] - c.normal[k]).abs() < 1e-2,
                        "ray {idx}: normal mismatch gpu={:?} cpu={:?}",
                        g.normal,
                        c.normal
                    );
                }
            }
            _ => panic!("ray {idx}: hit/miss mismatch gpu={gpu_h:?} cpu={cpu_h:?}"),
        }
    }

    // Consumed token returns unknown_token on second read.
    assert_eq!(
        tier.take_results(&world, &token),
        Err(GpuPhysicsError::UnknownToken),
        "consumed token must return unknown_token"
    );
}

/// Acceptance test 7: Shape cast and overlap batches match CPU oracle.
///
/// - One overlapping box pair and one separated pair: overlap batch returns only the first.
/// - Shape cast along a displacement that reaches the box returns a hit; a short displacement
///   returns none.
#[test]
fn gpu_shape_and_overlap_batches_match_cpu_oracle() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut world = fast_world(Vec3::ZERO);
    let box_a = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create box_a: {err:?}"),
    };
    let box_b = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(10.0, 0.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create box_b: {err:?}"),
    };

    let mut tier = open_forced_gpu_tier(&world, PickerConfig::discrete_default());
    let slot_a = match tier.tag_body(&world, box_a, world.body_generation(box_a).unwrap_or(0)) {
        Ok(s) => s,
        Err(err) => panic!("tag box_a: {err}"),
    };
    let _slot_b = match tier.tag_body(&world, box_b, world.body_generation(box_b).unwrap_or(0)) {
        Ok(s) => s,
        Err(err) => panic!("tag box_b: {err}"),
    };

    if let Err(err) = tier.step_gpu_frame(
        &world,
        1.0 / 60.0,
        1,
        BroadphaseConfig::default(),
        SolverConfig::default(),
    ) {
        panic!("step_gpu_frame: {err}");
    }

    // Overlap batch: query 0 overlaps box_a only; query 1 sits in empty space between box_a and box_b;
    // query 2 is a sphere overlapping box_a only.
    let overlaps = vec![
        OverlapQuery {
            volume: OverlapVolume::Aabb {
                min: [-0.25, -0.25, -0.25],
                max: [0.75, 0.75, 0.75],
            },
            max_hits: 16,
            mask: u32::MAX,
        },
        OverlapQuery {
            volume: OverlapVolume::Aabb {
                min: [3.0, -0.5, -0.5],
                max: [4.0, 0.5, 0.5],
            },
            max_hits: 16,
            mask: u32::MAX,
        },
        OverlapQuery::sphere([0.75, 0.0, 0.0], 0.5, 16),
    ];

    // Shape cast batch: cast 0 reaches box_a (x=-3 -> x=+1, hits at x=-1, fraction 0.5);
    // cast 1 has a short displacement (x=-3 -> x=-1.5) and returns None.
    let casts = vec![
        ShapeCastQuery {
            shape: QueryShape::Box {
                half_extents: [0.5, 0.5, 0.5],
            },
            position: [-3.0, 0.0, 0.0],
            orientation: [0.0, 0.0, 0.0, 1.0],
            displacement: [4.0, 0.0, 0.0],
            mask: u32::MAX,
        },
        ShapeCastQuery {
            shape: QueryShape::Box {
                half_extents: [0.5, 0.5, 0.5],
            },
            position: [-3.0, 0.0, 0.0],
            orientation: [0.0, 0.0, 0.0, 1.0],
            displacement: [1.5, 0.0, 0.0],
            mask: u32::MAX,
        },
        ShapeCastQuery::sphere(0.5, [10.0, 3.0, 0.0], [0.0, -4.0, 0.0]),
    ];

    let ov_tok = match tier.overlap_batch(&world, &overlaps) {
        Ok(t) => t,
        Err(err) => panic!("overlap_batch: {err}"),
    };
    let sc_tok = match tier.shape_cast_batch(&world, &casts) {
        Ok(t) => t,
        Err(err) => panic!("shape_cast_batch: {err}"),
    };
    assert_eq!(
        tier.take_results(&world, &ov_tok),
        Err(GpuPhysicsError::ResultsNotReady)
    );
    assert_eq!(
        tier.take_results(&world, &sc_tok),
        Err(GpuPhysicsError::ResultsNotReady)
    );

    if let Err(err) = tier.advance_frame(&world) {
        panic!("advance_frame: {err}");
    }

    let ov_res = match tier.take_results(&world, &ov_tok) {
        Ok(r) => r,
        Err(err) => panic!("take overlap results: {err}"),
    };
    let QueryResults::Overlaps(gpu_ov) = ov_res else {
        panic!("expected QueryResults::Overlaps");
    };
    let cpu_ov = overlap_batch_oracle(tier.host(), &overlaps);
    assert_eq!(gpu_ov, cpu_ov, "GPU overlap batch must match CPU oracle");
    assert_eq!(
        gpu_ov[0].slots,
        vec![slot_a],
        "overlapping pair returns only box_a"
    );
    assert!(gpu_ov[1].slots.is_empty(), "separated pair returns empty");
    assert_eq!(gpu_ov[2].slots, vec![slot_a], "sphere overlap returns box_a");

    let sc_res = match tier.take_results(&world, &sc_tok) {
        Ok(r) => r,
        Err(err) => panic!("take shape cast results: {err}"),
    };
    let QueryResults::ShapeCasts(gpu_sc) = sc_res else {
        panic!("expected QueryResults::ShapeCasts");
    };
    let cpu_sc = shape_cast_batch_oracle(
        tier.host(),
        tier.static_bvh_host(),
        tier.static_prims_host(),
        &casts,
    );
    assert_eq!(gpu_sc.len(), cpu_sc.len());

    let hit_reach = gpu_sc[0].expect("shape cast reaching box_a must hit");
    assert_eq!(hit_reach.slot, Some(slot_a));
    assert!(
        (hit_reach.fraction - 0.5).abs() < 1e-2,
        "expected fraction ~0.5, got {}",
        hit_reach.fraction
    );
    assert!(
        gpu_sc[1].is_none(),
        "short displacement shape cast must return None"
    );
    assert!(gpu_sc[2].is_some(), "sphere cast reaching box_b must hit");

    for (idx, (g, c)) in gpu_sc.iter().zip(cpu_sc.iter()).enumerate() {
        match (g, c) {
            (None, None) => {}
            (Some(gh), Some(ch)) => {
                assert_eq!(gh.slot, ch.slot, "shape_cast {idx}: slot mismatch");
                assert!(
                    (gh.fraction - ch.fraction).abs() < 2e-2,
                    "shape_cast {idx}: fraction mismatch gpu={} cpu={}",
                    gh.fraction,
                    ch.fraction
                );
            }
            _ => panic!("shape_cast {idx}: hit/miss mismatch gpu={g:?} cpu={c:?}"),
        }
    }
}

/// Acceptance test 8: Hashed / deterministic ray queries on Strict and detsim worlds stay on the
/// CPU core, do NOT increment the GPU query counter, allocate 0 GPU buffers, and still return the
/// core's exact hit.
#[test]
fn hashed_ray_stays_on_the_cpu() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let cases = [
        ("strict", Mode::Strict, WorldAuthority::Strict),
        ("detsim", Mode::Fast, WorldAuthority::detsim()),
    ];

    for (label, mode, authority) in cases {
        let mut world = World::new(WorldDef {
            mode,
            ..WorldDef::default()
        });
        let target_id = match world.create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 1.0)),
        )) {
            Ok(id) => id,
            Err(err) => panic!("{label}: create body: {err:?}"),
        };

        let dev = match GpuPhysicsDevice::open() {
            Ok(d) => d,
            Err(err) => panic!("{label}: open device: {err}"),
        };
        let tier = GpuPhysicsTier::with_gpu_device(authority, PickerConfig::discrete_default(), dev);

        let ray = RayQuery::new([0.0, 0.0, -5.0], [0.0, 0.0, 1.0], 10.0);
        let hit = match tier.cast_ray_hashed(&world, ray) {
            Ok(Some(h)) => h,
            Ok(None) => panic!("{label}: expected core hit on sphere"),
            Err(err) => panic!("{label}: cast_ray_hashed failed: {err}"),
        };

        assert_eq!(hit.stable_id, target_id.index() as u64, "{label}: wrong hit body");
        assert!(
            (hit.fraction - 0.4).abs() < 1e-4,
            "{label}: expected fraction 0.4, got {}",
            hit.fraction
        );
        assert_eq!(
            tier.gpu_query_count(),
            0,
            "{label}: hashed ray must not increment GPU query counter"
        );
        assert_eq!(
            tier.buffer_creations(),
            0,
            "{label}: hashed ray must allocate zero GPU buffers"
        );
    }
}
