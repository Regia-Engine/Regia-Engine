// SPDX-License-Identifier: MPL-2.0
//! Resting-contact acceptance tests: bounded sink across pile topologies, load continuity without
//! release pop, heavy-on-light stacks, and Strict/Fast parity across lane widths and worker counts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/threads.rs"]
mod threads;

use regia_phys_core::constants::LINEAR_SLOP;
use regia_phys_core::float::{det_max, det_max_f64};
use regia_phys_core::math::sqrt;
use regia_phys_core::state;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, ExecConfig, Mode, Shape, ShapeDef, SimdWidth, StateHash, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;
const DENSITY: f32 = 1000.0;
const FRICTION: f32 = 0.6;
const MAX_CONTACT_DEPTH: f32 = LINEAR_SLOP + 1.0e-3;
const MAX_TOP_HEIGHT_ERROR: f32 = 2.0e-3;

fn new_world(mode: Mode, exec: ExecConfig) -> World {
    threads::register();
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });
    world.set_exec_config(exec);
    world
}

fn add_floor(world: &mut World) -> BodyId {
    let mut shape = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
    shape.material.friction = FRICTION;
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, shape))
        .unwrap()
}

fn add_box(world: &mut World, pos: Vec3, half: Vec3, density: f32) -> BodyId {
    let mut shape = ShapeDef::new(Shape::cuboid(half.x, half.y, half.z));
    shape.density = density;
    shape.material.friction = FRICTION;
    world
        .create_body(&BodyDef::new(BodyType::Dynamic, pos, shape))
        .unwrap()
}

fn deepest_world_contact_depth(world: &World) -> f32 {
    let mut deepest = 0.0f32;
    let mut cursor = 0usize;
    while let Some((next, slot)) = world.touching_slot(cursor) {
        cursor = next;
        if let Some(contact) = world.touching_contact(slot) {
            for manifold in contact.manifolds {
                for pt in manifold.points() {
                    deepest = det_max(deepest, -pt.separation);
                }
            }
        }
    }
    deepest
}

fn max_linear_speed(world: &World, ids: &[BodyId]) -> f32 {
    let mut fastest = 0.0f32;
    for &id in ids {
        let v = world.linear_velocity(id);
        fastest = det_max(fastest, sqrt(v.dot(v)));
    }
    fastest
}

fn body_kinetic_energy(world: &World, id: BodyId) -> f64 {
    let v = world.linear_velocity(id);
    let w = world.angular_velocity(id);
    let iw = world.world_inertia(id).mul_v(w);
    let m = f64::from(world.mass(id));
    0.5 * m * f64::from(v.dot(v)) + 0.5 * f64::from(w.dot(iw))
}

struct PileScene {
    name: &'static str,
    world: World,
    bodies: Vec<BodyId>,
    top_bodies: Vec<BodyId>,
    geometric_top_y: f32,
}

fn build_column_20(mode: Mode, exec: ExecConfig) -> PileScene {
    let mut world = new_world(mode, exec);
    add_floor(&mut world);
    let half = Vec3::new(0.5, 0.5, 0.5);
    let mut bodies = Vec::with_capacity(20);
    for k in 0..20 {
        bodies.push(add_box(
            &mut world,
            Vec3::new(0.0, 0.5 + k as f32, 0.0),
            half,
            DENSITY,
        ));
    }
    let top_bodies = vec![*bodies.last().unwrap()];
    PileScene {
        name: "20-box column",
        world,
        bodies,
        top_bodies,
        geometric_top_y: 19.5,
    }
}

fn build_three_columns(mode: Mode, exec: ExecConfig) -> PileScene {
    let mut world = new_world(mode, exec);
    add_floor(&mut world);
    let half = Vec3::new(0.5, 0.5, 0.5);
    let mut bodies = Vec::with_capacity(60);
    let mut top_bodies = Vec::with_capacity(3);
    for col in [-3.0f32, 0.0, 3.0] {
        for k in 0..20 {
            let id = add_box(&mut world, Vec3::new(col, 0.5 + k as f32, 0.0), half, DENSITY);
            bodies.push(id);
            if k == 19 {
                top_bodies.push(id);
            }
        }
    }
    PileScene {
        name: "three 20-box columns",
        world,
        bodies,
        top_bodies,
        geometric_top_y: 19.5,
    }
}

fn build_pyramid_10(mode: Mode, exec: ExecConfig) -> PileScene {
    let mut world = new_world(mode, exec);
    add_floor(&mut world);
    let half = Vec3::new(0.5, 0.5, 0.5);
    let spacing = 1.05f32;
    let mut bodies = Vec::with_capacity(55);
    for row in 0..10 {
        let count = 10 - row;
        let y = 0.5 + row as f32;
        let x0 = -0.5 * (count - 1) as f32 * spacing;
        for c in 0..count {
            bodies.push(add_box(
                &mut world,
                Vec3::new(x0 + c as f32 * spacing, y, 0.0),
                half,
                DENSITY,
            ));
        }
    }
    let top_bodies = vec![*bodies.last().unwrap()];
    PileScene {
        name: "10-row pyramid",
        world,
        bodies,
        top_bodies,
        geometric_top_y: 9.5,
    }
}

fn build_heap_200(mode: Mode, exec: ExecConfig) -> PileScene {
    // Seven stepped layers: 8^2 + 7^2 + 6^2 + 5^2 + 4^2 + 3^2 + 1^2 = 200 unit cubes.
    // Every upper cube bridges four lower cubes (except the apex on the center of the 3x3 layer),
    // giving one connected 200-body island with exact geometric top height 6.5 m.
    let mut world = new_world(mode, exec);
    add_floor(&mut world);
    let half = Vec3::new(0.5, 0.5, 0.5);
    let spacing = 1.04f32;
    let layers = [8usize, 7, 6, 5, 4, 3, 1];
    let mut bodies = Vec::with_capacity(200);
    for (layer, &n) in layers.iter().enumerate() {
        let y = 0.5 + layer as f32;
        let offset = -0.5 * (n - 1) as f32 * spacing;
        for ix in 0..n {
            for iz in 0..n {
                bodies.push(add_box(
                    &mut world,
                    Vec3::new(offset + ix as f32 * spacing, y, offset + iz as f32 * spacing),
                    half,
                    DENSITY,
                ));
            }
        }
    }
    assert_eq!(bodies.len(), 200);
    let top_bodies = vec![*bodies.last().unwrap()];
    PileScene {
        name: "200-box heap",
        world,
        bodies,
        top_bodies,
        geometric_top_y: 6.5,
    }
}

fn build_beam_on_two_supports(mode: Mode, exec: ExecConfig) -> PileScene {
    // Two 3-box dynamic piers at x = +/- 1.5 supporting a 20,000 kg horizontal beam (4 x 1 x 1 m).
    let mut world = new_world(mode, exec);
    add_floor(&mut world);
    let half = Vec3::new(0.5, 0.5, 0.5);
    let mut bodies = Vec::with_capacity(7);
    for x in [-1.5f32, 1.5] {
        for k in 0..3 {
            bodies.push(add_box(
                &mut world,
                Vec3::new(x, 0.5 + k as f32, 0.0),
                half,
                DENSITY,
            ));
        }
    }
    let beam = add_box(
        &mut world,
        Vec3::new(0.0, 3.5, 0.0),
        Vec3::new(2.0, 0.5, 0.5),
        5.0 * DENSITY,
    );
    bodies.push(beam);
    PileScene {
        name: "beam on two supports",
        world,
        bodies,
        top_bodies: vec![beam],
        geometric_top_y: 3.5,
    }
}

#[test]
fn rest_sink_is_bounded_for_every_pile_shape() {
    let builders: [fn(Mode, ExecConfig) -> PileScene; 5] = [
        build_column_20,
        build_three_columns,
        build_pyramid_10,
        build_heap_200,
        build_beam_on_two_supports,
    ];
    for build in builders {
        let mut scene = build(Mode::Strict, ExecConfig::default());
        for _ in 0..3600 {
            scene.world.step(DT);
        }
        scene.world.validate().unwrap();
        let max_depth = deepest_world_contact_depth(&scene.world);
        let max_top_err = scene.top_bodies.iter().fold(0.0f32, |acc, &id| {
            det_max(acc, (scene.world.position(id).y - scene.geometric_top_y).abs())
        });
        let end_speed = max_linear_speed(&scene.world, &scene.bodies);
        println!(
            "pile '{}': max_depth={:.6} m (limit {:.6}), top_err={:.6} m (limit {:.6}), end_speed={:.6} m/s",
            scene.name, max_depth, MAX_CONTACT_DEPTH, max_top_err, MAX_TOP_HEIGHT_ERROR, end_speed
        );
        assert!(
            max_depth <= MAX_CONTACT_DEPTH,
            "pile '{}': deepest contact depth {max_depth} m exceeds LINEAR_SLOP + 1 mm ({MAX_CONTACT_DEPTH} m)",
            scene.name
        );
        assert!(
            max_top_err <= MAX_TOP_HEIGHT_ERROR,
            "pile '{}': top height error {max_top_err} m exceeds 2 mm ({MAX_TOP_HEIGHT_ERROR} m)",
            scene.name
        );
    }
}

fn min_pair_separation(world: &World, a: BodyId, b: BodyId) -> f32 {
    let manifold = world
        .manifold(a, b)
        .expect("adjacent bodies in column must retain contact");
    let mut min_s = f32::INFINITY;
    for pt in manifold.points() {
        if pt.separation < min_s {
            min_s = pt.separation;
        }
    }
    min_s
}

#[test]
fn rest_bias_is_continuous_in_load() {
    let mut world = new_world(Mode::Strict, ExecConfig::default());
    let floor = add_floor(&mut world);
    let half = Vec3::new(0.5, 0.5, 0.5);
    let mut boxes: Vec<BodyId> = Vec::with_capacity(20);
    let mut floor_seps = Vec::with_capacity(20);
    let mut dyn_seps = Vec::with_capacity(19);

    for count in 1..=20 {
        let y = match boxes.last() {
            Some(&top) => world.position(top).y + 1.0,
            None => 0.5,
        };
        boxes.push(add_box(&mut world, Vec3::new(0.0, y, 0.0), half, DENSITY));
        for _ in 0..300 {
            world.step(DT);
        }
        let s_floor = min_pair_separation(&world, floor, boxes[0]);
        floor_seps.push(s_floor);
        if count >= 2 {
            let s_dyn = min_pair_separation(&world, boxes[0], boxes[1]);
            dyn_seps.push(s_dyn);
        }
    }

    let mut max_floor_jump = 0.0f32;
    for (idx, win) in floor_seps.windows(2).enumerate() {
        let jump = (win[1] - win[0]).abs();
        max_floor_jump = det_max(max_floor_jump, jump);
        assert!(
            jump <= 1.0e-4,
            "floor contact rest separation jumped by {jump} m from load {} to {} ({} -> {})",
            idx + 1,
            idx + 2,
            win[0],
            win[1]
        );
    }
    let mut max_dyn_jump = 0.0f32;
    for (idx, win) in dyn_seps.windows(2).enumerate() {
        let jump = (win[1] - win[0]).abs();
        max_dyn_jump = det_max(max_dyn_jump, jump);
        assert!(
            jump <= 1.0e-4,
            "lowest dynamic contact rest separation jumped by {jump} m from load {} to {} ({} -> {})",
            idx + 2,
            idx + 3,
            win[0],
            win[1]
        );
    }

    // Remove the top box and verify no remaining body gains kinetic energy above one step's
    // free-fall gravity work: 0.5 * m * (g * dt)^2.
    let g = f64::from(-world.def().gravity.y);
    let top = boxes.pop().unwrap();
    assert!(world.destroy_body(top));
    let mut worst_ke_ratio = 0.0f64;
    for step in 1..=120 {
        world.step(DT);
        for (idx, &id) in boxes.iter().enumerate() {
            let m = f64::from(world.mass(id));
            let gravity_work = 0.5 * m * (g * f64::from(DT)) * (g * f64::from(DT));
            let ke = body_kinetic_energy(&world, id);
            worst_ke_ratio = det_max_f64(worst_ke_ratio, ke / gravity_work);
            assert!(
                ke <= gravity_work,
                "after removing top box, step {step}: body {idx} kinetic energy {ke} J exceeded step gravity work {gravity_work} J"
            );
        }
    }
    println!(
        "load continuity: max_floor_jump={max_floor_jump:.6} m, max_dyn_jump={max_dyn_jump:.6} m, worst_ke_ratio={worst_ke_ratio:.6e}"
    );
}

#[test]
fn heavy_on_light_stack_rests() {
    // Case 1: 1000 kg box on one 10 kg box.
    {
        let mut world = new_world(Mode::Strict, ExecConfig::default());
        add_floor(&mut world);
        let light = add_box(
            &mut world,
            Vec3::new(0.0, 0.5, 0.0),
            Vec3::new(0.5, 0.5, 0.5),
            10.0,
        );
        let heavy = add_box(
            &mut world,
            Vec3::new(0.0, 1.5, 0.0),
            Vec3::new(0.5, 0.5, 0.5),
            1000.0,
        );
        let ids = [light, heavy];
        let mut post_settle_speed = 0.0f32;
        for step in 1..=3600 {
            world.step(DT);
            if step > 600 {
                post_settle_speed = det_max(post_settle_speed, max_linear_speed(&world, &ids));
            }
        }
        world.validate().unwrap();
        let depth = deepest_world_contact_depth(&world);
        let top_err = (world.position(heavy).y - 1.5).abs();
        println!(
            "heavy-on-1-light: depth={depth:.6} m, top_err={top_err:.6} m, post_settle_speed={post_settle_speed:.6} m/s"
        );
        assert!(
            depth <= MAX_CONTACT_DEPTH,
            "1000 kg on 10 kg: depth {depth} m > {MAX_CONTACT_DEPTH} m"
        );
        assert!(
            top_err <= MAX_TOP_HEIGHT_ERROR,
            "1000 kg on 10 kg: top_err {top_err} m > {MAX_TOP_HEIGHT_ERROR} m"
        );
        assert!(
            post_settle_speed < 0.05,
            "1000 kg on 10 kg: post-settle speed {post_settle_speed} m/s >= 0.05 m/s"
        );
    }

    // Case 2: 1000 kg box on four 10 kg boxes.
    {
        let mut world = new_world(Mode::Strict, ExecConfig::default());
        add_floor(&mut world);
        let mut ids = Vec::with_capacity(5);
        for sx in [-0.6f32, 0.6] {
            for sz in [-0.6f32, 0.6] {
                ids.push(add_box(
                    &mut world,
                    Vec3::new(sx, 0.5, sz),
                    Vec3::new(0.5, 0.5, 0.5),
                    10.0,
                ));
            }
        }
        // 2.2 x 1.0 x 2.2 m slab -> volume 4.84 m^3 -> density 1000 / 4.84 gives 1000 kg.
        let heavy = add_box(
            &mut world,
            Vec3::new(0.0, 1.5, 0.0),
            Vec3::new(1.1, 0.5, 1.1),
            1000.0 / 4.84,
        );
        ids.push(heavy);
        let mut post_settle_speed = 0.0f32;
        for step in 1..=3600 {
            world.step(DT);
            if step > 600 {
                post_settle_speed = det_max(post_settle_speed, max_linear_speed(&world, &ids));
            }
        }
        world.validate().unwrap();
        let depth = deepest_world_contact_depth(&world);
        let top_err = (world.position(heavy).y - 1.5).abs();
        println!(
            "heavy-on-4-light: depth={depth:.6} m, top_err={top_err:.6} m, post_settle_speed={post_settle_speed:.6} m/s"
        );
        assert!(
            depth <= MAX_CONTACT_DEPTH,
            "1000 kg on 4x10 kg: depth {depth} m > {MAX_CONTACT_DEPTH} m"
        );
        assert!(
            top_err <= MAX_TOP_HEIGHT_ERROR,
            "1000 kg on 4x10 kg: top_err {top_err} m > {MAX_TOP_HEIGHT_ERROR} m"
        );
        assert!(
            post_settle_speed < 0.05,
            "1000 kg on 4x10 kg: post-settle speed {post_settle_speed} m/s >= 0.05 m/s"
        );
    }
}

#[test]
fn pile_scenes_strict_equals_fast_every_step() {
    let builders: [fn(Mode, ExecConfig) -> PileScene; 5] = [
        build_column_20,
        build_three_columns,
        build_pyramid_10,
        build_heap_200,
        build_beam_on_two_supports,
    ];
    let widths = [
        SimdWidth::Scalar4,
        SimdWidth::Scalar8,
        SimdWidth::W4,
        SimdWidth::W8,
        SimdWidth::Auto,
    ];
    let workers_list: &[usize] = if cfg!(feature = "parallel") {
        &[1, 2, 4, 8]
    } else {
        &[1, 2, 4]
    };
    const STEPS: usize = 120;

    for build in builders {
        let mut strict = build(Mode::Strict, ExecConfig::default());
        let mut expected = Vec::with_capacity(STEPS);
        for _ in 0..STEPS {
            strict.world.step(DT);
            expected.push(strict.world.state_hash());
        }
        for &simd_width in &widths {
            for &worker_count in workers_list {
                let exec = ExecConfig {
                    wide_solver: true,
                    worker_count,
                    simd_width,
                    force_scalar_sat: false,
                    ..ExecConfig::default()
                };
                let mut fast = build(Mode::Fast, exec);
                for (step, &want) in expected.iter().enumerate() {
                    fast.world.step(DT);
                    assert_eq!(
                        fast.world.state_hash(),
                        want,
                        "pile '{}' diverged at step {} for {:?} workers={worker_count}",
                        fast.name,
                        step + 1,
                        simd_width
                    );
                }
            }
        }
    }
}

/// Snapshot restore preserves the resting support impulse and replays identically.
#[test]
fn rest_reference_persists_through_snapshot_and_rewind() {
    let mut reference = build_column_20(Mode::Strict, ExecConfig::default());
    for _ in 0..300 {
        reference.world.step(DT);
    }
    let snap = reference
        .world
        .save_snapshot()
        .expect("save resting stack snapshot");
    let (tick, mut restored): (u64, World) = state::restore(&snap).expect("restore resting stack");
    assert_eq!(tick, 300);
    assert_eq!(restored.state_hash(), reference.world.state_hash());

    // Confirm the saved stack has a loaded contact point.
    let mut max_ref = 0.0f32;
    let mut cursor = 0usize;
    while let Some((next, slot)) = restored.touching_slot(cursor) {
        cursor = next;
        if let Some(c) = restored.touching_contact(slot) {
            for m in c.manifolds {
                for point in m.points() {
                    max_ref = det_max(max_ref, point.support_impulse);
                }
            }
        }
    }
    assert!(max_ref > 0.0, "expected positive support impulse at step 300");

    for step in 301..=600 {
        reference.world.step(DT);
        restored.step(DT);
        assert_eq!(
            restored.state_hash(),
            reference.world.state_hash(),
            "restored world diverged from uninterrupted run at step {step}"
        );
    }
}
