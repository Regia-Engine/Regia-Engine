// SPDX-License-Identifier: MPL-2.0
//! Unified air and water loads on the aerodynamic shell (ADR-17126): bit-exact air fallback,
//! closed-shell hydrostatics, surface continuity, hydrofoil lift and sinking, submerged fin
//! steering, Wagner wedge water entry, energy conservation, light-body stability, and
//! thread-count digest parity.

mod aero_shell_support;

use aero_shell_support::{Random, aircraft_parts, box_shell, finned_body, sphere, sphere_shell};
use regia_core::math::det::quat_rotate;
use regia_core::math::{Quat, Vec3};
use regia_detsim::digest::DigestWriter;
use regia_detsim::hash::FloatRule;
use regia_physics::aero::entry::{wagner_wedge_peak_force, water_entry_impulse};
use regia_physics::aero::fluid::{
    AirOnlySampler, BodyMassProps, FRESH_WATER_DENSITY, FlatWaterSampler, FluidBodyState, FluidSample,
    SEA_WATER_DENSITY, sample_shell_points,
};
use regia_physics::aero::shell::{
    AeroShell, ShellSource, shell_fluid_loads, shell_loads, shell_loads_with_sampler, step_fluid_body,
    step_fluid_body_with_sampler,
};
use regia_physics::aero::shell_body::{HingedPart, ShellModel};
use regia_physics::aero::{AeroEnvironment, ISA_SEA_LEVEL_DENSITY, Kinematics, attitude};
use regia_physics::{
    BodyDescriptor, ColliderDescriptor, ColliderShape, Mass, PhysicsExecution, PhysicsMode, PhysicsWorld,
};

const DT: f32 = 1.0 / 60.0;
const G: f32 = 9.81;
const GRAVITY: Vec3 = Vec3::new(0.0, -G, 0.0);

fn quat_axis_angle(axis: Vec3, angle: f32) -> Quat {
    let half = 0.5 * angle;
    let v = axis.normalize() * half.sin();
    Quat::from_xyzw(v.x, v.y, v.z, half.cos())
}

/// Closed triangular-prism wedge mesh: keel along `z` in `[-length/2, length/2]` at `y = 0`,
/// bottom faces rising at `deadrise` to chines at `x = ±half_beam, y = half_beam * tan(deadrise)`,
/// vertical sides up to `y = half_beam * tan(deadrise) + side_height`.
fn wedge_mesh(length: f32, half_beam: f32, deadrise: f32, side_height: f32) -> (Vec<Vec3>, Vec<u32>) {
    let hz = 0.5 * length;
    let chine_y = half_beam * deadrise.tan();
    let deck_y = chine_y + side_height;
    // Cross section vertices (counter-clockwise viewed from +Z):
    // 0: keel (0, 0), 1: right chine (+B, chine_y), 2: right deck (+B, deck_y),
    // 3: left deck (-B, deck_y), 4: left chine (-B, chine_y).
    let ring = |z: f32| {
        [
            Vec3::new(0.0, 0.0, z),
            Vec3::new(half_beam, chine_y, z),
            Vec3::new(half_beam, deck_y, z),
            Vec3::new(-half_beam, deck_y, z),
            Vec3::new(-half_beam, chine_y, z),
        ]
    };
    let mut positions = Vec::with_capacity(10);
    positions.extend(ring(-hz)); // 0..5 back (-Z)
    positions.extend(ring(hz)); // 5..10 front (+Z)
    let mut indices = Vec::new();
    // Side quads around the 5-vertex perimeter (outward counter-clockwise).
    for i in 0..5_u32 {
        let j = (i + 1) % 5;
        let (b0, b1, f0, f1) = (i, j, 5 + i, 5 + j);
        indices.extend([b0, b1, f1, b0, f1, f0]);
    }
    // Front (+Z) cap (fan from keel 5).
    indices.extend([5, 6, 7, 5, 7, 8, 5, 8, 9]);
    // Back (-Z) cap (reversed fan from keel 0).
    indices.extend([0, 2, 1, 0, 3, 2, 0, 4, 3]);
    (positions, indices)
}

fn box_mesh(half_extents: Vec3) -> (Vec<Vec3>, Vec<u32>) {
    const FACES: [u32; 36] = [
        0, 4, 6, 0, 6, 2, 1, 3, 7, 1, 7, 5, 0, 1, 5, 0, 5, 4, 2, 6, 7, 2, 7, 3, 0, 2, 3, 0, 3, 1, 4, 5, 7, 4,
        7, 6,
    ];
    let side = |corner: u32, bit: u32| if (corner >> bit) & 1 == 1 { 1.0 } else { -1.0 };
    let positions: Vec<Vec3> = (0..8_u32)
        .map(|c| Vec3::new(side(c, 0), side(c, 1), side(c, 2)) * half_extents)
        .collect();
    (positions, FACES.to_vec())
}

/// Exact submerged volume of a closed outward-wound triangle mesh transformed by `(translation, rotation)`
/// below the horizontal plane `y <= water_y`, using triangle clipping + Divergence Theorem from a point
/// on the water plane (where the waterplane cap contributes zero signed tetrahedron volume).
fn exact_submerged_volume(
    positions: &[Vec3],
    indices: &[u32],
    translation: Vec3,
    rotation: Quat,
    water_y: f32,
) -> f64 {
    let origin = glam::DVec3::new(
        f64::from(translation.x),
        f64::from(water_y),
        f64::from(translation.z),
    );
    let mut vol = 0.0_f64;
    let world = |idx: u32| {
        let p = translation + quat_rotate(rotation, positions[idx as usize]);
        p.as_dvec3()
    };
    let mut clipped = Vec::with_capacity(4);
    for tri in indices.as_chunks::<3>().0 {
        let verts = [world(tri[0]), world(tri[1]), world(tri[2])];
        clipped.clear();
        for i in 0..3 {
            let a = verts[i];
            let b = verts[(i + 1) % 3];
            let da = f64::from(water_y) - a.y;
            let db = f64::from(water_y) - b.y;
            if da >= 0.0 {
                clipped.push(a);
            }
            if (da > 0.0 && db < 0.0) || (da < 0.0 && db > 0.0) {
                let t = da / (da - db);
                clipped.push(a + (b - a) * t);
            }
        }
        if clipped.len() >= 3 {
            let v0 = clipped[0] - origin;
            for k in 1..clipped.len() - 1 {
                let v1 = clipped[k] - origin;
                let v2 = clipped[k + 1] - origin;
                vol += v0.cross(v1).dot(v2) / 6.0;
            }
        }
    }
    vol.abs()
}

fn mesh_y_bounds(positions: &[Vec3], translation: Vec3, rotation: Quat) -> (f32, f32) {
    let mut lo = f32::INFINITY;
    let mut hi = f32::NEG_INFINITY;
    for &p in positions {
        let y = (translation + quat_rotate(rotation, p)).y;
        lo = lo.min(y);
        hi = hi.max(y);
    }
    (lo, hi)
}

fn scan_mesh(positions: &[Vec3], indices: &[u32]) -> AeroShell {
    let mut source = ShellSource::new();
    source.add_triangles(positions, indices).expect("mesh");
    AeroShell::scan(&source).expect("scan")
}

#[test]
fn air_only_loads_are_bit_equal_to_before() {
    let shells = [
        box_shell(&aircraft_parts()),
        box_shell(&finned_body(1.7)),
        box_shell(&[(Vec3::ZERO, Vec3::new(4.0, 0.02, 1.0))]),
        sphere_shell(0.6, 20, 14),
    ];
    let mut random = Random(0xA1E0_F10D);
    let env = AeroEnvironment {
        wind: Vec3::new(3.5, -0.7, 2.1),
        sea_level_y: -12.0,
    };
    let dry_water = FlatWaterSampler::fresh_water(-500.0);
    for case in 0..128 {
        let shell = &shells[case % shells.len()];
        let motion = Kinematics {
            center_of_mass: Vec3::new(random.signed() * 20.0, 100.0 + random.signed() * 30.0, 0.0),
            rotation: random.rotation(),
            linear_velocity: random.vector() * 60.0,
            angular_velocity: random.vector() * 8.0,
        };
        let com = random.vector() * 0.4;
        let baseline = shell_loads(shell, &motion, &env, com);
        let via_air_sampler = shell_loads_with_sampler(shell, &motion, &env, com, GRAVITY, &AirOnlySampler);
        let via_empty = shell_fluid_loads(shell, &motion, &env, com, GRAVITY, &[]);
        let air_samples = vec![FluidSample::AIR; shell.patches().len()];
        let via_air_slice = shell_fluid_loads(shell, &motion, &env, com, GRAVITY, &air_samples);
        let via_far_water = shell_loads_with_sampler(shell, &motion, &env, com, GRAVITY, &dry_water);

        for (label, got) in [
            ("AirOnlySampler", via_air_sampler),
            ("empty slice", via_empty),
            ("FluidSample::AIR slice", via_air_slice),
            ("dry above water", via_far_water),
        ] {
            for axis in 0..3 {
                assert_eq!(
                    got.force[axis].to_bits(),
                    baseline.force[axis].to_bits(),
                    "case {case} ({label}) force[{axis}]: {:?} vs {:?}",
                    got.force,
                    baseline.force
                );
                assert_eq!(
                    got.torque[axis].to_bits(),
                    baseline.torque[axis].to_bits(),
                    "case {case} ({label}) torque[{axis}]: {:?} vs {:?}",
                    got.torque,
                    baseline.torque
                );
            }
        }
    }
}

#[test]
fn closed_shell_hydrostatics_equal_displaced_weight() {
    let (box_p, box_i) = box_mesh(Vec3::new(1.0, 0.5, 0.75));
    let (sph_p, sph_i) = sphere(0.8, 40, 32);
    let (wdg_p, wdg_i) = wedge_mesh(3.0, 1.0, 30.0_f32.to_radians(), 0.6);

    let shapes: [(&str, Vec<Vec3>, Vec<u32>, AeroShell); 3] = [
        ("box", box_p.clone(), box_i.clone(), scan_mesh(&box_p, &box_i)),
        ("sphere", sph_p.clone(), sph_i.clone(), scan_mesh(&sph_p, &sph_i)),
        ("wedge", wdg_p.clone(), wdg_i.clone(), scan_mesh(&wdg_p, &wdg_i)),
    ];
    let attitudes = [
        Quat::IDENTITY,
        (quat_axis_angle(Vec3::X, 20.0_f32.to_radians()) * quat_axis_angle(Vec3::Z, 15.0_f32.to_radians()))
            .normalize(),
        (quat_axis_angle(Vec3::Z, 35.0_f32.to_radians())
            * quat_axis_angle(Vec3::Y, 25.0_f32.to_radians())
            * quat_axis_angle(Vec3::X, -12.0_f32.to_radians()))
        .normalize(),
    ];
    // Five depths: four partial immersion fractions plus deeply submerged (5 m under).
    let depth_fractions = [0.20_f32, 0.40, 0.65, 0.85, 4.0];
    let env = AeroEnvironment::default();
    let water = FlatWaterSampler::fresh_water(0.0);

    for (name, positions, indices, shell) in &shapes {
        let mut worst_err = 0.0_f32;
        let mut worst_horiz = 0.0_f32;
        for (att_idx, &rotation) in attitudes.iter().enumerate() {
            let (lo, hi) = mesh_y_bounds(positions, Vec3::ZERO, rotation);
            let height = hi - lo;
            for (d_idx, &frac) in depth_fractions.iter().enumerate() {
                // Place lowest vertex at y = -frac * height below water_y = 0.
                let shift_y = -lo - frac * height;
                let translation = Vec3::new(0.0, shift_y, 0.0);
                let motion = Kinematics {
                    center_of_mass: translation,
                    rotation,
                    linear_velocity: Vec3::ZERO,
                    angular_velocity: Vec3::ZERO,
                };
                let loads = shell_loads_with_sampler(shell, &motion, &env, Vec3::ZERO, GRAVITY, &water);
                let v_sub = exact_submerged_volume(positions, indices, translation, rotation, 0.0);
                let displaced_weight = (f64::from(FRESH_WATER_DENSITY) * f64::from(G) * v_sub) as f32;
                assert!(displaced_weight > 1.0, "{name} att {att_idx} depth {d_idx}");
                let rel_err = (loads.force.y - displaced_weight).abs() / displaced_weight;
                worst_err = worst_err.max(rel_err);
                assert!(
                    rel_err <= 0.02,
                    "{name} att {att_idx} depth {d_idx} (frac {frac}): got {} N vs displaced {} N (err {:.3}%)",
                    loads.force.y,
                    displaced_weight,
                    rel_err * 100.0
                );
                let horiz = (loads.force.x * loads.force.x + loads.force.z * loads.force.z).sqrt();
                worst_horiz = worst_horiz.max(horiz / displaced_weight);
                assert!(
                    horiz <= 0.02 * displaced_weight,
                    "{name} att {att_idx} depth {d_idx}: horizontal hydrostatic leak {horiz} N vs {displaced_weight} N"
                );
            }
        }
        println!(
            "hydrostatics {name} ({} patches): max_rel_err={:.3}%, max_horiz={:.3}%",
            shell.patches().len(),
            worst_err * 100.0,
            worst_horiz * 100.0
        );
    }
}

#[test]
fn force_is_continuous_across_the_surface() {
    let water = FlatWaterSampler::fresh_water(0.0);
    let env = AeroEnvironment::default();
    let cube = box_shell(&[(Vec3::ZERO, Vec3::ONE)]);
    // Reference body weight for a 1 m³ cube of relative density 0.5 (500 kg).
    let weight = 500.0 * G;

    let cases: [(&str, Quat, Vec3); 4] = [
        ("level at rest", Quat::IDENTITY, Vec3::ZERO),
        (
            "tilted at rest",
            quat_axis_angle(Vec3::new(1.0, 0.0, 1.0), 25.0_f32.to_radians()),
            Vec3::ZERO,
        ),
        (
            "level moving horizontally",
            Quat::IDENTITY,
            Vec3::new(0.0, 0.0, -3.0),
        ),
        ("level moving down", Quat::IDENTITY, Vec3::new(0.0, -1.0, 0.0)),
    ];

    for (label, rotation, velocity) in cases {
        let mut prev: Option<Vec3> = None;
        let mut max_jump = 0.0_f32;
        // 1 mm steps from y = +1.0 m (completely dry) to y = -1.0 m (completely submerged).
        for step in 0..=2000 {
            let y = 1.0 - step as f32 * 0.001;
            let motion = Kinematics {
                center_of_mass: Vec3::new(0.0, y, 0.0),
                rotation,
                linear_velocity: velocity,
                angular_velocity: Vec3::ZERO,
            };
            let force = shell_loads_with_sampler(&cube, &motion, &env, Vec3::ZERO, GRAVITY, &water).force;
            if let Some(last) = prev {
                let jump = (force - last).length();
                max_jump = max_jump.max(jump);
            }
            prev = Some(force);
        }
        println!(
            "continuity {label}: max 1 mm jump {max_jump:.3} N ({:.3}% of weight)",
            (max_jump / weight) * 100.0
        );
        assert!(
            max_jump <= 0.02 * weight,
            "{label}: max 1 mm force jump {max_jump} N exceeds 2% of weight ({} N)",
            0.02 * weight
        );
    }
}

#[test]
fn submerged_wing_lift_scales_with_density() {
    let wing = box_shell(&[(Vec3::ZERO, Vec3::new(4.0, 0.02, 1.0))]);
    let angle = 5.0_f32.to_radians();
    let speed = 10.0_f32;
    let flight = Vec3::new(0.0, -angle.sin(), -angle.cos());
    let up = Vec3::new(0.0, angle.cos(), -angle.sin());
    let motion = Kinematics {
        center_of_mass: Vec3::new(0.0, -5.0, 0.0),
        rotation: Quat::IDENTITY,
        linear_velocity: flight * speed,
        angular_velocity: Vec3::ZERO,
    };
    let env = AeroEnvironment {
        wind: Vec3::ZERO,
        sea_level_y: -5.0,
    };
    let air_rho = ISA_SEA_LEVEL_DENSITY;
    let air_loads = shell_loads(&wing, &motion, &env, Vec3::ZERO);
    let air_lift = air_loads.force.dot(up);
    let air_drag = -air_loads.force.dot(flight);
    assert!(air_lift > 10.0, "expected positive wing lift in air: {air_lift}");

    for water_rho in [FRESH_WATER_DENSITY, SEA_WATER_DENSITY] {
        let water = FlatWaterSampler {
            surface_height: 0.0,
            density: water_rho,
            flow_velocity: Vec3::ZERO,
            surface_normal: Vec3::Y,
        };
        // Zero gravity isolates hydrodynamic lift and drag directly.
        let water_loads = shell_loads_with_sampler(&wing, &motion, &env, Vec3::ZERO, Vec3::ZERO, &water);
        let water_lift = water_loads.force.dot(up);
        let water_drag = -water_loads.force.dot(flight);
        let expected_ratio = water_rho / air_rho;
        let lift_ratio = water_lift / air_lift;
        let drag_ratio = water_drag / air_drag;
        assert!(
            (lift_ratio / expected_ratio - 1.0).abs() < 1.0e-3,
            "density {water_rho}: lift ratio {lift_ratio} vs {expected_ratio}"
        );
        assert!(
            (drag_ratio / expected_ratio - 1.0).abs() < 1.0e-3,
            "density {water_rho}: drag ratio {drag_ratio} vs {expected_ratio}"
        );
    }
}

/// Hydrofoil craft: buoyant hull above submerged pitched front (dihedral) and aft lifting foils,
/// trimmed with center of mass ahead of the foils' neutral point for pitch and roll stability.
fn hydrofoil_shell() -> (AeroShell, BodyMassProps, f32) {
    let mut source = ShellSource::new();
    // Buoyant hull: 1.2 m wide, 0.5 m tall, 4.0 m long (V = 2.4 m³), bottom at y = +0.15 m.
    source
        .add_box(
            Vec3::new(0.0, 0.40, 0.0),
            Vec3::new(0.6, 0.25, 2.0),
            Quat::IDENTITY,
        )
        .expect("hull");
    // Vertical struts connecting hull solidly to foils.
    source
        .add_box(
            Vec3::new(0.0, -0.25, -0.35),
            Vec3::new(0.015, 0.42, 0.14),
            Quat::IDENTITY,
        )
        .expect("front strut");
    source
        .add_box(
            Vec3::new(0.0, -0.25, 1.35),
            Vec3::new(0.015, 0.42, 0.12),
            Quat::IDENTITY,
        )
        .expect("aft strut");
    // Main forward hydrofoil with 8° dihedral (self-righting in roll): 2.4 m total span, 0.35 m chord, +6.5° pitch.
    for side in [-1.0_f32, 1.0] {
        let dihedral = quat_axis_angle(Vec3::Z, side * 8.0_f32.to_radians());
        let pitch = quat_axis_angle(Vec3::X, 6.5_f32.to_radians());
        source
            .add_box(
                Vec3::new(side * 0.60, -0.52, -0.35),
                Vec3::new(0.60, 0.008, 0.175),
                (dihedral * pitch).normalize(),
            )
            .expect("main foil half");
    }
    // Aft stabilizer foil: 1.6 m span, 0.016 m thick, 0.30 m chord, pitched +2.0° nose up.
    source
        .add_box(
            Vec3::new(0.0, -0.56, 1.35),
            Vec3::new(0.80, 0.008, 0.15),
            quat_axis_angle(Vec3::X, 2.0_f32.to_radians()),
        )
        .expect("aft foil");
    let shell = AeroShell::scan(&source).expect("scan hydrofoil");
    let mass = 600.0_f32;
    let props = BodyMassProps::from_inertia(mass, Vec3::new(0.0, 0.10, 0.0), Vec3::new(900.0, 750.0, 350.0));
    let hull_bottom_local_y = 0.15_f32;
    (shell, props, hull_bottom_local_y)
}

fn step_free_body(
    physics: &mut PhysicsWorld,
    handle: regia_physics::BodyHandle,
    shell: &AeroShell,
    mass_props: &BodyMassProps,
    external_force: Vec3,
    applied: &mut (Vec3, Vec3),
    state: &mut FluidBodyState,
) {
    let snap = physics.body_snapshot(handle).expect("body");
    let com_world = snap.translation + quat_rotate(snap.rotation, mass_props.center_of_mass);
    let kin = Kinematics {
        center_of_mass: com_world,
        rotation: snap.rotation,
        linear_velocity: snap.linear_velocity,
        angular_velocity: snap.angular_velocity,
    };
    let out = step_fluid_body_with_sampler(
        shell,
        &kin,
        mass_props,
        &AeroEnvironment::default(),
        GRAVITY,
        DT,
        &FlatWaterSampler::fresh_water(0.0),
        (external_force, Vec3::ZERO),
        state,
    );
    let next_force = out.loads.force + external_force;
    let next_torque = out.loads.torque;
    physics.add_body_force(handle, next_force - applied.0, true);
    physics.add_body_torque(handle, next_torque - applied.1, true);
    *applied = (next_force, next_torque);
    if out.entry_impulse != Vec3::ZERO {
        physics.apply_linear_impulse(handle, out.entry_impulse, true);
    }
    if out.entry_torque_impulse != Vec3::ZERO {
        physics.apply_torque_impulse(handle, out.entry_torque_impulse, true);
    }
    physics.step_simulation(GRAVITY, DT);
}

fn spawn_fluid_body(
    physics: &mut PhysicsWorld,
    translation: Vec3,
    rotation: Quat,
    linear_velocity: Vec3,
    mass_props: &BodyMassProps,
    half_extents: Vec3,
) -> regia_physics::BodyHandle {
    let body = physics.spawn_body(&BodyDescriptor {
        translation,
        rotation,
        linear_velocity,
        can_sleep: false,
        mass: Mass::Explicit {
            mass: mass_props.mass,
            center_of_mass: mass_props.center_of_mass,
            principal_inertia: mass_props.principal_inertia,
        },
        ..BodyDescriptor::dynamic()
    });
    let mut collider = ColliderDescriptor::new(ColliderShape::Box { half_extents });
    collider.density = 0.0;
    physics.spawn_collider(&collider, Some(body)).expect("collider");
    body
}

#[test]
fn hydrofoil_lifts_a_hull_at_speed() {
    let (shell, props, hull_bottom_local) = hydrofoil_shell();

    let mut physics = PhysicsWorld::default();
    let body = spawn_fluid_body(
        &mut physics,
        Vec3::new(0.0, -0.25, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
        &props,
        Vec3::new(0.6, 0.25, 2.0),
    );
    let mut state = FluidBodyState::new();
    let mut applied = (Vec3::ZERO, Vec3::ZERO);

    // Settle at rest first and verify the hull sits in the water.
    for _ in 0..180 {
        step_free_body(
            &mut physics,
            body,
            &shell,
            &props,
            Vec3::ZERO,
            &mut applied,
            &mut state,
        );
    }
    let rest_snap = physics.body_snapshot(body).expect("rest");
    let rest_hull_bottom = rest_snap.translation.y + hull_bottom_local;
    assert!(
        rest_hull_bottom < -0.02,
        "at rest the hull must float in the water, bottom at {rest_hull_bottom} m"
    );

    // Accelerate with steady forward thrust (along world -Z) until foil-borne.
    for _ in 0..360 {
        let snap = physics.body_snapshot(body).expect("run");
        let forward = quat_rotate(snap.rotation, Vec3::NEG_Z);
        let speed = snap.linear_velocity.dot(forward);
        // Speed-governing thrust along horizontal forward direction (~9.5 m/s cruise, clearing take-off drag).
        let thrust = if speed < 9.5 { 9_000.0 } else { 2_500.0 };
        let push = Vec3::new(forward.x, 0.0, forward.z).normalize_or(Vec3::NEG_Z) * thrust;
        step_free_body(&mut physics, body, &shell, &props, push, &mut applied, &mut state);
    }
    let fast_snap = physics.body_snapshot(body).expect("fast");
    let fast_hull_bottom = fast_snap.translation.y + hull_bottom_local;
    assert!(
        fast_snap.linear_velocity.z < -6.0,
        "craft should be moving fast forward: {:?}",
        fast_snap.linear_velocity
    );
    assert!(
        fast_hull_bottom > 0.05 && fast_hull_bottom > rest_hull_bottom + 0.20,
        "at speed the foils must lift the hull clear of y=0: rest {rest_hull_bottom} m, fast {fast_hull_bottom} m"
    );
}

#[test]
fn sinks_back_when_slow() {
    let (shell, props, hull_bottom_local) = hydrofoil_shell();

    let mut physics = PhysicsWorld::default();
    let body = spawn_fluid_body(
        &mut physics,
        Vec3::new(0.0, -0.25, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
        &props,
        Vec3::new(0.6, 0.25, 2.0),
    );
    let mut state = FluidBodyState::new();
    let mut applied = (Vec3::ZERO, Vec3::ZERO);

    // Bring up to foil-borne speed first.
    for _ in 0..360 {
        let snap = physics.body_snapshot(body).expect("run");
        let forward = quat_rotate(snap.rotation, Vec3::NEG_Z);
        let speed = snap.linear_velocity.dot(forward);
        let thrust = if speed < 9.5 { 9_000.0 } else { 2_500.0 };
        let push = Vec3::new(forward.x, 0.0, forward.z).normalize_or(Vec3::NEG_Z) * thrust;
        step_free_body(&mut physics, body, &shell, &props, push, &mut applied, &mut state);
    }
    let lifted_bottom = physics.body_snapshot(body).expect("lifted").translation.y + hull_bottom_local;
    assert!(
        lifted_bottom > 0.05,
        "must be lifted before slowing: {lifted_bottom} m"
    );

    // Cut thrust and let drag slow the craft down; the hull must settle back into the water.
    for _ in 0..480 {
        step_free_body(
            &mut physics,
            body,
            &shell,
            &props,
            Vec3::ZERO,
            &mut applied,
            &mut state,
        );
    }
    let slow_snap = physics.body_snapshot(body).expect("slow");
    let slow_hull_bottom = slow_snap.translation.y + hull_bottom_local;
    assert!(
        slow_snap.linear_velocity.length() < 2.0,
        "craft should have slowed down: {:?}",
        slow_snap.linear_velocity
    );
    assert!(
        slow_hull_bottom < -0.02,
        "when slow the hull must sink back into the water: {slow_hull_bottom} m (was {lifted_bottom} m)"
    );
}

#[test]
fn submerged_fins_steer() {
    let mut source = ShellSource::new();
    // Neutrally buoyant streamlined hull: 0.4 × 0.4 × 4.0 m (V = 0.64 m³, mass ~640 kg).
    source
        .add_box(Vec3::ZERO, Vec3::new(0.2, 0.2, 2.0), Quat::IDENTITY)
        .expect("hull");
    // Horizontal stabilizers for pitch stability.
    source
        .add_box(
            Vec3::new(0.0, 0.0, 1.5),
            Vec3::new(0.6, 0.015, 0.2),
            Quat::IDENTITY,
        )
        .expect("tailplane");
    // Fixed vertical fin ahead of rudder.
    source
        .add_box(
            Vec3::new(0.0, 0.0, 1.3),
            Vec3::new(0.015, 0.4, 0.15),
            Quat::IDENTITY,
        )
        .expect("fin");
    // Hinged rudder at the tail.
    let rudder = HingedPart {
        center: Vec3::new(0.0, 0.0, 1.65),
        half_extents: Vec3::new(0.015, 0.4, 0.2),
        rotation: Quat::IDENTITY,
        origin: Vec3::new(0.0, 0.0, 1.45),
        axis: Vec3::Y,
        angle: 0.0,
    };
    source
        .add_box(rudder.center, rudder.half_extents, rudder.rotation)
        .expect("rudder");
    source
        .split_box(rudder.center, rudder.half_extents, rudder.rotation)
        .expect("split rudder");
    let rest = std::sync::Arc::new(AeroShell::scan(&source).expect("scan sub"));
    let props = BodyMassProps::from_box(640.0, Vec3::ZERO, Vec3::new(0.2, 0.2, 2.0));

    let run_rudder = |angle_deg: f32| -> (f32, f32) {
        let mut model = ShellModel::new(rest.clone(), &[rudder]);
        assert!(model.turn(0, angle_deg.to_radians()));
        let mut physics = PhysicsWorld::default();
        let body = spawn_fluid_body(
            &mut physics,
            Vec3::new(0.0, -5.0, 0.0),
            Quat::IDENTITY,
            Vec3::new(0.0, 0.0, -6.0),
            &props,
            Vec3::new(0.2, 0.2, 2.0),
        );
        let mut state = FluidBodyState::new();
        let mut applied = (Vec3::ZERO, Vec3::ZERO);
        for _ in 0..180 {
            let snap = physics.body_snapshot(body).expect("body");
            let forward = quat_rotate(snap.rotation, Vec3::NEG_Z);
            // Straight forward thrust only (no torque!).
            let thrust = forward * 2_200.0;
            step_free_body(
                &mut physics,
                body,
                model.shell(),
                &props,
                thrust,
                &mut applied,
                &mut state,
            );
        }
        let snap = physics.body_snapshot(body).expect("end");
        let (heading, _, _) = attitude(snap.rotation);
        (heading, snap.translation.x)
    };

    // Negative rotation about +Y deflects the rudder's trailing edge left (-X) -> turns nose left (heading < 0, x < 0).
    let (left_heading, left_x) = run_rudder(-15.0);
    let (straight_heading, straight_x) = run_rudder(0.0);
    let (right_heading, right_x) = run_rudder(15.0);

    assert!(
        left_heading < -0.15 && left_x < -0.5,
        "rudder left must turn left: heading {left_heading} rad, x {left_x} m"
    );
    assert!(
        straight_heading.abs() < 1.0e-3 && straight_x.abs() < 1.0e-2,
        "neutral rudder must go straight: heading {straight_heading}, x {straight_x}"
    );
    assert!(
        right_heading > 0.15 && right_x > 0.5,
        "rudder right must turn right: heading {right_heading} rad, x {right_x} m"
    );
    assert!(
        (left_heading + right_heading).abs() < 0.05 * left_heading.abs(),
        "left/right turn symmetry: {left_heading} vs {right_heading}"
    );
}

#[test]
fn wedge_entry_peak_near_wagner() {
    let length = 8.0_f32;
    let half_beam = 1.0_f32;
    let speed = 2.0_f32;
    let step_dt = 1.0 / 120.0;
    let water = FlatWaterSampler::fresh_water(0.0);
    let mut peaks = Vec::new();

    for deadrise_deg in [10.0_f32, 20.0, 30.0] {
        let deadrise = deadrise_deg.to_radians();
        let (positions, indices) = wedge_mesh(length, half_beam, deadrise, 0.6);
        let shell = scan_mesh(&positions, &indices);
        // Heavy wedge so prescribed constant-velocity entry matches Wagner's constant-V solution.
        let mass_props = BodyMassProps::from_box(1.0e7, Vec3::new(0.0, 0.3, 0.0), Vec3::new(1.0, 0.5, 4.0));
        let mut state = FluidBodyState::in_air();
        let mut peak_force = 0.0_f32;
        let max_depth = 1.5 * half_beam * deadrise.tan() + 0.1;
        let steps = (max_depth / (speed * step_dt)).ceil() as usize + 5;
        let mut samples = vec![FluidSample::AIR; shell.patches().len()];

        for s in 0..steps {
            let keel_y = 0.02 - s as f32 * speed * step_dt;
            let kin = Kinematics {
                center_of_mass: Vec3::new(0.0, keel_y + mass_props.center_of_mass.y, 0.0),
                rotation: Quat::IDENTITY,
                linear_velocity: Vec3::new(0.0, -speed, 0.0),
                angular_velocity: Vec3::ZERO,
            };
            sample_shell_points(&shell, &kin, mass_props.center_of_mass, &water, &mut samples);
            let entry = water_entry_impulse(&shell, &kin, &mass_props, step_dt, &samples, &mut state);
            let force_y = entry.linear_impulse.y / step_dt;
            peak_force = peak_force.max(force_y);
        }

        let wagner = wagner_wedge_peak_force(FRESH_WATER_DENSITY, length, half_beam, speed, deadrise);
        let rel = (peak_force - wagner).abs() / wagner;
        println!(
            "deadrise {deadrise_deg}°: peak {peak_force:.1} N vs Wagner {wagner:.1} N (rel {:.1}%)",
            rel * 100.0
        );
        assert!(
            rel <= 0.30,
            "deadrise {deadrise_deg}°: peak {peak_force} N vs Wagner {wagner} N (err {:.1}%)",
            rel * 100.0
        );
        peaks.push(peak_force);
    }
    assert!(
        peaks[0] > peaks[1] && peaks[1] > peaks[2],
        "peaks must decrease with deadrise (10° > 20° > 30°): {peaks:?}"
    );
}

#[test]
fn water_entry_never_adds_energy() {
    let (wdg_p, wdg_i) = wedge_mesh(3.0, 0.8, 20.0_f32.to_radians(), 0.5);
    let shells = [
        scan_mesh(&wdg_p, &wdg_i),
        box_shell(&[(Vec3::ZERO, Vec3::ONE)]),
        sphere_shell(0.5, 16, 12),
        box_shell(&aircraft_parts()),
        box_shell(&[(Vec3::ZERO, Vec3::new(3.0, 0.03, 0.8))]),
    ];
    let water = FlatWaterSampler::fresh_water(0.0);
    let env = AeroEnvironment::default();
    let mut random = Random(0xE4E7_6700);
    let mut samples = [FluidSample::AIR; 256];
    let mut nonzero_entries = 0_usize;

    for seed in 0..10_000 {
        let shell = &shells[seed % shells.len()];
        let rotation = random.rotation();
        // Mix light bodies (relative density down to 0.02) and heavy bodies (up to 5x water).
        let mass = 20.0 + (random.signed() + 1.0) * 2_500.0;
        let inertia = Vec3::new(
            mass * (0.1 + (random.signed() + 1.0) * 0.8),
            mass * (0.1 + (random.signed() + 1.0) * 0.8),
            mass * (0.1 + (random.signed() + 1.0) * 0.8),
        );
        let com = random.vector() * 0.35;
        let props = BodyMassProps::from_inertia(mass, com, inertia);
        // Position spanning just below to straddling the surface so wetted area grows from 0.
        let y = -0.02 - (random.signed() + 1.0) * 0.45;
        let linvel = Vec3::new(
            random.signed() * 25.0,
            -0.2 - (random.signed() + 1.0) * 25.0,
            random.signed() * 25.0,
        );
        let angvel = random.vector() * 12.0;
        let kin = Kinematics {
            center_of_mass: Vec3::new(0.0, y, 0.0),
            rotation,
            linear_velocity: linvel,
            angular_velocity: angvel,
        };
        let dt = [1.0 / 120.0, 1.0 / 60.0, 1.0 / 30.0][seed % 3];
        let count = sample_shell_points(shell, &kin, com, &water, &mut samples);

        let kinetic_energy = |v: Vec3, w: Vec3| -> f64 {
            let wb = quat_rotate(rotation.conjugate(), w).as_dvec3();
            let lin = 0.5 * f64::from(mass) * v.as_dvec3().length_squared();
            let rot = 0.5
                * (f64::from(inertia.x) * wb.x * wb.x
                    + f64::from(inertia.y) * wb.y * wb.y
                    + f64::from(inertia.z) * wb.z * wb.z);
            lin + rot
        };
        let t0 = kinetic_energy(linvel, angvel);

        let mut state = FluidBodyState::in_air();
        let entry = water_entry_impulse(shell, &kin, &props, dt, &samples[..count], &mut state);
        assert!(
            entry.linear_impulse.is_finite() && entry.angular_impulse.is_finite(),
            "seed {seed}: non-finite entry impulse"
        );
        if entry.linear_impulse.length_squared() > 0.0 {
            nonzero_entries += 1;
        }
        let inv_i_world = |tau: Vec3| -> Vec3 {
            let tb = quat_rotate(rotation.conjugate(), tau);
            quat_rotate(rotation, tb / inertia)
        };
        let v_after_entry = linvel + entry.linear_impulse / mass;
        let w_after_entry = angvel + inv_i_world(entry.angular_impulse);
        let t_entry = kinetic_energy(v_after_entry, w_after_entry);
        assert!(
            t_entry <= t0 + 1.0e-6 * t0.max(1.0),
            "seed {seed}: water entry gained energy: {t0} -> {t_entry} J"
        );

        // Also check the full zero-gravity still-water step (entry + hydrodynamic drag/lift).
        let mut state_full = FluidBodyState::in_air();
        let out = step_fluid_body(
            shell,
            &kin,
            &props,
            &env,
            Vec3::ZERO,
            dt,
            &samples[..count],
            (Vec3::ZERO, Vec3::ZERO),
            &mut state_full,
        );
        let v_final = linvel + (out.entry_impulse + out.loads.force * dt) / mass;
        let w_final = angvel + inv_i_world(out.entry_torque_impulse + out.loads.torque * dt);
        let t_final = kinetic_energy(v_final, w_final);
        assert!(
            t_final <= t0 + 1.0e-5 * t0.max(1.0),
            "seed {seed}: full fluid step gained energy: {t0} -> {t_final} J"
        );
    }
    assert!(
        nonzero_entries > 8_000,
        "expected most seeded entries to produce slamming impulses, got {nonzero_entries}"
    );
}

#[test]
fn light_body_is_stable_at_rest() {
    let cube = box_shell(&[(Vec3::ZERO, Vec3::ONE)]);
    // Relative density 0.05: 50 kg for a 1 m³ cube in 1000 kg/m³ water. Equilibrium draft is 0.05 m
    // (cube center at y = +0.45 m).
    let mass = 50.0_f32;
    let props = BodyMassProps::from_box(mass, Vec3::ZERO, Vec3::splat(0.5));

    // Test both starting near equilibrium and starting slightly displaced with a small tilt.
    let starts = [
        ("at equilibrium", Vec3::new(0.0, 0.45, 0.0), Quat::IDENTITY),
        (
            "displaced and tilted",
            Vec3::new(0.0, 0.30, 0.0),
            quat_axis_angle(Vec3::new(1.0, 0.0, 0.5), 10.0_f32.to_radians()),
        ),
    ];

    for (label, start_pos, start_rot) in starts {
        let mut physics = PhysicsWorld::default();
        let body = spawn_fluid_body(
            &mut physics,
            start_pos,
            start_rot,
            Vec3::ZERO,
            &props,
            Vec3::splat(0.5),
        );
        let mut state = FluidBodyState::new();
        let mut applied = (Vec3::ZERO, Vec3::ZERO);
        for step in 0..3600 {
            step_free_body(
                &mut physics,
                body,
                &cube,
                &props,
                Vec3::ZERO,
                &mut applied,
                &mut state,
            );
            let snap = physics.body_snapshot(body).expect("snap");
            assert!(
                snap.translation.is_finite()
                    && snap.linear_velocity.is_finite()
                    && snap.angular_velocity.is_finite(),
                "{label} step {step}: non-finite state"
            );
            assert!(
                snap.translation.y > -2.0 && snap.translation.y < 3.0,
                "{label} step {step}: unstable height {} m (vel {:?})",
                snap.translation.y,
                snap.linear_velocity
            );
        }
        let end = physics.body_snapshot(body).expect("end");
        println!(
            "light_body {label}: final y={:.4} m, |v|={:.5} m/s, |w|={:.5} rad/s",
            end.translation.y,
            end.linear_velocity.length(),
            end.angular_velocity.length()
        );
        assert!(
            (end.translation.y - 0.45).abs() < 0.03,
            "{label}: final center height {} m vs expected 0.45 m",
            end.translation.y
        );
        assert!(
            end.linear_velocity.length() < 0.05 && end.angular_velocity.length() < 0.05,
            "{label}: did not settle after 60 s: v={:?}, w={:?}",
            end.linear_velocity,
            end.angular_velocity
        );
    }
}

#[test]
fn fluid_digest_is_equal_with_1_and_8_threads() {
    let shells = [
        box_shell(&[(Vec3::ZERO, Vec3::ONE)]),
        sphere_shell(0.5, 20, 14),
        box_shell(&aircraft_parts()),
        box_shell(&finned_body(1.7)),
    ];
    let water = FlatWaterSampler {
        surface_height: 0.0,
        density: SEA_WATER_DENSITY,
        flow_velocity: Vec3::new(0.8, 0.0, -0.4),
        surface_normal: Vec3::Y,
    };
    let env = AeroEnvironment::default();

    let run_world = |workers: usize| -> u64 {
        let mut physics = PhysicsWorld::default();
        physics.set_execution(PhysicsExecution {
            mode: PhysicsMode::Fast,
            workers,
            ..PhysicsExecution::default()
        });
        let mut handles = Vec::new();
        let mut props_list = Vec::new();
        let mut states = Vec::new();
        let mut applied_list = Vec::new();
        for i in 0..8_usize {
            let mass = 120.0 + i as f32 * 90.0;
            let props = BodyMassProps::from_box(mass, Vec3::ZERO, Vec3::splat(0.5));
            let body = spawn_fluid_body(
                &mut physics,
                Vec3::new(i as f32 * 4.0, 0.35 - (i % 3) as f32 * 0.25, 0.0),
                quat_axis_angle(Vec3::new(0.3, 1.0, -0.2), i as f32 * 0.2),
                Vec3::new(0.5, -2.5, -3.0),
                &props,
                Vec3::splat(0.5),
            );
            handles.push(body);
            props_list.push(props);
            states.push(FluidBodyState::in_air());
            applied_list.push((Vec3::ZERO, Vec3::ZERO));
        }
        let mut digest = DigestWriter::new(0xcbf2_9ce4_8422_2325, FloatRule::Canonical);
        for _step in 0..90 {
            for i in 0..handles.len() {
                let shell = &shells[i % shells.len()];
                let snap = physics.body_snapshot(handles[i]).expect("body");
                let com_world = snap.translation + quat_rotate(snap.rotation, props_list[i].center_of_mass);
                let kin = Kinematics {
                    center_of_mass: com_world,
                    rotation: snap.rotation,
                    linear_velocity: snap.linear_velocity,
                    angular_velocity: snap.angular_velocity,
                };
                let out = step_fluid_body_with_sampler(
                    shell,
                    &kin,
                    &props_list[i],
                    &env,
                    GRAVITY,
                    DT,
                    &water,
                    (Vec3::ZERO, Vec3::ZERO),
                    &mut states[i],
                );
                physics.add_body_force(handles[i], out.loads.force - applied_list[i].0, true);
                physics.add_body_torque(handles[i], out.loads.torque - applied_list[i].1, true);
                applied_list[i] = (out.loads.force, out.loads.torque);
                if out.entry_impulse != Vec3::ZERO {
                    physics.apply_linear_impulse(handles[i], out.entry_impulse, true);
                }
                if out.entry_torque_impulse != Vec3::ZERO {
                    physics.apply_torque_impulse(handles[i], out.entry_torque_impulse, true);
                }
            }
            physics.step_simulation(GRAVITY, DT);
        }
        for (i, &h) in handles.iter().enumerate() {
            let snap = physics.body_snapshot(h).expect("final");
            for v in [
                snap.translation,
                snap.linear_velocity,
                snap.angular_velocity,
                Vec3::new(snap.rotation.x, snap.rotation.y, snap.rotation.z),
            ] {
                for c in v.to_array() {
                    digest.f32(c);
                }
            }
            digest.f32(snap.rotation.w);
            digest.f32(states[i].prev_entry_added_mass());
        }
        digest.finish()
    };

    let d1 = run_world(1);
    let d8 = run_world(8);
    println!("fluid_digest_1_and_8_threads: {d1:#018x}");
    assert_eq!(d1, d8, "1-thread digest {d1:#x} != 8-thread digest {d8:#x}");

    // Also verify parallel evaluation across 8 threads gives identical per-body digests.
    let eval_one = |i: usize| -> u64 {
        let shell = &shells[i % shells.len()];
        let props = BodyMassProps::from_box(250.0, Vec3::ZERO, Vec3::splat(0.5));
        let kin = Kinematics {
            center_of_mass: Vec3::new(i as f32, -0.2, 0.0),
            rotation: quat_axis_angle(Vec3::X, 0.3),
            linear_velocity: Vec3::new(1.0, -3.0, -5.0),
            angular_velocity: Vec3::new(0.2, -0.3, 0.1),
        };
        let mut state = FluidBodyState::in_air();
        let out = step_fluid_body_with_sampler(
            shell,
            &kin,
            &props,
            &env,
            GRAVITY,
            DT,
            &water,
            (Vec3::ZERO, Vec3::ZERO),
            &mut state,
        );
        let mut w = DigestWriter::new(0xcbf2_9ce4_8422_2325, FloatRule::Canonical);
        for v in [
            out.loads.force,
            out.loads.torque,
            out.entry_impulse,
            out.entry_torque_impulse,
        ] {
            for c in v.to_array() {
                w.f32(c);
            }
        }
        w.finish()
    };
    let serial: Vec<u64> = (0..8).map(eval_one).collect();
    let parallel: Vec<u64> = std::thread::scope(|scope| {
        let jobs: Vec<_> = (0..8).map(|i| scope.spawn(move || eval_one(i))).collect();
        jobs.into_iter().map(|j| j.join().expect("thread")).collect()
    });
    assert_eq!(serial, parallel);
}
