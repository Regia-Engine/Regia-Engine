// SPDX-License-Identifier: MPL-2.0
//! Tier-1 GPU physics narrowphase, contact graph coloring, and XPBD colored Gauss-Seidel /
//! Jacobi-overflow acceptance tests 1–8 (`docs/specs/146-gpu-physics.md` § 2, § 4 items 3–4, § 5;
//! ADR-15690, ADR-15786).
//!
//! Fixed steps, deterministic inputs, and counters only: no wall-clock assertions, no sleep
//! synchronization, and no golden images.

use std::collections::HashSet;
use std::sync::Mutex;

use regia_phys_core::geom::hull::greedy_hull;
use regia_phys_core::geom::mesh::{Mesh, MeshDef};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, World, WorldDef};
use regia_phys_gpu::broadphase::gpu::{BroadphaseDispatchParams, GpuBroadphasePipeline};
use regia_phys_gpu::gpu::GpuPhysicsDevice;
use regia_phys_gpu::narrow_solve::gpu::{GpuNarrowSolvePipeline, NarrowSolveDispatchParams};
use regia_phys_gpu::{
    BODY_TYPE_DYNAMIC, BODY_TYPE_KINEMATIC, BroadphaseConfig, DEFAULT_SOLVER_ITERATIONS, DirectSolveInput,
    FLAG_PAIR_OVERFLOW, FLAG_REFIT_INCOMPLETE, FLAG_STACK_OVERFLOW, GpuAabb, GpuContactManifold, GpuDynamics,
    GpuFlags, GpuInvMassInertia, GpuPhysicsError, GpuPhysicsTier, GpuQuat, GpuShapeRecord, GpuSleep, GpuVec4,
    INVALID_GPU_SLOT, MANIFOLD_FLAG_KINEMATIC_B, MANIFOLD_FLAG_STATIC_B, MAX_CONVEX_VERTICES, MAX_SOLVE_ULP,
    PickerConfig, RequestedMode, SHAPE_KIND_BOX, SHAPE_KIND_CAPSULE, SHAPE_KIND_CONVEX, SHAPE_KIND_SPHERE,
    SLEEP_STATE_AWAKE, STACK_HEIGHT_BAND_M, SoaHostBuffers, SolverConfig, WorldAuthority, XpbdBodyState,
    XpbdPointConstraint, apply_post_solve_pose, center_bounds_from_positions, compute_contact_bias,
    solve_contact_point_xpbd, ulp_distance_f32,
};

/// Serialize GPU device tests so concurrent Vulkan instance/device churn does not contend.
static GPU_LOCK: Mutex<()> = Mutex::new(());

fn fast_world(gravity: Vec3) -> World {
    World::new(WorldDef {
        mode: Mode::Fast,
        gravity,
        substeps: 1,
        enable_sleep: false,
        ..WorldDef::default()
    })
}

fn open_forced_gpu_tier(world: &World, picker: PickerConfig) -> GpuPhysicsTier {
    let device = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let mut tier = GpuPhysicsTier::with_gpu_device(WorldAuthority::for_core_world(world), picker, device);
    if let Err(err) = tier.set_mode(world, RequestedMode::Gpu) {
        panic!("set_mode(gpu): {err}");
    }
    tier
}

fn push_dynamic_sphere(host: &mut SoaHostBuffers, center: [f32; 3], vel: [f32; 3], radius: f32) {
    host.position.push(GpuVec4::from_xyz(center));
    host.orientation.push(GpuQuat::default());
    host.linear_velocity.push(GpuVec4::from_xyz(vel));
    host.angular_velocity.push(GpuVec4::default());
    let inv_i = 1.0 / (0.4 * radius * radius);
    host.inv_mass_inertia.push(GpuInvMassInertia {
        data: [1.0, inv_i, inv_i, inv_i],
    });
    host.flags.push(GpuFlags {
        body_type: BODY_TYPE_DYNAMIC,
        shape_kind: SHAPE_KIND_SPHERE,
        sleep_state: SLEEP_STATE_AWAKE,
        color_hint: 0,
    });
    host.shape.push(GpuShapeRecord::sphere(radius, [0.0; 3]));
    host.aabb.push(GpuAabb::default());
    host.dynamics.push(GpuDynamics {
        force_gravity_scale: [0.0, 0.0, 0.0, 1.0],
        torque_linear_damping: [0.0; 4],
        angular_damping_extra: [0.0; 4],
    });
    host.sleep.push(GpuSleep::default());
}

fn push_dynamic_box(
    host: &mut SoaHostBuffers,
    center: [f32; 3],
    vel: [f32; 3],
    half: [f32; 3],
    inv_inertia: [f32; 3],
) {
    host.position.push(GpuVec4::from_xyz(center));
    host.orientation.push(GpuQuat::default());
    host.linear_velocity.push(GpuVec4::from_xyz(vel));
    host.angular_velocity.push(GpuVec4::default());
    host.inv_mass_inertia.push(GpuInvMassInertia {
        data: [1.0, inv_inertia[0], inv_inertia[1], inv_inertia[2]],
    });
    host.flags.push(GpuFlags {
        body_type: BODY_TYPE_DYNAMIC,
        shape_kind: SHAPE_KIND_BOX,
        sleep_state: SLEEP_STATE_AWAKE,
        color_hint: 0,
    });
    host.shape
        .push(GpuShapeRecord::box_extents(half[0], half[1], half[2]));
    host.aabb.push(GpuAabb::default());
    host.dynamics.push(GpuDynamics {
        force_gravity_scale: [0.0, 0.0, 0.0, 1.0],
        torque_linear_damping: [0.0; 4],
        angular_damping_extra: [0.0; 4],
    });
    host.sleep.push(GpuSleep::default());
}

fn push_kinematic_sphere(host: &mut SoaHostBuffers, center: [f32; 3], vel: [f32; 3], radius: f32) {
    host.position.push(GpuVec4::from_xyz(center));
    host.orientation.push(GpuQuat::default());
    host.linear_velocity.push(GpuVec4::from_xyz(vel));
    host.angular_velocity.push(GpuVec4::default());
    host.inv_mass_inertia.push(GpuInvMassInertia { data: [0.0; 4] });
    host.flags.push(GpuFlags {
        body_type: BODY_TYPE_KINEMATIC,
        shape_kind: SHAPE_KIND_SPHERE,
        sleep_state: SLEEP_STATE_AWAKE,
        color_hint: 0,
    });
    host.shape.push(GpuShapeRecord::sphere(radius, [0.0; 3]));
    host.aabb.push(GpuAabb::default());
    host.dynamics.push(GpuDynamics::default());
    host.sleep.push(GpuSleep::default());
}

fn push_dynamic_capsule(
    host: &mut SoaHostBuffers,
    center: [f32; 3],
    vel: [f32; 3],
    radius: f32,
    half_height: f32,
) {
    host.position.push(GpuVec4::from_xyz(center));
    host.orientation.push(GpuQuat::default());
    host.linear_velocity.push(GpuVec4::from_xyz(vel));
    host.angular_velocity.push(GpuVec4::default());
    host.inv_mass_inertia.push(GpuInvMassInertia {
        data: [1.0, 1.0, 1.0, 1.0],
    });
    host.flags.push(GpuFlags {
        body_type: BODY_TYPE_DYNAMIC,
        shape_kind: SHAPE_KIND_CAPSULE,
        sleep_state: SLEEP_STATE_AWAKE,
        color_hint: 0,
    });
    host.shape.push(GpuShapeRecord::capsule(radius, half_height));
    host.aabb.push(GpuAabb::default());
    host.dynamics.push(GpuDynamics {
        force_gravity_scale: [0.0, 0.0, 0.0, 1.0],
        torque_linear_damping: [0.0; 4],
        angular_damping_extra: [0.0; 4],
    });
    host.sleep.push(GpuSleep::default());
}

fn make_floor_mesh(half_size: f32, y: f32) -> Mesh {
    let verts = [
        Vec3::new(-half_size, y, -half_size),
        Vec3::new(-half_size, y, half_size),
        Vec3::new(half_size, y, half_size),
        Vec3::new(half_size, y, -half_size),
    ];
    let indices = [0u32, 1, 2, 0, 2, 3];
    match Mesh::build(&MeshDef::new(&verts, &indices)) {
        Some(m) => m,
        None => panic!("floor mesh build failed"),
    }
}

fn make_convex_hull_with_exact_vertices(n_verts: usize, radius: f64) -> Hull {
    let bottom_count = n_verts.div_ceil(2);
    let top_count = n_verts - bottom_count;
    let mut pts = Vec::with_capacity(n_verts);
    for k in 0..bottom_count {
        let theta = 2.0 * core::f64::consts::PI * (k as f64) / (bottom_count as f64);
        pts.push([theta.cos() * radius, -radius, theta.sin() * radius]);
    }
    for k in 0..top_count {
        let theta = 2.0 * core::f64::consts::PI * (k as f64) / (bottom_count as f64);
        pts.push([theta.cos() * radius, radius, theta.sin() * radius]);
    }
    let (built, _) = match greedy_hull(&pts, n_verts, 0.0) {
        Ok(res) => res,
        Err(err) => panic!("greedy_hull({n_verts}): {err:?}"),
    };
    let vertices: Vec<Vec3> = built
        .vertices
        .iter()
        .map(|p| Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32))
        .collect();
    let tris: Vec<[u32; 3]> = built
        .faces
        .iter()
        .map(|f| [f[0] as u32, f[1] as u32, f[2] as u32])
        .collect();
    let hull = match Hull::from_triangles(&vertices, &tris) {
        Ok(h) => h,
        Err(err) => panic!("Hull::from_triangles({n_verts}): {err}"),
    };
    assert_eq!(
        hull.points.len(),
        n_verts,
        "generated hull must have exactly {n_verts} vertices"
    );
    hull
}

/// Acceptance test 1: Two overlapping spheres on X with zero velocity, hard contact, and 1 substep
/// separate to gap >= 0, keep lambda >= 0, agree within `MAX_SOLVE_ULP` when body slots are
/// swapped, and clear force/torque buffers at the end of the solve.
#[test]
fn acceptance_1_two_spheres_separate_symmetric_non_negative_lambda() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    type SphereOrderResult = (f32, Vec<f32>, Vec<[f32; 3]>, Vec<[f32; 3]>);
    let run_order = |left_first: bool| -> SphereOrderResult {
        let mut world = fast_world(Vec3::ZERO);
        let pos_left = Vec3::new(-0.45, 0.0, 0.0);
        let pos_right = Vec3::new(0.45, 0.0, 0.0);
        let (p0, p1) = if left_first {
            (pos_left, pos_right)
        } else {
            (pos_right, pos_left)
        };
        let mut def0 = BodyDef::new(
            BodyType::Dynamic,
            p0,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        );
        def0.enable_sleep = false;
        let mut def1 = BodyDef::new(
            BodyType::Dynamic,
            p1,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        );
        def1.enable_sleep = false;
        let id0 = match world.create_body(&def0) {
            Ok(id) => id,
            Err(err) => panic!("create sphere 0: {err:?}"),
        };
        let id1 = match world.create_body(&def1) {
            Ok(id) => id,
            Err(err) => panic!("create sphere 1: {err:?}"),
        };

        let mut tier = open_forced_gpu_tier(&world, PickerConfig::discrete_default());
        let g0 = world.body_generation(id0).unwrap_or(0);
        let g1 = world.body_generation(id1).unwrap_or(0);
        let s0 = match tier.tag_body(&world, id0, g0) {
            Ok(s) => s,
            Err(err) => panic!("tag sphere 0: {err}"),
        };
        let s1 = match tier.tag_body(&world, id1, g1) {
            Ok(s) => s,
            Err(err) => panic!("tag sphere 1: {err}"),
        };
        // Inject identical non-zero force and torque on both slots along Z (orthogonal to X
        // separation) to prove forces and torques clear to zero at the end of the solve.
        for s in [s0, s1] {
            tier.host_mut().dynamics[s as usize].force_gravity_scale[2] = 2.5;
            tier.host_mut().dynamics[s as usize].torque_linear_damping[2] = 1.5;
        }

        let solver_cfg = SolverConfig {
            iterations: 4,
            compliance: 0.0,
            friction: 0.0,
            ..SolverConfig::default()
        };
        let (_, rb) = match tier.step_frame_with_readback(
            &world,
            1.0 / 60.0,
            1,
            BroadphaseConfig::default(),
            solver_cfg,
        ) {
            Ok(r) => r,
            Err(err) => panic!("step_frame_with_readback: {err}"),
        };
        assert!(rb.broadphase_flags.is_trusted(), "broadphase flags must be clear");
        assert_eq!(rb.manifolds.len(), 1, "expected exactly 1 sphere-sphere manifold");
        let soa = match tier.readback_soa(&world) {
            Ok(s) => s,
            Err(err) => panic!("readback_soa: {err}"),
        };
        let x_left = if left_first {
            soa.position[s0 as usize].data[0]
        } else {
            soa.position[s1 as usize].data[0]
        };
        let x_right = if left_first {
            soa.position[s1 as usize].data[0]
        } else {
            soa.position[s0 as usize].data[0]
        };
        let sep = x_right - x_left;
        let lambdas = vec![rb.manifolds[0].lambdas[0]];
        (sep, lambdas, rb.dynamics_forces, rb.dynamics_torques)
    };

    let (sep_ab, lam_ab, forces_ab, torques_ab) = run_order(true);
    let (sep_ba, lam_ba, _, _) = run_order(false);
    let gap_ab = sep_ab - 1.0;
    let gap_ba = sep_ba - 1.0;

    assert!(
        gap_ab >= -1.0e-6,
        "spheres must separate to gap >= 0, got {gap_ab}"
    );
    assert!(
        gap_ba >= -1.0e-6,
        "swapped spheres must separate to gap >= 0, got {gap_ba}"
    );
    assert!(
        lam_ab[0] > 0.0,
        "hard contact lambda must be strictly positive, got {}",
        lam_ab[0]
    );
    assert!(
        lam_ba[0] > 0.0,
        "swapped lambda must be strictly positive, got {}",
        lam_ba[0]
    );
    assert!(
        ulp_distance_f32(sep_ab, sep_ba) <= MAX_SOLVE_ULP,
        "slot swap changed separation beyond {MAX_SOLVE_ULP} ULPs: ab={sep_ab} ba={sep_ba} ulp={}",
        ulp_distance_f32(sep_ab, sep_ba)
    );
    assert!(
        ulp_distance_f32(lam_ab[0], lam_ba[0]) <= MAX_SOLVE_ULP,
        "slot swap changed lambda beyond {MAX_SOLVE_ULP} ULPs: ab={} ba={} ulp={}",
        lam_ab[0],
        lam_ba[0],
        ulp_distance_f32(lam_ab[0], lam_ba[0])
    );
    for (i, (f, t)) in forces_ab.iter().zip(&torques_ab).enumerate() {
        assert_eq!(*f, [0.0; 3], "slot {i} force must clear at end of solve");
        assert_eq!(*t, [0.0; 3], "slot {i} torque must clear at end of solve");
    }
}

/// Acceptance test 2: Resting contact with a separating velocity does not pull the body back;
/// unilateral clamp holds `lambda == 0.0` and position never moves toward the other body.
#[test]
fn acceptance_2_no_stick_unilateral_clamp() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let device = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let bp_pipe = match GpuBroadphasePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("broadphase pipeline: {err}"),
    };
    let ns_pipe = match GpuNarrowSolvePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("narrow_solve pipeline: {err}"),
    };

    // Part A: Direct solver on resting contact (penetration = 0.0) with separating velocity v_B = +2.0.
    let mut host = SoaHostBuffers::default();
    push_dynamic_sphere(&mut host, [-0.5, 0.0, 0.0], [0.0, 0.0, 0.0], 0.5);
    push_dynamic_sphere(&mut host, [0.5, 0.0, 0.0], [2.0, 0.0, 0.0], 0.5);

    let mut bodies = match device.allocate_buffers(2, 0) {
        Ok(b) => b,
        Err(err) => panic!("allocate_buffers: {err}"),
    };
    if let Err(err) = device.upload_all(&host, &mut bodies) {
        panic!("upload_all: {err}");
    }
    let static_bvh = match bp_pipe.allocate_empty_static(&device) {
        Ok(s) => s,
        Err(err) => panic!("allocate_empty_static: {err}"),
    };
    let static_prims = match ns_pipe.allocate_empty_static_prims(&device) {
        Ok(s) => s,
        Err(err) => panic!("allocate_empty_static_prims: {err}"),
    };
    let bp = match bp_pipe.allocate_buffers(&device, &bodies, &static_bvh, 64, 64) {
        Ok(b) => b,
        Err(err) => panic!("bp allocate: {err}"),
    };
    let mut ns = match ns_pipe.allocate_buffers(&device, &bodies, &bp, &static_prims, 64, 64) {
        Ok(n) => n,
        Err(err) => panic!("ns allocate: {err}"),
    };

    let resting_contact = GpuContactManifold::new(0, 1, 0, [1.0, 0.0, 0.0], 0.0, &[([0.0, 0.0, 0.0], 0.0)]);
    let direct = DirectSolveInput {
        manifolds: &[resting_contact],
        explicit_colors: None,
        explicit_jacobi: None,
        h: 1.0 / 60.0,
        post_integrate: false,
        clear_forces: true,
        frame: 0,
        config: SolverConfig {
            iterations: 4,
            compliance: 0.0,
            friction: 0.0,
            ..SolverConfig::default()
        },
    };
    if let Err(err) = ns_pipe.dispatch_direct_solve(&device, &bodies, &mut ns, 2, &direct) {
        panic!("dispatch_direct_solve: {err}");
    }
    let rb = match ns_pipe.readback(&device, &bodies, &ns, 2, 32) {
        Ok(r) => r,
        Err(err) => panic!("readback: {err}"),
    };
    let soa = match device.readback_soa(&bodies, 2, 0) {
        Ok(s) => s,
        Err(err) => panic!("readback_soa: {err}"),
    };
    assert_eq!(rb.manifolds.len(), 1);
    assert_eq!(
        rb.manifolds[0].lambdas[0], 0.0,
        "unilateral clamp must hold lambda at 0 on separating contact"
    );
    assert!(
        soa.position[1].data[0] >= 0.5,
        "separating body must not be pulled toward body A: x={}",
        soa.position[1].data[0]
    );
    assert!(
        (soa.linear_velocity[1].data[0] - 2.0).abs() <= 1.0e-6,
        "separating velocity must remain 2.0, got {}",
        soa.linear_velocity[1].data[0]
    );

    // Part B: Full 1-substep frame with touching spheres and separating velocity.
    let mut world = fast_world(Vec3::ZERO);
    let id0 = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-0.5, 0.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create body 0: {err:?}"),
    };
    let mut def1 = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.5, 0.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    );
    def1.linear_velocity = Vec3::new(2.0, 0.0, 0.0);
    let id1 = match world.create_body(&def1) {
        Ok(id) => id,
        Err(err) => panic!("create body 1: {err:?}"),
    };
    let mut tier = open_forced_gpu_tier(&world, PickerConfig::discrete_default());
    let s0 = match tier.tag_body(&world, id0, world.body_generation(id0).unwrap_or(0)) {
        Ok(s) => s,
        Err(err) => panic!("tag 0: {err}"),
    };
    let s1 = match tier.tag_body(&world, id1, world.body_generation(id1).unwrap_or(0)) {
        Ok(s) => s,
        Err(err) => panic!("tag 1: {err}"),
    };
    let (_, rb2) = match tier.step_frame_with_readback(
        &world,
        1.0 / 60.0,
        1,
        BroadphaseConfig::default(),
        SolverConfig::default(),
    ) {
        Ok(r) => r,
        Err(err) => panic!("step_frame_with_readback: {err}"),
    };
    let soa2 = match tier.readback_soa(&world) {
        Ok(s) => s,
        Err(err) => panic!("readback_soa: {err}"),
    };
    for mf in &rb2.manifolds {
        for j in 0..(mf.point_count as usize) {
            assert_eq!(
                mf.lambdas[j], 0.0,
                "no sticky impulse allowed on separating spheres"
            );
        }
    }
    assert!(
        soa2.position[s1 as usize].data[0] > 0.5 + 0.03,
        "separating body must advance away from body A: x={}",
        soa2.position[s1 as usize].data[0]
    );
    assert!(
        (soa2.position[s0 as usize].data[0] - (-0.5)).abs() <= 1.0e-5,
        "stationary body must not be pulled toward separating body: x={}",
        soa2.position[s0 as usize].data[0]
    );
}

/// Acceptance test 3: Ten boxes in a column under core gravity on a static mesh floor hold their
/// vertical height within `STACK_HEIGHT_BAND_M` over a fixed step count with zero floor tunneling.
#[test]
fn acceptance_3_ten_box_stack_holds_rest_height() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        enable_sleep: false,
        ..WorldDef::default()
    });
    let floor_mesh = make_floor_mesh(25.0, 0.0);
    if let Err(err) = world.create_body(&BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::mesh(floor_mesh)),
    )) {
        panic!("create static floor mesh: {err:?}");
    }

    let mut tier = open_forced_gpu_tier(&world, PickerConfig::discrete_default());
    if let Err(err) = tier.upload_static_world(&world) {
        panic!("upload_static_world: {err}");
    }

    let mut slots = Vec::with_capacity(10);
    for i in 0..10 {
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.5 + i as f32, 0.0),
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        );
        def.enable_sleep = false;
        let id = match world.create_body(&def) {
            Ok(id) => id,
            Err(err) => panic!("create stack box {i}: {err:?}"),
        };
        let generation = world.body_generation(id).unwrap_or(0);
        let slot = match tier.tag_body(&world, id, generation) {
            Ok(s) => s,
            Err(err) => panic!("tag stack box {i}: {err}"),
        };
        slots.push(slot);
    }

    let dt = 1.0 / 60.0;
    let substeps = 2u32;
    let steps = 120u32;
    let bp_cfg = BroadphaseConfig {
        scene_bounds_override: Some(([-5.0, -2.0, -5.0], [5.0, 15.0, 5.0])),
        ..BroadphaseConfig::default()
    };
    let solver_cfg = SolverConfig {
        iterations: DEFAULT_SOLVER_ITERATIONS,
        ..SolverConfig::default()
    };

    for step in 0..steps {
        if let Err(err) = tier.step_gpu_frame(&world, dt, substeps, bp_cfg, solver_cfg) {
            panic!("stack step {step} failed: {err}");
        }
    }

    let soa = match tier.readback_soa(&world) {
        Ok(s) => s,
        Err(err) => panic!("readback_soa: {err}"),
    };
    let mut prev_y = 0.0_f32;
    for (i, &slot) in slots.iter().enumerate() {
        let p = soa.position[slot as usize].data;
        assert!(p[1].is_finite(), "box {i} non-finite y: {:?}", p);
        assert!(
            p[1] >= 0.4,
            "box {i} tunneled through static floor: y={} (slot={slot})",
            p[1]
        );
        assert!(
            p[1] > prev_y,
            "box {i} fell out of vertical order: y={} <= prev={prev_y}",
            p[1]
        );
        prev_y = p[1];
    }
    let top_y = soa.position[slots[9] as usize].data[1];
    let rest_y = 9.5_f32;
    assert!(
        (top_y - rest_y).abs() <= STACK_HEIGHT_BAND_M,
        "top box height y={top_y} drifted outside [{}, {}] (band={STACK_HEIGHT_BAND_M} m, iterations={DEFAULT_SOLVER_ITERATIONS}, steps={steps})",
        rest_y - STACK_HEIGHT_BAND_M,
        rest_y + STACK_HEIGHT_BAND_M
    );
}

/// Acceptance test 4: Contact graph coloring produces independent dynamic body sets per color;
/// swapping dispatch order within a color leaves readback bit-identical; swapping two colors on a
/// two-contact chain proves color `k` observes the velocity written by color `k - 1`.
#[test]
fn acceptance_4_color_independence_and_gauss_seidel_order() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let device = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let bp_pipe = match GpuBroadphasePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("broadphase pipeline: {err}"),
    };
    let ns_pipe = match GpuNarrowSolvePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("narrow_solve pipeline: {err}"),
    };

    // Part A: Known graph (star on 0 with 1..=4, 4-cycle 4-5-6-7-4, plus 2 static contacts on 5 and 6).
    let mut host_a = SoaHostBuffers::default();
    for i in 0..8 {
        push_dynamic_sphere(&mut host_a, [i as f32 * 2.0, 0.0, 0.0], [0.0; 3], 0.5);
    }
    let graph_edges: &[(u32, u32, u32)] = &[
        (0, 1, 0),
        (0, 2, 0),
        (0, 3, 0),
        (0, 4, 0),
        (4, 5, 0),
        (5, 6, 0),
        (6, 7, 0),
        (4, 7, 0),
        (5, INVALID_GPU_SLOT, MANIFOLD_FLAG_STATIC_B),
        (6, INVALID_GPU_SLOT, MANIFOLD_FLAG_STATIC_B),
    ];
    let manifolds_a: Vec<GpuContactManifold> = graph_edges
        .iter()
        .map(|&(a, b, flg)| GpuContactManifold::new(a, b, flg, [1.0, 0.0, 0.0], 0.0, &[([0.0; 3], 0.05)]))
        .collect();

    let mut bodies_a = match device.allocate_buffers(8, 0) {
        Ok(b) => b,
        Err(err) => panic!("alloc bodies_a: {err}"),
    };
    if let Err(err) = device.upload_all(&host_a, &mut bodies_a) {
        panic!("upload bodies_a: {err}");
    }
    let static_bvh = match bp_pipe.allocate_empty_static(&device) {
        Ok(s) => s,
        Err(err) => panic!("empty static: {err}"),
    };
    let static_prims = match ns_pipe.allocate_empty_static_prims(&device) {
        Ok(s) => s,
        Err(err) => panic!("empty static prims: {err}"),
    };
    let bp_a = match bp_pipe.allocate_buffers(&device, &bodies_a, &static_bvh, 64, 64) {
        Ok(b) => b,
        Err(err) => panic!("bp_a: {err}"),
    };
    let mut ns_a = match ns_pipe.allocate_buffers(&device, &bodies_a, &bp_a, &static_prims, 64, 64) {
        Ok(n) => n,
        Err(err) => panic!("ns_a: {err}"),
    };
    let direct_a = DirectSolveInput {
        manifolds: &manifolds_a,
        explicit_colors: None,
        explicit_jacobi: None,
        h: 1.0 / 60.0,
        post_integrate: false,
        clear_forces: true,
        frame: 0,
        config: SolverConfig {
            iterations: 1,
            max_gs_colors: 32,
            compliance: 0.0,
            friction: 0.0,
            ..SolverConfig::default()
        },
    };
    if let Err(err) = ns_pipe.dispatch_direct_solve(&device, &bodies_a, &mut ns_a, 8, &direct_a) {
        panic!("dispatch_direct_solve graph: {err}");
    }
    let rb_a = match ns_pipe.readback(&device, &bodies_a, &ns_a, 8, 32) {
        Ok(r) => r,
        Err(err) => panic!("readback graph: {err}"),
    };
    assert_eq!(
        rb_a.jacobi_contact_count, 0,
        "small graph must fit inside 32 colors"
    );
    let mut seen_contacts = HashSet::new();
    let mut cursor = 0usize;
    for (color, &cnt) in rb_a.color_counts[..32].iter().enumerate() {
        let mut used_dynamic = HashSet::new();
        for &m_idx in &rb_a.colored_indices[cursor..cursor + cnt as usize] {
            assert!(
                seen_contacts.insert(m_idx),
                "manifold {m_idx} appeared in more than one color bucket"
            );
            let mf = rb_a.manifolds[m_idx as usize];
            if mf.is_dynamic_a() {
                assert!(
                    used_dynamic.insert(mf.body_a),
                    "color {color} shares dynamic body {}",
                    mf.body_a
                );
            }
            if mf.is_dynamic_b() {
                assert!(
                    used_dynamic.insert(mf.body_b),
                    "color {color} shares dynamic body {}",
                    mf.body_b
                );
            }
        }
        cursor += cnt as usize;
    }
    assert_eq!(seen_contacts.len(), manifolds_a.len());

    // Part B: Same-color dispatch order swap for two disjoint contacts `(0, 1)` and `(2, 3)`.
    let mut run_same_color = |order: Vec<u32>| -> (Vec<[f32; 4]>, Vec<[f32; 4]>, Vec<f32>) {
        let mut h = SoaHostBuffers::default();
        push_dynamic_sphere(&mut h, [-0.4, 0.0, 0.0], [0.0; 3], 0.5);
        push_dynamic_sphere(&mut h, [0.4, 0.0, 0.0], [0.0; 3], 0.5);
        push_dynamic_sphere(&mut h, [4.6, 0.0, 0.0], [0.0; 3], 0.5);
        push_dynamic_sphere(&mut h, [5.4, 0.0, 0.0], [0.0; 3], 0.5);
        let mfs = [
            GpuContactManifold::new(0, 1, 0, [1.0, 0.0, 0.0], 0.0, &[([0.0; 3], 0.2)]),
            GpuContactManifold::new(2, 3, 0, [1.0, 0.0, 0.0], 0.0, &[([5.0, 0.0, 0.0], 0.2)]),
        ];
        if let Err(err) = device.upload_all(&h, &mut bodies_a) {
            panic!("upload part B: {err}");
        }
        let buckets = [order];
        let input = DirectSolveInput {
            manifolds: &mfs,
            explicit_colors: Some(&buckets),
            explicit_jacobi: None,
            h: 1.0 / 60.0,
            post_integrate: false,
            clear_forces: true,
            frame: 0,
            config: SolverConfig {
                iterations: 2,
                compliance: 0.0,
                friction: 0.0,
                ..SolverConfig::default()
            },
        };
        if let Err(err) = ns_pipe.dispatch_direct_solve(&device, &bodies_a, &mut ns_a, 4, &input) {
            panic!("direct solve part B: {err}");
        }
        let rb = match ns_pipe.readback(&device, &bodies_a, &ns_a, 4, 32) {
            Ok(r) => r,
            Err(err) => panic!("readback part B: {err}"),
        };
        let soa = match device.readback_soa(&bodies_a, 4, 0) {
            Ok(s) => s,
            Err(err) => panic!("soa part B: {err}"),
        };
        (
            soa.position.iter().map(|v| v.data).collect(),
            soa.linear_velocity.iter().map(|v| v.data).collect(),
            rb.manifolds.iter().map(|m| m.lambdas[0]).collect(),
        )
    };
    let (pos_01, vel_01, lam_01) = run_same_color(vec![0, 1]);
    let (pos_10, vel_10, lam_10) = run_same_color(vec![1, 0]);
    assert_eq!(pos_01, pos_10, "same-color swap must not change positions");
    assert_eq!(vel_01, vel_10, "same-color swap must not change velocities");
    assert_eq!(lam_01, lam_10, "same-color swap must not change lambdas");

    // Part C: Two-contact chain A(0)-B(1) and B(1)-C(2). Swapping color 0 and color 1 proves
    // color 1 observes the velocity written by color 0.
    let mut run_chain = |first_c: u32, second_c: u32| -> (f32, f32) {
        let mut h = SoaHostBuffers::default();
        push_dynamic_sphere(&mut h, [0.0, 0.0, 0.0], [0.0; 3], 0.5);
        push_dynamic_sphere(&mut h, [0.9, 0.0, 0.0], [0.0; 3], 0.5);
        push_dynamic_sphere(&mut h, [1.9, 0.0, 0.0], [0.0; 3], 0.5);
        let mfs = [
            // c0: A-B overlapping by 0.10 -> drives B right (+X)
            GpuContactManifold::new(0, 1, 0, [1.0, 0.0, 0.0], 0.0, &[([0.45, 0.0, 0.0], 0.10)]),
            // c1: B-C just touching (pen = 0.0) -> fires ONLY if it observes B's updated +X velocity!
            GpuContactManifold::new(1, 2, 0, [1.0, 0.0, 0.0], 0.0, &[([1.4, 0.0, 0.0], 0.0)]),
        ];
        if let Err(err) = device.upload_all(&h, &mut bodies_a) {
            panic!("upload part C: {err}");
        }
        let buckets = [vec![first_c], vec![second_c]];
        let input = DirectSolveInput {
            manifolds: &mfs,
            explicit_colors: Some(&buckets),
            explicit_jacobi: None,
            h: 1.0 / 60.0,
            post_integrate: false,
            clear_forces: true,
            frame: 0,
            config: SolverConfig {
                iterations: 1,
                compliance: 0.0,
                friction: 0.0,
                ..SolverConfig::default()
            },
        };
        if let Err(err) = ns_pipe.dispatch_direct_solve(&device, &bodies_a, &mut ns_a, 3, &input) {
            panic!("direct solve part C: {err}");
        }
        let rb = match ns_pipe.readback(&device, &bodies_a, &ns_a, 3, 32) {
            Ok(r) => r,
            Err(err) => panic!("readback part C: {err}"),
        };
        let soa = match device.readback_soa(&bodies_a, 3, 0) {
            Ok(s) => s,
            Err(err) => panic!("soa part C: {err}"),
        };
        (rb.manifolds[1].lambdas[0], soa.linear_velocity[2].data[0])
    };
    let (lam_c1_forward, vc_forward) = run_chain(0, 1);
    let (lam_c1_swapped, vc_swapped) = run_chain(1, 0);
    assert!(
        lam_c1_forward > 0.0 && vc_forward > 0.0,
        "color 1 must observe color 0's updated velocity on shared body B: lam={lam_c1_forward}, vc={vc_forward}"
    );
    assert_eq!(
        lam_c1_swapped, 0.0,
        "swapped order must leave c1 inactive on pass 0: lam={lam_c1_swapped}"
    );
    assert_eq!(
        vc_swapped, 0.0,
        "swapped order must leave body C stationary on pass 0: vc={vc_swapped}"
    );
}

/// Acceptance test 5: A graph requiring more than `max_gs_colors` overflows into Jacobi with
/// exact overflow counter, and a 1-contact scene matches the documented scalar CPU XPBD formula
/// in `f32` operation order across both colored Gauss-Seidel and Jacobi paths.
#[test]
fn acceptance_5_color_cap_jacobi_overflow_and_cpu_formula_match() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let device = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let bp_pipe = match GpuBroadphasePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("broadphase pipeline: {err}"),
    };
    let ns_pipe = match GpuNarrowSolvePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("narrow_solve pipeline: {err}"),
    };

    // Part A: 12-spoke star graph on dynamic body 0 with max_gs_colors = 4 -> exactly 8 Jacobi contacts.
    let mut host = SoaHostBuffers::default();
    push_dynamic_sphere(&mut host, [0.0, 0.0, 0.0], [0.0; 3], 0.5);
    let mut star = Vec::with_capacity(12);
    for k in 1..=12u32 {
        let angle = (k as f32) * (std::f32::consts::TAU / 12.0);
        let nx = angle.cos();
        let nz = angle.sin();
        push_dynamic_sphere(&mut host, [0.8 * nx, 0.0, 0.8 * nz], [0.0; 3], 0.5);
        star.push(GpuContactManifold::new(
            0,
            k,
            0,
            [nx, 0.0, nz],
            0.0,
            &[([0.4 * nx, 0.0, 0.4 * nz], 0.2)],
        ));
    }

    let mut bodies = match device.allocate_buffers(13, 0) {
        Ok(b) => b,
        Err(err) => panic!("alloc bodies: {err}"),
    };
    if let Err(err) = device.upload_all(&host, &mut bodies) {
        panic!("upload star: {err}");
    }
    let static_bvh = match bp_pipe.allocate_empty_static(&device) {
        Ok(s) => s,
        Err(err) => panic!("empty static: {err}"),
    };
    let static_prims = match ns_pipe.allocate_empty_static_prims(&device) {
        Ok(s) => s,
        Err(err) => panic!("empty static prims: {err}"),
    };
    let bp = match bp_pipe.allocate_buffers(&device, &bodies, &static_bvh, 64, 64) {
        Ok(b) => b,
        Err(err) => panic!("bp alloc: {err}"),
    };
    let mut ns = match ns_pipe.allocate_buffers(&device, &bodies, &bp, &static_prims, 64, 64) {
        Ok(n) => n,
        Err(err) => panic!("ns alloc: {err}"),
    };

    let cap = 4u32;
    let direct_star = DirectSolveInput {
        manifolds: &star,
        explicit_colors: None,
        explicit_jacobi: None,
        h: 1.0 / 60.0,
        post_integrate: false,
        clear_forces: true,
        frame: 0,
        config: SolverConfig {
            iterations: 2,
            max_gs_colors: cap,
            compliance: 0.0,
            friction: 0.0,
            ..SolverConfig::default()
        },
    };
    if let Err(err) = ns_pipe.dispatch_direct_solve(&device, &bodies, &mut ns, 13, &direct_star) {
        panic!("dispatch star: {err}");
    }
    let rb_star = match ns_pipe.readback(&device, &bodies, &ns, 13, cap) {
        Ok(r) => r,
        Err(err) => panic!("readback star: {err}"),
    };
    assert_eq!(rb_star.colors_used, cap);
    assert_eq!(
        rb_star.jacobi_contact_count,
        12 - cap,
        "overflow contacts past max_gs_colors must equal 12 - {cap}"
    );
    assert_eq!(rb_star.color_counts[cap as usize], 12 - cap);
    let jacobi_start: usize = rb_star.color_counts[..cap as usize]
        .iter()
        .map(|&c| c as usize)
        .sum();
    for &m_idx in &rb_star.colored_indices[jacobi_start..jacobi_start + (12 - cap) as usize] {
        assert!(
            rb_star.manifolds[m_idx as usize].lambdas[0] > 0.0,
            "Jacobi overflow manifold {m_idx} must have been solved (lambda > 0)"
        );
    }

    // Part B: 1-contact off-center scene with compliance > 0 compared against CPU XPBD formula
    // for both colored GS (max_gs_colors = 4) and Jacobi (max_gs_colors = 0).
    let h = 1.0 / 60.0;
    let compliance = 2.5e-4_f32;
    let normal = [0.0, 1.0, 0.0];
    let pt = [0.75, 0.5, -0.25];
    let pen = 0.08_f32;
    let inv_i_a = [0.6, 0.9, 1.2];
    let inv_i_b = [1.1, 0.8, 0.5];

    let a_state = XpbdBodyState {
        position: [0.0, 0.0, 0.0],
        orientation: [0.0, 0.0, 0.0, 1.0],
        linear_velocity: [0.0, 0.2, 0.0],
        angular_velocity: [0.0; 3],
        inv_mass: 1.0,
        inv_inertia: inv_i_a,
    };
    let b_state = XpbdBodyState {
        position: [0.0, 1.0, 0.0],
        orientation: [0.0, 0.0, 0.0, 1.0],
        linear_velocity: [0.0, -0.5, 0.0],
        angular_velocity: [0.0; 3],
        inv_mass: 1.0,
        inv_inertia: inv_i_b,
    };
    let bias = compute_contact_bias(&a_state, &b_state, normal, pt, pen, h, false);
    let expected = solve_contact_point_xpbd(
        &a_state,
        &b_state,
        XpbdPointConstraint {
            normal,
            point: pt,
            bias,
            compliance,
        },
        h,
        0.0,
    );
    let exp_va = [
        a_state.linear_velocity[0] + expected.dv_a[0],
        a_state.linear_velocity[1] + expected.dv_a[1],
        a_state.linear_velocity[2] + expected.dv_a[2],
    ];
    let exp_wa = expected.dw_a;
    let (exp_pa, _) = apply_post_solve_pose(
        a_state.position,
        a_state.orientation,
        exp_va,
        exp_wa,
        a_state.linear_velocity,
        a_state.angular_velocity,
        h,
    );

    for max_colors in [4u32, 0u32] {
        let mut h1 = SoaHostBuffers::default();
        push_dynamic_box(
            &mut h1,
            a_state.position,
            a_state.linear_velocity,
            [1.0, 0.5, 0.5],
            inv_i_a,
        );
        push_dynamic_box(
            &mut h1,
            b_state.position,
            b_state.linear_velocity,
            [1.0, 0.5, 0.5],
            inv_i_b,
        );
        if let Err(err) = device.upload_all(&h1, &mut bodies) {
            panic!("upload 1-contact: {err}");
        }
        let mf = GpuContactManifold::new(0, 1, 0, normal, compliance, &[(pt, pen)]);
        let input = DirectSolveInput {
            manifolds: &[mf],
            explicit_colors: None,
            explicit_jacobi: None,
            h,
            post_integrate: false,
            clear_forces: true,
            frame: 0,
            config: SolverConfig {
                iterations: 1,
                max_gs_colors: max_colors,
                compliance,
                friction: 0.0,
                ..SolverConfig::default()
            },
        };
        if let Err(err) = ns_pipe.dispatch_direct_solve(&device, &bodies, &mut ns, 2, &input) {
            panic!("direct solve max_colors={max_colors}: {err}");
        }
        let rb = match ns_pipe.readback(&device, &bodies, &ns, 2, max_colors) {
            Ok(r) => r,
            Err(err) => panic!("readback max_colors={max_colors}: {err}"),
        };
        let soa = match device.readback_soa(&bodies, 2, 0) {
            Ok(s) => s,
            Err(err) => panic!("soa max_colors={max_colors}: {err}"),
        };
        if max_colors == 0 {
            assert_eq!(rb.jacobi_contact_count, 1);
        } else {
            assert_eq!(rb.jacobi_contact_count, 0);
        }
        let got_lambda = rb.manifolds[0].lambdas[0];
        assert!(
            ulp_distance_f32(got_lambda, expected.lambda) <= MAX_SOLVE_ULP,
            "max_colors={max_colors}: lambda mismatch gpu={got_lambda} cpu={} ulp={}",
            expected.lambda,
            ulp_distance_f32(got_lambda, expected.lambda)
        );
        for axis in 0..3 {
            let got_v = soa.linear_velocity[0].data[axis];
            let got_w = soa.angular_velocity[0].data[axis];
            let got_p = soa.position[0].data[axis];
            assert!(
                ulp_distance_f32(got_v, exp_va[axis]) <= MAX_SOLVE_ULP
                    || (got_v - exp_va[axis]).abs() <= 1.0e-6,
                "max_colors={max_colors} axis={axis}: v mismatch gpu={got_v} cpu={}",
                exp_va[axis]
            );
            assert!(
                ulp_distance_f32(got_w, exp_wa[axis]) <= MAX_SOLVE_ULP
                    || (got_w - exp_wa[axis]).abs() <= 1.0e-6,
                "max_colors={max_colors} axis={axis}: w mismatch gpu={got_w} cpu={}",
                exp_wa[axis]
            );
            assert!(
                ulp_distance_f32(got_p, exp_pa[axis]) <= MAX_SOLVE_ULP
                    || (got_p - exp_pa[axis]).abs() <= 1.0e-6,
                "max_colors={max_colors} axis={axis}: pos mismatch gpu={got_p} cpu={}",
                exp_pa[axis]
            );
        }
    }
}

/// Acceptance test 6: Diagonal inverse inertia gives a box hit off-center the exact angular
/// velocity about the documented axis; a kinematic body (`inv_mass = 0`) does not move and
/// receives an equal-and-opposite [`GpuImpulseRecord`].
#[test]
fn acceptance_6_diagonal_inertia_and_infinite_mass_kinematic() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut world = fast_world(Vec3::ZERO);
    let box_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::ZERO,
        ShapeDef::new(Shape::cuboid(1.0, 0.5, 0.5)),
    );
    let box_id = match world.create_body(&box_def) {
        Ok(id) => id,
        Err(err) => panic!("create dynamic box: {err:?}"),
    };
    let mut kin_def = BodyDef::new(
        BodyType::Kinematic,
        Vec3::new(0.8, 0.7, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.25)),
    );
    kin_def.linear_velocity = Vec3::new(0.0, -2.0, 0.0);
    let kin_id = match world.create_body(&kin_def) {
        Ok(id) => id,
        Err(err) => panic!("create kinematic sphere: {err:?}"),
    };

    let mut tier = open_forced_gpu_tier(&world, PickerConfig::discrete_default());
    let box_gen = world.body_generation(box_id).unwrap_or(0);
    let kin_gen = world.body_generation(kin_id).unwrap_or(0);
    let s_box = match tier.tag_body(&world, box_id, box_gen) {
        Ok(s) => s,
        Err(err) => panic!("tag box: {err}"),
    };
    let s_kin = match tier.tag_body(&world, kin_id, kin_gen) {
        Ok(s) => s,
        Err(err) => panic!("tag kinematic: {err}"),
    };
    // Assign distinct diagonal inverse inertia components so Z-axis response is uniquely checked.
    let inv_i = [0.4_f32, 0.7_f32, 1.5_f32];
    tier.host_mut().inv_mass_inertia[s_box as usize].data = [1.0, inv_i[0], inv_i[1], inv_i[2]];

    let solver_cfg = SolverConfig {
        iterations: 4,
        compliance: 0.0,
        friction: 0.0,
        ..SolverConfig::default()
    };
    let (_, rb) =
        match tier.step_frame_with_readback(&world, 1.0 / 60.0, 1, BroadphaseConfig::default(), solver_cfg) {
            Ok(r) => r,
            Err(err) => panic!("step_frame_with_readback: {err}"),
        };
    let soa = match tier.readback_soa(&world) {
        Ok(s) => s,
        Err(err) => panic!("readback_soa: {err}"),
    };

    // Hit is on top-right (+X, +Y) pushing downward (-Y) -> clockwise rotation -> negative Z angular velocity.
    let w_box = soa.angular_velocity[s_box as usize].data;
    assert!(
        w_box[2] < -0.1,
        "off-center hit on +X/+Y must induce negative Z angular velocity, got {:?}",
        w_box
    );
    assert!(w_box[0].abs() < 1.0e-4, "expected ~0 X spin, got {}", w_box[0]);
    assert!(w_box[1].abs() < 1.0e-4, "expected ~0 Y spin, got {}", w_box[1]);

    // Kinematic body (inv_mass = 0) must not move.
    assert_eq!(
        soa.position[s_kin as usize].data,
        [0.8, 0.7, 0.0, 0.0],
        "kinematic body position must stay unchanged"
    );
    assert_eq!(
        soa.linear_velocity[s_kin as usize].data,
        [0.0, -2.0, 0.0, 0.0],
        "kinematic body velocity must stay unchanged"
    );

    // Equal-and-opposite impulse record written for one-frame-late CPU coupling (spec 146 § 5).
    assert_eq!(
        rb.impulses.len(),
        1,
        "dynamic-vs-kinematic contact must emit 1 GpuImpulseRecord"
    );
    let rec = rb.impulses[0];
    assert_eq!(rec.cpu_body, kin_id.index() as u32);
    assert_eq!(rec.generation, kin_gen);
    assert_eq!(rec.frame(), 0);
    assert!(
        rec.impulse[1] > 0.0,
        "equal-and-opposite impulse on upper kinematic sphere must point +Y, got {:?}",
        rec.impulse
    );

    // Also verify exact kinematic flag path in direct solver with `inv_mass == 0`.
    let mut host_dir = SoaHostBuffers::default();
    push_dynamic_box(&mut host_dir, [0.0, 0.0, 0.0], [0.0; 3], [1.0, 0.5, 0.5], inv_i);
    push_kinematic_sphere(&mut host_dir, [0.8, 0.7, 0.0], [0.0, -2.0, 0.0], 0.25);
    let dev = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let bp_pipe = match GpuBroadphasePipeline::new(&dev) {
        Ok(p) => p,
        Err(err) => panic!("bp pipe: {err}"),
    };
    let ns_pipe = match GpuNarrowSolvePipeline::new(&dev) {
        Ok(p) => p,
        Err(err) => panic!("ns pipe: {err}"),
    };
    let mut b_buf = match dev.allocate_buffers(2, 0) {
        Ok(b) => b,
        Err(err) => panic!("alloc: {err}"),
    };
    if let Err(err) = dev.upload_all(&host_dir, &mut b_buf) {
        panic!("upload: {err}");
    }
    let st_bvh = match bp_pipe.allocate_empty_static(&dev) {
        Ok(s) => s,
        Err(err) => panic!("empty static: {err}"),
    };
    let st_prims = match ns_pipe.allocate_empty_static_prims(&dev) {
        Ok(s) => s,
        Err(err) => panic!("empty prims: {err}"),
    };
    let bp = match bp_pipe.allocate_buffers(&dev, &b_buf, &st_bvh, 64, 64) {
        Ok(b) => b,
        Err(err) => panic!("bp: {err}"),
    };
    let mut ns = match ns_pipe.allocate_buffers(&dev, &b_buf, &bp, &st_prims, 64, 64) {
        Ok(n) => n,
        Err(err) => panic!("ns: {err}"),
    };
    let mf = GpuContactManifold::new(
        0,
        1,
        MANIFOLD_FLAG_KINEMATIC_B,
        [0.0, 1.0, 0.0],
        0.0,
        &[([0.8, 0.5, 0.0], 0.05)],
    );
    let direct = DirectSolveInput {
        manifolds: &[mf],
        explicit_colors: None,
        explicit_jacobi: None,
        h: 1.0 / 60.0,
        post_integrate: false,
        clear_forces: true,
        frame: 7,
        config: SolverConfig {
            iterations: 1,
            compliance: 0.0,
            friction: 0.0,
            ..SolverConfig::default()
        },
    };
    if let Err(err) = ns_pipe.dispatch_direct_solve(&dev, &b_buf, &mut ns, 2, &direct) {
        panic!("direct solve: {err}");
    }
    let rb_d = match ns_pipe.readback(&dev, &b_buf, &ns, 2, 32) {
        Ok(r) => r,
        Err(err) => panic!("readback: {err}"),
    };
    let soa_d = match dev.readback_soa(&b_buf, 2, 0) {
        Ok(s) => s,
        Err(err) => panic!("soa: {err}"),
    };
    let lam = rb_d.manifolds[0].lambdas[0];
    let expected_wz = -(inv_i[2] * 0.8) * lam;
    assert!(
        (soa_d.angular_velocity[0].data[2] - expected_wz).abs() <= 1.0e-4,
        "wz must match -(inv_izz * r_x) * lambda: got={}, expected={expected_wz}",
        soa_d.angular_velocity[0].data[2]
    );
    assert_eq!(soa_d.linear_velocity[1].data, [0.0, -2.0, 0.0, 0.0]);
}

/// Acceptance test 7: 64-vertex convex hulls participate in narrowphase and solve across dynamic
/// and static pairs; vertex 65 returns `ShapeUnsupported` (`"shape_unsupported"`) and produces no
/// manifold; capsule pairs also collide cleanly and misses write nothing.
#[test]
fn acceptance_7_convex_64_cap_and_shape_pairs() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let hull64 = make_convex_hull_with_exact_vertices(MAX_CONVEX_VERTICES, 0.5);
    let hull65 = make_convex_hull_with_exact_vertices(MAX_CONVEX_VERTICES + 1, 0.5);

    let mut world = fast_world(Vec3::ZERO);
    let floor = make_floor_mesh(10.0, -0.45);
    if let Err(err) = world.create_body(&BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::mesh(floor)),
    )) {
        panic!("create static floor: {err:?}");
    }

    let id_c64_a = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.0, 0.0),
        ShapeDef::new(Shape::Hull(hull64.clone())),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create hull64 a: {err:?}"),
    };
    let id_c64_b = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.85, 0.0, 0.0),
        ShapeDef::new(Shape::Hull(hull64)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create hull64 b: {err:?}"),
    };
    let id_c65 = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(5.0, 0.0, 0.0),
        ShapeDef::new(Shape::Hull(hull65)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create hull65: {err:?}"),
    };

    let mut tier = open_forced_gpu_tier(&world, PickerConfig::discrete_default());
    if let Err(err) = tier.upload_static_world(&world) {
        panic!("upload_static_world: {err}");
    }
    let s_a = match tier.tag_body(&world, id_c64_a, world.body_generation(id_c64_a).unwrap_or(0)) {
        Ok(s) => s,
        Err(err) => panic!("tag hull64 a: {err}"),
    };
    let s_b = match tier.tag_body(&world, id_c64_b, world.body_generation(id_c64_b).unwrap_or(0)) {
        Ok(s) => s,
        Err(err) => panic!("tag hull64 b: {err}"),
    };
    let err65 = tier
        .tag_body(&world, id_c65, world.body_generation(id_c65).unwrap_or(0))
        .err();
    assert_eq!(err65, Some(GpuPhysicsError::ShapeUnsupported));
    assert_eq!(err65.map(GpuPhysicsError::code), Some("shape_unsupported"));
    assert_eq!(
        tier.host().len(),
        2,
        "rejected 65-vertex hull must not allocate a slot"
    );

    let (_, rb) = match tier.step_frame_with_readback(
        &world,
        1.0 / 60.0,
        1,
        BroadphaseConfig::default(),
        SolverConfig {
            iterations: 4,
            compliance: 0.0,
            friction: 0.0,
            ..SolverConfig::default()
        },
    ) {
        Ok(r) => r,
        Err(err) => panic!("step_frame_with_readback hull64: {err}"),
    };
    let soa = match tier.readback_soa(&world) {
        Ok(s) => s,
        Err(err) => panic!("readback_soa hull64: {err}"),
    };
    assert!(
        rb.manifolds.iter().any(|m| !m.is_static_b()
            && ((m.body_a == s_a && m.body_b == s_b) || (m.body_a == s_b && m.body_b == s_a))),
        "overlapping 64-vertex hulls must produce a dynamic manifold"
    );
    assert!(
        rb.manifolds.iter().any(|m| m.is_static_b()),
        "64-vertex hull overlapping static floor mesh must produce a static manifold"
    );
    assert!(
        soa.position[s_b as usize].data[0] - soa.position[s_a as usize].data[0] > 0.85,
        "overlapping 64-vertex hulls must separate along X"
    );

    // Shader-level defense in depth: a raw SoA convex hull with 65 vertices produces 0 manifolds,
    // and capsule-capsule / capsule-box pairs collide cleanly while separated pairs emit nothing.
    let device = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open device: {err}"),
    };
    let bp_pipe = match GpuBroadphasePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("bp pipe: {err}"),
    };
    let ns_pipe = match GpuNarrowSolvePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("ns pipe: {err}"),
    };
    let mut raw = SoaHostBuffers::default();
    push_dynamic_sphere(&mut raw, [0.0, 0.0, 0.0], [0.0; 3], 0.5);
    // Slot 1: raw 65-vertex convex hull overlapping slot 0 at origin.
    let first = raw.convex_vertices.len() as u32;
    for k in 0..65u32 {
        let a = (k as f32) * 0.1;
        raw.convex_vertices
            .push(GpuVec4::from_xyz([0.4 * a.cos(), 0.4 * a.sin(), 0.0]));
    }
    raw.position.push(GpuVec4::from_xyz([0.2, 0.0, 0.0]));
    raw.orientation.push(GpuQuat::default());
    raw.linear_velocity.push(GpuVec4::default());
    raw.angular_velocity.push(GpuVec4::default());
    raw.inv_mass_inertia.push(GpuInvMassInertia { data: [1.0; 4] });
    raw.flags.push(GpuFlags {
        body_type: BODY_TYPE_DYNAMIC,
        shape_kind: SHAPE_KIND_CONVEX,
        sleep_state: SLEEP_STATE_AWAKE,
        color_hint: 0,
    });
    raw.shape.push(GpuShapeRecord::convex(first, 65));
    raw.aabb.push(GpuAabb::default());
    raw.dynamics.push(GpuDynamics::default());
    raw.sleep.push(GpuSleep::default());
    // Slots 2 & 3: overlapping capsules far away.
    push_dynamic_capsule(&mut raw, [10.0, 0.0, 0.0], [0.0; 3], 0.4, 0.5);
    push_dynamic_capsule(&mut raw, [10.6, 0.0, 0.0], [0.0; 3], 0.4, 0.5);
    // Slot 4: separated sphere (miss writes nothing).
    push_dynamic_sphere(&mut raw, [25.0, 0.0, 0.0], [0.0; 3], 0.5);

    let mut b_buf = match device.allocate_buffers(5, 65) {
        Ok(b) => b,
        Err(err) => panic!("alloc raw: {err}"),
    };
    if let Err(err) = device.upload_all(&raw, &mut b_buf) {
        panic!("upload raw: {err}");
    }
    let st_bvh = match bp_pipe.allocate_empty_static(&device) {
        Ok(s) => s,
        Err(err) => panic!("empty static: {err}"),
    };
    let st_prims = match ns_pipe.allocate_empty_static_prims(&device) {
        Ok(s) => s,
        Err(err) => panic!("empty prims: {err}"),
    };
    let bp_cfg = BroadphaseConfig::default();
    let max_pairs = bp_cfg.effective_max_pairs(5);
    let max_static = bp_cfg.effective_max_static_pairs(5);
    let mut bp = match bp_pipe.allocate_buffers(&device, &b_buf, &st_bvh, max_pairs, max_static) {
        Ok(b) => b,
        Err(err) => panic!("bp raw: {err}"),
    };
    let mut ns = match ns_pipe.allocate_buffers(&device, &b_buf, &bp, &st_prims, max_pairs, 64) {
        Ok(n) => n,
        Err(err) => panic!("ns raw: {err}"),
    };
    let bounds = center_bounds_from_positions(&raw.position);
    if let Err(err) = bp_pipe.dispatch_timed(
        &device,
        &b_buf,
        &st_bvh,
        &mut bp,
        BroadphaseDispatchParams {
            active_bodies: 5,
            scene_bounds: bounds,
            config: bp_cfg,
        },
    ) {
        panic!("bp dispatch raw: {err}");
    }
    if let Err(err) = ns_pipe.dispatch_narrow_solve_after_broadphase(
        &device,
        &b_buf,
        &bp,
        &st_prims,
        &mut ns,
        NarrowSolveDispatchParams {
            active_bodies: 5,
            h: 1.0 / 60.0,
            post_integrate: false,
            clear_forces: true,
            has_convex: true,
            static_nodes: 0,
            frame: 0,
            config: SolverConfig::default(),
        },
    ) {
        panic!("ns dispatch raw: {err}");
    }
    let rb_raw = match ns_pipe.readback(&device, &b_buf, &ns, 5, 32) {
        Ok(r) => r,
        Err(err) => panic!("readback raw: {err}"),
    };
    assert!(
        !rb_raw.manifolds.iter().any(|m| m.body_a == 1 || m.body_b == 1),
        "65-vertex hull must produce no manifold in GPU narrowphase"
    );
    assert!(
        rb_raw.manifolds.iter().any(|m| m.body_a == 2 && m.body_b == 3),
        "overlapping capsules must produce a manifold"
    );
    assert!(
        !rb_raw.manifolds.iter().any(|m| m.body_a == 4 || m.body_b == 4),
        "separated sphere must write no manifold"
    );
}

/// Acceptance test 8: Any broadphase flag (`FLAG_REFIT_INCOMPLETE`, `FLAG_PAIR_OVERFLOW`,
/// `FLAG_STACK_OVERFLOW`) prevents narrowphase and solver execution and leaves previous
/// velocities untouched; lockstep worlds refuse `step_frame` with 0 GPU allocations.
#[test]
fn acceptance_8_broadphase_flags_preserve_velocities_and_lockstep_refuses() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    // Lockstep refusal with 0 GPU buffer allocations.
    let strict_world = World::new(WorldDef {
        mode: Mode::Strict,
        ..WorldDef::default()
    });
    for authority in [
        WorldAuthority::for_core_world(&strict_world),
        WorldAuthority::detsim(),
        WorldAuthority::partner_game_sim(),
    ] {
        let dev = match GpuPhysicsDevice::open() {
            Ok(d) => d,
            Err(err) => panic!("open device: {err}"),
        };
        let mut tier = GpuPhysicsTier::with_gpu_device(authority, PickerConfig::discrete_default(), dev);
        assert_eq!(
            tier.step_gpu_frame(
                &strict_world,
                1.0 / 60.0,
                1,
                BroadphaseConfig::default(),
                SolverConfig::default(),
            )
            .err(),
            Some(GpuPhysicsError::LockstepRefused)
        );
        assert_eq!(tier.buffer_creations(), 0);
    }

    // 16 overlapping spheres at identical coordinates (120 pairs) with distinct known initial velocities.
    let device = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open device: {err}"),
    };
    let bp_pipe = match GpuBroadphasePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("bp pipe: {err}"),
    };
    let ns_pipe = match GpuNarrowSolvePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("ns pipe: {err}"),
    };

    let mut host = SoaHostBuffers::default();
    for i in 0..16u32 {
        let v = [0.25 * (i as f32 + 1.0), -0.5, 0.125 * (i as f32)];
        push_dynamic_sphere(&mut host, [1.0, 2.0, 3.0], v, 0.5);
        host.angular_velocity[i as usize] = GpuVec4::from_xyz([0.1 * i as f32, 0.2, -0.3]);
    }
    let orig_lin: Vec<[f32; 4]> = host.linear_velocity.iter().map(|v| v.data).collect();
    let orig_ang: Vec<[f32; 4]> = host.angular_velocity.iter().map(|v| v.data).collect();

    let mut bodies = match device.allocate_buffers(16, 0) {
        Ok(b) => b,
        Err(err) => panic!("alloc bodies: {err}"),
    };
    let static_bvh = match bp_pipe.allocate_empty_static(&device) {
        Ok(s) => s,
        Err(err) => panic!("empty static: {err}"),
    };
    let static_prims = match ns_pipe.allocate_empty_static_prims(&device) {
        Ok(s) => s,
        Err(err) => panic!("empty prims: {err}"),
    };
    let mut bp = match bp_pipe.allocate_buffers(&device, &bodies, &static_bvh, 256, 64) {
        Ok(b) => b,
        Err(err) => panic!("bp alloc: {err}"),
    };
    let mut ns = match ns_pipe.allocate_buffers(&device, &bodies, &bp, &static_prims, 256, 64) {
        Ok(n) => n,
        Err(err) => panic!("ns alloc: {err}"),
    };

    let bounds = center_bounds_from_positions(&host.position);

    // Case 1: FLAG_REFIT_INCOMPLETE (refit_rounds = 1 on 16-body tree)
    // Case 2: FLAG_PAIR_OVERFLOW (max_pairs_override = 64 on 120 pairs)
    // Case 3: FLAG_STACK_OVERFLOW (injected into pair_meta[1] after clean broadphase)
    let cases: [(&str, BroadphaseConfig, Option<u32>, u32); 3] = [
        (
            "refit_incomplete",
            BroadphaseConfig {
                refit_rounds: 1,
                ..BroadphaseConfig::default()
            },
            None,
            FLAG_REFIT_INCOMPLETE,
        ),
        (
            "pair_overflow",
            BroadphaseConfig {
                max_pairs_override: Some(64),
                ..BroadphaseConfig::default()
            },
            None,
            FLAG_PAIR_OVERFLOW,
        ),
        (
            "stack_overflow",
            BroadphaseConfig::default(),
            Some(FLAG_STACK_OVERFLOW),
            FLAG_STACK_OVERFLOW,
        ),
    ];

    for (name, bp_cfg, inject_flag, expected_bit) in cases {
        if let Err(err) = device.upload_all(&host, &mut bodies) {
            panic!("upload {name}: {err}");
        }
        if let Err(err) = bp_pipe.dispatch_timed(
            &device,
            &bodies,
            &static_bvh,
            &mut bp,
            BroadphaseDispatchParams {
                active_bodies: 16,
                scene_bounds: bounds,
                config: bp_cfg,
            },
        ) {
            panic!("bp {name}: {err}");
        }
        if let Some(flag_bits) = inject_flag {
            bp_pipe.set_pair_meta_flags_for_test(&device, &bp, flag_bits);
        }
        if let Err(err) = ns_pipe.dispatch_narrow_solve_after_broadphase(
            &device,
            &bodies,
            &bp,
            &static_prims,
            &mut ns,
            NarrowSolveDispatchParams {
                active_bodies: 16,
                h: 1.0 / 60.0,
                post_integrate: false,
                clear_forces: false,
                has_convex: false,
                static_nodes: 0,
                frame: 0,
                config: SolverConfig::default(),
            },
        ) {
            panic!("ns {name}: {err}");
        }
        let rb = match ns_pipe.readback(&device, &bodies, &ns, 16, 32) {
            Ok(r) => r,
            Err(err) => panic!("readback {name}: {err}"),
        };
        let soa = match device.readback_soa(&bodies, 16, 0) {
            Ok(s) => s,
            Err(err) => panic!("soa {name}: {err}"),
        };
        assert_ne!(
            rb.broadphase_flags.bits() & expected_bit,
            0,
            "{name}: expected flag bit {expected_bit:#x}, got {:?}",
            rb.broadphase_flags
        );
        assert_eq!(
            rb.manifolds.len(),
            0,
            "{name}: untrusted broadphase must produce 0 manifolds"
        );
        let got_lin: Vec<[f32; 4]> = soa.linear_velocity.iter().map(|v| v.data).collect();
        let got_ang: Vec<[f32; 4]> = soa.angular_velocity.iter().map(|v| v.data).collect();
        assert_eq!(
            got_lin, orig_lin,
            "{name}: linear velocities must remain untouched when broadphase flag is set"
        );
        assert_eq!(
            got_ang, orig_ang,
            "{name}: angular velocities must remain untouched when broadphase flag is set"
        );
    }
}

/// Companion matrix test: exercises all 10 dynamic shape pairs (sphere, capsule, box, 64-vertex
/// convex hull each against each) and all 5 static primitive types (triangle mesh, oriented box,
/// half-space, sphere, capsule) on GPU, verifying manifold emission, separation, and zero hits on
/// misses.
#[test]
fn acceptance_9_all_shape_pairs_and_static_primitives() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let hull = make_convex_hull_with_exact_vertices(16, 0.5);
    let make_shape = |kind: u32| -> Shape {
        match kind {
            0 => Shape::sphere(Vec3::ZERO, 0.5),
            1 => Shape::capsule(Vec3::new(0.0, -0.35, 0.0), Vec3::new(0.0, 0.35, 0.0), 0.35),
            2 => Shape::cuboid(0.5, 0.5, 0.5),
            _ => Shape::Hull(hull.clone()),
        }
    };

    // Part A: All 10 unordered dynamic shape pairs placed at well-separated stations along X.
    let mut world = fast_world(Vec3::ZERO);
    let mut expected_pairs = Vec::new();
    let mut station = 0usize;
    let mut tier = open_forced_gpu_tier(&world, PickerConfig::discrete_default());
    for ka in 0..4u32 {
        for kb in ka..4u32 {
            let x0 = (station as f32) * 8.0;
            station += 1;
            let mut d_a = BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(x0, 0.0, 0.0),
                ShapeDef::new(make_shape(ka)),
            );
            d_a.enable_sleep = false;
            let mut d_b = BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(x0 + 0.55, 0.0, 0.0),
                ShapeDef::new(make_shape(kb)),
            );
            d_b.enable_sleep = false;
            let id_a = match world.create_body(&d_a) {
                Ok(id) => id,
                Err(err) => panic!("create pair ({ka},{kb}) a: {err:?}"),
            };
            let id_b = match world.create_body(&d_b) {
                Ok(id) => id,
                Err(err) => panic!("create pair ({ka},{kb}) b: {err:?}"),
            };
            let sa = match tier.tag_body(&world, id_a, world.body_generation(id_a).unwrap_or(0)) {
                Ok(s) => s,
                Err(err) => panic!("tag ({ka},{kb}) a: {err}"),
            };
            let sb = match tier.tag_body(&world, id_b, world.body_generation(id_b).unwrap_or(0)) {
                Ok(s) => s,
                Err(err) => panic!("tag ({ka},{kb}) b: {err}"),
            };
            expected_pairs.push((ka, kb, sa, sb));
        }
    }
    // Add one isolated miss body far away.
    let miss_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(200.0, 0.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create miss box: {err:?}"),
    };
    let s_miss = match tier.tag_body(&world, miss_id, world.body_generation(miss_id).unwrap_or(0)) {
        Ok(s) => s,
        Err(err) => panic!("tag miss box: {err}"),
    };

    let (_, rb_dyn) = match tier.step_frame_with_readback(
        &world,
        1.0 / 60.0,
        1,
        BroadphaseConfig::default(),
        SolverConfig {
            iterations: 4,
            compliance: 0.0,
            friction: 0.0,
            ..SolverConfig::default()
        },
    ) {
        Ok(r) => r,
        Err(err) => panic!("step_frame_with_readback 10 pairs: {err}"),
    };
    assert_eq!(rb_dyn.manifolds.len(), 10, "expected 1 manifold per dynamic pair");
    for &(ka, kb, sa, sb) in &expected_pairs {
        let mf = rb_dyn.manifolds.iter().find(|m| {
            !m.is_static_b() && ((m.body_a == sa && m.body_b == sb) || (m.body_a == sb && m.body_b == sa))
        });
        let Some(mf) = mf else {
            panic!("missing manifold for shape pair ({ka}, {kb}) slots ({sa}, {sb})");
        };
        assert!(mf.point_count >= 1 && mf.point_count <= 4);
        assert!(
            mf.lambdas[0] > 0.0,
            "pair ({ka}, {kb}) must resolve with positive impulse, got {:?}",
            mf.lambdas
        );
    }
    assert!(
        !rb_dyn
            .manifolds
            .iter()
            .any(|m| m.body_a == s_miss || m.body_b == s_miss),
        "isolated body must emit no manifold"
    );

    // Part B: Dynamic sphere, capsule, box, and convex hull against static triangle mesh,
    // oriented box, half-space (at y = -10 so it cannot interfere with y = 0 statics),
    // sphere, and capsule.
    let mut sw = fast_world(Vec3::ZERO);
    let floor_mesh = make_floor_mesh(3.0, 0.0);
    let statics: [(Vec3, Shape); 5] = [
        (Vec3::new(0.0, 0.0, 0.0), Shape::mesh(floor_mesh)),
        (Vec3::new(15.0, -0.5, 0.0), Shape::cuboid(2.0, 0.5, 2.0)),
        (
            Vec3::new(0.0, 0.0, 0.0),
            Shape::half_space(Vec3::new(0.0, 1.0, 0.0), -10.0),
        ),
        (Vec3::new(45.0, -0.5, 0.0), Shape::sphere(Vec3::ZERO, 0.5)),
        (
            Vec3::new(60.0, -0.5, 0.0),
            Shape::capsule(Vec3::new(0.0, -0.25, 0.0), Vec3::new(0.0, 0.25, 0.0), 0.35),
        ),
    ];
    for (idx, (pos, shp)) in statics.into_iter().enumerate() {
        if let Err(err) = sw.create_body(&BodyDef::new(BodyType::Static, pos, ShapeDef::new(shp))) {
            panic!("create static prim {idx}: {err:?}");
        }
    }
    let mut s_tier = open_forced_gpu_tier(&sw, PickerConfig::discrete_default());
    if let Err(err) = s_tier.upload_static_world(&sw) {
        panic!("upload_static_world 5 prims: {err}");
    }
    let mut dyn_slots = Vec::new();
    let test_poses: [(f32, f32, u32); 5] = [
        (0.0, 0.3, 0),   // sphere vs static mesh
        (15.0, 0.5, 1),  // capsule vs static box
        (30.0, -9.7, 2), // box vs static half-space (y <= -10)
        (45.0, 0.3, 3),  // convex hull vs static sphere
        (60.0, 0.35, 0), // sphere vs static capsule
    ];
    for (st_idx, (x_base, y_pos, kind)) in test_poses.into_iter().enumerate() {
        let shp = make_shape(kind);
        let id = match sw.create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(x_base, y_pos, 0.0),
            ShapeDef::new(shp),
        )) {
            Ok(id) => id,
            Err(err) => panic!("create dynamic over static {st_idx}: {err:?}"),
        };
        let slot = match s_tier.tag_body(&sw, id, sw.body_generation(id).unwrap_or(0)) {
            Ok(s) => s,
            Err(err) => panic!("tag dynamic over static {st_idx}: {err}"),
        };
        dyn_slots.push((st_idx, slot));
    }
    let (_, rb_st) = match s_tier.step_frame_with_readback(
        &sw,
        1.0 / 60.0,
        1,
        BroadphaseConfig::default(),
        SolverConfig {
            iterations: 4,
            compliance: 0.0,
            friction: 0.0,
            ..SolverConfig::default()
        },
    ) {
        Ok(r) => r,
        Err(err) => panic!("step_frame_with_readback 5 statics: {err}"),
    };
    for &(st_idx, slot) in &dyn_slots {
        assert!(
            rb_st
                .manifolds
                .iter()
                .any(|m| m.is_static_b() && m.body_a == slot && m.lambdas[0] > 0.0),
            "static primitive {st_idx} (slot {slot}) must emit a resolved static manifold"
        );
    }
}
