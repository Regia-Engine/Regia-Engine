// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for the soft-step contact solver: stacking, sleep and wake, energy, coloring, warm
//! starting and the Strict state hash.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::narrow::{Capsule, Sphere};
use regia_phys_core::{BodyDef, BodyId, BodyType, Mode, Shape, ShapeDef, StateHash, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn ground(world: &mut World) -> BodyId {
    let plane = Shape::half_space(Vec3::Y, 0.0);
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ShapeDef::new(plane)))
        .unwrap()
}

fn sphere_def(p: Vec3, r: f32) -> BodyDef {
    BodyDef::new(
        BodyType::Dynamic,
        p,
        ShapeDef::new(Shape::Sphere(Sphere {
            center: Vec3::ZERO,
            radius: r,
        })),
    )
}

fn capsule_def(p: Vec3, half: f32, r: f32) -> BodyDef {
    let g = Shape::Capsule(Capsule {
        center1: Vec3::new(0.0, -half, 0.0),
        center2: Vec3::new(0.0, half, 0.0),
        radius: r,
    });
    BodyDef::new(BodyType::Dynamic, p, ShapeDef::new(g))
}

/// A 5-4-3-2-1 square pyramid of 55 unit-diameter spheres with rolling resistance, resting on a plane.
fn pyramid(world: &mut World) -> Vec<BodyId> {
    let r = 0.5;
    let layer_height = core::f32::consts::FRAC_1_SQRT_2;
    let mut ids = Vec::new();
    for layer in 0..5 {
        let n = 5 - layer;
        let y = r + layer as f32 * layer_height;
        let off = -0.5 * (n as f32 - 1.0);
        for i in 0..n {
            for k in 0..n {
                let mut def = sphere_def(Vec3::new(off + i as f32, y, off + k as f32), r);
                def.shape.material.rolling_resistance = 0.2;
                ids.push(world.create_body(&def).unwrap());
            }
        }
    }
    ids
}

fn kinetic(world: &World, id: BodyId) -> f64 {
    let v = world.linear_velocity(id);
    let w = world.angular_velocity(id);
    let iw = world.world_inertia(id).mul_v(w);
    0.5 * f64::from(world.mass(id)) * f64::from(v.dot(v)) + 0.5 * f64::from(w.dot(iw))
}

fn max_speed(world: &World, ids: &[BodyId]) -> f32 {
    let mut m = 0.0f32;
    for &id in ids {
        let v = world.linear_velocity(id);
        let s = regia_phys_core::math::sqrt(v.dot(v));
        if s > m {
            m = s;
        }
    }
    m
}

#[test]
fn column_holds_rest_height_for_36000_steps() {
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    ground(&mut world);
    let mut ids = Vec::new();
    let mut y = 0.0;
    for k in 0..10 {
        if k % 2 == 0 {
            ids.push(
                world
                    .create_body(&sphere_def(Vec3::new(0.0, y + 0.5, 0.0), 0.5))
                    .unwrap(),
            );
            y += 1.0;
        } else {
            ids.push(
                world
                    .create_body(&capsule_def(Vec3::new(0.0, y + 1.0, 0.0), 0.5, 0.5))
                    .unwrap(),
            );
            y += 2.0;
        }
    }
    for _ in 0..600 {
        world.step(DT);
    }
    let rest: Vec<f32> = ids.iter().map(|&id| world.position(id).y).collect();
    let mut worst = 0.0f32;
    for step in 600..36_000 {
        world.step(DT);
        for (k, &id) in ids.iter().enumerate() {
            let p = world.position(id);
            let dy = (p.y - rest[k]).abs();
            let drift = (p.x * p.x + p.z * p.z).abs();
            if dy > worst {
                worst = dy;
            }
            assert!(dy < 1.0e-3, "body {k} moved {dy} m from rest at step {step}");
            assert!(drift < 1.0e-6, "body {k} left the axis at step {step}");
        }
        assert_eq!(world.awake_body_count(), 10);
    }
    // The settled column sits within a few millimetres of the touching heights.
    let top = rest[9];
    assert!((top - 14.0).abs() < 0.05, "top body centre {top}");
    println!("column: worst drift {worst} m over 35400 steps, top centre {top}");
}

#[test]
fn pyramid_sleeps_wakes_on_touch_and_sleeps_again() {
    let mut world = World::new(WorldDef::default());
    ground(&mut world);
    let ids = pyramid(&mut world);
    assert_eq!(ids.len(), 55);
    let mut slept_at = None;
    for step in 1..=300 {
        world.step(DT);
        world.validate().unwrap();
        if world.awake_body_count() == 0 {
            slept_at = Some(step);
            break;
        }
    }
    let slept_at = slept_at.expect("pyramid did not sleep within 5 s");
    println!(
        "pyramid: asleep after {slept_at} steps ({} s)",
        slept_at as f32 * DT
    );
    let rest: Vec<Vec3> = ids.iter().map(|&id| world.position(id)).collect();
    // A sleeping pyramid holds its shape.
    for (k, &id) in ids.iter().enumerate() {
        let d = world.position(id) - rest[k];
        assert!(d.dot(d) < 1.0e-12);
    }

    // A sphere sliding gently into a corner of the base wakes the whole pyramid on contact. It has the
    // pyramid's rolling resistance: a sphere rolling freely on a plane keeps its speed and never sleeps.
    let mut probe = sphere_def(Vec3::new(-3.4, 0.5, -2.0), 0.5);
    probe.linear_velocity = Vec3::new(2.0, 0.0, 0.0);
    probe.shape.material.rolling_resistance = 0.2;
    let probe = world.create_body(&probe).unwrap();
    let mut woke_at = None;
    for step in 1..=240 {
        world.step(DT);
        world.validate().unwrap();
        if world.is_awake(ids[0]) {
            woke_at = Some(step);
            break;
        }
    }
    let woke_at = woke_at.expect("pyramid did not wake when touched");
    assert!(world.is_awake(ids[54]), "the whole sleeping set wakes together");
    println!("pyramid: woke {woke_at} steps after the probe launched");

    let mut slept_again = None;
    for step in 1..=900 {
        world.step(DT);
        world.validate().unwrap();
        if world.awake_body_count() == 0 {
            slept_again = Some(step);
            break;
        }
    }
    let slept_again = slept_again.expect("pyramid did not sleep again within 15 s");
    assert!(!world.is_awake(probe));
    println!("pyramid: asleep again {slept_again} steps after waking");
    for (k, &id) in ids.iter().enumerate() {
        let d = world.position(id) - rest[k];
        assert!(d.dot(d) < 0.05 * 0.05, "body {k} moved {:?} while waking", d);
    }
}

fn total_energy(world: &World, ids: &[BodyId]) -> f64 {
    let g = 10.0f64;
    ids.iter()
        .map(|&id| kinetic(world, id) + f64::from(world.mass(id)) * g * f64::from(world.center_of_mass(id).y))
        .sum()
}

/// Runs `steps` steps and returns (start energy, end energy, largest one-step rise, largest rise over
/// the start), the rises relative to the start energy.
fn energy_trace(world: &mut World, ids: &[BodyId], steps: usize) -> (f64, f64, f64, f64) {
    let e0 = total_energy(world, ids);
    let mut prev = e0;
    let mut step_rise = f64::MIN;
    let mut start_rise = f64::MIN;
    for _ in 0..steps {
        world.step(DT);
        let e = total_energy(world, ids);
        let r = (e - prev) / e0;
        if r > step_rise {
            step_rise = r;
        }
        let r0 = (e - e0) / e0;
        if r0 > start_rise {
            start_rise = r0;
        }
        prev = e;
    }
    (e0, prev, step_rise, start_rise)
}

#[test]
fn energy_never_increases_in_contact_without_restitution() {
    // Bodies that start on the ground or within the speculative margin of what they land on: sliding,
    // spinning and tipping, every contact caught before it penetrates.
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    ground(&mut world);
    let mut ids = Vec::new();
    for k in 0..6 {
        let r = 0.4 + 0.05 * k as f32;
        let mut def = sphere_def(Vec3::new(k as f32 * 1.5 - 4.0, r, 0.3 * k as f32), r);
        def.linear_velocity = Vec3::new(0.5 + 0.3 * k as f32, 0.0, -0.2 * k as f32);
        def.angular_velocity = Vec3::new(0.4 * k as f32, 1.0, -0.5);
        ids.push(world.create_body(&def).unwrap());
    }
    for k in 0..3 {
        // Capsules lying along x, one end lifted 1 cm so they tip onto the ground.
        let mut def = capsule_def(Vec3::new(k as f32 * 2.5 - 2.0, 0.3 + 0.005, -2.0), 0.4, 0.3);
        def.rotation = regia_phys_core::Quaternion {
            v: Vec3::new(0.0, 0.0, 0.704_746_6),
            s: 0.709_459_3,
        };
        def.linear_velocity = Vec3::new(0.0, 0.0, 0.6 * k as f32);
        ids.push(world.create_body(&def).unwrap());
    }
    // A sphere resting on a sphere: a dynamic-dynamic contact under load. The pairs below sit behind
    // the bodies above, which all travel towards +x or -z or roll along +z near x = -2 to 3, so nothing
    // knocks the stack over (a fall from it is a drop).
    for y in [0.5, 1.5] {
        ids.push(
            world
                .create_body(&sphere_def(Vec3::new(-8.0, y, 6.0), 0.5))
                .unwrap(),
        );
    }
    // A frictionless sphere sliding along the ground into a resting sphere. It moves 17 mm per step,
    // inside the 20 mm speculative margin, so the contact is caught before it penetrates. Without
    // friction it does not spin, so the hit carries no vertical friction that would drive the target
    // into the ground. A sphere rolling off another one falls past the margin: that is the drop case.
    ids.push(
        world
            .create_body(&sphere_def(Vec3::new(-8.0, 0.5, 12.0), 0.5))
            .unwrap(),
    );
    let mut slider = sphere_def(Vec3::new(-6.0, 0.5, 12.0), 0.5);
    slider.linear_velocity = Vec3::new(-1.0, 0.0, 0.0);
    slider.shape.material.friction = 0.0;
    ids.push(world.create_body(&slider).unwrap());
    let (e0, end, step_rise, start_rise) = energy_trace(&mut world, &ids, 1200);
    println!(
        "energy in contact: start {e0} J, end {end} J, largest step rise {step_rise:e}, above start {start_rise:e}"
    );
    assert!(
        step_rise <= 1.0e-4,
        "energy rose by {step_rise} of the start in one step"
    );
    assert!(end < e0);
}

#[test]
fn energy_never_exceeds_the_start_after_drops() {
    // Drops from up to 4.5 m: an arrival faster than the speculative margin per substep penetrates, and the
    // soft contact pushes it back out at up to `contact_speed`, which returns that depth's potential energy
    // over the next steps. The total never climbs above the start.
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    ground(&mut world);
    let mut ids = Vec::new();
    for k in 0..6 {
        let x = k as f32 * 1.5 - 4.0;
        let mut def = sphere_def(
            Vec3::new(x, 1.0 + 0.7 * k as f32, 0.3 * k as f32),
            0.4 + 0.05 * k as f32,
        );
        def.angular_velocity = Vec3::new(0.0, 0.0, 1.0);
        ids.push(world.create_body(&def).unwrap());
    }
    for k in 0..3 {
        let mut def = capsule_def(Vec3::new(k as f32 * 2.0 - 2.0, 3.0 + k as f32, -2.0), 0.4, 0.3);
        def.rotation = regia_phys_core::Quaternion {
            v: Vec3::new(0.0, 0.0, 0.382_683_43),
            s: 0.923_879_5,
        };
        def.linear_velocity = Vec3::new(0.5, 0.0, 0.0);
        ids.push(world.create_body(&def).unwrap());
    }
    let (e0, end, step_rise, start_rise) = energy_trace(&mut world, &ids, 1200);
    println!(
        "energy after drops: start {e0} J, end {end} J, largest step rise {step_rise:e}, above start {start_rise:e}"
    );
    assert!(
        start_rise <= 1.0e-4,
        "energy climbed {start_rise} above the start"
    );
}

#[test]
fn coloring_invariants_hold_and_statics_are_never_colored() {
    // Sleep off, so the graph after each step holds the contacts that step solved.
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    ground(&mut world);
    pyramid(&mut world);
    // A static sphere many bodies rest against: its contacts share colors.
    let static_ball = BodyDef::new(
        BodyType::Static,
        Vec3::new(8.0, 1.0, 0.0),
        ShapeDef::new(Shape::Sphere(Sphere {
            center: Vec3::ZERO,
            radius: 1.0,
        })),
    );
    world.create_body(&static_ball).unwrap();
    for k in 0..6 {
        let a = k as f32;
        world
            .create_body(&sphere_def(
                Vec3::new(8.0 + 0.3 * (a - 2.5), 2.6 + a, 0.2 * (a - 2.5)),
                0.4,
            ))
            .unwrap();
    }
    let mut max_colors_used = 0;
    for _ in 0..240 {
        world.step(DT);
        world.validate().unwrap();
        let counts = world.color_contact_counts();
        assert_eq!(counts[23], 0, "nothing needs the overflow color here");
        let used = counts.iter().filter(|&&n| n > 0).count();
        if used > max_colors_used {
            max_colors_used = used;
        }
        let stats = world.last_solve_stats();
        assert_eq!(counts.iter().sum::<usize>(), stats.constraints);
    }
    assert!(max_colors_used >= 2);
    println!("coloring: up to {max_colors_used} colors in use");
}

#[test]
fn hub_with_more_partners_than_colors_spills_into_overflow() {
    // A dynamic hub touched by 30 dynamic spheres: dynamic pairs have 20 colors, so 10 contacts overflow.
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    });
    let hub = world.create_body(&sphere_def(Vec3::ZERO, 2.0)).unwrap();
    let golden = 2.399_963_2f32;
    for k in 0..30 {
        // Points on a sphere of radius 2.5 (Fibonacci spiral), each ball touching the hub.
        let y = 1.0 - 2.0 * (k as f32 + 0.5) / 30.0;
        let ring = regia_phys_core::math::sqrt(1.0 - y * y);
        let a = golden * k as f32;
        let (s, c) = (regia_phys_core::math::sin(a), regia_phys_core::math::cos(a));
        world
            .create_body(&sphere_def(
                Vec3::new(2.5 * ring * c, 2.5 * y, 2.5 * ring * s),
                0.5,
            ))
            .unwrap();
    }
    world.step(DT);
    world.validate().unwrap();
    let counts = world.color_contact_counts();
    let stats = world.last_solve_stats();
    assert!(stats.constraints >= 30, "hub contacts {}", stats.constraints);
    assert!(counts[23] >= 10, "overflow contacts {}", counts[23]);
    assert_eq!(stats.overflow_constraints, counts[23]);
    for _ in 0..60 {
        world.step(DT);
        world.validate().unwrap();
    }
    assert!(world.position(hub).length() < 1.0e-3);
}

#[test]
fn forced_overflow_solves_everything_in_one_color() {
    let mut forced = World::new(WorldDef {
        force_overflow: true,
        enable_sleep: false,
        ..WorldDef::default()
    });
    ground(&mut forced);
    let ids = pyramid(&mut forced);
    for _ in 0..240 {
        forced.step(DT);
        forced.validate().unwrap();
        let counts = forced.color_contact_counts();
        assert_eq!(counts.iter().take(23).sum::<usize>(), 0);
        assert_eq!(counts[23], forced.last_solve_stats().constraints);
    }
    // Serial order differs from colored order, so the result differs, but the pyramid still stands.
    let top = forced.position(ids[54]);
    assert!(
        (top.y - (0.5 + 4.0 * core::f32::consts::FRAC_1_SQRT_2)).abs() < 0.05,
        "top at {:?}",
        top
    );
}

/// Steps until every body moves slower than 1 cm/s for 30 steps in a row (3000 if never), and the
/// largest body speed over the last 60 of 3000 steps.
fn steps_to_rest(warm: bool) -> (usize, f32) {
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        enable_warm_starting: warm,
        ..WorldDef::default()
    });
    ground(&mut world);
    let ids = pyramid(&mut world);
    let mut calm = 0;
    let mut at_rest = None;
    let mut residual = 0.0f32;
    for step in 1..=3000 {
        world.step(DT);
        let speed = max_speed(&world, &ids);
        if speed < 0.01 {
            calm += 1;
            if calm == 30 && at_rest.is_none() {
                at_rest = Some(step - 29);
            }
        } else {
            calm = 0;
        }
        if step > 2940 && speed > residual {
            residual = speed;
        }
    }
    (at_rest.unwrap_or(3000), residual)
}

#[test]
fn warm_starting_reaches_rest_sooner() {
    let (on, on_residual) = steps_to_rest(true);
    let (off, off_residual) = steps_to_rest(false);
    println!(
        "warm start: pyramid at rest after {on} steps with warm starting (residual {on_residual} m/s), {off} without (residual {off_residual} m/s)"
    );
    assert!(on < off, "warm {on} vs cold {off}");
    assert!(on_residual < off_residual);
}

/// The mixed scene behind the golden: a pyramid, a capsule pile, a bouncing ball and a static sphere.
fn mixed_scene(mode: Mode) -> World {
    let mut world = World::new(WorldDef {
        mode,
        ..WorldDef::default()
    });
    ground(&mut world);
    pyramid(&mut world);
    for k in 0..8 {
        let mut def = capsule_def(
            Vec3::new(6.0 + 0.2 * k as f32, 1.0 + 1.1 * k as f32, 0.1 * k as f32),
            0.5,
            0.3,
        );
        def.rotation = regia_phys_core::Quaternion {
            v: Vec3::new(0.0, 0.0, 0.707_106_77),
            s: 0.707_106_77,
        };
        def.angular_velocity = Vec3::new(0.0, 0.3 * k as f32, 0.0);
        world.create_body(&def).unwrap();
    }
    let mut ball = sphere_def(Vec3::new(-6.0, 4.0, 0.0), 0.5);
    ball.shape.material.restitution = 0.6;
    ball.linear_velocity = Vec3::new(1.5, 0.0, 0.0);
    world.create_body(&ball).unwrap();
    let rock = BodyDef::new(
        BodyType::Static,
        Vec3::new(-3.0, 0.0, 3.0),
        ShapeDef::new(Shape::Sphere(Sphere {
            center: Vec3::ZERO,
            radius: 1.0,
        })),
    );
    world.create_body(&rock).unwrap();
    for k in 0..4 {
        world
            .create_body(&sphere_def(
                Vec3::new(-3.0 + 0.1 * k as f32, 2.0 + 1.2 * k as f32, 3.0),
                0.45,
            ))
            .unwrap();
    }
    world
}

fn run_hash(mode: Mode, steps: usize) -> u64 {
    let mut world = mixed_scene(mode);
    for _ in 0..steps {
        world.step(DT);
    }
    world.validate().unwrap();
    world.state_hash()
}

/// The Strict state hash of [`mixed_scene`] after 600 steps (ADR-14304: folds `WorldDef` physics settings
/// and sorted pair keys), under the `(R * I) * Rᵀ` inertia rotation order (ADR-14732, re-pinned in ADR-14795).
const GOLDEN_600: u64 = 0x55ed_a146_a2c9_f762;

#[test]
fn strict_golden_hash_of_mixed_scene() {
    let a = run_hash(Mode::Strict, 600);
    let b = run_hash(Mode::Strict, 600);
    println!("PLATFORM LEGS: strict_golden_hash_of_mixed_scene {a:#018x}");
    assert_eq!(a, b, "two runs in one process differ");
    let fast = run_hash(Mode::Fast, 600);
    assert_eq!(a, fast, "Fast differs from Strict");
    assert_eq!(a, GOLDEN_600, "golden moved: {a:#018x}");
}

#[test]
fn snapshot_resume_matches_straight_run() {
    let mut world = mixed_scene(Mode::Strict);
    for _ in 0..300 {
        world.step(DT);
    }
    let bytes = regia_phys_core::state::snapshot(&world, world.step_count()).unwrap();
    let (tick, mut resumed): (u64, World) = regia_phys_core::state::restore(&bytes).unwrap();
    assert_eq!(tick, 300);
    assert_eq!(resumed.state_hash(), world.state_hash());
    resumed.validate().unwrap();
    for _ in 0..300 {
        world.step(DT);
        resumed.step(DT);
    }
    assert_eq!(resumed.state_hash(), world.state_hash());
}

#[test]
fn contacts_iterator_matches_solve_order_and_live_count() {
    use regia_phys_core::constants::OVERFLOW_INDEX;

    let mut world = mixed_scene(Mode::Strict);
    for step in 0..120 {
        world.step(DT);
        if step % 20 == 0 {
            let views: Vec<_> = world.contacts().collect();
            assert_eq!(views.len(), world.contact_count());
            let mut prev_rank = 0usize;
            for v in &views {
                let rank = match v.color {
                    Some(c) if c == OVERFLOW_INDEX => 0,
                    Some(c) => 1 + c,
                    None => 1 + OVERFLOW_INDEX,
                };
                assert!(rank >= prev_rank, "step {step}: out-of-order color {:?}", v.color);
                prev_rank = rank;
                if v.color.is_some() {
                    assert!(v.touching, "colored contact must be touching");
                }
            }
            let touching_via_iter = views.iter().filter(|v| v.touching).count();
            assert_eq!(touching_via_iter, world.touching_contact_count());
        }
    }
}

/// A higher dominance group is not moved by a lower one. Group 0 keeps the default snapshot.
#[test]
fn a_higher_dominance_group_is_not_pushed() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    });
    let mut resting = sphere_def(Vec3::ZERO, 0.5);
    resting.shape.material.restitution = 0.0;
    let resting_id = world.create_body(&resting).unwrap();
    let before = world.state_hash();
    let before_bytes = regia_phys_core::state::snapshot(&world, world.step_count()).unwrap();
    world.set_dominance(resting_id, 0);
    assert_eq!(world.dominance(resting_id), 0);
    assert_eq!(world.state_hash(), before);
    assert_eq!(
        regia_phys_core::state::snapshot(&world, world.step_count()).unwrap(),
        before_bytes
    );

    world.set_dominance(resting_id, 1);
    assert_ne!(world.state_hash(), before);
    let bytes = regia_phys_core::state::snapshot(&world, world.step_count()).unwrap();
    let (_tick, restored): (u64, World) = regia_phys_core::state::restore(&bytes).unwrap();
    assert_eq!(restored.dominance(resting_id), 1);
    assert_eq!(restored.state_hash(), world.state_hash());

    let mut mover = sphere_def(Vec3::new(-2.0, 0.0, 0.0), 0.5);
    mover.shape.material.restitution = 0.0;
    mover.linear_velocity = Vec3::new(4.0, 0.0, 0.0);
    let mover_id = world.create_body(&mover).unwrap();
    for _ in 0..60 {
        world.step(DT);
    }
    let stay = world.position(resting_id);
    assert!(stay.length_squared() < 1.0e-6, "dominant sphere moved: {stay:?}");
    let hit = world.position(mover_id);
    assert!(hit.x < -0.9, "hitter did not stop: {hit:?}");
}
