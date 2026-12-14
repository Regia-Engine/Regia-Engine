// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// test/test_vehicle.c, MIT licence, extended with Regia acceptance tests (20-degree slope hold
// and 40-car 60-second no-flip lot).

//! Vehicle integration tests: Box3D tire joint & wagon port, Jolt collision testers,
//! 20-degree slope hold acceptance test, and 40-car 60-second no-flip lot.

use regia_phys_core::body::{BodyDef, BodyType, Filter, ShapeDef};
use regia_phys_core::constants::{PI, SPECULATIVE_DISTANCE};
use regia_phys_core::det_math::{DetMath, Mode, PinnedLibm};
use regia_phys_core::float::{det_max, det_min};
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::{Quaternion, Transform, Vec3, mul_add, mul_sub, sqrt};
use regia_phys_core::narrow::distance::{DistanceInput, ShapeProxy, SimplexCache, shape_distance};
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::state;
use regia_phys_core::vehicle::{
    AxisAlignJoint, TireJoint, TireJointDef, VehicleCollisionTester, WAGON_WHEEL_COUNT, Wagon, WagonDef,
    WagonGait, WagonInput, WheelCastSpec, WorldWheelQuery, make_cylinder_hull, make_wheel_frame,
    quat_between_unit_vectors, quat_from_axis_angle, step_world_with_tire_and_roll_joints,
    step_world_with_tire_joints,
};
use regia_phys_core::world::{BodyId, World, WorldDef};

const DT: f32 = 1.0 / 60.0;
const MAX_TREE_DEPTH: f32 = 0.05;

fn create_ground(world: &mut World, slope: f32, math: &dyn DetMath) -> BodyId {
    let angle = -DetMath::atan2(math, slope, 1.0);
    let box_hull = Hull::make_transformed_box(
        200.0,
        1.0,
        200.0,
        Transform::new(Vec3::new(0.0, -1.0, 0.0), Quaternion::IDENTITY),
    );
    let mut def = BodyDef::new(BodyType::Static, Vec3::ZERO, ShapeDef::new(Shape::Hull(box_hull)));
    def.rotation = quat_from_axis_angle(Vec3::Z, angle, math);
    world.create_body(&def).expect("ground body")
}

fn create_test_wagon(world: &mut World, slope: f32, math: &dyn DetMath) -> Wagon {
    let angle = -DetMath::atan2(math, slope, 1.0);
    let def = WagonDef {
        position: Vec3::new(0.0, 0.1, 0.0),
        rotation: quat_from_axis_angle(Vec3::Z, angle, math),
        ..WagonDef::default()
    };
    Wagon::create(world, &def, math).expect("test wagon")
}

fn create_tree(world: &mut World, x: f32, z: f32, radius: f32, math: &dyn DetMath) -> BodyId {
    let hull = make_cylinder_hull(8.0, radius, 0.0, 16, math);
    let def = BodyDef::new(
        BodyType::Static,
        Vec3::new(x, 0.0, z),
        ShapeDef::new(Shape::Hull(hull)),
    );
    world.create_body(&def).expect("tree body")
}

fn capsule_tree_gap(world: &World, wagon: &Wagon, tree_x: f32, tree_z: f32, tree_radius: f32) -> f32 {
    let xf = world.transform(wagon.horse_id);
    let p1 = xf.apply(wagon.horse_capsule.center1);
    let p2 = xf.apply(wagon.horse_capsule.center2);
    let ax = p1.x - tree_x;
    let az = p1.z - tree_z;
    let dx = p2.x - p1.x;
    let dz = p2.z - p1.z;
    let len_sq = dx * dx + dz * dz;
    let t = if len_sq > 0.0 {
        regia_phys_core::float::det_clamp(-(ax * dx + az * dz) / len_sq, 0.0, 1.0)
    } else {
        0.0
    };
    let cx = ax + t * dx;
    let cz = az + t * dz;
    sqrt(cx * cx + cz * cz) - wagon.horse_capsule.radius - tree_radius
}

fn hull_tree_gap(world: &World, wagon: &Wagon, tree_x: f32, tree_z: f32, tree_radius: f32) -> f32 {
    let tolerance = 0.1f32;
    let Shape::Hull(hull) = world.body_shape(wagon.chassis_id) else {
        return 0.0;
    };
    let xf = world.transform(wagon.chassis_id);
    let axis = [Vec3::new(0.0, -10.0, 0.0), Vec3::new(0.0, 10.0, 0.0)];
    let tree_xf = Transform::new(Vec3::new(tree_x, 0.0, tree_z), Quaternion::IDENTITY);
    let rel = Transform::new(
        xf.q.inv_rotate(tree_xf.p - xf.p),
        xf.q.conjugate().mul_quat(tree_xf.q),
    );
    let input = DistanceInput {
        proxy_a: ShapeProxy::new(&hull.points, 0.0),
        proxy_b: ShapeProxy::new(&axis, tree_radius - tolerance),
        transform: rel,
        use_radii: true,
    };
    let mut cache = SimplexCache::default();
    let out = shape_distance(&input, &mut cache, None);
    out.distance - tolerance
}

struct TreeRun {
    pass_step: i32,
    min_horse_gap: f32,
    min_hull_gap: f32,
    max_horse_offset: f32,
    min_up: f32,
    horse_contact_steps: i32,
    hull_contact_steps: i32,
    asleep: bool,
}

fn drive_at_tree(
    tree_z: f32,
    tree_radius: f32,
    gait: WagonGait,
    drive_steps: i32,
    total_steps: i32,
) -> TreeRun {
    let math = PinnedLibm;
    let mut world = World::new(WorldDef::default());
    create_ground(&mut world, 0.0, &math);
    let tree_x = 12.0f32;
    create_tree(&mut world, tree_x, tree_z, tree_radius, &math);
    let mut wagon = create_test_wagon(&mut world, 0.0, &math);
    if let Shape::Hull(h) = world.body_shape(wagon.chassis_id) {
        assert_eq!(h.points.len(), 10, "wagon hull must be the 10-vertex wedge");
    } else {
        panic!("wagon chassis must be a hull");
    }

    let mut run = TreeRun {
        pass_step: -1,
        min_horse_gap: f32::MAX,
        min_hull_gap: f32::MAX,
        max_horse_offset: 0.0,
        min_up: 1.0,
        horse_contact_steps: 0,
        hull_contact_steps: 0,
        asleep: false,
    };
    let touch = 0.5 * SPECULATIVE_DISTANCE;
    for i in 0..total_steps {
        let input = if i < drive_steps {
            WagonInput {
                gait,
                steer: 0.0,
                brake: false,
            }
        } else {
            WagonInput {
                gait: WagonGait::Halt,
                steer: 0.0,
                brake: true,
            }
        };
        wagon.step(&mut world, input, DT, &math);

        let horse_gap = capsule_tree_gap(&world, &wagon, tree_x, tree_z, tree_radius);
        let hull_gap = hull_tree_gap(&world, &wagon, tree_x, tree_z, tree_radius);
        run.min_horse_gap = det_min(run.min_horse_gap, horse_gap);
        run.min_hull_gap = det_min(run.min_hull_gap, hull_gap);
        if horse_gap < touch {
            run.horse_contact_steps += 1;
        }
        if hull_gap < touch {
            run.hull_contact_steps += 1;
        }
        if i >= 60 {
            run.max_horse_offset = det_max(run.max_horse_offset, wagon.horse_offset);
        }
        let up = world.rotation(wagon.chassis_id).rotate(Vec3::Y);
        run.min_up = det_min(run.min_up, up.y);
        let back = world.world_point(wagon.chassis_id, Vec3::new(-1.6, 0.0, 0.0));
        if run.pass_step < 0 && back.x > tree_x + tree_radius {
            run.pass_step = i;
        }
    }
    run.asleep = !world.is_awake(wagon.chassis_id) && !world.is_awake(wagon.horse_id);
    run
}

#[test]
fn tire_joint_api() {
    let math = PinnedLibm;
    let mut world = World::new(WorldDef::default());
    let ground_id = create_ground(&mut world, 0.0, &math);

    let body_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 1.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
    );
    let body_id = world.create_body(&body_def).expect("body");

    let mut def = TireJointDef::new(ground_id, body_id);
    def.local_frame_b.q = quat_from_axis_angle(Vec3::Z, 0.5 * PI, &math);
    assert!(def.is_valid());
    let mut joint = TireJoint::from_def(&def, world.rotation(ground_id));

    let tilted = Vec3::new(0.1, 1.0, 0.0).normalize();
    joint.set_contact(Vec3::new(0.2, 0.0, 0.0), tilted, world.rotation(ground_id));
    assert!((joint.world_normal(world.rotation(ground_id)) - tilted).length() < 1.0e-6);
    assert_eq!(joint.local_frame_a.p.x, 0.2);

    joint.set_brake_force(50.0);
    assert_eq!(joint.brake_force(), 50.0);

    let mut joints = [joint];
    for _ in 0..60 {
        step_world_with_tire_joints(&mut world, &mut joints, DT);
    }
    assert!(joints[0].constraint_force().is_finite());
}

#[test]
fn wagon_settle_flat() {
    let math = PinnedLibm;
    let mut world = World::new(WorldDef::default());
    create_ground(&mut world, 0.0, &math);
    let mut wagon = create_test_wagon(&mut world, 0.0, &math);
    if let Shape::Hull(h) = world.body_shape(wagon.chassis_id) {
        assert_eq!(h.points.len(), 10, "wagon hull must be the 10-vertex wedge");
    } else {
        panic!("wagon chassis must be a hull");
    }

    let input = WagonInput {
        gait: WagonGait::Halt,
        steer: 0.0,
        brake: true,
    };
    let mut grounded = false;
    let mut last_loaded = [-100i32; WAGON_WHEEL_COUNT];
    let mut sleep_step = -1i32;
    for i in 0..(10 * 60) {
        wagon.step(&mut world, input, DT, &math);
        if world.is_awake(wagon.chassis_id) {
            grounded = true;
            for (j, wheel) in wagon.wheels.iter().enumerate() {
                if wheel.grounded && wheel.normal_force > 0.0 {
                    last_loaded[j] = i;
                }
                grounded = grounded && wheel.grounded && (i - last_loaded[j] < 10);
            }
        } else {
            sleep_step = i;
            break;
        }
    }
    eprintln!("wagon_settle_flat: grounded={grounded}, sleep_step={sleep_step}");
    assert!(grounded, "all four wagon wheels should carry load on flat ground");
    assert!(sleep_step >= 0, "wagon should settle and sleep on flat ground");
}

#[test]
fn wagon_slope_sleep() {
    let math = PinnedLibm;
    let mut world = World::new(WorldDef::default());
    create_ground(&mut world, 0.1, &math);
    let mut wagon = create_test_wagon(&mut world, 0.1, &math);

    let input = WagonInput {
        gait: WagonGait::Halt,
        steer: 0.0,
        brake: true,
    };
    let mut sleep_step = -1i32;
    for i in 0..(10 * 60) {
        wagon.step(&mut world, input, DT, &math);
        if !world.is_awake(wagon.chassis_id) {
            sleep_step = i;
            break;
        }
    }
    eprintln!("wagon_slope_sleep: sleep_step={sleep_step}");
    assert!(sleep_step >= 0, "braked wagon on 10% slope should go to sleep");
}

#[test]
fn wagon_tree_glance() {
    let run = drive_at_tree(0.5, 0.2, WagonGait::Trot, 15 * 60, 25 * 60);
    eprintln!(
        "wagon_tree_glance: pass={} horse_gap={:.4} hull_gap={:.4} contacts=({},{}) offset={:.4} min_up={:.3} asleep={}",
        run.pass_step,
        run.min_horse_gap,
        run.min_hull_gap,
        run.horse_contact_steps,
        run.hull_contact_steps,
        run.max_horse_offset,
        run.min_up,
        run.asleep
    );
    assert!(run.horse_contact_steps > 0);
    assert!(run.pass_step >= 0);
    assert!(run.min_horse_gap > -MAX_TREE_DEPTH);
    assert!(run.min_hull_gap > -MAX_TREE_DEPTH);
    assert!(run.max_horse_offset < 0.05);
    assert!(run.min_up > 0.9);
    assert!(run.asleep);
}

#[test]
fn wagon_tree_side_swipe() {
    let run = drive_at_tree(1.0, 0.3, WagonGait::Trot, 15 * 60, 15 * 60);
    eprintln!(
        "wagon_tree_side_swipe: pass={} hull_gap={:.4} contacts=({},{}) min_up={:.3}",
        run.pass_step, run.min_hull_gap, run.horse_contact_steps, run.hull_contact_steps, run.min_up
    );
    assert_eq!(run.horse_contact_steps, 0);
    assert!(run.hull_contact_steps > 0);
    assert!(run.pass_step >= 0);
    assert!(run.min_hull_gap > -MAX_TREE_DEPTH);
    assert!(run.min_up > 0.9);
}

#[test]
fn wagon_tree_head_on() {
    let run = drive_at_tree(0.0, 0.3, WagonGait::Walk, 15 * 60, 25 * 60);
    eprintln!(
        "wagon_tree_head_on: horse_gap={:.4} offset={:.4} min_up={:.3} asleep={}",
        run.min_horse_gap, run.max_horse_offset, run.min_up, run.asleep
    );
    assert!(run.horse_contact_steps > 0);
    assert!(run.min_horse_gap > -MAX_TREE_DEPTH);
    assert!(run.max_horse_offset < 0.05);
    assert!(run.min_up > 0.9);
    assert!(run.asleep);
}

#[test]
fn wagon_tree_crash() {
    let run = drive_at_tree(0.0, 0.3, WagonGait::Gallop, 10 * 60, 20 * 60);
    eprintln!(
        "wagon_tree_crash: contacts={} min_up={:.3} asleep={}",
        run.horse_contact_steps, run.min_up, run.asleep
    );
    assert!(run.horse_contact_steps > 0);
    assert!(run.min_up > 0.9);
    assert!(run.asleep);
}

#[test]
fn wagon_hill_climb() {
    let math = PinnedLibm;
    let slope = -0.12f32;
    let mut world = World::new(WorldDef::default());
    create_ground(&mut world, slope, &math);
    let mut wagon = create_test_wagon(&mut world, slope, &math);

    let mut max_drag = 0.0f32;
    let mut max_pitch = 0.0f32;
    let mut speed = 0.0f32;
    let mut max_anchor_gap = 0.0f32;
    let start_anchor = world.position(wagon.horse_anchor_id);

    for i in 0..(10 * 60) {
        wagon.step(
            &mut world,
            WagonInput {
                gait: WagonGait::Canter,
                steer: 0.0,
                brake: false,
            },
            DT,
            &math,
        );
        let anchor_gap = (world.position(wagon.horse_anchor_id) - wagon.horse_transform.p).length();
        max_anchor_gap = det_max(max_anchor_gap, anchor_gap);
        if i < 120 {
            continue;
        }
        max_drag = det_max(max_drag, wagon.leg_drag(&world));
        let fwd = world.rotation(wagon.horse_id).rotate(Vec3::X);
        let pitch = DetMath::atan2(&math, fwd.y, sqrt(det_max(1.0 - fwd.y * fwd.y, 0.0)));
        max_pitch = det_max(max_pitch, pitch);
        speed = wagon.speed;
    }

    let hill = DetMath::atan2(&math, -slope, 1.0);
    let anchor_travel = (world.position(wagon.horse_anchor_id) - start_anchor).length();
    eprintln!(
        "wagon_hill_climb: speed={speed:.2} pitch={:.1}deg hill={:.1}deg leg_drag={max_drag:.4}W travel={anchor_travel:.2}m gap={max_anchor_gap:.2}m",
        max_pitch * 180.0 / PI,
        hill * 180.0 / PI
    );
    assert!(speed > 0.5 * wagon.tuning.gait_speed[WagonGait::Canter.index()]);
    assert!((max_pitch - hill).abs() < 0.05);
    assert!(max_drag < 1.0e-3);
    assert!(anchor_travel > 10.0);
    assert!(max_anchor_gap < 11.0);
}

#[test]
fn wagon_ledge_drop() {
    let math = PinnedLibm;
    let height = 1.5f32;
    let mut world = World::new(WorldDef::default());
    create_ground(&mut world, 0.0, &math);
    let ledge_def = BodyDef::new(
        BodyType::Static,
        Vec3::new(-10.0, 0.5 * height, 0.0),
        ShapeDef::new(Shape::cuboid(20.0, 0.5 * height, 5.0)),
    );
    world.create_body(&ledge_def).expect("ledge");

    let def = WagonDef {
        position: Vec3::new(-5.0, height + 0.1, 0.0),
        ..WagonDef::default()
    };
    let mut wagon = Wagon::create(&mut world, &def, &math).expect("wagon");

    let mut min_pitch = 0.0f32;
    let mut max_pitch = 0.0f32;
    let mut max_drop = 0.0f32;
    let mut deck_drag = 0.0f32;

    for i in 0..(6 * 60) {
        wagon.step(
            &mut world,
            WagonInput {
                gait: WagonGait::Canter,
                steer: 0.0,
                brake: false,
            },
            DT,
            &math,
        );
        if i < 60 {
            continue;
        }
        let horse = world.transform(wagon.horse_id);
        let fwd = horse.q.rotate(Vec3::X);
        let pitch = DetMath::atan2(&math, fwd.y, sqrt(det_max(1.0 - fwd.y * fwd.y, 0.0)));
        min_pitch = det_min(min_pitch, pitch);
        max_pitch = det_max(max_pitch, pitch);
        let kb = wagon.kingbolt_world(&world);
        max_drop = det_max(max_drop, kb.y - horse.p.y);
        if kb.x < 9.5 {
            deck_drag = det_max(deck_drag, wagon.leg_drag(&world));
        }
    }

    let drop_limit =
        wagon.tug_height - wagon.tug_distance * DetMath::sin(&math, wagon.tuning.min_shaft_pitch);
    eprintln!(
        "wagon_ledge_drop: pitch=[{:.1}, {:.1}]deg max_drop={max_drop:.2}m limit={drop_limit:.2}m deck_drag={deck_drag:.4}W",
        min_pitch * 180.0 / PI,
        max_pitch * 180.0 / PI
    );
    assert!(min_pitch > wagon.tuning.min_horse_pitch - 0.05);
    assert!(max_pitch < wagon.tuning.max_horse_pitch + 0.05);
    assert!(max_drop < drop_limit + 0.05);
    assert!(deck_drag < 1.0e-3);
}

fn run_wagon_scene(
    mode: Mode,
    snapshot_step: Option<usize>,
    steps: usize,
    steer_change: usize,
) -> (Vec<u64>, usize) {
    let math = PinnedLibm;
    let def = WorldDef {
        mode,
        ..WorldDef::default()
    };
    let mut world = World::new(def);
    create_ground(&mut world, 0.0, &math);
    // 10 cm curb under left wheels + 3 dynamic crates + tree.
    let curb_def = BodyDef::new(
        BodyType::Static,
        Vec3::new(60.0, 0.05, -5.0),
        ShapeDef::new(Shape::cuboid(50.0, 0.05, 5.0)),
    );
    world.create_body(&curb_def).expect("curb");
    for i in 0..3 {
        let mut sdef = ShapeDef::new(Shape::cuboid(0.3, 0.08, 0.3));
        sdef.density = 150.0;
        let bdef = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(4.0 + 1.5 * i as f32, 0.08, 0.725),
            sdef,
        );
        world.create_body(&bdef).expect("crate");
    }
    let tree_id = create_tree(&mut world, 13.0, -1.5, 0.25, &math);
    let mut wagon = create_test_wagon(&mut world, 0.0, &math);
    if let Shape::Hull(h) = world.body_shape(wagon.chassis_id) {
        assert_eq!(h.points.len(), 10, "wagon hull must be the 10-vertex wedge");
    } else {
        panic!("wagon chassis must be a hull");
    }

    let mut hashes = Vec::with_capacity(steps);
    let mut contact_steps = 0;
    for i in 0..steps {
        if snapshot_step == Some(i) {
            let w_bytes = state::snapshot(&world, i as u64).expect("world snapshot");
            let v_bytes = state::snapshot(&wagon, i as u64).expect("wagon snapshot");
            let (_, restored_world): (u64, World) = state::restore(&w_bytes).expect("world restore");
            let (_, restored_wagon): (u64, Wagon) = state::restore(&v_bytes).expect("wagon restore");
            world = restored_world;
            wagon = restored_wagon;
        }
        let input = WagonInput {
            gait: WagonGait::Trot,
            steer: if i < steer_change { 0.05 } else { -0.05 },
            brake: false,
        };
        wagon.step(&mut world, input, DT, &math);
        if world.manifold(wagon.horse_id, tree_id).is_some_and(|m| {
            m.points[..m.point_count]
                .iter()
                .any(|p| p.total_normal_impulse > 0.0)
        }) {
            contact_steps += 1;
        }
        let mut m = Mix::new(u64::from_le_bytes(*b"S7AWAGON"));
        world.hash_into(&mut m);
        wagon.hash_into(&mut m);
        hashes.push(m.finish());
    }
    (hashes, contact_steps)
}

#[test]
fn wagon_strict_fast_parity_and_snapshot_restore() {
    let strict = run_wagon_scene(Mode::Strict, None, 240, 120).0;
    let fast = run_wagon_scene(Mode::Fast, None, 240, 120).0;
    let restored = run_wagon_scene(Mode::Strict, Some(120), 240, 120).0;
    assert_eq!(strict, fast, "Mode::Fast must match Mode::Strict at every step");
    assert_eq!(
        strict, restored,
        "DetState snapshot/restore mid-run must match straight run bit for bit"
    );
    // ADR-15063. The previous pin named the packed hull hash, the old inertia
    // association, and the pre-sensor static fat box.
    const GOLDEN: u64 = 0xe9f1_a328_adc9_92b2;
    assert_eq!(
        strict[239], GOLDEN,
        "wagon strict golden changed: got 0x{:016x}, expected 0x{GOLDEN:016x}",
        strict[239]
    );
    eprintln!(
        "PLATFORM LEGS: wagon_strict_fast_parity_and_snapshot_restore 0x{:016x}",
        strict[239]
    );
}

#[test]
fn full_duration_wagon_reference_scene_contacts_tree_and_replays() {
    let strict = run_wagon_scene(Mode::Strict, None, 480, 240);
    let fast = run_wagon_scene(Mode::Fast, None, 480, 240);
    let restored = run_wagon_scene(Mode::Strict, Some(240), 480, 240);
    eprintln!(
        "full-duration wagon reference: horse/tree impulse steps={}",
        strict.1
    );
    assert!(
        strict.1 > 0,
        "the reference scene must exercise horse/tree contact impulses"
    );
    assert_eq!(strict, fast);
    assert_eq!(strict, restored);
}

#[test]
fn collision_testers_ray_sphere_cylinder_agree_on_flat_ground() {
    let math = PinnedLibm;
    let mut world = World::new(WorldDef::default());
    let ground_id = create_ground(&mut world, 0.0, &math);
    let dummy_chassis = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 5.0, 0.0),
            ShapeDef::new(Shape::cuboid(1.0, 0.3, 0.8)),
        ))
        .expect("dummy");

    let spec = WheelCastSpec {
        origin: Vec3::new(0.0, 0.5, 0.0),
        direction: -Vec3::Y,
        forward: Vec3::X,
        axle: Vec3::Z,
        radius: 0.35,
        half_width: 0.1,
        max_suspension_length: 0.3,
        filter: Filter::DEFAULT,
        ignore_body: dummy_chassis,
    };
    let query = WorldWheelQuery::new(&world);
    let max_slope = 80.0 * PI / 180.0;
    let testers = [
        VehicleCollisionTester::ray(Vec3::Y, max_slope, &math),
        VehicleCollisionTester::sphere(0.15, Vec3::Y, max_slope, &math),
        VehicleCollisionTester::cylinder(1.0, Vec3::Y, max_slope, &math),
    ];
    for tester in testers {
        let hit = tester
            .collide(&query, &spec, &math)
            .expect("flat ground wheel hit");
        assert_eq!(hit.body_id, ground_id);
        assert!(hit.point.y.abs() < 0.01, "hit y={}", hit.point.y);
        assert!((hit.normal - Vec3::Y).length() < 1.0e-3);
        assert!(
            (hit.suspension_length - 0.15).abs() < 0.015,
            "expected ~0.15 m suspension length, got {}",
            hit.suspension_length
        );
        // Check PredictContactProperties stays consistent on the same plane.
        let mut pred_pt = hit.point;
        let mut pred_len = hit.suspension_length;
        tester.predict_contact_properties(&spec, &mut pred_pt, hit.normal, &mut pred_len);
        assert!((pred_len - 0.15).abs() < 0.015);
    }
}

// ---------------------------------------------------------------------------------------------------
// Minimal four-wheel TireJoint car helper for Acceptance 1 (20-deg slope) and 40-car no-flip test.
// ---------------------------------------------------------------------------------------------------

struct SimpleTireCar {
    chassis_id: BodyId,
    category_bits: u64,
    weight: f32,
    mounts: [Vec3; 4],
    radius: f32,
    half_width: f32,
    travel: f32,
    rest_length: f32,
    hertz: f32,
    rebound_damping: f32,
    bump_damping: f32,
    lateral_friction: f32,
    rolling_friction: f32,
    rolling_resistance: f32,
    tire_force_height: f32,
    joints: [Option<TireJoint>; 4],
    roll_joint: Option<AxisAlignJoint>,
    roll_anchor_id: Option<BodyId>,
}

impl SimpleTireCar {
    fn spawn(world: &mut World, pos: Vec3, rot: Quaternion, category_bits: u64) -> Self {
        let half_extents = Vec3::new(2.1, 0.35, 0.9);
        let mut sdef = ShapeDef::new(Shape::cuboid(half_extents.x, half_extents.y, half_extents.z));
        sdef.density = 1200.0 / (8.0 * half_extents.x * half_extents.y * half_extents.z);
        sdef.filter = Filter {
            category_bits,
            mask_bits: u64::MAX,
            group_index: 0,
        };
        let mut bdef = BodyDef::new(BodyType::Dynamic, pos, sdef);
        bdef.rotation = rot.normalize();
        let chassis_id = world.create_body(&bdef).expect("car chassis");
        let mass = world.mass(chassis_id);
        let weight = mass * world.def().gravity.length();
        // Low COM (0.12 m below geometric center) for realistic passenger-car roll stability.
        let mut md = Shape::cuboid(half_extents.x, half_extents.y, half_extents.z)
            .mass_data(mass / (8.0 * half_extents.x * half_extents.y * half_extents.z));
        md.center = Vec3::new(0.0, -0.12, 0.0);
        world.set_mass_data(chassis_id, md);

        let mounts = [
            Vec3::new(1.35, -0.10, -0.82),  // front left
            Vec3::new(1.35, -0.10, 0.82),   // front right
            Vec3::new(-1.35, -0.10, -0.82), // rear left
            Vec3::new(-1.35, -0.10, 0.82),  // rear right
        ];
        Self {
            chassis_id,
            category_bits,
            weight,
            mounts,
            radius: 0.35,
            half_width: 0.11,
            travel: 0.25,
            rest_length: 0.30,
            hertz: 2.2,
            rebound_damping: 0.85,
            bump_damping: 0.55,
            lateral_friction: 1.0,
            rolling_friction: 1.0,
            rolling_resistance: 0.015,
            tire_force_height: 0.15,
            joints: [None, None, None, None],
            roll_joint: None,
            roll_anchor_id: None,
        }
    }

    fn pre_step(
        &mut self,
        world: &mut World,
        throttle: f32,
        brake: f32,
        steer: f32,
        use_roll_stabilizer: bool,
        math: &dyn DetMath,
    ) {
        let xf = world.transform(self.chassis_id);
        let up = xf.q.rotate(Vec3::Y);
        let fwd = xf.q.rotate(Vec3::X);
        let tester = VehicleCollisionTester::ray(up, 80.0 * PI / 180.0, math);
        let cast_filter = Filter {
            category_bits: self.category_bits,
            mask_bits: !self.category_bits,
            group_index: 0,
        };
        let mut hits: [Option<regia_phys_core::vehicle::WheelCastHit>; 4] = [None; 4];
        {
            let query = WorldWheelQuery::new(world);
            for (i, &mount) in self.mounts.iter().enumerate() {
                let w_steer = if i < 2 { steer } else { 0.0 };
                let wq = xf.q.mul_quat(quat_from_axis_angle(Vec3::Y, w_steer, math));
                let w_fwd = wq.rotate(Vec3::X);
                let w_axle = w_fwd.cross(up).normalize();
                let spec = WheelCastSpec {
                    origin: xf.apply(mount),
                    direction: -up,
                    forward: w_fwd,
                    axle: w_axle,
                    radius: self.radius,
                    half_width: self.half_width,
                    max_suspension_length: self.travel,
                    filter: cast_filter,
                    ignore_body: self.chassis_id,
                };
                hits[i] = tester.collide(&query, &spec, math);
            }
        }
        let brake_force = brake * 0.5 * self.weight;
        for (i, hit) in hits.into_iter().enumerate() {
            let w_steer = if i < 2 { steer } else { 0.0 };
            let Some(contact) = hit else {
                self.joints[i] = None;
                continue;
            };
            let local_pt = world.local_point(contact.body_id, contact.point);
            let rot_a = world.rotation(contact.body_id);
            let frame_b = Transform::new(self.mounts[i], make_wheel_frame(w_steer, math));
            if let Some(j) = self.joints[i].as_mut()
                && j.body_a == contact.body_id
            {
                j.set_contact(local_pt, contact.normal, rot_a);
                j.set_local_frame_b(frame_b);
                j.set_brake_force(brake_force);
                continue;
            }
            let mut def = TireJointDef::new(contact.body_id, self.chassis_id);
            if let Some(prev) = &self.joints[i] {
                def.suspension_impulse = prev.suspension_impulse;
                def.stop_impulse = prev.stop_impulse;
                def.lateral_impulse = prev.lateral_impulse;
                def.rolling_impulse = prev.rolling_impulse;
            }
            def.local_frame_a = Transform::new(local_pt, Quaternion::IDENTITY);
            def.local_frame_b = frame_b;
            def.normal = contact.normal;
            def.radius = self.radius;
            def.half_width = self.half_width;
            def.max_suspension_length = self.travel;
            def.rest_length = self.rest_length;
            def.suspension_hertz = self.hertz;
            def.suspension_damping_ratio = self.rebound_damping;
            def.bump_damping_ratio = self.bump_damping;
            def.max_suspension_force = 1.5 * self.weight;
            def.bump_stop_hertz = 8.0;
            def.bump_stop_damping_ratio = 1.0;
            def.lateral_friction = self.lateral_friction;
            def.rolling_friction = self.rolling_friction;
            def.rolling_resistance = self.rolling_resistance;
            def.brake_force = brake_force;
            def.tire_force_height = self.tire_force_height;
            self.joints[i] = Some(TireJoint::from_def(&def, rot_a));
        }

        if use_roll_stabilizer {
            let anchor_id = match self.roll_anchor_id {
                Some(id) => id,
                None => {
                    let mut adef = BodyDef::new(
                        BodyType::Static,
                        xf.p,
                        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.05)),
                    );
                    adef.shape.is_sensor = true;
                    let id = world.create_body(&adef).expect("roll anchor");
                    self.roll_anchor_id = Some(id);
                    id
                }
            };
            let target_up = mul_sub(Vec3::Y, Vec3::Y.dot(fwd), fwd).normalize();
            let target_up = if target_up.length_squared() > 0.0 {
                target_up
            } else {
                Vec3::Y
            };
            let max_torque = 0.8 * self.weight * 0.82;
            match self.roll_joint.as_mut() {
                Some(j) => {
                    j.local_frame_a =
                        Transform::new(Vec3::ZERO, quat_between_unit_vectors(Vec3::Z, target_up));
                }
                None => {
                    self.roll_joint = Some(AxisAlignJoint::new(
                        anchor_id,
                        self.chassis_id,
                        Transform::new(Vec3::ZERO, quat_between_unit_vectors(Vec3::Z, target_up)),
                        Transform::new(
                            world.local_center(self.chassis_id),
                            quat_from_axis_angle(Vec3::X, -0.5 * PI, math),
                        ),
                        2.0,
                        1.0,
                        max_torque,
                    ));
                }
            }
        }

        if throttle.abs() > 0.0 {
            // Direct longitudinal force isolates the standalone tire constraints from drivetrain coupling.
            let grounded = self.joints.iter().filter(|j| j.is_some()).count();
            if grounded > 0 {
                let drive = fwd.scale(throttle * 0.45 * self.weight);
                let com = world.center_of_mass(self.chassis_id);
                world.apply_force(self.chassis_id, drive, com, true);
            }
        }
    }
}

/// Acceptance 1: A car parked on a 20-degree slope with the brake on moves less than 1 cm in 60 s;
/// with the brake off it rolls. Measures raw TireJoint friction both with sleep enabled and with
/// sleep disabled (Addendum item 6).
#[test]
fn acceptance1_parked_on_20_degree_slope_holds_with_brake_and_rolls_without() {
    let math = PinnedLibm;
    let angle = 20.0 * PI / 180.0;
    let (s, c) = DetMath::sin_cos(&math, angle);
    let slope = s / c; // tan(20 deg) ~= 0.36397

    for enable_sleep in [true, false] {
        let mut world = World::new(WorldDef {
            enable_sleep,
            ..WorldDef::default()
        });
        create_ground(&mut world, slope, &math);
        let slope_rot = quat_from_axis_angle(Vec3::Z, -angle, &math);
        let normal = slope_rot.rotate(Vec3::Y);
        let start_pos = mul_add(Vec3::ZERO, 0.56, normal);
        let mut car = SimpleTireCar::spawn(&mut world, start_pos, slope_rot, 0x10);

        // Settle 2 seconds with brake on so suspension reaches static equilibrium on the 20-deg slope.
        for _ in 0..120 {
            car.pre_step(&mut world, 0.0, 1.0, 0.0, false, &math);
            let mut active: Vec<TireJoint> = car.joints.iter().flatten().cloned().collect();
            step_world_with_tire_joints(&mut world, &mut active, DT);
            let mut k = 0;
            for slot in &mut car.joints {
                if slot.is_some() {
                    *slot = Some(active[k].clone());
                    k += 1;
                }
            }
        }
        let settled_pos = world.position(car.chassis_id);

        // Now hold for 60 simulated seconds (3,600 steps at 60 Hz).
        for _ in 0..3600 {
            car.pre_step(&mut world, 0.0, 1.0, 0.0, false, &math);
            let mut active: Vec<TireJoint> = car.joints.iter().flatten().cloned().collect();
            step_world_with_tire_joints(&mut world, &mut active, DT);
            let mut k = 0;
            for slot in &mut car.joints {
                if slot.is_some() {
                    *slot = Some(active[k].clone());
                    k += 1;
                }
            }
        }
        let final_pos = world.position(car.chassis_id);
        let drift_m = (final_pos - settled_pos).length();
        eprintln!(
            "acceptance1 (20 deg, brake ON, enable_sleep={enable_sleep}): 60s drift = {:.4} cm ({drift_m:.3e} m, awake={})",
            drift_m * 100.0,
            world.is_awake(car.chassis_id)
        );
        assert!(
            drift_m < 0.01,
            "car parked on 20-deg slope with brake ON moved {:.4} cm in 60s (enable_sleep={enable_sleep}), must be < 1 cm",
            drift_m * 100.0
        );
    }

    // Brake OFF: must roll downhill.
    let mut world = World::new(WorldDef::default());
    create_ground(&mut world, slope, &math);
    let slope_rot = quat_from_axis_angle(Vec3::Z, -angle, &math);
    let normal = slope_rot.rotate(Vec3::Y);
    let start_pos = mul_add(Vec3::ZERO, 0.56, normal);
    let mut car = SimpleTireCar::spawn(&mut world, start_pos, slope_rot, 0x10);
    for _ in 0..300 {
        car.pre_step(&mut world, 0.0, 0.0, 0.0, false, &math);
        let mut active: Vec<TireJoint> = car.joints.iter().flatten().cloned().collect();
        step_world_with_tire_joints(&mut world, &mut active, DT);
        let mut k = 0;
        for slot in &mut car.joints {
            if slot.is_some() {
                *slot = Some(active[k].clone());
                k += 1;
            }
        }
    }
    let rolled = world.position(car.chassis_id).x - start_pos.x;
    eprintln!("acceptance1 (20 deg, brake OFF, 5s): rolled downhill = {rolled:.2} m");
    assert!(
        rolled > 10.0,
        "unbraked car on 20-deg slope should roll downhill, moved {rolled:.2} m"
    );
}

/// Review 12-08 Addendum item 4: 40-car lot running 60 s (3,600 steps at 60 Hz) with scripted
/// throttle, brake, and steering matching A3's vehicle_lot_40. Zero cars end on their roof or side.
#[test]
fn s7a_vehicle_lot_40_cars_60s_no_flips() {
    let math = PinnedLibm;
    let mut world = World::new(WorldDef::default());
    create_ground(&mut world, 0.0, &math);

    let mut cars = Vec::with_capacity(40);
    for index in 0..40usize {
        let col = index % 8;
        let row = index / 8;
        let at = Vec3::new((col as f32 - 3.5) * 8.0, 0.65, (row as f32 - 2.0) * 14.0);
        // Distinct category bit or shared vehicle category skipped by own casts; cars still collide with each other.
        cars.push(SimpleTireCar::spawn(
            &mut world,
            at,
            Quaternion::IDENTITY,
            1u64 << 1,
        ));
    }

    let mut worst_roll_rad = 0.0f32;
    let mut worst_min_up_y = 1.0f32;
    let mut tire_buf: Vec<TireJoint> = Vec::with_capacity(160);
    let mut roll_buf: Vec<AxisAlignJoint> = Vec::with_capacity(40);

    for step in 0..3600usize {
        let t = step as f32 * DT;
        // Scripted throttle, periodic braking, and sinusoidal steering (A3 lot_input pattern + braking).
        for (index, car) in cars.iter_mut().enumerate() {
            let phase = (step + index * 23) % 600;
            let (throttle, brake) = if phase < 420 {
                (0.55, 0.0)
            } else if phase < 510 {
                (0.0, 0.75)
            } else {
                (0.35, 0.0)
            };
            let steer = 0.5 * 0.45 * DetMath::sin(&math, 0.5 * t + index as f32);
            car.pre_step(&mut world, throttle, brake, steer, true, &math);
        }

        tire_buf.clear();
        roll_buf.clear();
        for car in &cars {
            for j in car.joints.iter().flatten() {
                tire_buf.push(j.clone());
            }
            if let Some(rj) = car.roll_joint.as_ref() {
                roll_buf.push(rj.clone());
            }
        }
        step_world_with_tire_and_roll_joints(&mut world, &mut tire_buf, &mut roll_buf, DT);

        let mut ti = 0usize;
        let mut ri = 0usize;
        for car in &mut cars {
            for slot in &mut car.joints {
                if slot.is_some() {
                    *slot = Some(tire_buf[ti].clone());
                    ti += 1;
                }
            }
            if car.roll_joint.is_some() {
                car.roll_joint = Some(roll_buf[ri].clone());
                ri += 1;
            }
            let q = world.rotation(car.chassis_id);
            let up = q.rotate(Vec3::Y);
            let fwd = q.rotate(Vec3::X);
            let right = q.rotate(Vec3::Z);
            worst_min_up_y = det_min(worst_min_up_y, up.y);
            // Roll angle about the chassis forward axis: angle between world up projected onto
            // chassis YZ plane and chassis +Y.
            let world_up_yz = mul_sub(Vec3::Y, Vec3::Y.dot(fwd), fwd);
            let roll = DetMath::atan2(
                &math,
                world_up_yz.dot(right).abs(),
                det_max(world_up_yz.dot(up), 1.0e-6),
            );
            worst_roll_rad = det_max(worst_roll_rad, roll);
        }
    }

    let mut flipped = 0usize;
    let mut moving = 0usize;
    for car in &cars {
        let pos = world.position(car.chassis_id);
        assert!(pos.is_finite(), "non-finite car position");
        let up = world.rotation(car.chassis_id).rotate(Vec3::Y);
        if up.y < 0.5 {
            flipped += 1;
        }
        if world.linear_velocity(car.chassis_id).length() > 0.5 {
            moving += 1;
        }
    }
    let worst_roll_deg = worst_roll_rad * 180.0 / PI;
    eprintln!(
        "s7a_vehicle_lot_40_cars_60s_no_flips: flipped={flipped}/40 worst_roll={worst_roll_deg:.2}deg min_up_y={worst_min_up_y:.4} moving={moving}/40"
    );
    assert_eq!(flipped, 0, "no car may end on its roof or side");
    assert!(
        worst_min_up_y > 0.5,
        "worst up.y={worst_min_up_y:.4} flipped during run"
    );
    assert!(
        moving >= 30,
        "expected most cars to be actively driving, moving={moving}"
    );
}
