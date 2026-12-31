// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for continuous collision detection: speculative contacts, 500 m/s thin-wall
//! parity across all four projectile shapes and four angles, thin spinning plank, bullet vs dynamic
//! and kinematic targets, pass-through documentation cases, sensors, custom filter and pre-solve
//! vetoes, debris chunks against a wall, order independence, snapshot resume, and the 300-step
//! Strict/Fast bullet golden.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::constants::{LINEAR_SLOP, PI, SPECULATIVE_DISTANCE};
use regia_phys_core::float::det_min;
use regia_phys_core::narrow::Hull;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, DetMath, Filter, Mode, PinnedLibm, Quaternion, Shape, ShapeDef, StateHash,
    Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

fn octahedron(radius: f32) -> Hull {
    let points = [
        Vec3::new(radius, 0.0, 0.0),
        Vec3::new(-radius, 0.0, 0.0),
        Vec3::new(0.0, radius, 0.0),
        Vec3::new(0.0, -radius, 0.0),
        Vec3::new(0.0, 0.0, radius),
        Vec3::new(0.0, 0.0, -radius),
    ];
    let mut tris = Vec::new();
    for (x, sx) in [(0u32, 1i32), (1, -1)] {
        for (y, sy) in [(2u32, 1i32), (3, -1)] {
            for (z, sz) in [(4u32, 1i32), (5, -1)] {
                tris.push(if sx * sy * sz > 0 { [x, y, z] } else { [x, z, y] });
            }
        }
    }
    Hull::from_triangles(&points, &tris).expect("octahedron is a valid convex hull")
}

fn projectile_shapes() -> [(&'static str, Shape, f32); 4] {
    [
        ("sphere", Shape::sphere(Vec3::ZERO, 0.1), 0.1),
        (
            "capsule",
            Shape::capsule(Vec3::new(0.0, -0.1, 0.0), Vec3::new(0.0, 0.1, 0.0), 0.08),
            0.08,
        ),
        ("box", Shape::cuboid(0.1, 0.1, 0.1), 0.1),
        ("hull", Shape::Hull(octahedron(0.12)), 0.12),
    ]
}

// ---------------------------------------------------------------------------
// Speculative contacts
// ---------------------------------------------------------------------------

#[test]
fn speculative_contacts_create_points_within_margin_and_do_not_push_resting_bodies() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    });
    // Static wall at x in [-0.05, 0.05].
    let wall = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(0.05, 5.0, 5.0)),
        ))
        .unwrap();

    // Resting box separated by 0.5 * SPECULATIVE_DISTANCE (0.01 m) from the wall face x = -0.05.
    let gap = 0.5 * SPECULATIVE_DISTANCE;
    let start_x = -0.05 - 0.1 - gap;
    let rest_box = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(start_x, 0.0, 0.0),
            ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
        ))
        .unwrap();

    // A second box outside SPECULATIVE_DISTANCE has no manifold points.
    let far_x = -0.05 - 0.1 - 2.0 * SPECULATIVE_DISTANCE;
    let far_box = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(far_x, 2.0, 0.0),
            ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
        ))
        .unwrap();

    // A third box starting at the speculative gap moving toward the wall at 0.9 m/s (0.015 m/step,
    // which would cross the 0.01 m gap in one step without speculative bias).
    let mut approach_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(start_x, -2.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
    );
    approach_def.linear_velocity = Vec3::new(0.9, 0.0, 0.0);
    let approach_box = world.create_body(&approach_def).unwrap();

    world.step(DT);

    // Narrowphase created speculative contact points for the near box, none for the far box.
    let m_near = world.manifold(wall, rest_box).expect("near pair exists");
    assert!(
        m_near.point_count > 0,
        "expected speculative points within margin"
    );
    for p in m_near.points() {
        assert!(p.separation > 0.0 && p.separation <= SPECULATIVE_DISTANCE);
    }
    if let Some(m_far) = world.manifold(wall, far_box) {
        assert_eq!(m_far.point_count, 0, "far pair must have no manifold points");
    }

    // Zero-velocity separated box received zero push from the speculative contact.
    assert!(
        (world.position(rest_box).x - start_x).abs() < 1e-6,
        "resting speculative box moved: {} vs {start_x}",
        world.position(rest_box).x
    );
    assert!(world.linear_velocity(rest_box).length() < 1e-6);

    // Approaching box stopped cleanly at the wall without penetrating past LINEAR_SLOP.
    let approach_x = world.position(approach_box).x;
    assert!(
        approach_x <= -0.05 - 0.1 + LINEAR_SLOP,
        "speculative box penetrated wall: x = {approach_x}"
    );
}

// ---------------------------------------------------------------------------
// Speed cap (addendum item 2)
// ---------------------------------------------------------------------------

#[test]
fn default_speed_cap_clamps_500_mps_to_400_and_raised_cap_preserves_500() {
    assert_eq!(WorldDef::default().max_linear_speed, 400.0);

    let mut default_world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let mut def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::ZERO,
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
    );
    def.linear_velocity = Vec3::new(500.0, 0.0, 0.0);
    let capped = default_world.create_body(&def).unwrap();
    default_world.step(DT);
    let capped_speed = default_world.linear_velocity(capped).length();
    assert!(
        (capped_speed - 400.0).abs() < 1e-3,
        "expected default 400 m/s cap, got {capped_speed}"
    );

    let mut fast_world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        max_linear_speed: 1000.0,
        ..WorldDef::default()
    });
    let uncapped = fast_world.create_body(&def).unwrap();
    fast_world.step(DT);
    let uncapped_speed = fast_world.linear_velocity(uncapped).length();
    assert!(
        uncapped_speed >= 499.0,
        "expected raised cap to preserve 500 m/s, got {uncapped_speed}"
    );
}

#[test]
fn full_speed_ccd_leaves_the_world_cap_on_other_bodies() {
    for mode in [Mode::Strict, Mode::Fast] {
        let mut world = World::new(WorldDef {
            gravity: Vec3::ZERO,
            mode,
            ..WorldDef::default()
        });
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
        );
        def.linear_velocity = Vec3::new(500.0, 0.0, 0.0);
        let ordinary = world.create_body(&def).unwrap();
        def.position.y = 10.0;
        def.is_bullet = true;
        let bullet = world.create_body(&def).unwrap();

        world.step_without_bullet_speed_cap(DT);
        assert!((world.linear_velocity(ordinary).x - 400.0).abs() < 1e-3);
        assert_eq!(world.linear_velocity(bullet).x, 500.0);
        world.step(DT);
        assert!((world.linear_velocity(bullet).x - 400.0).abs() < 1e-3);
    }
}

// ---------------------------------------------------------------------------
// Acceptance 1 (addendum items 2 and 4): 500 m/s through 0.1 m static walls
// ---------------------------------------------------------------------------

#[test]
fn fast_500_mps_shots_never_tunnel_thin_static_walls() {
    let angles_deg = [0.0f32, 30.0, 60.0, 75.0];
    let shapes = projectile_shapes();

    for (name, shape, _min_ext) in &shapes {
        for &angle_deg in &angles_deg {
            let rad = angle_deg * (PI / 180.0);
            let dir = Vec3::new(
                DetMath::cos(&PinnedLibm, rad),
                0.0,
                DetMath::sin(&PinnedLibm, rad),
            );
            let vel = dir.scale(500.0);

            for is_bullet in [false, true] {
                let make_world = |mode: Mode| {
                    let mut w = World::new(WorldDef {
                        gravity: Vec3::ZERO,
                        max_linear_speed: 1000.0,
                        mode,
                        ..WorldDef::default()
                    });
                    // 0.1 m thick static wall covering x in [-0.05, 0.05], wide enough for 75° shots.
                    w.create_body(&BodyDef::new(
                        BodyType::Static,
                        Vec3::ZERO,
                        ShapeDef::new(Shape::cuboid(0.05, 50.0, 120.0)),
                    ))
                    .unwrap();

                    let mut p = BodyDef::new(
                        BodyType::Dynamic,
                        Vec3::new(-12.0, 0.0, 0.0),
                        ShapeDef::new(shape.clone()),
                    );
                    p.linear_velocity = vel;
                    p.is_bullet = is_bullet;
                    let id = w.create_body(&p).unwrap();
                    (w, id)
                };

                let (mut strict, id) = make_world(Mode::Strict);
                let (mut fast, _) = make_world(Mode::Fast);

                let mut pre_impact_speed = 0.0f32;
                let mut saw_toi = false;

                for step in 1..=30 {
                    let prev_speed = strict.linear_velocity(id).length();
                    strict.step(DT);
                    fast.step(DT);
                    assert_eq!(
                        strict.state_hash(),
                        fast.state_hash(),
                        "Strict vs Fast diverged for {name} angle={angle_deg} bullet={is_bullet} step={step}"
                    );
                    if strict.had_time_of_impact(id) && !saw_toi {
                        saw_toi = true;
                        pre_impact_speed = prev_speed;
                    }
                    let pos = strict.position(id);
                    assert!(
                        pos.x < -0.05,
                        "tunneling for {name} angle={angle_deg} bullet={is_bullet} step={step}: pos={pos:?}"
                    );
                }
                assert!(
                    saw_toi,
                    "expected a TOI hit for {name} angle={angle_deg} bullet={is_bullet}"
                );
                assert!(
                    pre_impact_speed >= 499.0,
                    "approach speed before impact was {pre_impact_speed} (< 499 m/s) for {name} angle={angle_deg} bullet={is_bullet}"
                );
            }
        }
    }
}

#[test]
fn disabling_continuous_allows_500_mps_sphere_to_tunnel_thin_wall() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        max_linear_speed: 1000.0,
        enable_continuous: false,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(0.05, 10.0, 10.0)),
        ))
        .unwrap();
    let mut p = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-4.0, 0.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
    );
    p.linear_velocity = Vec3::new(500.0, 0.0, 0.0);
    let id = world.create_body(&p).unwrap();
    world.step(DT);
    assert!(
        world.position(id).x > 0.05,
        "expected tunneling with enable_continuous=false, got x={}",
        world.position(id).x
    );
}

// ---------------------------------------------------------------------------
// Acceptance 2: thin 0.05 m spinning plank at 40 rad/s against a 0.1 m wall
// ---------------------------------------------------------------------------

#[test]
fn thin_spinning_plank_at_40_rad_s_never_passes_through_thin_wall() {
    // Part A: plank translating toward the 0.1 m wall while spinning at 40 rad/s.
    for allow_fast_rotation in [false, true] {
        let make_world = |mode: Mode| {
            let mut w = World::new(WorldDef {
                gravity: Vec3::ZERO,
                mode,
                ..WorldDef::default()
            });
            // 0.1 m static wall at x in [-0.05, 0.05].
            w.create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::cuboid(0.05, 10.0, 10.0)),
            ))
            .unwrap();

            // Thin 0.05 m plank (1.0 m long, 0.05 m thick, 0.2 m wide).
            let mut plank = BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(-1.2, 0.0, 0.0),
                ShapeDef::new(Shape::cuboid(0.5, 0.025, 0.1)),
            );
            plank.linear_velocity = Vec3::new(15.0, 0.0, 0.0);
            plank.angular_velocity = Vec3::new(0.0, 0.0, 40.0);
            plank.allow_fast_rotation = allow_fast_rotation;
            let id = w.create_body(&plank).unwrap();
            (w, id)
        };

        let (mut strict, id) = make_world(Mode::Strict);
        let (mut fast, _) = make_world(Mode::Fast);

        for step in 1..=60 {
            strict.step(DT);
            fast.step(DT);
            assert_eq!(strict.state_hash(), fast.state_hash());
            let xf = strict.transform(id);
            assert!(
                xf.p.x < -0.05,
                "translating spinning plank center passed wall (allow_fast_rotation={allow_fast_rotation}, step={step}): {:?}",
                xf.p
            );
            // Check every corner stays on the entry side of the far wall face (x <= 0.05).
            for &sx in &[-0.5f32, 0.5] {
                for &sy in &[-0.025f32, 0.025] {
                    for &sz in &[-0.1f32, 0.1] {
                        let corner = xf.apply(Vec3::new(sx, sy, sz));
                        assert!(
                            corner.x <= 0.05,
                            "spinning plank corner exited far wall face (step={step}): {corner:?}"
                        );
                    }
                }
            }
        }
    }

    // Part B: plank spinning in place next to a 0.1 m wall so its tip sweeps into the wall.
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(0.05, 10.0, 10.0)),
        ))
        .unwrap();
    // Start vertical along Y at x = -0.35 (separated from x = -0.05 by 0.275 m, but half-length is
    // 0.5 m so spinning at 40 rad/s swings the tip across the 0.1 m wall).
    let mut plank = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-0.35, 0.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.025, 0.5, 0.1)),
    );
    plank.angular_velocity = Vec3::new(0.0, 0.0, 40.0);
    let id = world.create_body(&plank).unwrap();
    for step in 1..=60 {
        world.step(DT);
        let xf = world.transform(id);
        assert!(
            xf.p.x < -0.05,
            "spinning-in-place plank passed wall at step {step}: {:?}",
            xf.p
        );
        for &sx in &[-0.025f32, 0.025] {
            for &sy in &[-0.5f32, 0.5] {
                for &sz in &[-0.1f32, 0.1] {
                    let corner = xf.apply(Vec3::new(sx, sy, sz));
                    assert!(
                        corner.x <= 0.05,
                        "spinning-in-place plank corner exited far face at step {step}: {corner:?}"
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Acceptance 3a, 3b, 3c (addendum item 3)
// ---------------------------------------------------------------------------

#[test]
fn bullet_against_resting_dynamic_and_kinematic_box_never_passes_or_exceeds_slop() {
    for target_type in [BodyType::Dynamic, BodyType::Kinematic] {
        let mut world = World::new(WorldDef {
            gravity: Vec3::ZERO,
            enable_sleep: false,
            ..WorldDef::default()
        });
        let target = world
            .create_body(&BodyDef::new(
                target_type,
                Vec3::ZERO,
                ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
            ))
            .unwrap();

        let mut bullet_def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(-2.5, 0.0, 0.0),
            ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
        );
        bullet_def.linear_velocity = Vec3::new(100.0, 0.0, 0.0);
        bullet_def.is_bullet = true;
        let bullet = world.create_body(&bullet_def).unwrap();

        let mut worst_overlap = 0.0f32;
        let mut collided = false;
        for step in 1..=30 {
            world.step(DT);
            let pb = world.position(bullet);
            let pt = world.position(target);
            if world.linear_velocity(bullet).x < 90.0 {
                collided = true;
            }
            assert!(
                pb.x < pt.x,
                "bullet passed {target_type:?} target at step {step}: bullet={} target={}",
                pb.x,
                pt.x
            );
            let overlap = (pb.x + 0.1) - (pt.x - 0.1);
            if overlap > worst_overlap {
                worst_overlap = overlap;
            }
            assert!(
                overlap <= LINEAR_SLOP + 1e-4,
                "bullet vs {target_type:?} overlap {overlap} exceeded slop {LINEAR_SLOP} at step {step}"
            );
        }
        assert!(collided, "bullet never impacted {target_type:?} target");
        if target_type == BodyType::Dynamic {
            assert!(
                world.linear_velocity(target).x > 10.0,
                "dynamic target did not receive impact momentum"
            );
        }
        println!("3a bullet vs {target_type:?}: worst end-of-step overlap = {worst_overlap:.6} m");
    }

    // Moving kinematic target (sliding sideways across the bullet path at 5 m/s).
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    });
    let mut kin_def = BodyDef::new(
        BodyType::Kinematic,
        Vec3::new(0.0, 0.0, -0.15),
        ShapeDef::new(Shape::cuboid(0.1, 0.2, 0.3)),
    );
    kin_def.linear_velocity = Vec3::new(0.0, 0.0, 5.0);
    let kin = world.create_body(&kin_def).unwrap();

    let mut bullet_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-2.5, 0.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
    );
    bullet_def.linear_velocity = Vec3::new(100.0, 0.0, 0.0);
    bullet_def.is_bullet = true;
    let bullet = world.create_body(&bullet_def).unwrap();

    let mut collided = false;
    for step in 1..=30 {
        world.step(DT);
        let pb = world.position(bullet);
        let pk = world.position(kin);
        if world.linear_velocity(bullet).x < 90.0 {
            collided = true;
        }
        assert!(
            pb.x < pk.x,
            "bullet passed moving kinematic target at step {step}: bullet={} kin={}",
            pb.x,
            pk.x
        );
        let overlap = (pb.x + 0.1) - (pk.x - 0.1);
        assert!(
            overlap <= LINEAR_SLOP + 1e-4,
            "bullet vs moving kinematic overlap {overlap} exceeded slop at step {step}"
        );
    }
    assert!(collided, "bullet never impacted moving kinematic target");
}

#[test]
fn bullet_against_approaching_non_bullet_box_never_swaps_sides() {
    let world_def = WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    };
    // Box3D types.h: contactSpeed caps overlap-resolution speed; 1e-4 m/s allows rounding.
    let response_speed_limit = world_def.contact_speed + 1e-4;
    let mut world = World::new(world_def);

    let mut bullet_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-5.0, 0.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
    );
    bullet_def.linear_velocity = Vec3::new(100.0, 0.0, 0.0);
    bullet_def.is_bullet = true;
    bullet_def.shape.material.restitution = 0.0;
    let bullet = world.create_body(&bullet_def).unwrap();

    let mut other_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(5.0, 0.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
    );
    other_def.linear_velocity = Vec3::new(-100.0, 0.0, 0.0);
    other_def.is_bullet = false;
    other_def.shape.material.restitution = 0.0;
    let other = world.create_body(&other_def).unwrap();

    let kinetic = |world: &World, id: BodyId| {
        let v = world.linear_velocity(id);
        let w = world.angular_velocity(id);
        0.5 * f64::from(world.mass(id)) * f64::from(v.dot(v))
            + 0.5 * f64::from(w.dot(world.world_inertia(id).mul_v(w)))
    };
    assert_eq!(world.mass(bullet), world.mass(other));
    let initial_kinetic = kinetic(&world, bullet) + kinetic(&world, other);
    let mut deepest_overlap = 0.0f32;
    let mut first_deep_step: Option<usize> = None;
    let mut steps_until_under_slop: usize = 0;

    for step in 1..=30 {
        world.step(DT);
        let pb = world.position(bullet);
        let po = world.position(other);
        assert!(
            pb.x < po.x,
            "bullet and approaching non-bullet swapped sides at step {step}: bullet={} other={}",
            pb.x,
            po.x
        );
        let overlap = (pb.x + 0.1) - (po.x - 0.1);
        if overlap > deepest_overlap {
            deepest_overlap = overlap;
        }
        if overlap > LINEAR_SLOP && first_deep_step.is_none() {
            first_deep_step = Some(step);
        } else if let Some(start) = first_deep_step
            && steps_until_under_slop == 0
            && overlap <= LINEAR_SLOP
        {
            steps_until_under_slop = step - start;
        }
    }

    println!(
        "3b bullet vs approaching 100 m/s non-bullet: deepest_overlap={deepest_overlap:.6} m, steps_until_under_slop={steps_until_under_slop}"
    );
    // Equal-mass inelastic impact stops approach without retaining a large separating speed.
    assert!(
        world.linear_velocity(bullet).x <= 0.0 && world.linear_velocity(other).x >= 0.0,
        "head-on collision did not stop approach: bullet={:?}, other={:?}",
        world.linear_velocity(bullet),
        world.linear_velocity(other)
    );
    assert!(
        world.linear_velocity(bullet).x.abs() <= response_speed_limit
            && world.linear_velocity(other).x.abs() <= response_speed_limit,
        "inelastic response speed: bullet={:?}, other={:?}",
        world.linear_velocity(bullet),
        world.linear_velocity(other)
    );
    assert!(
        (world.linear_velocity(bullet) + world.linear_velocity(other)).length() < 1e-4,
        "equal-mass linear momentum changed"
    );
    // (3/100)^2 = 0.0009; a 1% energy ceiling leaves headroom for rotational residuals.
    let final_kinetic = kinetic(&world, bullet) + kinetic(&world, other);
    assert!(
        final_kinetic <= initial_kinetic * 0.01,
        "inelastic kinetic energy: initial={initial_kinetic}, final={final_kinetic}"
    );
    println!("kinetic energy ratio: {}", final_kinetic / initial_kinetic);
    println!(
        "inelastic final velocities: {:?}, {:?}",
        world.linear_velocity(bullet),
        world.linear_velocity(other)
    );
    // Pin documented behavior for this head-on 100 m/s vs 100 m/s setup.
    assert!(
        deepest_overlap <= LINEAR_SLOP + 1e-4,
        "documented overlap changed: {deepest_overlap}"
    );
    assert_eq!(steps_until_under_slop, 0);
}

#[test]
fn fast_non_bullet_pair_and_bullet_pair_pass_through_each_other() {
    // Two fast non-bullet boxes at +/-100 m/s have no dynamic-vs-dynamic sweep.
    for both_bullets in [false, true] {
        let mut world = World::new(WorldDef {
            gravity: Vec3::ZERO,
            enable_sleep: false,
            ..WorldDef::default()
        });
        let mut a_def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(-1.0, 0.0, 0.0),
            ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
        );
        a_def.linear_velocity = Vec3::new(100.0, 0.0, 0.0);
        a_def.is_bullet = both_bullets;
        let a = world.create_body(&a_def).unwrap();

        let mut b_def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(1.0, 0.0, 0.0),
            ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
        );
        b_def.linear_velocity = Vec3::new(-100.0, 0.0, 0.0);
        b_def.is_bullet = both_bullets;
        let b = world.create_body(&b_def).unwrap();

        world.step(DT);
        assert!(
            world.position(a).x > world.position(b).x,
            "expected pass-through when both_bullets={both_bullets}, got a={} b={}",
            world.position(a).x,
            world.position(b).x
        );
    }

    // Remedy: mark ONE of the two as a bullet (same starting positions and speeds).
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    });
    let mut a_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-1.0, 0.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
    );
    a_def.linear_velocity = Vec3::new(100.0, 0.0, 0.0);
    a_def.is_bullet = true;
    let a = world.create_body(&a_def).unwrap();

    let mut b_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(1.0, 0.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
    );
    b_def.linear_velocity = Vec3::new(-100.0, 0.0, 0.0);
    b_def.is_bullet = false;
    let b = world.create_body(&b_def).unwrap();

    world.step(DT);
    assert!(
        world.position(a).x < world.position(b).x,
        "marking one body as bullet must prevent pass-through: a={} b={}",
        world.position(a).x,
        world.position(b).x
    );
}

// ---------------------------------------------------------------------------
// Rule 3.5: sensors never stop a body; crossings before first solid hit emit events
// ---------------------------------------------------------------------------

#[test]
fn sensor_never_stops_fast_body_and_only_pre_hit_sensors_emit_events() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        max_linear_speed: 1000.0,
        ..WorldDef::default()
    });

    // Sensor 1 (opted in) before the wall, at x = -3.0.
    let mut s1_shape = ShapeDef::new(Shape::cuboid(0.05, 5.0, 5.0));
    s1_shape.is_sensor = true;
    s1_shape.enable_sensor_events = true;
    let sensor_before = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(-3.0, 0.0, 0.0),
            s1_shape,
        ))
        .unwrap();

    // Sensor 2 (not opted in) before the wall, at x = -2.0: must neither stop nor emit.
    let mut s2_shape = ShapeDef::new(Shape::cuboid(0.05, 5.0, 5.0));
    s2_shape.is_sensor = true;
    s2_shape.enable_sensor_events = false;
    let _sensor_silent = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(-2.0, 0.0, 0.0),
            s2_shape,
        ))
        .unwrap();

    // Solid wall at x = 0.0.
    let wall = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(0.05, 5.0, 5.0)),
        ))
        .unwrap();

    // Sensor 3 (opted in) behind the wall at x = +1.0 (inside the single-step sweep, but after wall).
    let mut s3_shape = ShapeDef::new(Shape::cuboid(0.05, 5.0, 5.0));
    s3_shape.is_sensor = true;
    s3_shape.enable_sensor_events = true;
    let sensor_after = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(1.0, 0.0, 0.0),
            s3_shape,
        ))
        .unwrap();

    // Fast projectile sweeping from x = -5.0 to x = +3.333 in one step.
    let mut p_shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1));
    p_shape.enable_sensor_events = true;
    let mut p_def = BodyDef::new(BodyType::Dynamic, Vec3::new(-5.0, 0.0, 0.0), p_shape);
    p_def.linear_velocity = Vec3::new(500.0, 0.0, 0.0);
    let projectile = world.create_body(&p_def).unwrap();

    world.step(DT);

    // Sensor 1 did not stop the projectile: it reached the solid wall at x = -0.15 (within slop).
    let px = world.position(projectile).x;
    assert!(px > -1.0 && px < -0.05, "projectile stopped at unexpected x={px}");
    assert!(world.had_time_of_impact(projectile));

    // Only sensor_before emitted a sensor hit (not sensor_silent, not sensor_after).
    let hits = world.continuous_sensor_hits();
    assert_eq!(hits.len(), 1, "expected 1 sensor hit, got {hits:?}");
    assert_eq!(hits[0].sensor_body, sensor_before);
    assert_eq!(hits[0].visitor_body, projectile);
    assert_ne!(hits[0].sensor_body, sensor_after);

    let solid_hits = world.continuous_hit_events();
    assert_eq!(solid_hits.len(), 1);
    assert_eq!(solid_hits[0].fast_body, projectile);
    assert_eq!(solid_hits[0].target_body, wall);
    assert!(hits[0].fraction < solid_hits[0].fraction);
}

// ---------------------------------------------------------------------------
// Rule 3.6: filter bits, custom pair filter, and pre-solve veto (CCD and discrete)
// ---------------------------------------------------------------------------

#[test]
fn custom_filter_and_pre_solve_veto_are_honored_by_both_ccd_and_discrete_contacts() {
    // 1. Custom filter vetoes wall_1, allows wall_2 (tested for both fast CCD and slow discrete).
    for speed in [500.0f32, 1.5] {
        let mut world = World::new(WorldDef {
            gravity: Vec3::ZERO,
            max_linear_speed: 1000.0,
            ..WorldDef::default()
        });
        let mut w1_shape = ShapeDef::new(Shape::cuboid(0.05, 5.0, 5.0));
        w1_shape.enable_custom_filtering = true;
        let wall1 = world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, w1_shape))
            .unwrap();
        let wall2 = world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::new(2.0, 0.0, 0.0),
                ShapeDef::new(Shape::cuboid(0.05, 5.0, 5.0)),
            ))
            .unwrap();
        let mut p_def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(-1.0, 0.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
        );
        p_def.linear_velocity = Vec3::new(speed, 0.0, 0.0);
        let body = world.create_body(&p_def).unwrap();

        world.set_custom_filter(Some(move |a: BodyId, b: BodyId| a != wall1 && b != wall1));
        let steps = if speed > 100.0 { 10 } else { 180 };
        for _ in 0..steps {
            world.step(DT);
        }
        let x = world.position(body).x;
        assert!(
            x > 0.05 && x < 1.95,
            "custom filter failed at speed={speed}: expected body between wall1 and wall2 ({wall2:?}), got x={x}"
        );
    }

    // 2. Pre-solve callback vetoes wall_1, allows wall_2 (tested for both fast CCD and slow discrete).
    for speed in [500.0f32, 1.5] {
        let mut world = World::new(WorldDef {
            gravity: Vec3::ZERO,
            max_linear_speed: 1000.0,
            ..WorldDef::default()
        });
        let mut w1_shape = ShapeDef::new(Shape::cuboid(0.05, 5.0, 5.0));
        w1_shape.enable_pre_solve_events = true;
        let wall1 = world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, w1_shape))
            .unwrap();
        let _wall2 = world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::new(2.0, 0.0, 0.0),
                ShapeDef::new(Shape::cuboid(0.05, 5.0, 5.0)),
            ))
            .unwrap();
        let mut p_def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(-1.0, 0.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
        );
        p_def.linear_velocity = Vec3::new(speed, 0.0, 0.0);
        let body = world.create_body(&p_def).unwrap();

        world.set_pre_solve(Some(move |a: BodyId, b: BodyId, _pt: Vec3, _n: Vec3| {
            a != wall1 && b != wall1
        }));
        let steps = if speed > 100.0 { 10 } else { 180 };
        for _ in 0..steps {
            world.step(DT);
        }
        let x = world.position(body).x;
        assert!(
            x > 0.05 && x < 1.95,
            "pre-solve veto failed at speed={speed}: expected body between wall1 and wall2, got x={x}"
        );
    }

    // 3. Static Filter bits/groups are honored identically by CCD and discrete contacts.
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        max_linear_speed: 1000.0,
        ..WorldDef::default()
    });
    let mut w1_shape = ShapeDef::new(Shape::cuboid(0.05, 5.0, 5.0));
    w1_shape.filter = Filter {
        category_bits: 0b10,
        mask_bits: 0b10,
        group_index: 0,
    };
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, w1_shape))
        .unwrap();
    let mut p_shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1));
    p_shape.filter = Filter {
        category_bits: 0b01,
        mask_bits: 0b01,
        group_index: 0,
    };
    let mut p_def = BodyDef::new(BodyType::Dynamic, Vec3::new(-1.0, 0.0, 0.0), p_shape);
    p_def.linear_velocity = Vec3::new(500.0, 0.0, 0.0);
    let body = world.create_body(&p_def).unwrap();
    world.step(DT);
    assert!(
        world.position(body).x > 0.05,
        "filtered wall should not stop fast projectile: x={}",
        world.position(body).x
    );
}

// ---------------------------------------------------------------------------
// Acceptance 4 (addendum item 5): core-level "chunk into a wall" repro
// ---------------------------------------------------------------------------

/// 24 spinning 0.3 m box debris chunks thrown at 30 m/s toward a 0.5 m thick static wall never end
/// up inside or past it over 180 ticks.
#[test]
fn debris_chunks_thrown_at_wall_never_end_inside_it() {
    let mut world = World::new(WorldDef::default());
    // Ground plane at y = 0.
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    // Wall slab x in [-0.25, 0.25], 3 m tall, 60 m long.
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, 1.5, 0.0),
            ShapeDef::new(Shape::cuboid(0.25, 1.5, 30.0)),
        ))
        .unwrap();

    let half = 0.15f32;
    let mut chunks = Vec::with_capacity(24);
    for k in 0..24usize {
        let mut shape = ShapeDef::new(Shape::cuboid(half, half, half));
        shape.density = 2500.0;
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(-4.0, 0.6 + (k % 4) as f32 * 0.5, -3.0 + (k / 4) as f32 * 1.2),
            shape,
        );
        let vz = ((k % 5) as f32 - 2.0) * 4.0;
        let vy = (k % 3) as f32 * 2.0;
        def.linear_velocity = Vec3::new(30.0, vy, vz).normalize().scale(30.0);
        def.angular_velocity =
            Vec3::new((k % 7) as f32 - 3.0, (k % 4) as f32, (k % 3) as f32 - 1.0).scale(6.0);
        chunks.push(world.create_body(&def).unwrap());
    }

    for tick in 0..180 {
        world.step(DT);
        for (k, &chunk) in chunks.iter().enumerate() {
            let p = world.position(chunk);
            assert!(
                p.x <= -0.25 - half + 0.05,
                "tick {tick}: chunk {k} at {p:?} is inside or past the wall"
            );
        }
    }
    world.validate().unwrap();
}

// ---------------------------------------------------------------------------
// Acceptance 5 + Addendum items 6, 7, 8: 300-step bullet golden, order independence, snapshot
// ---------------------------------------------------------------------------

fn bullet_golden_scene(mode: Mode) -> World {
    let mut world = World::new(WorldDef {
        gravity: Vec3::new(0.0, -10.0, 0.0),
        max_linear_speed: 1000.0,
        mode,
        ..WorldDef::default()
    });
    // Floor.
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    // Thin 0.1 m static backstop wall at x = 6.0.
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(6.0, 5.0, 0.0),
            ShapeDef::new(Shape::cuboid(0.05, 5.0, 12.0)),
        ))
        .unwrap();
    // Static sensor curtain at x = 1.0 (in front of targets and wall).
    let mut sensor_shape = ShapeDef::new(Shape::cuboid(0.05, 5.0, 12.0));
    sensor_shape.is_sensor = true;
    sensor_shape.enable_sensor_events = true;
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(1.0, 5.0, 0.0),
            sensor_shape,
        ))
        .unwrap();

    // Dynamic resting stack of non-bullet target boxes at x = 3.0.
    for row in 0..4 {
        for col in 0..3 {
            let mut target = BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(3.0, 0.25 + row as f32 * 0.5, -1.0 + col as f32 * 1.0),
                ShapeDef::new(Shape::cuboid(0.25, 0.25, 0.25)),
            );
            target.shape.material.restitution = 0.2;
            world.create_body(&target).unwrap();
        }
    }

    // Kinematic sweeping barrier moving along Z at x = 2.0.
    let mut kin = BodyDef::new(
        BodyType::Kinematic,
        Vec3::new(2.0, 1.5, -3.0),
        ShapeDef::new(Shape::cuboid(0.1, 1.0, 0.8)),
    );
    kin.linear_velocity = Vec3::new(0.0, 0.0, 2.0);
    world.create_body(&kin).unwrap();

    // Eight bullets of all four shapes + four fast non-bullet shots.
    let shapes = projectile_shapes();
    for i in 0..12usize {
        let (_, ref shape, _) = shapes[i % 4];
        let mut sdef = ShapeDef::new(shape.clone());
        sdef.enable_sensor_events = true;
        sdef.material.restitution = 0.35;
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(
                -10.0 - (i as f32) * 3.5,
                0.6 + (i % 4) as f32 * 0.65,
                -2.0 + (i % 5) as f32 * 0.9,
            ),
            sdef,
        );
        let speed = if i < 8 { 220.0 + (i as f32) * 35.0 } else { 520.0 };
        def.linear_velocity = Vec3::new(speed, 1.0 + (i % 3) as f32, ((i % 3) as f32 - 1.0) * 15.0);
        def.angular_velocity = Vec3::new(0.0, (i as f32) * 3.0, 20.0);
        def.is_bullet = i < 8;
        def.rotation = Quaternion::IDENTITY;
        world.create_body(&def).unwrap();
    }

    world
}

/// The 300-step bullet scene includes CCD and subsequent support from the cuboid backstop.
const GOLDEN_BULLET_300: u64 = 0xe655_f5d0_290e_82d5;

#[test]
fn strict_golden_hash_of_bullet_scene() {
    let mut strict = bullet_golden_scene(Mode::Strict);
    let mut fast = bullet_golden_scene(Mode::Fast);
    assert_eq!(strict.state_hash(), fast.state_hash(), "initial hash mismatch");

    let mut total_sensor_hits = 0usize;
    let mut total_toi_hits = 0usize;

    for step in 1..=300 {
        strict.step(DT);
        fast.step(DT);
        assert_eq!(
            strict.state_hash(),
            fast.state_hash(),
            "Fast differs from Strict at step {step}"
        );
        total_sensor_hits += strict.continuous_sensor_hits().len();
        total_toi_hits += strict.continuous_hit_events().len();
    }
    strict.validate().unwrap();
    assert!(total_sensor_hits > 0, "bullet scene must exercise sensor hits");
    assert!(total_toi_hits > 0, "bullet scene must exercise TOI hits");

    let hash = strict.state_hash();
    println!("PLATFORM LEGS: strict_golden_hash_of_bullet_scene {hash:#018x}");

    let mut again = bullet_golden_scene(Mode::Strict);
    for _ in 0..300 {
        again.step(DT);
    }
    assert_eq!(hash, again.state_hash(), "two runs in one process differ");
    assert_eq!(hash, GOLDEN_BULLET_300, "golden moved: {hash:#018x}");
}

#[test]
fn bullet_scene_is_order_independent_and_events_are_sorted() {
    let mut forward = bullet_golden_scene(Mode::Strict);
    let mut reversed = bullet_golden_scene(Mode::Strict);
    reversed.set_ccd_reverse_order(true);

    for step in 1..=300 {
        forward.step(DT);
        reversed.step(DT);
        assert_eq!(
            forward.state_hash(),
            reversed.state_hash(),
            "fast-body reversal changed state hash at step {step}"
        );
        let s_hits = forward.continuous_sensor_hits();
        assert_eq!(s_hits, reversed.continuous_sensor_hits());
        for pair in s_hits.windows(2) {
            let a = (
                pair[0].fraction.to_bits(),
                pair[0].sensor_body,
                pair[0].sensor_shape,
                pair[0].visitor_body,
                pair[0].visitor_shape,
            );
            let b = (
                pair[1].fraction.to_bits(),
                pair[1].sensor_body,
                pair[1].sensor_shape,
                pair[1].visitor_body,
                pair[1].visitor_shape,
            );
            assert!(a <= b, "sensor hits unsorted at step {step}: {a:?} > {b:?}");
        }
        let h_events = forward.continuous_hit_events();
        assert_eq!(h_events, reversed.continuous_hit_events());
        for pair in h_events.windows(2) {
            let a = (
                pair[0].fraction.to_bits(),
                pair[0].fast_body,
                pair[0].fast_shape,
                pair[0].target_body,
                pair[0].target_shape,
            );
            let b = (
                pair[1].fraction.to_bits(),
                pair[1].fast_body,
                pair[1].fast_shape,
                pair[1].target_body,
                pair[1].target_shape,
            );
            assert!(a <= b, "hit events unsorted at step {step}: {a:?} > {b:?}");
        }
    }
}

#[test]
fn bullet_scene_snapshot_resume_matches_straight_run() {
    // Also test saving right on a step that has active TOI / sensor events AND at step 150.
    let mut world = bullet_golden_scene(Mode::Strict);
    let mut tested_active_ccd_step = false;
    let mut resumed_mid: Option<World> = None;

    for step in 1..=300 {
        world.step(DT);
        if let Some(ref mut r) = resumed_mid {
            r.step(DT);
            assert_eq!(
                r.state_hash(),
                world.state_hash(),
                "mid-run restored world diverged at step {step}"
            );
        }
        if !tested_active_ccd_step
            && (!world.continuous_hit_events().is_empty() || !world.continuous_sensor_hits().is_empty())
        {
            let bytes = regia_phys_core::state::snapshot(&world, world.step_count()).unwrap();
            let (tick, mut resumed): (u64, World) = regia_phys_core::state::restore(&bytes).unwrap();
            assert_eq!(tick, step as u64);
            assert_eq!(resumed.state_hash(), world.state_hash());
            assert_eq!(resumed.continuous_hit_events(), world.continuous_hit_events());
            assert_eq!(resumed.continuous_sensor_hits(), world.continuous_sensor_hits());
            resumed.validate().unwrap();
            // Step both once more to prove `had_time_of_impact` survived restore bit-for-bit.
            let mut probe_orig = world.clone();
            probe_orig.step(DT);
            resumed.step(DT);
            assert_eq!(resumed.state_hash(), probe_orig.state_hash());
            tested_active_ccd_step = true;
        }
        if step == 150 {
            let bytes = regia_phys_core::state::snapshot(&world, world.step_count()).unwrap();
            let (tick, resumed): (u64, World) = regia_phys_core::state::restore(&bytes).unwrap();
            assert_eq!(tick, 150);
            assert_eq!(resumed.state_hash(), world.state_hash());
            resumed.validate().unwrap();
            resumed_mid = Some(resumed);
        }
    }
    assert!(
        tested_active_ccd_step,
        "never observed an active CCD step to snapshot"
    );
    assert!(resumed_mid.is_some());
}

#[test]
fn convex_hull_crossing_a_finite_face_between_contact_updates() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.25, 0.0),
            ShapeDef::new(Shape::cuboid(2.0, 0.25, 2.0)),
        ))
        .unwrap();
    let mut falling = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.54, 0.0),
        ShapeDef::new(Shape::Hull(octahedron(0.5))),
    );
    falling.linear_velocity = Vec3::new(0.0, -4.8, 0.0);
    let on_face = world.create_body(&falling).unwrap();
    falling.position.x = 2.25;
    let off_edge = world.create_body(&falling).unwrap();
    world.step(DT);
    assert!(
        world.position(on_face).y - 0.5 >= -LINEAR_SLOP,
        "{:?}",
        world.position(on_face)
    );
    assert!(
        world.position(off_edge).y - 0.5 < -LINEAR_SLOP,
        "{:?}",
        world.position(off_edge)
    );
}

#[test]
fn finite_face_recovery_follows_the_surface_normal_and_pre_solve_veto() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let q = Quaternion::new(Vec3::new(0.0, 0.0, 0.382_683_43), 0.923_879_5);
    let n = q.rotate(Vec3::Y);
    let mut slab = BodyDef::new(
        BodyType::Static,
        n.scale(-0.25),
        ShapeDef::new(Shape::cuboid(3.0, 0.25, 2.0)),
    );
    slab.rotation = q;
    slab.shape.enable_pre_solve_events = true;
    world.create_body(&slab).unwrap();
    let mut falling = BodyDef::new(
        BodyType::Dynamic,
        q.rotate(Vec3::new(-1.0, 0.54, 0.0)),
        ShapeDef::new(Shape::Hull(octahedron(0.5))),
    );
    falling.rotation = q;
    falling.linear_velocity = n.scale(-4.8);
    let solid = world.create_body(&falling).unwrap();
    falling.position = q.rotate(Vec3::new(1.0, 0.54, 0.0));
    let vetoed = world.create_body(&falling).unwrap();
    world.set_pre_solve(Some(move |a: BodyId, b: BodyId, _p: Vec3, _n: Vec3| {
        a != vetoed && b != vetoed
    }));
    world.step(DT);
    assert!(n.dot(world.position(solid)) - 0.5 >= -LINEAR_SLOP);
    assert!(n.dot(world.position(vetoed)) - 0.5 < -LINEAR_SLOP);
}

/// A light box on a slab under a box 100 times heavier settles deeper than the slop. The contact
/// solver holds its corners there. Lifting them out of the slab every time they cross the slop
/// drives the light box into its load until the pair slides apart.
#[test]
fn finite_face_recovery_leaves_a_loaded_resting_box_to_the_solver() {
    let half = 0.25;
    let mut world = World::new(WorldDef::default());
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ShapeDef::new(Shape::cuboid(10.0, 0.5, 10.0)),
        ))
        .unwrap();
    let [light, heavy] = [(half, 1.0), (3.0 * half + 0.001, 100.0)].map(|(y, density)| {
        let mut shape = ShapeDef::new(Shape::cuboid(half, half, half));
        shape.density = density;
        world
            .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(0.0, y, 0.0), shape))
            .unwrap()
    });
    let mut lowest = f32::MAX;
    for step in 1..=600 {
        world.step(DT);
        let (l, h) = (world.position(light), world.position(heavy));
        lowest = det_min(lowest, l.y - half);
        assert!(
            h.y - l.y > 2.0 * half - 0.1 && (h.x - l.x).abs() < 0.1 && (h.z - l.z).abs() < 0.1,
            "step {step}: the pair stayed stacked: heavy {h:?}, light {l:?}"
        );
    }
    assert!(
        lowest < -LINEAR_SLOP,
        "the load must press past the slop: {lowest}"
    );
}
