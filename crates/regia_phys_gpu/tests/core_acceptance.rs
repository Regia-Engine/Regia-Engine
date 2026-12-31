// SPDX-License-Identifier: MPL-2.0
//! Tier-1 GPU physics core acceptance tests 1–7 (spec 146, ADR-15690).
//!
//! Fixed steps and counters only: no wall-clock assertions, no sleep synchronization, and no
//! golden images.

use std::sync::Mutex;

use regia_phys_core::geom::hull::greedy_hull;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::state::{DetState, DetWriter};
use regia_phys_core::{BodyDef, BodyId, BodyType, Mode, Shape, ShapeDef, World, WorldDef};
use regia_phys_gpu::agent;
use regia_phys_gpu::gpu::{GpuBudget, GpuPhysicsDevice};
use regia_phys_gpu::{
    AABB_STRIDE, ANGULAR_VELOCITY_STRIDE, BODY_TYPE_DYNAMIC, BODY_TYPE_KINEMATIC, CONVEX_VERTEX_STRIDE,
    FLAGS_STRIDE, GpuPhysicsError, GpuPhysicsMode, GpuPhysicsTier, INV_MASS_INERTIA_STRIDE, INVALID_GPU_SLOT,
    IntegrateBodyInput, IntegrateStepParams, LINEAR_VELOCITY_STRIDE, MAX_INTEGRATE_ULP, ORIENTATION_STRIDE,
    POSITION_STRIDE, PickerConfig, REASON_LOCKSTEP_REFUSED, RequestedMode, SHAPE_KIND_BOX,
    SHAPE_KIND_CAPSULE, SHAPE_KIND_CONVEX, SHAPE_KIND_SPHERE, SHAPE_STRIDE, SLEEP_STATE_ASLEEP,
    SLEEP_STATE_AWAKE, WAKE_FLAG_AWAKE_NEIGHBOR, WAKE_FLAG_KINEMATIC_MOVED, WorldAuthority,
    integrate_body_oracle, ulp_distance_f32,
};
use serde_json::json;

/// Serialize GPU device tests so concurrent Vulkan instance/device churn does not contend.
static GPU_LOCK: Mutex<()> = Mutex::new(());

fn fast_world(gravity: Vec3, substeps: usize) -> World {
    World::new(WorldDef {
        mode: Mode::Fast,
        gravity,
        substeps,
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

/// Builds a valid closed convex hull with exactly `n_verts` vertices (`64` or `65`) that fits
/// inside `regia_phys_core`'s half-edge hull limits (`<= 254` half-edges, `<= 128` faces).
fn make_cylinder_convex_hull(n_verts: usize) -> Hull {
    let bottom_count = n_verts.div_ceil(2);
    let top_count = n_verts - bottom_count;
    let mut pts = Vec::with_capacity(n_verts);
    for k in 0..bottom_count {
        let theta = 2.0 * core::f64::consts::PI * (k as f64) / (bottom_count as f64);
        pts.push([theta.cos(), -0.5, theta.sin()]);
    }
    for k in 0..top_count {
        let theta = 2.0 * core::f64::consts::PI * (k as f64) / (bottom_count as f64);
        pts.push([theta.cos(), 0.5, theta.sin()]);
    }
    let (built, _err) = match greedy_hull(&pts, n_verts, 0.0) {
        Ok(res) => res,
        Err(err) => panic!("greedy_hull failed for {n_verts} vertices: {err:?}"),
    };
    assert_eq!(
        built.vertices.len(),
        n_verts,
        "expected exactly {n_verts} hull vertices"
    );
    let points: Vec<Vec3> = built
        .vertices
        .iter()
        .map(|p| Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32))
        .collect();
    let tris: Vec<[u32; 3]> = built
        .faces
        .iter()
        .map(|f| [f[0] as u32, f[1] as u32, f[2] as u32])
        .collect();
    let hull = match Hull::from_triangles(&points, &tris) {
        Ok(hull) => hull,
        Err(err) => panic!("Hull::from_triangles failed for {n_verts} vertices: {err}"),
    };
    assert_eq!(hull.points.len(), n_verts, "runtime hull vertex count mismatch");
    hull
}

/// Acceptance test 1: Lockstep allocates nothing.
#[test]
fn acceptance_1_lockstep_allocates_nothing() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut strict_world = World::new(WorldDef {
        mode: Mode::Strict,
        ..WorldDef::default()
    });
    let strict_body = match strict_world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 2.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create strict body: {err:?}"),
    };
    let strict_gen = strict_world.body_generation(strict_body).unwrap_or(0);

    let mut fast_base = fast_world(Vec3::new(0.0, -10.0, 0.0), 1);
    let fast_body = match fast_base.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 2.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create fast body: {err:?}"),
    };
    let fast_gen = fast_base.body_generation(fast_body).unwrap_or(0);

    let cases: [(&str, WorldAuthority, &World, BodyId, u32); 3] = [
        (
            "Mode::Strict",
            WorldAuthority::for_core_world(&strict_world),
            &strict_world,
            strict_body,
            strict_gen,
        ),
        (
            "regia_detsim",
            WorldAuthority::detsim(),
            &fast_base,
            fast_body,
            fast_gen,
        ),
        (
            "partner_game_sim",
            WorldAuthority::partner_game_sim(),
            &fast_base,
            fast_body,
            fast_gen,
        ),
    ];

    for (label, authority, world, body_id, generation) in cases {
        let device = match GpuPhysicsDevice::open() {
            Ok(dev) => dev,
            Err(err) => panic!("headless GPU device failed to open: {err}"),
        };
        let dev_counter = device.buffer_creation_counter();
        let before_dev = dev_counter.load(std::sync::atomic::Ordering::Relaxed);
        let mut tier = GpuPhysicsTier::with_gpu_device(authority, PickerConfig::default(), device);

        // Status returns off + lockstep_refused and is NOT an error.
        let status_json = match agent::dispatch(&mut tier, world, "gpu_physics.status", &json!({})) {
            Ok(val) => val,
            Err(err) => panic!("{label}: status must not fail: {err}"),
        };
        assert_eq!(status_json["mode"], json!("off"), "{label}: {status_json}");
        assert_eq!(
            status_json["reason"],
            json!(REASON_LOCKSTEP_REFUSED),
            "{label}: {status_json}"
        );
        assert_eq!(tier.status(world).mode, GpuPhysicsMode::Off);

        // set_mode(gpu) returns lockstep_refused and allocates nothing.
        let err = agent::dispatch(
            &mut tier,
            world,
            "gpu_physics.set_mode",
            &json!({ "mode": "gpu" }),
        )
        .err();
        assert_eq!(err, Some(GpuPhysicsError::LockstepRefused), "{label}");
        assert_eq!(
            err.map(GpuPhysicsError::code),
            Some("lockstep_refused"),
            "{label}"
        );

        // tag_body returns lockstep_refused and allocates nothing.
        let err = agent::dispatch(
            &mut tier,
            world,
            "gpu_physics.tag_body",
            &json!({ "body": body_id.index(), "generation": generation }),
        )
        .err();
        assert_eq!(err, Some(GpuPhysicsError::LockstepRefused), "{label}");

        // untag_body returns lockstep_refused as well.
        let err = agent::dispatch(
            &mut tier,
            world,
            "gpu_physics.untag_body",
            &json!({ "body": body_id.index(), "generation": generation }),
        )
        .err();
        assert_eq!(err, Some(GpuPhysicsError::LockstepRefused), "{label}");

        assert_eq!(
            tier.buffer_creations(),
            0,
            "{label}: tier buffer creation counter must stay 0"
        );
        assert_eq!(
            dev_counter.load(std::sync::atomic::Ordering::Relaxed),
            before_dev,
            "{label}: device buffer creation counter must stay unchanged"
        );
    }
}

/// Acceptance test 2: Isolated integrate matches CPU Fast oracle on this device.
#[test]
fn acceptance_2_isolated_integrate_matches_oracle() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let dt = 1.0_f32 / 60.0_f32;
    let gravity = Vec3::new(0.0, -10.0, 0.0);
    let mut def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(1.25, 5.5, -2.75),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    );
    def.linear_velocity = Vec3::new(2.5, -1.25, 0.75);
    def.angular_velocity = Vec3::new(0.4, -0.6, 0.25);
    def.linear_damping = 0.1;
    def.angular_damping = 0.05;
    def.gravity_scale = 1.0;

    let mut gpu_world = fast_world(gravity, 1);
    let body = match gpu_world.create_body(&def) {
        Ok(id) => id,
        Err(err) => panic!("create sphere: {err:?}"),
    };
    let generation = gpu_world.body_generation(body).unwrap_or(0);

    // Reference CPU Fast world stepped one tick with no contacts and no forces.
    let mut core_world = fast_world(gravity, 1);
    let core_body = match core_world.create_body(&def) {
        Ok(id) => id,
        Err(err) => panic!("create core sphere: {err:?}"),
    };
    core_world.step(dt);

    // Run CPU oracle using the shader's documented f32 operation order.
    let inv_i = gpu_world.inv_inertia_local(body);
    let oracle_input = IntegrateBodyInput {
        position: gpu_world.center_of_mass(body).to_array(),
        orientation: [
            gpu_world.rotation(body).v.x,
            gpu_world.rotation(body).v.y,
            gpu_world.rotation(body).v.z,
            gpu_world.rotation(body).s,
        ],
        linear_velocity: gpu_world.linear_velocity(body).to_array(),
        angular_velocity: gpu_world.angular_velocity(body).to_array(),
        inv_mass: gpu_world.inv_mass(body),
        inv_inertia_body: [inv_i.cx.x, inv_i.cy.y, inv_i.cz.z],
        body_type: BODY_TYPE_DYNAMIC,
        sleep_state: SLEEP_STATE_AWAKE,
        force: [0.0; 3],
        gravity_scale: gpu_world.gravity_scale(body),
        torque: [0.0; 3],
        linear_damping: gpu_world.linear_damping(body),
        angular_damping: gpu_world.angular_damping(body),
        extra_flags: 0,
    };
    let step_params = IntegrateStepParams {
        h: dt,
        inv_dt: 1.0 / dt,
        gravity: gravity.to_array(),
        max_linear_speed: gpu_world.def().max_linear_speed,
    };
    let oracle = integrate_body_oracle(&oracle_input, &step_params);
    assert!(oracle.moved);

    // Confirm CPU oracle matches regia_phys_core Fast world bit-for-bit for this isolated sphere.
    let core_pos = core_world.center_of_mass(core_body).to_array();
    let core_vel = core_world.linear_velocity(core_body).to_array();
    let core_ang = core_world.angular_velocity(core_body).to_array();
    let core_rot = core_world.rotation(core_body);
    let core_q = [core_rot.v.x, core_rot.v.y, core_rot.v.z, core_rot.s];
    assert_eq!(oracle.position.map(f32::to_bits), core_pos.map(f32::to_bits));
    assert_eq!(
        oracle.linear_velocity.map(f32::to_bits),
        core_vel.map(f32::to_bits)
    );
    assert_eq!(
        oracle.angular_velocity.map(f32::to_bits),
        core_ang.map(f32::to_bits)
    );
    assert_eq!(oracle.orientation.map(f32::to_bits), core_q.map(f32::to_bits));

    // Run GPU integrate on this device and verify readback against oracle.
    let device = match GpuPhysicsDevice::open() {
        Ok(dev) => dev,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let adapter_name = device.adapter_line();
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&gpu_world),
        PickerConfig {
            substeps: 1,
            ..PickerConfig::default()
        },
        device,
    );
    if let Err(err) = tier.set_mode(&gpu_world, RequestedMode::Gpu) {
        panic!("set_mode(gpu) on {adapter_name}: {err}");
    }
    let slot = match tier.tag_body(&gpu_world, body, generation) {
        Ok(slot) => slot,
        Err(err) => panic!("tag_body on {adapter_name}: {err}"),
    };
    assert_eq!(slot, 0);
    if let Err(err) = tier.step_integrate_only(&mut gpu_world, dt) {
        panic!("step_integrate_only on {adapter_name}: {err}");
    }
    let readback = match tier.readback_soa(&gpu_world) {
        Ok(rb) => rb,
        Err(err) => panic!("readback_soa on {adapter_name}: {err}"),
    };

    let got_pos = [
        readback.position[0].data[0],
        readback.position[0].data[1],
        readback.position[0].data[2],
    ];
    let got_vel = [
        readback.linear_velocity[0].data[0],
        readback.linear_velocity[0].data[1],
        readback.linear_velocity[0].data[2],
    ];
    let got_ang = [
        readback.angular_velocity[0].data[0],
        readback.angular_velocity[0].data[1],
        readback.angular_velocity[0].data[2],
    ];
    let got_q = readback.orientation[0].data;

    let mut pos_ulp = 0u32;
    let mut vel_ulp = 0u32;
    let mut ang_ulp = 0u32;
    let mut quat_ulp = 0u32;
    for axis in 0..3 {
        let dp = ulp_distance_f32(got_pos[axis], oracle.position[axis]);
        let dv = ulp_distance_f32(got_vel[axis], oracle.linear_velocity[axis]);
        let dw = ulp_distance_f32(got_ang[axis], oracle.angular_velocity[axis]);
        pos_ulp = pos_ulp.max(dp);
        vel_ulp = vel_ulp.max(dv);
        ang_ulp = ang_ulp.max(dw);
        assert!(
            dp <= MAX_INTEGRATE_ULP,
            "device={adapter_name} pos[{axis}] got={} want={} ulp={dp} > {MAX_INTEGRATE_ULP}",
            got_pos[axis],
            oracle.position[axis]
        );
        assert!(
            dv <= MAX_INTEGRATE_ULP,
            "device={adapter_name} vel[{axis}] got={} want={} ulp={dv} > {MAX_INTEGRATE_ULP}",
            got_vel[axis],
            oracle.linear_velocity[axis]
        );
        assert!(
            dw <= MAX_INTEGRATE_ULP,
            "device={adapter_name} ang[{axis}] got={} want={} ulp={dw} > {MAX_INTEGRATE_ULP}",
            got_ang[axis],
            oracle.angular_velocity[axis]
        );
    }
    for (lane, (&got, &want)) in got_q.iter().zip(oracle.orientation.iter()).enumerate() {
        let dq = ulp_distance_f32(got, want);
        quat_ulp = quat_ulp.max(dq);
        assert!(
            dq <= MAX_INTEGRATE_ULP,
            "device={adapter_name} quat[{lane}] got={got} want={want} ulp={dq} > {MAX_INTEGRATE_ULP}",
        );
    }
    assert_eq!(readback.move_counts[0], 1, "device={adapter_name}");
    eprintln!(
        "acceptance_2 device={adapter_name} pos_ulp={pos_ulp} vel_ulp={vel_ulp} ang_ulp={ang_ulp} quat_ulp={quat_ulp}"
    );
}

/// A non-zero force is applied on the first integrate and must not be applied again on the next.
///
/// Damping is zero and gravity is along Y, so the X velocity after the second step has the same
/// bits as after the first. The core accumulated force is zero after the first step, matching
/// `finalize_body`.
#[test]
fn acceptance_force_consumed_after_one_integrate() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let dt = 1.0_f32 / 60.0_f32;
    let gravity = Vec3::new(0.0, -10.0, 0.0);
    let mut def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 2.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    );
    def.linear_damping = 0.0;
    def.angular_damping = 0.0;
    def.gravity_scale = 1.0;

    let mut world = fast_world(gravity, 1);
    let body = match world.create_body(&def) {
        Ok(id) => id,
        Err(err) => panic!("create sphere: {err:?}"),
    };
    let generation = world.body_generation(body).unwrap_or(0);
    let com = world.center_of_mass(body);
    world.apply_force(body, Vec3::new(100.0, 0.0, 0.0), com, true);
    assert_eq!(world.accumulated_force(body), Vec3::new(100.0, 0.0, 0.0));

    let device = match GpuPhysicsDevice::open() {
        Ok(dev) => dev,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let adapter_name = device.adapter_line();
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig {
            substeps: 1,
            ..PickerConfig::default()
        },
        device,
    );
    if let Err(err) = tier.set_mode(&world, RequestedMode::Gpu) {
        panic!("set_mode(gpu) on {adapter_name}: {err}");
    }
    if let Err(err) = tier.tag_body(&world, body, generation) {
        panic!("tag_body on {adapter_name}: {err}");
    }
    if let Err(err) = tier.step_integrate_only(&mut world, dt) {
        panic!("first step_integrate_only on {adapter_name}: {err}");
    }
    assert_eq!(
        world.accumulated_force(body),
        Vec3::ZERO,
        "device={adapter_name}: force must be consumed after the integrate that applied it"
    );
    assert_eq!(world.accumulated_torque(body), Vec3::ZERO);
    let first = match tier.readback_soa(&world) {
        Ok(rb) => rb,
        Err(err) => panic!("readback after first step on {adapter_name}: {err}"),
    };
    let vx1 = first.linear_velocity[0].data[0];
    assert_ne!(
        vx1, 0.0,
        "device={adapter_name}: the X force must change linear velocity"
    );

    if let Err(err) = tier.step_integrate_only(&mut world, dt) {
        panic!("second step_integrate_only on {adapter_name}: {err}");
    }
    let second = match tier.readback_soa(&world) {
        Ok(rb) => rb,
        Err(err) => panic!("readback after second step on {adapter_name}: {err}"),
    };
    let vx2 = second.linear_velocity[0].data[0];
    assert_eq!(
        vx2.to_bits(),
        vx1.to_bits(),
        "device={adapter_name}: vx changed from {vx1} to {vx2}; the force was applied twice"
    );
}

/// Acceptance test 3: Kinematic slot with nonzero velocity is skipped by integrate.
#[test]
fn acceptance_3_kinematic_skip() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut world = fast_world(Vec3::new(0.0, -10.0, 0.0), 1);
    let mut kin_def = BodyDef::new(
        BodyType::Kinematic,
        Vec3::new(3.0, 4.0, 5.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    );
    kin_def.linear_velocity = Vec3::new(12.0, -4.0, 7.0);
    kin_def.angular_velocity = Vec3::new(1.5, -2.0, 0.5);
    let kin_id = match world.create_body(&kin_def) {
        Ok(id) => id,
        Err(err) => panic!("create kinematic: {err:?}"),
    };
    let kin_gen = world.body_generation(kin_id).unwrap_or(0);

    let mut dyn_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 10.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    );
    dyn_def.linear_velocity = Vec3::new(1.0, 0.0, 0.0);
    let dyn_id = match world.create_body(&dyn_def) {
        Ok(id) => id,
        Err(err) => panic!("create dynamic: {err:?}"),
    };
    let dyn_gen = world.body_generation(dyn_id).unwrap_or(0);

    let device = match GpuPhysicsDevice::open() {
        Ok(dev) => dev,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig {
            substeps: 1,
            ..PickerConfig::default()
        },
        device,
    );
    if let Err(err) = tier.set_mode(&world, RequestedMode::Gpu) {
        panic!("set_mode(gpu): {err}");
    }
    let kin_slot = match tier.tag_body(&world, kin_id, kin_gen) {
        Ok(s) => s,
        Err(err) => panic!("tag kinematic: {err}"),
    };
    let dyn_slot = match tier.tag_body(&world, dyn_id, dyn_gen) {
        Ok(s) => s,
        Err(err) => panic!("tag dynamic: {err}"),
    };

    if let Err(err) = tier.step_integrate_only(&mut world, 1.0 / 60.0) {
        panic!("step_integrate_only: {err}");
    }
    let rb = match tier.readback_soa(&world) {
        Ok(rb) => rb,
        Err(err) => panic!("readback: {err}"),
    };

    let ks = kin_slot as usize;
    let ds = dyn_slot as usize;
    assert_eq!(rb.flags[ks].body_type, BODY_TYPE_KINEMATIC);
    assert_eq!(rb.inv_mass_inertia[ks].data[0], 0.0);
    assert_eq!(
        rb.position[ks].data[0..3],
        [3.0, 4.0, 5.0],
        "kinematic slot must keep its uploaded position"
    );
    assert_eq!(
        rb.move_counts[ks], 0,
        "shader moved counter must stay 0 for kinematic slot"
    );
    assert_eq!(rb.flags[ds].body_type, BODY_TYPE_DYNAMIC);
    assert_eq!(rb.move_counts[ds], 1, "dynamic slot must be counted as moved");
    assert_ne!(rb.position[ds].data[0..3], [0.0, 10.0, 0.0]);
}

/// Acceptance test 4: Sleep after threshold duration, wake on uploaded flag, core snapshot unchanged.
#[test]
fn acceptance_4_sleep_wake_and_snapshot_isolation() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let dt = 1.0_f32 / 60.0_f32;
    let mut world = fast_world(Vec3::ZERO, 1);
    let mut def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 1.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    );
    // Non-zero speed strictly below default sleep_threshold (0.05 m/s) so awake steps visibly move.
    def.linear_velocity = Vec3::new(0.02, 0.0, 0.0);
    def.sleep_threshold = 0.05;
    def.enable_sleep = true;
    let body = match world.create_body(&def) {
        Ok(id) => id,
        Err(err) => panic!("create body: {err:?}"),
    };
    let generation = world.body_generation(body).unwrap_or(0);
    let snap_before = snapshot_bytes(&world);

    let device = match GpuPhysicsDevice::open() {
        Ok(dev) => dev,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig {
            substeps: 1,
            ..PickerConfig::default()
        },
        device,
    );
    if let Err(err) = tier.set_mode(&world, RequestedMode::Gpu) {
        panic!("set_mode(gpu): {err}");
    }
    let slot = match tier.tag_body(&world, body, generation) {
        Ok(s) => s,
        Err(err) => panic!("tag body: {err}"),
    };

    // Step 32 frames (> TIME_TO_SLEEP = 0.5 s at dt = 1/60) so the body falls asleep.
    for _ in 0..32 {
        if let Err(err) = tier.step_integrate_and_sleep(&mut world, dt, 1) {
            panic!("step_integrate_and_sleep: {err}");
        }
    }
    let rb_asleep = match tier.readback_soa(&world) {
        Ok(rb) => rb,
        Err(err) => panic!("readback asleep: {err}"),
    };
    assert_eq!(
        rb_asleep.flags[slot as usize].sleep_state, SLEEP_STATE_ASLEEP,
        "body should be asleep after 32 low-speed frames"
    );
    let asleep_pos = rb_asleep.position[slot as usize].data;
    let asleep_moves = rb_asleep.move_counts[slot as usize];

    // Core snapshot bytes must remain identical while the GPU body is asleep.
    assert_eq!(
        snapshot_bytes(&world),
        snap_before,
        "core snapshot must not change while GPU body is asleep"
    );

    // Next integrate must skip the sleeping body and leave position unchanged.
    if let Err(err) = tier.step_integrate_only(&mut world, dt) {
        panic!("integrate while asleep: {err}");
    }
    let rb_still_asleep = match tier.readback_soa(&world) {
        Ok(rb) => rb,
        Err(err) => panic!("readback still asleep: {err}"),
    };
    assert_eq!(
        rb_still_asleep.position[slot as usize].data.map(f32::to_bits),
        asleep_pos.map(f32::to_bits),
        "sleeping body position must not change on integrate"
    );
    assert_eq!(rb_still_asleep.move_counts[slot as usize], asleep_moves);

    // Upload "awake neighbor" wake flag: clears sleep_time and lets the next integrate move it.
    if let Err(err) = tier.upload_wake_flags(&world, slot, WAKE_FLAG_AWAKE_NEIGHBOR) {
        panic!("upload_wake_flags: {err}");
    }
    if let Err(err) = tier.step_integrate_and_sleep(&mut world, dt, 1) {
        panic!("step after wake: {err}");
    }
    let rb_woken = match tier.readback_soa(&world) {
        Ok(rb) => rb,
        Err(err) => panic!("readback woken: {err}"),
    };
    assert_eq!(rb_woken.flags[slot as usize].sleep_state, SLEEP_STATE_AWAKE);
    assert_eq!(
        rb_woken.sleep[slot as usize].time, 0.0,
        "awake neighbor wake flag must clear sleep_time"
    );
    assert!(
        rb_woken.position[slot as usize].data[0] > asleep_pos[0],
        "following integrate after wake must move the body"
    );
    assert_eq!(rb_woken.move_counts[slot as usize], asleep_moves + 1);

    // Also verify kinematic-pose-changed wake flag wakes a sleeping body.
    for _ in 0..32 {
        if let Err(err) = tier.step_integrate_and_sleep(&mut world, dt, 1) {
            panic!("re-sleep step: {err}");
        }
    }
    let rb_resleep = match tier.readback_soa(&world) {
        Ok(rb) => rb,
        Err(err) => panic!("readback re-sleep: {err}"),
    };
    assert_eq!(rb_resleep.flags[slot as usize].sleep_state, SLEEP_STATE_ASLEEP);
    let pos_before_kin_wake = rb_resleep.position[slot as usize].data;
    if let Err(err) = tier.upload_wake_flags(&world, slot, WAKE_FLAG_KINEMATIC_MOVED) {
        panic!("upload kinematic wake flag: {err}");
    }
    if let Err(err) = tier.step_integrate_and_sleep(&mut world, dt, 1) {
        panic!("step after kinematic wake: {err}");
    }
    let rb_kin_woken = match tier.readback_soa(&world) {
        Ok(rb) => rb,
        Err(err) => panic!("readback kin woken: {err}"),
    };
    assert_eq!(rb_kin_woken.flags[slot as usize].sleep_state, SLEEP_STATE_AWAKE);
    assert_eq!(rb_kin_woken.sleep[slot as usize].time, 0.0);
    assert!(rb_kin_woken.position[slot as usize].data[0] > pos_before_kin_wake[0]);

    // Core snapshot bytes must remain identical after the full sleep/wake cycle.
    assert_eq!(
        snapshot_bytes(&world),
        snap_before,
        "core snapshot must be identical before and after GPU sleep/wake"
    );
}

/// Acceptance test 5: Dense layout from 0, 16/32 byte strides, untag leaves u32::MAX, 65-vert hull refused.
#[test]
fn acceptance_5_layout_strides_untag_and_convex_cap() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut world = fast_world(Vec3::new(0.0, -10.0, 0.0), 1);
    let sphere_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 1.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create sphere: {err:?}"),
    };
    let capsule_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(2.0, 1.0, 0.0),
        ShapeDef::new(Shape::capsule(
            Vec3::new(0.0, -0.5, 0.0),
            Vec3::new(0.0, 0.5, 0.0),
            0.25,
        )),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create capsule: {err:?}"),
    };
    let box_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(4.0, 1.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.5, 0.75, 1.0)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create box: {err:?}"),
    };
    let convex_64_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(6.0, 1.0, 0.0),
        ShapeDef::new(Shape::Hull(make_cylinder_convex_hull(64))),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create 64-vertex hull: {err:?}"),
    };
    let convex_65_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(8.0, 1.0, 0.0),
        ShapeDef::new(Shape::Hull(make_cylinder_convex_hull(65))),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create 65-vertex hull: {err:?}"),
    };

    let device = match GpuPhysicsDevice::open() {
        Ok(dev) => dev,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig::default(),
        device,
    );
    if let Err(err) = tier.set_mode(&world, RequestedMode::Gpu) {
        panic!("set_mode(gpu): {err}");
    }

    let s0 = match tier.tag_body(&world, sphere_id, world.body_generation(sphere_id).unwrap_or(0)) {
        Ok(s) => s,
        Err(err) => panic!("tag sphere: {err}"),
    };
    let s1 = match tier.tag_body(&world, capsule_id, world.body_generation(capsule_id).unwrap_or(0)) {
        Ok(s) => s,
        Err(err) => panic!("tag capsule: {err}"),
    };
    let s2 = match tier.tag_body(&world, box_id, world.body_generation(box_id).unwrap_or(0)) {
        Ok(s) => s,
        Err(err) => panic!("tag box: {err}"),
    };
    let s3 = match tier.tag_body(
        &world,
        convex_64_id,
        world.body_generation(convex_64_id).unwrap_or(0),
    ) {
        Ok(s) => s,
        Err(err) => panic!("tag 64-vert convex: {err}"),
    };
    assert_eq!([s0, s1, s2, s3], [0, 1, 2, 3], "slots must be dense from 0");

    // 65-vertex hull must return shape_unsupported and must not grow the convex heap or take a slot.
    let heap_before = tier.host().convex_vertex_count();
    let err = tier
        .tag_body(
            &world,
            convex_65_id,
            world.body_generation(convex_65_id).unwrap_or(0),
        )
        .err();
    assert_eq!(err, Some(GpuPhysicsError::ShapeUnsupported));
    assert_eq!(err.map(GpuPhysicsError::code), Some("shape_unsupported"));
    assert_eq!(tier.host().len(), 4);
    assert_eq!(tier.host().convex_vertex_count(), heap_before);
    assert_eq!(tier.host().side_table.raw_slot(convex_65_id), INVALID_GPU_SLOT);

    // Sync & read back GPU buffers to verify exact 16-byte (and 32-byte AABB) strides.
    if let Err(err) = tier.sync_from_world(&world) {
        panic!("sync_from_world: {err}");
    }
    let rb = match tier.readback_soa(&world) {
        Ok(rb) => rb,
        Err(err) => panic!("readback_soa: {err}"),
    };
    assert_eq!(rb.position_bytes, 4 * POSITION_STRIDE);
    assert_eq!(rb.orientation_bytes, 4 * ORIENTATION_STRIDE);
    assert_eq!(rb.linear_velocity_bytes, 4 * LINEAR_VELOCITY_STRIDE);
    assert_eq!(rb.angular_velocity_bytes, 4 * ANGULAR_VELOCITY_STRIDE);
    assert_eq!(rb.inv_mass_inertia_bytes, 4 * INV_MASS_INERTIA_STRIDE);
    assert_eq!(rb.flags_bytes, 4 * FLAGS_STRIDE);
    assert_eq!(rb.shape_bytes, 4 * SHAPE_STRIDE);
    assert_eq!(rb.aabb_bytes, 4 * AABB_STRIDE);
    assert_eq!(rb.convex_vertices_bytes, 64 * CONVEX_VERTEX_STRIDE);
    assert_eq!(rb.flags[0].shape_kind, SHAPE_KIND_SPHERE);
    assert_eq!(rb.flags[1].shape_kind, SHAPE_KIND_CAPSULE);
    assert_eq!(rb.flags[2].shape_kind, SHAPE_KIND_BOX);
    assert_eq!(rb.flags[3].shape_kind, SHAPE_KIND_CONVEX);
    assert_eq!(rb.shape[3].convex_span(), (0, 64));

    // Untag leaves u32::MAX in the side table and keeps remaining slots dense.
    let cap_gen = world.body_generation(capsule_id).unwrap_or(0);
    if let Err(err) = tier.untag_body(&world, capsule_id, cap_gen) {
        panic!("untag capsule: {err}");
    }
    assert_eq!(tier.host().side_table.raw_slot(capsule_id), INVALID_GPU_SLOT);
    assert_eq!(
        tier.host().side_table.slot_of(capsule_id, cap_gen),
        INVALID_GPU_SLOT
    );
    assert_eq!(tier.host().len(), 3);
}

/// Acceptance test 6: Generation mismatch drops stale upload; bad id returns unknown_body.
#[test]
fn acceptance_6_generation_mismatch_and_unknown_body() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut world = fast_world(Vec3::new(0.0, -10.0, 0.0), 1);
    let shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5));
    // Create and destroy once so the recycled body starts at generation 1.
    let gen0_id = match world.create_body(&BodyDef::new(BodyType::Dynamic, Vec3::ZERO, shape.clone())) {
        Ok(id) => id,
        Err(err) => panic!("create gen 0: {err:?}"),
    };
    assert!(world.destroy_body(gen0_id));

    let pos_gen1 = Vec3::new(1.0, 2.0, 3.0);
    let id = match world.create_body(&BodyDef::new(BodyType::Dynamic, pos_gen1, shape.clone())) {
        Ok(id) => id,
        Err(err) => panic!("create gen 1: {err:?}"),
    };
    assert_eq!(id, gen0_id);
    assert_eq!(world.body_generation(id), Some(1));

    let device = match GpuPhysicsDevice::open() {
        Ok(dev) => dev,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig::default(),
        device,
    );
    if let Err(err) = tier.set_mode(&world, RequestedMode::Gpu) {
        panic!("set_mode(gpu): {err}");
    }
    let slot = match tier.tag_body(&world, id, 1) {
        Ok(s) => s,
        Err(err) => panic!("tag gen 1: {err}"),
    };
    assert_eq!(slot, 0);
    if let Err(err) = tier.sync_from_world(&world) {
        panic!("initial sync: {err}");
    }

    // Destroy generation 1 and recycle slot to generation 2 at a distinct position.
    assert!(world.destroy_body(id));
    let pos_gen2 = Vec3::new(99.0, 88.0, 77.0);
    let recycled = match world.create_body(&BodyDef::new(BodyType::Dynamic, pos_gen2, shape)) {
        Ok(id) => id,
        Err(err) => panic!("create gen 2: {err:?}"),
    };
    assert_eq!(recycled, id);
    assert_eq!(world.body_generation(recycled), Some(2));

    // Re-sync: stale slot (gen 1) must be dropped and NOT overwritten with gen 2's pose.
    let report = match tier.sync_from_world(&world) {
        Ok(r) => r,
        Err(err) => panic!("stale sync: {err}"),
    };
    assert_eq!(report.dropped_stale, 1);
    assert_eq!(report.updated, 0);
    let rb = match tier.readback_soa(&world) {
        Ok(rb) => rb,
        Err(err) => panic!("readback after stale sync: {err}"),
    };
    assert_eq!(
        rb.position[0].data[0..3],
        pos_gen1.to_array(),
        "stale slot must not be overwritten by generation 2"
    );
    assert!(!tier.host_mut().validate_impulse_record(&world, id, 1));

    // Bad id and wrong generation return unknown_body.
    let bad_id = BodyId::from_index(9999);
    assert_eq!(
        tier.tag_body(&world, bad_id, 0).err(),
        Some(GpuPhysicsError::UnknownBody)
    );
    assert_eq!(
        tier.tag_body(&world, id, 1).err(),
        Some(GpuPhysicsError::UnknownBody)
    );
    assert_eq!(
        tier.untag_body(&world, bad_id, 0).err(),
        Some(GpuPhysicsError::UnknownBody)
    );
}

/// Acceptance test 7: Exceeding storage-buffer budget returns body_cap and keeps prior slots intact.
#[test]
fn acceptance_7_storage_budget_cap_preserves_prior_slots() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    // Largest per-body storage buffer is `dynamics` (48 bytes), so 48 * 4 = 192 bytes caps at 4 bodies.
    let budget = GpuBudget {
        max_storage_buffer_bytes: Some(48 * 4),
        max_bodies: None,
    };
    let device = match GpuPhysicsDevice::open_with_budget(budget) {
        Ok(dev) => dev,
        Err(err) => panic!("open budgeted GPU device: {err}"),
    };
    assert_eq!(device.max_bodies_cap(), 4);

    // Direct allocation above the cap must also return body_cap.
    assert_eq!(
        device.allocate_buffers(5, 0).err(),
        Some(GpuPhysicsError::BodyCap)
    );

    let mut world = fast_world(Vec3::ZERO, 1);
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig::default(),
        device,
    );
    if let Err(err) = tier.set_mode(&world, RequestedMode::Gpu) {
        panic!("set_mode(gpu): {err}");
    }

    let mut expected_positions = Vec::new();
    for i in 0..4u32 {
        let pos = Vec3::new(i as f32 * 2.0 + 1.0, 3.0, -1.0);
        let id = match world.create_body(&BodyDef::new(
            BodyType::Dynamic,
            pos,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        )) {
            Ok(id) => id,
            Err(err) => panic!("create sphere {i}: {err:?}"),
        };
        let generation = world.body_generation(id).unwrap_or(0);
        let slot = match tier.tag_body(&world, id, generation) {
            Ok(s) => s,
            Err(err) => panic!("tag sphere {i}: {err}"),
        };
        assert_eq!(slot, i);
        expected_positions.push(pos.to_array());
    }
    if let Err(err) = tier.sync_from_world(&world) {
        panic!("sync 4 spheres: {err}");
    }

    // 5th sphere exceeds storage-buffer cap.
    let extra_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(99.0, 0.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create extra sphere: {err:?}"),
    };
    let extra_gen = world.body_generation(extra_id).unwrap_or(0);
    let err = tier.tag_body(&world, extra_id, extra_gen).err();
    assert_eq!(err, Some(GpuPhysicsError::BodyCap));
    assert_eq!(err.map(GpuPhysicsError::code), Some("body_cap"));
    assert_eq!(tier.host().len(), 4);
    assert_eq!(tier.host().side_table.raw_slot(extra_id), INVALID_GPU_SLOT);

    // Previous 4 slots remain completely intact on the GPU.
    let rb = match tier.readback_soa(&world) {
        Ok(rb) => rb,
        Err(err) => panic!("readback after cap refusal: {err}"),
    };
    assert_eq!(rb.position.len(), 4);
    for (slot, want) in expected_positions.iter().enumerate() {
        assert_eq!(
            rb.position[slot].data[0..3],
            *want,
            "slot {slot} corrupted after body_cap refusal"
        );
    }
}
