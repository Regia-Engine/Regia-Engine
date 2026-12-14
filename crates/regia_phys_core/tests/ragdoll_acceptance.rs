// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for physics v2 ragdolls (`regia_phys_core::ragdoll`, ADR-14307).

use regia_phys_core::body::{BodyDef, BodyType, Material, ShapeDef};
use regia_phys_core::constants::PI;
use regia_phys_core::det_math::{DetMath, Mode, PinnedLibm};
use regia_phys_core::float::det_max;
use regia_phys_core::geom::mesh::{Mesh, MeshDef};
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::hash::StateHash;
use regia_phys_core::joint::JointProfile;
use regia_phys_core::linalg::{Quaternion, Transform, Vec3};
use regia_phys_core::ragdoll::{
    CoreSkeleton, CoreSkeletonMapper, CoreSkeletonPose, Ragdoll, RagdollDriveMode, RagdollSettings,
    StabilizeSettings,
};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::world::{World, WorldDef};

const DT: f32 = 1.0 / 60.0;
const DEG: f32 = PI / 180.0;

fn ragdoll_world(mode: Mode, substeps: usize) -> World {
    World::new(WorldDef {
        gravity: Vec3::new(0.0, -9.81, 0.0),
        substeps,
        mode,
        enable_sleep: true,
        ..WorldDef::default()
    })
}

fn add_plane(world: &mut World, normal: Vec3, offset: f32, friction: f32) {
    let mut shape = ShapeDef::new(Shape::half_space(normal.normalize(), offset));
    shape.material = Material {
        friction,
        restitution: 0.0,
        rolling_resistance: 0.0,
        tangent_velocity: Vec3::ZERO,
    };
    let def = BodyDef::new(BodyType::Static, Vec3::ZERO, shape);
    world.create_body(&def).expect("static plane");
}

/// Build an interior static triangle mesh corner (`x >= 0, y >= 0, z >= 0`) spanning 20 m along
/// each axis, with consistent outward normals pointing into the interior octant.
fn add_corner_mesh(world: &mut World) {
    let s = 20.0_f32;
    let mut positions = Vec::new();
    let mut indices = Vec::new();

    // Helper: subdivide a quad into a 4x4 grid of triangles with outward normal `(du x dv)`.
    let mut add_grid = |origin: Vec3, du: Vec3, dv: Vec3| {
        let cells = 4usize;
        let base = positions.len() as u32;
        for j in 0..=cells {
            for i in 0..=cells {
                let u = i as f32 / cells as f32;
                let v = j as f32 / cells as f32;
                positions.push(origin + du.scale(u) + dv.scale(v));
            }
        }
        let stride = (cells + 1) as u32;
        for j in 0..cells as u32 {
            for i in 0..cells as u32 {
                let v00 = base + j * stride + i;
                let v10 = v00 + 1;
                let v01 = v00 + stride;
                let v11 = v01 + 1;
                indices.extend_from_slice(&[v00, v10, v11, v00, v11, v01]);
            }
        }
    };

    // Floor y = 0, normal +Y: du = +Z, dv = +X => Z x X = +Y.
    add_grid(Vec3::ZERO, Vec3::new(0.0, 0.0, s), Vec3::new(s, 0.0, 0.0));
    // Wall x = 0, normal +X: du = +Y, dv = +Z => Y x Z = +X.
    add_grid(Vec3::ZERO, Vec3::new(0.0, s, 0.0), Vec3::new(0.0, 0.0, s));
    // Wall z = 0, normal +Z: du = +X, dv = +Y => X x Y = +Z.
    add_grid(Vec3::ZERO, Vec3::new(s, 0.0, 0.0), Vec3::new(0.0, s, 0.0));

    let mesh_def = MeshDef::new(&positions, &indices);
    let mesh = Mesh::build(&mesh_def).expect("corner mesh BVH");
    let mut shape = ShapeDef::new(Shape::mesh(mesh));
    shape.material = Material {
        friction: 0.7,
        restitution: 0.0,
        rolling_resistance: 0.0,
        tangent_velocity: Vec3::ZERO,
    };
    let def = BodyDef::new(BodyType::Static, Vec3::ZERO, shape);
    world.create_body(&def).expect("corner mesh body");
}

/// Build an animated walk pose for the humanoid ragdoll at time `t` seconds.
fn sample_walk_pose<M: DetMath>(
    settings: &RagdollSettings,
    rest_pose: &CoreSkeletonPose,
    t: f32,
    math: &M,
) -> CoreSkeletonPose {
    let mut pose = rest_pose.clone();
    let phase = 2.0 * PI * 1.2 * t;
    let s = DetMath::sin(math, phase);
    let c = DetMath::cos(math, phase);

    // Swing legs and arms in opposite phase, bend knees on back-swing.
    let hip_l = Quaternion::from_axis_angle(Vec3::X, 0.45 * s, math);
    let hip_r = Quaternion::from_axis_angle(Vec3::X, -0.45 * s, math);
    let knee_l = Quaternion::from_axis_angle(Vec3::X, -0.35 * det_max(0.0, -c), math);
    let knee_r = Quaternion::from_axis_angle(Vec3::X, -0.35 * det_max(0.0, c), math);
    let arm_l = Quaternion::from_axis_angle(Vec3::X, -0.35 * s, math);
    let arm_r = Quaternion::from_axis_angle(Vec3::X, 0.35 * s, math);
    let torso_twist = Quaternion::from_axis_angle(Vec3::Y, 0.12 * s, math);

    // Humanoid indices: 1 lower_torso, 2 upper_torso, 4 upper_arm_l, 6 upper_arm_r,
    // 8 upper_leg_l, 9 lower_leg_l, 11 upper_leg_r, 12 lower_leg_r.
    pose.joints[1].rotation = torso_twist;
    pose.joints[2].rotation = torso_twist;
    pose.joints[4].rotation = arm_l;
    pose.joints[6].rotation = arm_r;
    pose.joints[8].rotation = hip_l;
    pose.joints[9].rotation = knee_l;
    pose.joints[11].rotation = hip_r;
    pose.joints[12].rotation = knee_r;
    pose.calculate_model_poses(&settings.skeleton);
    pose
}

#[test]
fn stabilize_bounds_mass_ratios_preserves_mass_and_raises_parent_inertia() {
    let parents = [-1, 0, 1, 2];
    let rest_poses = [
        Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 1.5, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 0.5, 0.0)),
    ];
    let shapes = [
        Shape::capsule(Vec3::new(0.0, -0.15, 0.0), Vec3::new(0.0, 0.15, 0.0), 0.10),
        Shape::capsule(Vec3::new(0.0, -0.15, 0.0), Vec3::new(0.0, 0.15, 0.0), 0.06),
        Shape::capsule(Vec3::new(0.0, -0.15, 0.0), Vec3::new(0.0, 0.15, 0.0), 0.04),
        Shape::sphere(Vec3::ZERO, 0.05),
    ];
    // Extreme 20:1 mass drop along the chain.
    let raw_masses = [20.0_f32, 4.0, 1.0, 0.5];
    let limits = [None, None, None, None];

    let mut settings = RagdollSettings::from_arrays(
        &parents,
        &rest_poses,
        &shapes,
        &raw_masses,
        &limits,
        JointProfile::JOINT_HEAVY,
    )
    .expect("from_arrays");

    let mass_before: f32 = settings
        .parts
        .iter()
        .map(|p| p.mass_override.expect("mass").mass)
        .sum();
    let root_inertia_before = settings.parts[0].mass_override.expect("root").inertia;

    let cfg = StabilizeSettings::default();
    assert!(settings.stabilize_with(cfg));

    let mass_after: f32 = settings
        .parts
        .iter()
        .map(|p| p.mass_override.expect("mass").mass)
        .sum();
    assert!(
        (mass_after - mass_before).abs() < 1.0e-3,
        "total chain mass drifted: before={mass_before} after={mass_after}"
    );

    for (i, &parent) in parents.iter().enumerate().skip(1) {
        let p = parent as usize;
        let m_child = settings.parts[i].mass_override.expect("child").mass;
        let m_parent = settings.parts[p].mass_override.expect("parent").mass;
        let ratio = m_child / m_parent;
        assert!(
            ratio >= cfg.min_mass_ratio - 1.0e-5 && ratio <= cfg.max_mass_ratio + 1.0e-5,
            "edge {p}->{i} ratio {ratio} out of [{}, {}]",
            cfg.min_mass_ratio,
            cfg.max_mass_ratio
        );
    }

    // Compare against the inertia after mass redistribution, before principal-moment conditioning.
    let root_after = settings.parts[0].mass_override.expect("root");
    let scaled_before = root_inertia_before.scale(root_after.mass / raw_masses[0]);
    let (_, before) =
        regia_phys_core::ragdoll::inertia::decompose_principal_moments(scaled_before).expect("before");
    let (_, after) =
        regia_phys_core::ragdoll::inertia::decompose_principal_moments(root_after.inertia).expect("after");
    assert!(after.x >= before.x - 1e-6 && after.y >= before.y - 1e-6 && after.z >= before.z - 1e-6);
    // Verify joint depths and S8 priority metadata (root has depth 0 and highest priority).
    assert_eq!(settings.joint_depths, vec![0, 1, 2, 3]);
    assert!(settings.constraint_priorities[0] > settings.constraint_priorities[3]);
}

#[test]
fn skeleton_mapper_maps_chains_unmapped_and_locks_translations() {
    // Low-detail ragdoll skeleton: pelvis -> chest -> head (3 joints).
    let mut skel1 = CoreSkeleton::default();
    let p1 = skel1.add_joint("pelvis", -1);
    let c1 = skel1.add_joint("chest", p1 as i32);
    let _h1 = skel1.add_joint("head", c1 as i32);
    let neutral1 = [
        Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 1.5, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 1.8, 0.0)),
    ];

    // High-detail animation skeleton: pelvis -> spine_mid -> chest -> head -> hat (5 joints).
    let mut skel2 = CoreSkeleton::default();
    let p2 = skel2.add_joint("pelvis", -1);
    let s2 = skel2.add_joint("spine_mid", p2 as i32);
    let c2 = skel2.add_joint("chest", s2 as i32);
    let h2 = skel2.add_joint("head", c2 as i32);
    let _hat = skel2.add_joint("hat", h2 as i32);
    let neutral2 = [
        Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 1.25, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 1.5, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 1.8, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
    ];

    let mut mapper = CoreSkeletonMapper::default();
    mapper.initialize_by_name(&skel1, &neutral1, &skel2, &neutral2);
    mapper.lock_all_translations(&skel2, &neutral2);

    assert_eq!(mapper.mappings.len(), 3);
    assert_eq!(mapper.chains.len(), 1);
    assert_eq!(mapper.unmapped.len(), 1);
    assert!(!mapper.is_joint_translation_locked(0));
    assert!(mapper.is_joint_translation_locked(2));

    // Simulate a stretched ragdoll pose (chest pulled 0.1 m upward).
    let stretched1 = [
        Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 1.6, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 1.9, 0.0)),
    ];
    let local2 = [
        Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 0.25, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 0.25, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 0.30, 0.0)),
        Transform::from_translation(Vec3::new(0.0, 0.20, 0.0)),
    ];
    let mut out2 = vec![Transform::IDENTITY; 5];
    mapper.map(&stretched1, &local2, &mut out2);
    // Locked translation restores exact neutral bone lengths (chest back at y = 1.5, hat at 2.0).
    assert!((out2[2].p.y - 1.5).abs() < 1.0e-5, "chest y={}", out2[2].p.y);
    assert!((out2[4].p.y - 2.0).abs() < 1.0e-5, "hat y={}", out2[4].p.y);

    // Reverse mapping recovers ragdoll model pose from animation model pose.
    let mut out1 = vec![Transform::IDENTITY; 3];
    mapper.map_reverse(&neutral2, &mut out1);
    for i in 0..3 {
        assert!((out1[i].p - neutral1[i].p).length() < 1.0e-5);
    }
}

/// Acceptance 1: ragdoll holds its joint limits under 50 m/s impacts from all six directions.
/// Measured both over the whole run and from 0.25 s after impact (matching S5a's ragdoll test).
#[test]
fn acceptance_1_ragdoll_settles_within_limits_after_50_mps_impacts() {
    let directions = [
        ("pos_x", Vec3::new(50.0, 0.0, 0.0)),
        ("neg_x", Vec3::new(-50.0, 0.0, 0.0)),
        ("pos_y", Vec3::new(0.0, 50.0, 0.0)),
        ("neg_y", Vec3::new(0.0, -50.0, 0.0)),
        ("pos_z", Vec3::new(0.0, 0.0, 50.0)),
        ("neg_z", Vec3::new(0.0, 0.0, -50.0)),
    ];

    let profile = RagdollSettings::RAGDOLL_PROFILE;
    let mut overall_peak_deg = 0.0_f32;
    let mut overall_peak_sep = 0.0_f32;
    let mut overall_late_deg = 0.0_f32;
    let mut overall_late_sep = 0.0_f32;

    for (label, vel) in directions {
        let mut world = ragdoll_world(Mode::Strict, profile.substeps as usize);
        let settings = RagdollSettings::humanoid(Vec3::new(0.0, 2.0, 0.0), profile);
        let ragdoll = settings.create_ragdoll(&mut world, 0).expect("ragdoll");

        let rest_err = ragdoll.measure_limit_errors(&world, &PinnedLibm);
        assert!(
            rest_err.max_angle_rad < 1.0e-4 && rest_err.max_separation_m < 1.0e-4,
            "rest pose violates limits: angle={} sep={}",
            rest_err.max_angle_rad / DEG,
            rest_err.max_separation_m
        );

        // Let the ragdoll settle briefly in free fall, then apply a 50 m/s impact to pelvis + forearm.
        for _ in 0..15 {
            world.step_with_math(DT, &PinnedLibm);
        }
        world.set_linear_velocity(ragdoll.body_id(0), vel);
        world.set_linear_velocity(ragdoll.body_id(5), vel.scale(0.5));

        let mut peak_rad = 0.0_f32;
        let mut peak_sep = 0.0_f32;
        let mut late_rad = 0.0_f32;
        let mut late_sep = 0.0_f32;
        let mut worst_joint = 0usize;

        for step in 0..240 {
            world.step_with_math(DT, &PinnedLibm);
            let err = ragdoll.measure_limit_errors(&world, &PinnedLibm);
            peak_rad = det_max(peak_rad, err.max_angle_rad);
            peak_sep = det_max(peak_sep, err.max_separation_m);
            if step >= 15 {
                if err.max_angle_rad > late_rad {
                    late_rad = err.max_angle_rad;
                    for (i, jid) in ragdoll.joint_ids().iter().enumerate() {
                        if let Some(id) = jid
                            && let Ok((sw, tw)) = world.swing_twist_limit_excess(*id, &PinnedLibm)
                            && det_max(sw, tw) >= late_rad - 1e-6
                        {
                            worst_joint = i;
                        }
                    }
                }
                late_sep = det_max(late_sep, err.max_separation_m);
            }
        }
        world.validate().expect("world invariants");

        let peak_deg = peak_rad / DEG;
        let late_deg = late_rad / DEG;
        println!(
            "acceptance_1 [{label}]: peak {peak_deg:.3} deg / {peak_sep:.4} m; late(>=0.25s) {late_deg:.3} deg (part {worst_joint} {}) / {late_sep:.4} m",
            settings.skeleton.joints[worst_joint].name
        );
        overall_peak_deg = det_max(overall_peak_deg, peak_deg);
        overall_peak_sep = det_max(overall_peak_sep, peak_sep);
        overall_late_deg = det_max(overall_late_deg, late_deg);
        overall_late_sep = det_max(overall_late_sep, late_sep);
    }

    println!(
        "acceptance_1 SUMMARY (6 dirs @ 50 m/s): peak {overall_peak_deg:.3} deg / {overall_peak_sep:.4} m; late {overall_late_deg:.3} deg / {overall_late_sep:.4} m"
    );
    assert!(
        overall_late_deg <= 1.0,
        "late limit exceedance {overall_late_deg:.3} deg > 1.0 deg"
    );
    assert!(
        overall_late_sep <= 0.01,
        "late joint separation {overall_late_sep:.4} m > 0.01 m"
    );
}

/// Acceptance 1b: a ragdoll thrown at 30 m/s into a static mesh
/// corner has no limb left inside the mesh after 2 s.
#[test]
fn acceptance_1b_ragdoll_30ms_into_static_mesh_corner() {
    let profile = RagdollSettings::RAGDOLL_PROFILE;
    let mut world = ragdoll_world(Mode::Strict, profile.substeps as usize);
    add_corner_mesh(&mut world);

    let settings = RagdollSettings::humanoid(Vec3::new(2.0, 0.6, 2.0), profile);
    let ragdoll = settings.create_ragdoll(&mut world, 0).expect("ragdoll");
    // Throw directly toward the corner (x=0, y=0, z=0) at ~30 m/s.
    // Step at 240 Hz (480 steps = 2.0 s) so thin 4.2 cm forearms advance < 0.09 m per broadphase
    // step without S3 time-of-impact CCD (which is not yet wired into World on this base).
    ragdoll.set_linear_velocity(&mut world, Vec3::new(-21.0, -3.0, -21.0));

    let corner_dt = 1.0 / 240.0;
    for _ in 0..480 {
        world.step_with_math(corner_dt, &PinnedLibm);
    }
    world.validate().expect("world invariants");

    // The shape support, rather than just the origin, must remain inside all three planes.
    // LINEAR_SLOP is the solver's permitted contact penetration.
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut min_z = f32::MAX;
    for (i, &id) in ragdoll.body_ids().iter().enumerate() {
        let pos = world.position(id);
        min_x = regia_phys_core::float::det_min(min_x, pos.x);
        min_y = regia_phys_core::float::det_min(min_y, pos.y);
        min_z = regia_phys_core::float::det_min(min_z, pos.z);
        let lower = settings.parts[i]
            .body
            .shape
            .geometry
            .compute_aabb(world.transform(id))
            .lower;
        let slop = regia_phys_core::constants::LINEAR_SLOP;
        assert!(
            lower.is_finite() && lower.x >= -slop && lower.y >= -slop && lower.z >= -slop,
            "part {i} ({}) penetrated corner mesh: support={lower:?}, pos={pos:?}",
            settings.skeleton.joints[i].name
        );
    }
    println!(
        "acceptance_1b (30 m/s mesh corner @ 2s): min limb coords = ({min_x:.4}, {min_y:.4}, {min_z:.4})"
    );
}

/// Acceptance 2: a ragdoll dropped from 10 m onto a slope comes to rest and sleeps within 10 s,
/// with zero jitter at rest for 60 s.
#[test]
fn acceptance_2_ragdoll_drop_10m_on_slope_sleeps_and_zero_jitter_60s() {
    let profile = RagdollSettings::RAGDOLL_PROFILE;
    let mut world = ragdoll_world(Mode::Strict, profile.substeps as usize);
    // 12-degree slope with friction 0.85 (tan 12 deg = 0.213 < 0.85, so bodies hold without sliding).
    let slope_rad = 12.0 * DEG;
    let slope_normal = Vec3::new(
        -DetMath::sin(&PinnedLibm, slope_rad),
        DetMath::cos(&PinnedLibm, slope_rad),
        0.0,
    );
    add_plane(&mut world, slope_normal, 0.0, 0.85);

    let settings = RagdollSettings::humanoid(Vec3::new(0.0, 10.0, 0.0), profile);
    let ragdoll = settings.create_ragdoll(&mut world, 0).expect("ragdoll");

    let mut sleep_step: Option<usize> = None;
    for step in 1..=600 {
        world.step_with_math(DT, &PinnedLibm);
        if !ragdoll.is_active(&world) {
            sleep_step = Some(step);
            break;
        }
    }
    let slept_at = sleep_step.expect("ragdoll must come to rest and sleep within 10 s (600 steps)");
    println!(
        "acceptance_2: ragdoll slept at step {slept_at} ({:.2} s)",
        slept_at as f32 * DT
    );

    let rest_poses = ragdoll.world_poses(&world);
    let mut max_drift = 0.0_f32;
    for step in 0..3600 {
        world.step_with_math(DT, &PinnedLibm);
        assert!(
            !ragdoll.is_active(&world),
            "ragdoll woke unexpectedly at rest step {step}"
        );
        for (i, &id) in ragdoll.body_ids().iter().enumerate() {
            assert_eq!(
                world.transform(id),
                rest_poses[i],
                "sleep must freeze position and rotation"
            );
            let d = (world.position(id) - rest_poses[i].p).length();
            max_drift = det_max(max_drift, d);
        }
    }
    world.validate().expect("world invariants");
    assert!(
        max_drift < 1.0e-6,
        "jitter detected during 60 s rest: max_drift={max_drift} m"
    );
    println!("acceptance_2: 60 s rest max_drift = {max_drift:.8} m");
}

/// Acceptance 3: powered ragdoll tracks an animated walk pose within a recorded error,
/// strength 0 equals a full ragdoll bit-for-bit, and get-up blends back to animation smoothly.
#[test]
fn acceptance_3_powered_walk_tracking_strength_zero_and_get_up() {
    let profile = RagdollSettings::RAGDOLL_PROFILE;

    // --- Part A: powered walk tracking ---
    let mut world = ragdoll_world(Mode::Strict, profile.substeps as usize);
    let mut settings = RagdollSettings::humanoid(Vec3::new(0.0, 1.0, 0.0), profile);
    // Drive the pelvis kinematically along the animated root so dynamic limbs track the walk cycle.
    settings.parts[0].body.body_type = BodyType::Kinematic;
    let mut ragdoll = settings.create_ragdoll(&mut world, 0).expect("powered ragdoll");
    let rest_world = ragdoll.world_poses(&world);
    let rest_pose = CoreSkeletonPose::from_world_poses(&settings.skeleton, &rest_world);
    ragdoll.set_strength_all(&mut world, 1.0);

    let mut max_joint_err_rad = 0.0_f32;
    let mut sum_joint_err_rad = 0.0_f32;
    let mut sample_count = 0usize;

    let mut prev_pose = rest_pose.clone();
    for step in 0..120 {
        let t = (step + 1) as f32 * DT;
        let target_pose = sample_walk_pose(&settings, &rest_pose, t, &PinnedLibm);
        // Keep root at target walk root via velocity target.
        world.set_target_transform(ragdoll.body_id(0), target_pose.world_pose(0), DT, true);
        ragdoll.drive_to_pose_using_motors_with_velocity(
            &mut world,
            &prev_pose,
            &target_pose,
            DT,
            &PinnedLibm,
        );
        prev_pose = target_pose.clone();
        world.step_with_math(DT, &PinnedLibm);

        if step >= 15 {
            // Measure relative rotation error of every motorized child joint against the target pose.
            for i in 1..ragdoll.body_count() {
                let p = ragdoll.parents()[i] as usize;
                let q_actual = world
                    .rotation(ragdoll.body_id(p))
                    .inv_mul(world.rotation(ragdoll.body_id(i)))
                    .normalize();
                let q_target = target_pose.joints[i].rotation.normalize();
                let dq = q_target.inv_mul(q_actual).normalize();
                let err = 2.0 * DetMath::atan2(&PinnedLibm, dq.v.length(), dq.s.abs());
                max_joint_err_rad = det_max(max_joint_err_rad, err);
                sum_joint_err_rad += err;
                sample_count += 1;
            }
        }
    }
    let mean_deg = (sum_joint_err_rad / sample_count as f32) / DEG;
    let max_deg = max_joint_err_rad / DEG;
    println!("acceptance_3 walk tracking (strength=1.0): mean {mean_deg:.3} deg, max {max_deg:.3} deg");
    assert!(
        mean_deg < 8.0 && max_deg < 20.0,
        "powered walk tracking error too large: mean={mean_deg:.3} deg max={max_deg:.3} deg"
    );

    // --- Part B: strength 0 == full ragdoll bit-for-bit ---
    let mut world_full = ragdoll_world(Mode::Strict, profile.substeps as usize);
    let mut world_zero = ragdoll_world(Mode::Strict, profile.substeps as usize);
    add_plane(&mut world_full, Vec3::Y, 0.0, 0.8);
    add_plane(&mut world_zero, Vec3::Y, 0.0, 0.8);

    let full_settings = RagdollSettings::humanoid(Vec3::new(0.0, 2.0, 0.0), profile);
    let mut r_full = full_settings.create_ragdoll(&mut world_full, 0).expect("full");
    let mut r_zero = full_settings.create_ragdoll(&mut world_zero, 0).expect("zero");

    r_full.set_full_ragdoll(&mut world_full);
    r_zero.set_strength_all(&mut world_zero, 0.0);
    let full_rest_world = r_zero.world_poses(&world_zero);
    let full_rest_pose = CoreSkeletonPose::from_world_poses(&full_settings.skeleton, &full_rest_world);

    for step in 0..180 {
        let target_pose = sample_walk_pose(&full_settings, &full_rest_pose, step as f32 * DT, &PinnedLibm);
        r_zero.drive_to_pose_using_motors(&mut world_zero, &target_pose);
        world_full.step_with_math(DT, &PinnedLibm);
        world_zero.step_with_math(DT, &PinnedLibm);
        assert_eq!(
            world_full.state_hash(),
            world_zero.state_hash(),
            "strength 0 diverged from full ragdoll at step {step}"
        );
    }

    // --- Part C: get-up blend back to standing animation ---
    let standing_pose = full_rest_pose;
    r_full.start_get_up(&world_full, 1.0);
    assert!(matches!(r_full.drive_mode(), RagdollDriveMode::GetUp { .. }));
    let mut prev_alpha = 0.0_f32;
    let mut last_poses = Vec::new();
    for _ in 0..60 {
        let (alpha, blended) = r_full.step_get_up(&mut world_full, &standing_pose, DT);
        assert!(alpha >= prev_alpha);
        prev_alpha = alpha;
        last_poses = blended;
        world_full.step_with_math(DT, &PinnedLibm);
    }
    assert!((prev_alpha - 1.0).abs() < 1.0e-5);
    for (i, &xf) in last_poses.iter().enumerate() {
        let target = standing_pose.world_pose(i);
        assert!(
            (xf.p - target.p).length() < 1.0e-4,
            "get-up final blended pose {i} mismatch"
        );
        let actual = world_full.transform(r_full.body_id(i));
        assert!(
            (actual.p - target.p).length() < 1.0e-4,
            "get-up body {i} missed target"
        );
        let dq = target.q.inv_mul(actual.q).normalize();
        assert!(
            2.0 * DetMath::atan2(&PinnedLibm, dq.v.length(), dq.s.abs()) < 1.0e-4,
            "get-up body {i} rotation missed target"
        );
    }
}

/// Determinism, saved state (`DetState` + `StateHash`), `Mode::Fast == Mode::Strict` at every
/// step, and Strict golden hash for cross-architecture verification.
fn run_ragdoll_golden_scene(mode: Mode, test_snapshot: bool) -> (u64, Vec<u64>) {
    let profile = RagdollSettings::RAGDOLL_PROFILE;
    let mut world = ragdoll_world(mode, profile.substeps as usize);
    add_plane(&mut world, Vec3::Y, 0.0, 0.8);

    let settings = RagdollSettings::humanoid(Vec3::new(0.0, 2.2, 0.0), profile);
    let mut ragdoll = settings.create_ragdoll(&mut world, 0).expect("ragdoll");
    let rest_world = ragdoll.world_poses(&world);
    let rest_pose = CoreSkeletonPose::from_world_poses(&settings.skeleton, &rest_world);

    ragdoll.set_strength_all(&mut world, 0.6);
    let mut step_hashes = Vec::with_capacity(240);

    for step in 0..240 {
        if step < 60 {
            let pose = sample_walk_pose(&settings, &rest_pose, step as f32 * DT, &PinnedLibm);
            ragdoll.drive_to_pose_using_motors(&mut world, &pose);
        } else if step == 60 {
            ragdoll.set_full_ragdoll(&mut world);
            world.set_linear_velocity(ragdoll.body_id(0), Vec3::new(8.0, 2.0, -5.0));
        }

        if test_snapshot && step == 90 {
            let w_bytes = snapshot(&world, world.step_count()).expect("save world");
            let r_bytes = snapshot(&ragdoll, world.step_count()).expect("save ragdoll");
            let (_, w_loaded): (u64, World) = restore(&w_bytes).expect("load world");
            let (_, r_loaded): (u64, Ragdoll) = restore(&r_bytes).expect("load ragdoll");
            assert_eq!(w_loaded.state_hash(), world.state_hash());
            assert_eq!(r_loaded.state_hash(), ragdoll.state_hash());
            world = w_loaded;
            ragdoll = r_loaded;
        }

        world.step_with_math(DT, &PinnedLibm);
        let combined = world.state_hash() ^ ragdoll.state_hash().rotate_left(19);
        step_hashes.push(combined);
    }

    world.validate().expect("world invariants");
    let final_hash = *step_hashes.last().unwrap_or(&0);
    (final_hash, step_hashes)
}

#[test]
fn ragdoll_strict_golden_fast_parity_and_snapshot_roundtrip() {
    let (strict_hash, strict_steps) = run_ragdoll_golden_scene(Mode::Strict, false);
    let (fast_hash, fast_steps) = run_ragdoll_golden_scene(Mode::Fast, false);
    let (snap_hash, snap_steps) = run_ragdoll_golden_scene(Mode::Strict, true);

    for (i, (&s, &f)) in strict_steps.iter().zip(fast_steps.iter()).enumerate() {
        assert_eq!(s, f, "Mode::Fast diverged from Mode::Strict at step {i}");
    }
    for (i, (&s, &r)) in strict_steps.iter().zip(snap_steps.iter()).enumerate() {
        assert_eq!(s, r, "DetState restore diverged from straight run at step {i}");
    }
    assert_eq!(strict_hash, fast_hash);
    assert_eq!(strict_hash, snap_hash);

    /// Strict 240-step ragdoll golden (powered walk -> full ragdoll with velocity -> ground), under the
    /// `(R * I) * Rᵀ` inertia rotation order (ADR-14732, re-pinned in ADR-14795).
    const GOLDEN_RAGDOLL_240: u64 = 0x6929_c70b_8025_d693;
    println!("PLATFORM LEGS: ragdoll_strict_golden_fast_parity_and_snapshot_roundtrip {strict_hash:#018x}");
    assert_eq!(
        strict_hash, GOLDEN_RAGDOLL_240,
        "ragdoll strict golden mismatch: got {strict_hash:#018x}"
    );
}
