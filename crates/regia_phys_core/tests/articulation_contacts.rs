// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for articulations whose links are bodies of a [`World`]: contacts with
//! dynamic and static bodies and with other trees, loop closure through an ordinary joint,
//! sleeping and waking as a unit, snapshot and restore, thread-count independence and the refusal
//! of a damaged snapshot section. A world without articulations keeps its bytes and hashes.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::articulation::{
    ArticulationId, ArticulationLinkDef, JointKind, LinkJoint, WorldArticulationDef, WorldArticulationError,
};
use regia_phys_core::joint::{JointDef, RevoluteJointDef, SphericalJointDef, WeldJointDef};
use regia_phys_core::linalg::Transform;
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::snap;
use regia_phys_core::state::{self, DetReadLimits, DetStateError};
use regia_phys_core::world_snapshot::{TAG_ARTICULATIONS, WORLD_SNAPSHOT_VERSION, parse_sections};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, DetMath, ExecConfig, Mode, PinnedLibm, Quaternion, Shape, ShapeDef, SimdWidth,
    StateHash, TaskExecutor, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

// -------------------------------------------------------------------------------------------------
// Helpers
// -------------------------------------------------------------------------------------------------

fn new_world(mode: Mode, enable_sleep: bool) -> World {
    World::new(WorldDef {
        mode,
        enable_sleep,
        substeps: 4,
        ..WorldDef::default()
    })
}

fn add_floor(world: &mut World) -> BodyId {
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap()
}

fn at(p: Vec3) -> Transform {
    Transform::new(p, Quaternion::IDENTITY)
}

/// A dynamic body definition for a link or a free body.
fn dynamic(shape: Shape, density: f32, friction: f32) -> BodyDef {
    let mut shape = ShapeDef::new(shape);
    shape.density = density;
    shape.material.friction = friction;
    BodyDef::new(BodyType::Dynamic, Vec3::ZERO, shape)
}

fn link(key: u32, parent: Option<u32>, joint: LinkJoint, body: BodyDef) -> ArticulationLinkDef {
    ArticulationLinkDef {
        key,
        parent,
        joint,
        body,
        collide_with_parent: false,
    }
}

/// `point` in the frame of `frame`.
fn to_local(frame: Transform, point: Vec3) -> Vec3 {
    frame.q.inv_rotate(point - frame.p)
}

/// The body of every link sits where the tree puts the link.
fn assert_links_match_bodies(world: &World, id: ArticulationId, keys: &[u32]) {
    let tree = world.articulation(id).expect("live articulation");
    for &key in keys {
        let body = world.articulation_link_body(id, key).expect("link body");
        let index = tree.link_index(key).expect("link index");
        let pose = tree.link_pose(index);
        let gap = (world.position(body) - pose.p).length();
        assert!(gap < 1.0e-4, "link {key}: body is {gap} m from its link");
    }
}

/// Two planks joined end to end by a hinge about z, lying flat with the root plank's center at
/// `center`. Keys 0 (free root) and 1.
fn hinged_board(world: &mut World, center: Vec3, half: Vec3, density: f32) -> ArticulationId {
    let plank = || dynamic(Shape::cuboid(half.x, half.y, half.z), density, 0.6);
    let mut hinge = LinkJoint::new(
        JointKind::Revolute,
        at(Vec3::new(half.x, 0.0, 0.0)),
        at(Vec3::new(-half.x, 0.0, 0.0)),
    );
    hinge.axes[0].damping = 0.5;
    let def = WorldArticulationDef {
        links: vec![
            link(
                0,
                None,
                LinkJoint::new(JointKind::Free, at(center), Transform::IDENTITY),
                plank(),
            ),
            link(1, Some(0), hinge, plank()),
        ],
        positions: Vec::new(),
    };
    world.create_articulation(&def).expect("hinged board")
}

/// A chain of capsules: a free root and `links - 1` ball-jointed links hanging along -y from
/// `top`, bent by `bend` radians about z at every joint. Keys `0..links`.
fn hanging_chain(world: &mut World, top: Vec3, links: u32, bend: f32) -> ArticulationId {
    const HALF: f32 = 0.2;
    const RADIUS: f32 = 0.08;
    let capsule = || {
        dynamic(
            Shape::capsule(Vec3::new(0.0, -HALF, 0.0), Vec3::new(0.0, HALF, 0.0), RADIUS),
            800.0,
            0.6,
        )
    };
    let mut defs = vec![link(
        0,
        None,
        LinkJoint::new(JointKind::Free, at(top), Transform::IDENTITY),
        capsule(),
    )];
    for key in 1..links {
        let mut joint = LinkJoint::new(
            JointKind::Spherical,
            at(Vec3::new(0.0, -HALF - RADIUS, 0.0)),
            at(Vec3::new(0.0, HALF + RADIUS, 0.0)),
        );
        for axis in &mut joint.axes[..3] {
            axis.damping = 0.2;
            axis.friction = 0.5;
        }
        defs.push(link(key, Some(key - 1), joint, capsule()));
    }
    // Rest coordinates, then the bend on every ball joint.
    let (s, c) = PinnedLibm.sin_cos(0.5 * bend);
    let mut positions = vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0];
    for _ in 1..links {
        positions.extend_from_slice(&[0.0, 0.0, s, c]);
    }
    world
        .create_articulation(&WorldArticulationDef {
            links: defs,
            positions,
        })
        .expect("hanging chain")
}

/// A floor, bent chains that fall on it, hinged boards and ordinary boxes that land on the trees.
fn mixed_scene(mode: Mode, chains: u32) -> (World, Vec<ArticulationId>) {
    let mut world = new_world(mode, true);
    add_floor(&mut world);
    let mut ids = Vec::new();
    for i in 0..chains {
        let x = 1.5 * (i % 4) as f32;
        let z = 1.5 * (i / 4) as f32;
        ids.push(hanging_chain(
            &mut world,
            Vec3::new(x, 2.4, z),
            4,
            0.3 + 0.05 * i as f32,
        ));
        ids.push(hinged_board(
            &mut world,
            Vec3::new(x - 0.3, 0.11, z + 0.6),
            Vec3::new(0.3, 0.1, 0.2),
            400.0,
        ));
        let mut crate_def = dynamic(Shape::cuboid(0.15, 0.15, 0.15), 300.0, 0.5);
        crate_def.position = Vec3::new(x + 0.1, 0.8 + 0.1 * i as f32, z + 0.55);
        world.create_body(&crate_def).unwrap();
        let mut ball = dynamic(Shape::sphere(Vec3::ZERO, 0.12), 500.0, 0.5);
        ball.position = Vec3::new(x + 0.05, 3.2, z + 0.02);
        world.create_body(&ball).unwrap();
    }
    (world, ids)
}

// -------------------------------------------------------------------------------------------------
// A world without articulations keeps every pin
// -------------------------------------------------------------------------------------------------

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

/// The scene of the cross-platform snapshot fixture in `tests/world_snapshot.rs`, built the same
/// way.
fn pinned_scene() -> World {
    let mut world = new_world(Mode::Strict, true);
    add_floor(&mut world);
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
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.05, 1.5, 0.0),
            box_shape,
        ))
        .unwrap();
    let mut sph = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4));
    sph.material.rolling_resistance = 0.15;
    let mut sph_def = BodyDef::new(BodyType::Dynamic, Vec3::new(-1.4, 0.4, 0.0), sph);
    sph_def.linear_velocity = Vec3::new(2.0, 0.0, 0.0);
    world.create_body(&sph_def).unwrap();
    let cap = ShapeDef::new(Shape::capsule(
        Vec3::new(0.0, -0.3, 0.0),
        Vec3::new(0.0, 0.3, 0.0),
        0.25,
    ));
    let mut cap_def = BodyDef::new(BodyType::Dynamic, Vec3::new(1.2, 0.7, 0.2), cap);
    cap_def.rotation = Quaternion::new(Vec3::new(0.0, 0.0, 0.25), 0.968_245_8).normalize();
    world.create_body(&cap_def).unwrap();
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

/// The checked-in snapshot of [`pinned_scene`] at step 30 and the hashes that follow it. They are
/// the values `tests/world_snapshot.rs` pins; this file never writes them.
const PINNED_SNAPSHOT: &[u8] = include_bytes!("data/world_snapshot_v5.bin");
const PINNED_SNAPSHOT_FNV1A: u64 = 0xf4b4_ab33_3e84_c9af;
const PINNED_HASH_30: u64 = 0x8538_034a_4c4d_1f14;
const PINNED_HASH_31: u64 = 0x5018_2511_8e39_1fb7;
const PINNED_HASH_60: u64 = 0xec02_c51a_e8fe_be51;
const PINNED_HASH_90: u64 = 0xdb3c_7ef5_dcca_3687;

#[test]
fn worlds_without_articulations_keep_every_pin() {
    let mut world = pinned_scene();
    assert_eq!(world.articulation_count(), 0);
    assert_eq!(world.articulation_link_count(), 0);
    assert_eq!(world.articulation_dof_count(), 0);
    for _ in 0..30 {
        world.step(DT);
    }
    let framed = world.save_snapshot().expect("save");
    assert_eq!(framed, PINNED_SNAPSHOT, "snapshot bytes moved");
    assert_eq!(snap::fnv1a(&framed), PINNED_SNAPSHOT_FNV1A);

    // The version did not move and no articulation section is written.
    assert_eq!(WORLD_SNAPSHOT_VERSION, 5);
    let raw = state::to_bytes(&world).expect("raw");
    let (version, sections) = parse_sections(&raw).expect("sections");
    assert_eq!(version, WORLD_SNAPSHOT_VERSION);
    assert!(sections.iter().all(|s| s.tag != TAG_ARTICULATIONS));

    assert_eq!(world.state_hash(), PINNED_HASH_30, "h30 moved");
    world.step(DT);
    assert_eq!(world.state_hash(), PINNED_HASH_31, "h31 moved");
    for _ in 32..=60 {
        world.step(DT);
    }
    assert_eq!(world.state_hash(), PINNED_HASH_60, "h60 moved");
    for _ in 61..=90 {
        world.step(DT);
    }
    assert_eq!(world.state_hash(), PINNED_HASH_90, "h90 moved");

    // A refused articulation leaves the world as it was: still no section, the same bytes.
    let before = state::to_bytes(&world).expect("raw");
    let refused = world.create_articulation(&WorldArticulationDef::default());
    assert!(matches!(refused, Err(WorldArticulationError::Tree(_))));
    assert_eq!(state::to_bytes(&world).expect("raw"), before);
}

// -------------------------------------------------------------------------------------------------
// Contacts between a link and a dynamic body
// -------------------------------------------------------------------------------------------------

/// Lift speed of the arm's column at `step`: a ramp up, a cruise and a ramp down.
fn lift_speed(step: u32) -> f32 {
    const RAMP: u32 = 15;
    const CRUISE_END: u32 = 60;
    const PEAK: f32 = 0.2;
    if step < RAMP {
        PEAK * (step as f32 + 1.0) / RAMP as f32
    } else if step < CRUISE_END {
        PEAK
    } else if step < CRUISE_END + RAMP {
        PEAK * (CRUISE_END + RAMP - 1 - step) as f32 / RAMP as f32
    } else {
        0.0
    }
}

#[test]
fn articulated_arm_lifts_box() {
    const HOLD_FORCE: f32 = 1.0e5;
    let mut world = new_world(Mode::Strict, false);

    // Prismatic joints slide on the x axis of their frame: turn it to point up.
    let up = Quaternion::from_axis_half_cos_sin(
        Vec3::Z,
        core::f32::consts::FRAC_1_SQRT_2,
        core::f32::consts::FRAC_1_SQRT_2,
    );
    let heavy = |hx: f32, hy: f32, hz: f32| dynamic(Shape::cuboid(hx, hy, hz), 2000.0, 0.8);
    let motor = |mut joint: LinkJoint| {
        joint.axes[0].enable_motor = true;
        joint.axes[0].motor_speed = 0.0;
        joint.axes[0].max_motor_force = HOLD_FORCE;
        joint
    };
    let def = WorldArticulationDef {
        links: vec![
            // The base is fixed to the world.
            link(
                0,
                None,
                LinkJoint::new(
                    JointKind::Fixed,
                    at(Vec3::new(0.0, 0.5, 0.0)),
                    Transform::IDENTITY,
                ),
                heavy(0.2, 0.5, 0.2),
            ),
            // The column slides up out of the base.
            link(
                1,
                Some(0),
                motor(LinkJoint::new(
                    JointKind::Prismatic,
                    Transform::new(Vec3::new(0.0, 0.5, 0.0), up),
                    Transform::new(Vec3::new(0.0, -0.3, 0.0), up),
                )),
                heavy(0.1, 0.3, 0.1),
            ),
            // Shoulder, elbow and wrist hinge about z, so gravity loads every one of them.
            link(
                2,
                Some(1),
                motor(LinkJoint::new(
                    JointKind::Revolute,
                    at(Vec3::new(0.0, 0.3, 0.0)),
                    at(Vec3::new(-0.3, 0.0, 0.0)),
                )),
                heavy(0.3, 0.05, 0.05),
            ),
            link(
                3,
                Some(2),
                motor(LinkJoint::new(
                    JointKind::Revolute,
                    at(Vec3::new(0.3, 0.0, 0.0)),
                    at(Vec3::new(-0.3, 0.0, 0.0)),
                )),
                heavy(0.3, 0.05, 0.05),
            ),
            // The palm: a flat plate.
            link(
                4,
                Some(3),
                motor(LinkJoint::new(
                    JointKind::Revolute,
                    at(Vec3::new(0.3, 0.0, 0.0)),
                    at(Vec3::new(-0.2, 0.0, 0.0)),
                )),
                heavy(0.2, 0.02, 0.2),
            ),
        ],
        positions: Vec::new(),
    };
    let arm = world.create_articulation(&def).expect("arm");
    assert_eq!(world.articulation_count(), 1);
    assert_eq!(world.articulation_link_count(), 5);
    assert_eq!(world.articulation_dof_count(), 4);
    // Five link bodies; four graph joints tie the links together.
    assert_eq!(world.body_count(), 5);
    assert_eq!(world.joint_count(), 4);

    let palm = world.articulation_link_body(arm, 4).expect("palm body");
    let palm_start = world.position(palm);
    // The palm's top face is 0.02 above its center; the box (0.4 kg, the palm is 12.8 kg) rests on it.
    let mut box_def = dynamic(Shape::cuboid(0.1, 0.1, 0.1), 50.0, 0.8);
    box_def.position = palm_start + Vec3::new(0.0, 0.02 + 0.1, 0.0);
    let cargo = world.create_body(&box_def).unwrap();

    // Settle, then lift.
    for _ in 0..30 {
        world.step(DT);
    }
    let palm_before = world.position(palm);
    let box_before = world.position(cargo);
    for step in 0..75 {
        world.articulation_mut(arm).expect("arm").axis_mut(0).motor_speed = lift_speed(step);
        world.step(DT);
    }
    world.articulation_mut(arm).expect("arm").axis_mut(0).motor_speed = 0.0;
    let palm_rise = world.position(palm).y - palm_before.y;
    let box_rise = world.position(cargo).y - box_before.y;
    assert!(palm_rise > 0.19 && palm_rise < 0.21, "palm rose {palm_rise} m");
    assert!(
        (box_rise - palm_rise).abs() < 0.005,
        "box rose {box_rise} m, palm {palm_rise} m"
    );

    // Hold for 10 s. Slip is how far the box moves over the palm's face.
    let hold_palm = world.position(palm);
    let hold_local = to_local(world.transform(palm), world.position(cargo));
    let mut worst_slip = 0.0_f32;
    let mut worst_lift = 0.0_f32;
    for _ in 0..600 {
        world.step(DT);
        let local = to_local(world.transform(palm), world.position(cargo));
        let moved = local - hold_local;
        let slip = Vec3::new(moved.x, 0.0, moved.z).length();
        if slip > worst_slip {
            worst_slip = slip;
        }
        if moved.y.abs() > worst_lift {
            worst_lift = moved.y.abs();
        }
    }
    println!("articulated_arm_lifts_box: slip {worst_slip} m, normal travel {worst_lift} m");
    assert!(worst_slip < 0.001, "the box slipped {worst_slip} m in 10 s");
    assert!(worst_lift < 0.005, "the box left the palm by {worst_lift} m");
    let sag = (world.position(palm) - hold_palm).length();
    assert!(sag < 0.02, "the palm moved {sag} m while holding");
    assert!(world.touching_contact_count() >= 1);
    assert_links_match_bodies(&world, arm, &[0, 1, 2, 3, 4]);
    world.validate().expect("valid world");
}

// -------------------------------------------------------------------------------------------------
// Stacking, sleeping and waking
// -------------------------------------------------------------------------------------------------

#[test]
fn link_stack_settles_and_sleeps() {
    let mut world = new_world(Mode::Strict, true);
    add_floor(&mut world);
    let half = Vec3::new(0.5, 0.1, 0.25);
    // Three hinged boards on top of each other: links rest on the floor and on links of other
    // trees.
    let boards: Vec<ArticulationId> = (0..3)
        .map(|level| {
            let y = 0.1 + 0.2 * level as f32 + 0.01 * (level + 1) as f32;
            hinged_board(&mut world, Vec3::new(-0.5, y, 0.0), half, 400.0)
        })
        .collect();
    assert_eq!(world.articulation_count(), 3);
    assert_eq!(world.body_count(), 7);

    let mut slept_at = None;
    for step in 0..900 {
        world.step(DT);
        if world.awake_body_count() == 0 {
            slept_at = Some(step);
            break;
        }
    }
    let slept_at = slept_at.expect("the stack never fell asleep in 15 s");
    println!("link_stack_settles_and_sleeps: asleep after {slept_at} steps");

    for (level, &board) in boards.iter().enumerate() {
        let want = 0.1 + 0.2 * level as f32;
        for key in [0, 1] {
            let body = world.articulation_link_body(board, key).expect("link body");
            assert!(!world.is_awake(body));
            let p = world.position(body);
            assert!(
                (p.y - want).abs() < 0.01,
                "board {level} link {key} rests at y = {}",
                p.y
            );
            let want_x = if key == 0 { -0.5 } else { 0.5 };
            assert!(
                (p.x - want_x).abs() < 0.02,
                "board {level} link {key} drifted to x = {}",
                p.x
            );
            assert!(
                p.z.abs() < 0.02,
                "board {level} link {key} drifted to z = {}",
                p.z
            );
        }
        assert_links_match_bodies(&world, board, &[0, 1]);
    }
    // A sleeping stack stays where it is.
    let root = world.articulation_link_body(boards[2], 0).expect("link body");
    let before = world.position(root);
    for _ in 0..60 {
        world.step(DT);
    }
    assert_eq!(world.awake_body_count(), 0);
    assert_eq!(world.position(root), before);
    world.validate().expect("valid world");
}

#[test]
fn sleeping_tree_wakes_on_touch() {
    let mut world = new_world(Mode::Strict, true);
    add_floor(&mut world);
    let board = hinged_board(
        &mut world,
        Vec3::new(-0.5, 0.3, 0.0),
        Vec3::new(0.5, 0.3, 0.3),
        200.0,
    );
    let near = world.articulation_link_body(board, 0).expect("near link");
    let far = world.articulation_link_body(board, 1).expect("far link");
    let mut ball_def = dynamic(Shape::sphere(Vec3::ZERO, 0.3), 2000.0, 0.5);
    ball_def.position = Vec3::new(-3.0, 0.3, 0.0);
    let ball = world.create_body(&ball_def).unwrap();

    for _ in 0..600 {
        world.step(DT);
        if world.awake_body_count() == 0 {
            break;
        }
    }
    assert_eq!(world.awake_body_count(), 0, "nothing fell asleep in 10 s");
    let far_rest = world.position(far);

    // The ball starts to move; the board sleeps on until the ball touches it.
    world.set_linear_velocity(ball, Vec3::new(4.0, 0.0, 0.0));
    world.step(DT);
    assert!(world.is_awake(ball));
    assert!(!world.is_awake(near) && !world.is_awake(far));

    let mut woke_at = None;
    for step in 0..240 {
        world.step(DT);
        // The links of a tree are awake together or asleep together.
        assert_eq!(world.is_awake(near), world.is_awake(far), "step {step}");
        if world.is_awake(near) {
            woke_at = Some(step);
            break;
        }
    }
    let woke_at = woke_at.expect("the touch never woke the tree");
    assert!(
        woke_at > 5,
        "the tree woke before the ball could reach it (step {woke_at})"
    );

    for step in 0..30 {
        world.step(DT);
        assert_eq!(
            world.is_awake(near),
            world.is_awake(far),
            "step {step} after the touch"
        );
    }
    // The push on the near link moved the far link too.
    let pushed = world.position(far).x - far_rest.x;
    assert!(pushed > 0.001, "the far link moved {pushed} m");
    assert_links_match_bodies(&world, board, &[0, 1]);
    world.validate().expect("valid world");
}

// -------------------------------------------------------------------------------------------------
// Loop closure through an ordinary joint
// -------------------------------------------------------------------------------------------------

#[test]
fn loop_closed_four_bar_keeps_length() {
    // Ground pivots A and D, crank AB, coupler BC, rocker CD. The crank is the shortest bar and
    // the lengths satisfy Grashof's condition, so it turns all the way around.
    const GROUND: f32 = 0.4;
    const CRANK: f32 = 0.15;
    const COUPLER: f32 = 0.35;
    const ROCKER: f32 = 0.3;
    const TURNS: f32 = 100.0;
    // Each bar moves in its own plane so that bars pass by each other.
    const PLANE: f32 = 0.1;
    let math = PinnedLibm;
    let a = Vec3::new(0.0, 1.0, 0.0);
    let d = Vec3::new(GROUND, 1.0, 2.0 * PLANE);

    // Start with the crank pointing up; C is where the circles around B and D meet.
    let b = Vec3::new(0.0, 1.0 + CRANK, 0.0);
    let (bd_x, bd_y) = (d.x - b.x, d.y - b.y);
    let dist = math.sqrt(bd_x * bd_x + bd_y * bd_y);
    let along = (COUPLER * COUPLER - ROCKER * ROCKER + dist * dist) / (2.0 * dist);
    let off = math.sqrt(COUPLER * COUPLER - along * along);
    let (ux, uy) = (bd_x / dist, bd_y / dist);
    let c = Vec3::new(b.x + along * ux - off * uy, b.y + along * uy + off * ux, 0.0);
    let crank_angle = core::f32::consts::FRAC_PI_2;
    let coupler_angle = math.atan2(c.y - b.y, c.x - b.x);
    let rocker_angle = math.atan2(d.y - c.y, d.x - c.x);

    let mut world = new_world(Mode::Strict, false);
    let bar = |length: f32| {
        dynamic(
            Shape::capsule(Vec3::ZERO, Vec3::new(length, 0.0, 0.0), 0.02),
            1000.0,
            0.5,
        )
    };
    let mut crank_joint = LinkJoint::new(JointKind::Revolute, at(a), Transform::IDENTITY);
    crank_joint.axes[0].enable_motor = true;
    crank_joint.axes[0].motor_speed = core::f32::consts::TAU;
    crank_joint.axes[0].max_motor_force = 1.0e4;
    let def = WorldArticulationDef {
        links: vec![
            link(0, None, crank_joint, bar(CRANK)),
            link(
                1,
                Some(0),
                LinkJoint::new(
                    JointKind::Revolute,
                    at(Vec3::new(CRANK, 0.0, PLANE)),
                    Transform::IDENTITY,
                ),
                bar(COUPLER),
            ),
            link(
                2,
                Some(1),
                LinkJoint::new(
                    JointKind::Revolute,
                    at(Vec3::new(COUPLER, 0.0, PLANE)),
                    Transform::IDENTITY,
                ),
                bar(ROCKER),
            ),
        ],
        positions: vec![
            crank_angle,
            coupler_angle - crank_angle,
            rocker_angle - coupler_angle,
        ],
    };
    let bars = world.create_articulation(&def).expect("four-bar tree");
    let rocker = world.articulation_link_body(bars, 2).expect("rocker body");
    let tip = Vec3::new(ROCKER, 0.0, 0.0);
    let open = (world.world_point(rocker, tip) - d).length();
    assert!(open < 1.0e-4, "the bars start {open} m from closed");

    // An ordinary hinge between the rocker's end and a static body at D closes the loop.
    // Jointed bodies do not collide, and the other bars move in planes the anchor does not reach.
    let anchor_def = BodyDef::new(
        BodyType::Static,
        d,
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.01)),
    );
    let anchor = world.create_body(&anchor_def).unwrap();
    let closure = RevoluteJointDef {
        base: JointDef {
            local_frame_a: Transform::IDENTITY,
            local_frame_b: at(tip),
            ..JointDef::default()
        },
        ..RevoluteJointDef::default()
    };
    world
        .create_revolute_joint(anchor, rocker, &closure)
        .expect("closing hinge");
    assert_eq!(world.joint_count(), 3);

    let mut worst = 0.0_f32;
    let mut steps = 0u32;
    let goal = TURNS * core::f32::consts::TAU + crank_angle;
    while world.articulation(bars).expect("bars").positions()[0] < goal {
        world.step(DT);
        steps += 1;
        let error = (world.world_point(rocker, tip) - d).length();
        if error > worst {
            worst = error;
        }
        assert!(steps < 20_000, "the crank made too few turns: the loop is stuck");
    }
    println!("loop_closed_four_bar_keeps_length: worst closure error {worst} m over {steps} steps");
    assert!(worst < 0.001, "the loop opened by {worst} m");
    // The rocker only rocks: it never passes the line through the ground pivots.
    assert!(
        steps >= 5_900,
        "the crank ran away: {steps} steps for {TURNS} turns"
    );
    assert_links_match_bodies(&world, bars, &[0, 1, 2]);
    world.validate().expect("valid world");
}

// -------------------------------------------------------------------------------------------------
// Snapshot, restore and digest
// -------------------------------------------------------------------------------------------------

/// One FNV-1a word over a run's per-step hashes, printed so two targets can be compared.
fn run_digest(hashes: &[u64]) -> u64 {
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    for byte in hashes.iter().flat_map(|hash| hash.to_le_bytes()) {
        digest = (digest ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    digest
}

#[test]
fn articulation_snapshot_restores_bit_equal() {
    let (mut world, ids) = mixed_scene(Mode::Strict, 3);
    let mut hashes = Vec::new();
    let mut saved_raw = Vec::new();
    let mut saved_framed = Vec::new();
    for step in 1..=400 {
        world.step(DT);
        hashes.push(world.state_hash());
        if step == 200 {
            saved_raw = state::to_bytes(&world).expect("raw");
            saved_framed = world.save_snapshot().expect("framed");
        }
    }
    assert!(world.touching_contact_count() > 0);
    world.validate().expect("valid world");

    // The section is the last one in the snapshot.
    let (version, sections) = parse_sections(&saved_raw).expect("sections");
    assert_eq!(version, WORLD_SNAPSHOT_VERSION);
    assert_eq!(sections.last().map(|s| s.tag), Some(TAG_ARTICULATIONS));

    let mut restored: World = state::from_bytes(&saved_raw, DetReadLimits::DEFAULT).expect("restore raw");
    restored.validate().expect("valid restored world");
    assert_eq!(restored.state_hash(), hashes[199]);
    assert_eq!(state::to_bytes(&restored).expect("raw again"), saved_raw);
    assert_eq!(restored.articulation_count(), 6);
    assert_eq!(
        restored.articulation_link_count(),
        world.articulation_link_count()
    );
    assert_eq!(restored.articulation_dof_count(), world.articulation_dof_count());
    for (i, &expected) in hashes.iter().enumerate().skip(200) {
        restored.step(DT);
        assert_eq!(
            restored.state_hash(),
            expected,
            "restored run diverged at step {}",
            i + 1
        );
    }
    println!(
        "articulation_snapshot_restores_bit_equal: digest {:#018x}",
        run_digest(&hashes)
    );
    assert_eq!(
        state::to_bytes(&restored).expect("raw"),
        state::to_bytes(&world).expect("raw"),
        "bytes differ after the restored run caught up"
    );
    // Handles survive the restore.
    for &id in &ids {
        assert_eq!(
            restored.articulation(id).map(|tree| tree.positions().to_vec()),
            world.articulation(id).map(|tree| tree.positions().to_vec())
        );
    }

    let (tick, mut framed): (u64, World) = state::restore(&saved_framed).expect("restore framed");
    assert_eq!(tick, 200);
    assert_eq!(framed.state_hash(), hashes[199]);
    framed.step(DT);
    assert_eq!(framed.state_hash(), hashes[200]);

    // The digest reads the articulation state: a joint force that no body records moves it.
    let mut pushed: World = state::from_bytes(&saved_raw, DetReadLimits::DEFAULT).expect("restore raw");
    pushed.articulation_mut(ids[0]).expect("chain").joint_forces_mut()[6] = 0.25;
    assert_ne!(pushed.state_hash(), hashes[199]);

    // A destroyed articulation leaves its slot in the section, so its handle stays refused.
    let mut emptied: World = state::from_bytes(&saved_raw, DetReadLimits::DEFAULT).expect("restore raw");
    for &id in &ids {
        emptied.destroy_articulation(id).expect("destroy");
    }
    assert_eq!(emptied.articulation_count(), 0);
    emptied.validate().expect("valid emptied world");
    let bytes = state::to_bytes(&emptied).expect("raw");
    let mut reloaded: World = state::from_bytes(&bytes, DetReadLimits::DEFAULT).expect("restore emptied");
    assert_eq!(reloaded.state_hash(), emptied.state_hash());
    assert_eq!(
        reloaded.destroy_articulation(ids[0]),
        Err(WorldArticulationError::StaleId)
    );
    emptied.step(DT);
    reloaded.step(DT);
    assert_eq!(reloaded.state_hash(), emptied.state_hash());
}

// -------------------------------------------------------------------------------------------------
// Thread-count independence
// -------------------------------------------------------------------------------------------------

/// Scoped OS-thread executor, so a worker count is tested without the optional thread pool.
struct ScopedExecutor {
    max_workers: usize,
}

impl TaskExecutor for ScopedExecutor {
    fn max_concurrency(&self) -> usize {
        self.max_workers
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        let actual = worker_count.clamp(1, self.max_workers);
        if actual <= 1 {
            f(0);
            return;
        }
        std::thread::scope(|scope| {
            for worker in 1..actual {
                scope.spawn(move || f(worker));
            }
            f(0);
        });
    }
}

fn fast_hashes(worker_count: usize, steps: usize) -> Vec<u64> {
    let (mut world, _) = mixed_scene(Mode::Fast, 12);
    world.set_exec_config(ExecConfig {
        wide_solver: true,
        worker_count,
        simd_width: SimdWidth::Auto,
        force_scalar_sat: false,
        ..ExecConfig::default()
    });
    let executor = ScopedExecutor {
        max_workers: worker_count,
    };
    let mut hashes = Vec::with_capacity(steps);
    for _ in 0..steps {
        world.step_with(DT, &executor);
        hashes.push(world.state_hash());
    }
    assert!(world.touching_contact_count() > 0);
    world.validate().expect("valid world");
    hashes
}

#[test]
fn articulation_parallel_matches_serial() {
    const STEPS: usize = 240;
    let serial = fast_hashes(1, STEPS);
    for workers in [4, 8] {
        let parallel = fast_hashes(workers, STEPS);
        for (step, (got, want)) in parallel.iter().zip(&serial).enumerate() {
            assert_eq!(
                got,
                want,
                "{workers} workers diverged from one worker at step {}",
                step + 1
            );
        }
    }
    // The scene is not a still life: the hash keeps changing while things fall and settle.
    assert_ne!(serial[0], serial[STEPS - 1]);
    println!(
        "articulation_parallel_matches_serial: digest {:#018x}",
        run_digest(&serial)
    );
}

// -------------------------------------------------------------------------------------------------
// A damaged section is refused
// -------------------------------------------------------------------------------------------------

#[test]
fn truncated_articulation_section_is_refused() {
    let (mut world, _) = mixed_scene(Mode::Strict, 1);
    for _ in 0..40 {
        world.step(DT);
    }
    let raw = state::to_bytes(&world).expect("raw");
    let (_, sections) = parse_sections(&raw).expect("sections");
    let section = *sections.last().expect("sections");
    assert_eq!(section.tag, TAG_ARTICULATIONS);
    assert_eq!(section.payload_offset + section.payload_len, raw.len());
    let load = |bytes: &[u8]| state::from_bytes::<World>(bytes, DetReadLimits::DEFAULT);

    // The input ends inside the section.
    for cut in section.header_offset..raw.len() {
        let error = load(&raw[..cut]).expect_err("a cut snapshot loaded");
        assert_eq!(error.code(), "truncated", "cut at byte {cut}: {error}");
    }

    // The section is whole in the file but its payload stops early.
    for keep in 0..section.payload_len {
        let mut bytes = raw[..section.payload_offset + keep].to_vec();
        let len_at = section.header_offset + 4;
        bytes[len_at..len_at + 4].copy_from_slice(&(keep as u32).to_le_bytes());
        let error = load(&bytes).expect_err("a short section loaded");
        assert_eq!(error.code(), "truncated", "payload of {keep} bytes: {error}");
    }

    // A section that holds no articulation slot is not written, and is refused when read.
    let mut bytes = raw[..section.payload_offset].to_vec();
    bytes.extend_from_slice(&[0; 8]);
    let len_at = section.header_offset + 4;
    bytes[len_at..len_at + 4].copy_from_slice(&8u32.to_le_bytes());
    match load(&bytes) {
        Err(DetStateError::BadValue { detail }) => {
            assert!(detail.starts_with("articulation section:"), "{detail}");
        }
        other => panic!("an empty section gave {:?}", other.map(|_| "a world")),
    }

    // No single damaged byte of the section makes the loader panic: it refuses the input or
    // returns a world that can be written again.
    for at in section.payload_offset..raw.len() {
        let mut bytes = raw.clone();
        bytes[at] ^= 0xff;
        if let Ok(loaded) = load(&bytes) {
            state::to_bytes(&loaded).expect("a loaded world encodes");
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Removal
// -------------------------------------------------------------------------------------------------

#[test]
fn removing_a_link_dissolves_the_tree() {
    let mut world = new_world(Mode::Strict, true);
    add_floor(&mut world);
    let chain = hanging_chain(&mut world, Vec3::new(0.0, 2.4, 0.0), 4, 0.3);
    let bodies: Vec<BodyId> = (0..4)
        .map(|key| world.articulation_link_body(chain, key).expect("link body"))
        .collect();
    assert_eq!(world.body_count(), 5);
    assert_eq!(world.joint_count(), 3);
    for _ in 0..20 {
        world.step(DT);
    }

    assert_eq!(
        world.remove_articulation_link(chain, 9),
        Err(WorldArticulationError::UnknownLink(9))
    );
    assert_eq!(world.articulation_count(), 1);

    // Taking a link out of the middle leaves the other links as free bodies where they were.
    let kept: Vec<Vec3> = bodies.iter().map(|&body| world.position(body)).collect();
    world.remove_articulation_link(chain, 1).expect("remove");
    assert_eq!(world.articulation_count(), 0);
    assert_eq!(world.articulation_link_count(), 0);
    assert_eq!(world.live_body_count(), 4);
    assert_eq!(world.joint_count(), 0);
    assert!(world.articulation(chain).is_none());
    assert_eq!(world.body_articulation(bodies[0]), None);
    assert_eq!(
        world.remove_articulation_link(chain, 0),
        Err(WorldArticulationError::StaleId)
    );
    for (i, &body) in bodies.iter().enumerate() {
        if i != 1 {
            assert_eq!(world.position(body), kept[i]);
        }
    }
    world.validate().expect("valid world");

    // The loose links fall as ordinary bodies and come to rest on the floor.
    for _ in 0..600 {
        world.step(DT);
    }
    for (i, &body) in bodies.iter().enumerate() {
        if i != 1 {
            let y = world.position(body).y;
            assert!(y > 0.0 && y < 0.5, "loose link {i} ended at y = {y}");
        }
    }
    world.validate().expect("valid world");

    // Destroying a link's body does the same as removing the link.
    let board = hinged_board(
        &mut world,
        Vec3::new(3.0, 0.11, 0.0),
        Vec3::new(0.3, 0.1, 0.2),
        400.0,
    );
    let root = world.articulation_link_body(board, 0).expect("root body");
    let other = world.articulation_link_body(board, 1).expect("other body");
    assert!(world.destroy_body(root));
    assert_eq!(world.articulation_count(), 0);
    assert_eq!(world.body_articulation(other), None);
    assert_eq!(world.joint_count(), 0);
    world.step(DT);
    world.validate().expect("valid world");
}

// -------------------------------------------------------------------------------------------------
// Bench: ragdolls as trees against ragdolls on ordinary joints
// -------------------------------------------------------------------------------------------------

/// One part of the 16-part figure: a capsule along y joined to its parent.
struct Part {
    key: u32,
    parent: Option<u32>,
    /// A hinge about z when true, a ball joint otherwise.
    hinge: bool,
    /// The joint in the parent's frame and in the part's frame.
    parent_anchor: Vec3,
    anchor: Vec3,
    half: f32,
    radius: f32,
}

fn figure() -> Vec<Part> {
    let part = |key, parent, hinge, parent_anchor, anchor, half, radius| Part {
        key,
        parent,
        hinge,
        parent_anchor,
        anchor,
        half,
        radius,
    };
    let v = Vec3::new;
    vec![
        // Pelvis, two spine parts, head.
        part(0, None, false, Vec3::ZERO, Vec3::ZERO, 0.05, 0.12),
        part(
            1,
            Some(0),
            false,
            v(0.0, 0.18, 0.0),
            v(0.0, -0.18, 0.0),
            0.06,
            0.12,
        ),
        part(
            2,
            Some(1),
            false,
            v(0.0, 0.19, 0.0),
            v(0.0, -0.19, 0.0),
            0.07,
            0.12,
        ),
        part(3, Some(2), false, v(0.0, 0.2, 0.0), v(0.0, -0.13, 0.0), 0.03, 0.1),
        // Left arm: upper arm, forearm, hand.
        part(4, Some(2), false, v(0.26, 0.1, 0.0), v(0.0, 0.16, 0.0), 0.1, 0.05),
        part(
            5,
            Some(4),
            true,
            v(0.0, -0.16, 0.0),
            v(0.0, 0.15, 0.0),
            0.1,
            0.045,
        ),
        part(
            6,
            Some(5),
            false,
            v(0.0, -0.15, 0.0),
            v(0.0, 0.07, 0.0),
            0.02,
            0.04,
        ),
        // Right arm.
        part(
            7,
            Some(2),
            false,
            v(-0.26, 0.1, 0.0),
            v(0.0, 0.16, 0.0),
            0.1,
            0.05,
        ),
        part(
            8,
            Some(7),
            true,
            v(0.0, -0.16, 0.0),
            v(0.0, 0.15, 0.0),
            0.1,
            0.045,
        ),
        part(
            9,
            Some(8),
            false,
            v(0.0, -0.15, 0.0),
            v(0.0, 0.07, 0.0),
            0.02,
            0.04,
        ),
        // Left leg: thigh, shin, foot.
        part(
            10,
            Some(0),
            false,
            v(0.1, -0.18, 0.0),
            v(0.0, 0.22, 0.0),
            0.14,
            0.07,
        ),
        part(
            11,
            Some(10),
            true,
            v(0.0, -0.22, 0.0),
            v(0.0, 0.21, 0.0),
            0.14,
            0.06,
        ),
        part(
            12,
            Some(11),
            false,
            v(0.0, -0.21, 0.0),
            v(0.0, 0.07, 0.0),
            0.02,
            0.045,
        ),
        // Right leg.
        part(
            13,
            Some(0),
            false,
            v(-0.1, -0.18, 0.0),
            v(0.0, 0.22, 0.0),
            0.14,
            0.07,
        ),
        part(
            14,
            Some(13),
            true,
            v(0.0, -0.22, 0.0),
            v(0.0, 0.21, 0.0),
            0.14,
            0.06,
        ),
        part(
            15,
            Some(14),
            false,
            v(0.0, -0.21, 0.0),
            v(0.0, 0.07, 0.0),
            0.02,
            0.045,
        ),
    ]
}

fn part_body(part: &Part) -> BodyDef {
    dynamic(
        Shape::capsule(
            Vec3::new(0.0, -part.half, 0.0),
            Vec3::new(0.0, part.half, 0.0),
            part.radius,
        ),
        1000.0,
        0.6,
    )
}

/// The figure as one articulation with its pelvis at `origin`, leaning by `lean` radians about z.
fn figure_as_tree(world: &mut World, parts: &[Part], origin: Vec3, lean: f32) {
    let (s, c) = PinnedLibm.sin_cos(0.5 * lean);
    let root_frame = Transform::new(origin, Quaternion::from_axis_half_cos_sin(Vec3::Z, c, s));
    let links = parts
        .iter()
        .map(|part| {
            let joint = match part.parent {
                None => LinkJoint::new(JointKind::Free, root_frame, Transform::IDENTITY),
                Some(_) => {
                    let kind = if part.hinge {
                        JointKind::Revolute
                    } else {
                        JointKind::Spherical
                    };
                    let mut joint = LinkJoint::new(kind, at(part.parent_anchor), at(part.anchor));
                    for axis in &mut joint.axes[..kind.dof_count()] {
                        axis.damping = 0.5;
                    }
                    if part.hinge {
                        joint.axes[0].enable_limit = true;
                        joint.axes[0].lower = -2.0;
                        joint.axes[0].upper = 0.0;
                    }
                    joint
                }
            };
            link(part.key, part.parent, joint, part_body(part))
        })
        .collect();
    world
        .create_articulation(&WorldArticulationDef {
            links,
            positions: Vec::new(),
        })
        .expect("figure tree");
}

/// The same figure as free bodies tied by ordinary ball joints and hinges.
fn figure_on_joints(world: &mut World, parts: &[Part], origin: Vec3, lean: f32) {
    let (s, c) = PinnedLibm.sin_cos(0.5 * lean);
    let rotation = Quaternion::from_axis_half_cos_sin(Vec3::Z, c, s);
    // Offsets of the part origins from the pelvis with every joint at rest; parents come first.
    let mut offsets: Vec<Vec3> = Vec::with_capacity(parts.len());
    let mut bodies: Vec<BodyId> = Vec::with_capacity(parts.len());
    for part in parts {
        let offset = match part.parent {
            None => Vec3::ZERO,
            Some(parent) => offsets[parent as usize] + part.parent_anchor - part.anchor,
        };
        offsets.push(offset);
        let mut def = part_body(part);
        def.position = origin + rotation.rotate(offset);
        def.rotation = rotation;
        let body = world.create_body(&def).unwrap();
        bodies.push(body);
        let Some(parent) = part.parent else {
            continue;
        };
        let base = JointDef {
            local_frame_a: at(part.parent_anchor),
            local_frame_b: at(part.anchor),
            ..JointDef::default()
        };
        let parent = bodies[parent as usize];
        if part.hinge {
            let def = RevoluteJointDef {
                base,
                enable_limit: true,
                lower_angle: -2.0,
                upper_angle: 0.0,
                ..RevoluteJointDef::default()
            };
            world.create_revolute_joint(parent, body, &def).expect("hinge");
        } else {
            let def = SphericalJointDef {
                base,
                ..SphericalJointDef::default()
            };
            world
                .create_spherical_joint(parent, body, &def)
                .expect("ball joint");
        }
    }
}

/// 100 figures in a 10 × 10 grid that fall on a floor; returns the mean milliseconds per step.
fn figure_pile_ms(as_trees: bool, steps: u32) -> f64 {
    let mut world = new_world(Mode::Strict, false);
    add_floor(&mut world);
    let parts = figure();
    for i in 0..100u32 {
        let origin = Vec3::new(1.2 * (i % 10) as f32, 1.3, 1.2 * (i / 10) as f32);
        let lean = 0.15 + 0.01 * (i % 7) as f32;
        if as_trees {
            figure_as_tree(&mut world, &parts, origin, lean);
        } else {
            figure_on_joints(&mut world, &parts, origin, lean);
        }
    }
    assert_eq!(world.body_count(), 1601);
    assert_eq!(world.joint_count(), 1500);
    assert_eq!(world.articulation_count(), if as_trees { 100 } else { 0 });
    // The first steps build the contact set; they are not timed.
    for _ in 0..30 {
        world.step(DT);
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "a wall-clock benchmark; the timing never feeds the simulation"
    )]
    let start = std::time::Instant::now();
    for _ in 0..steps {
        world.step(DT);
    }
    let ms = start.elapsed().as_secs_f64() * 1000.0 / f64::from(steps);
    world.validate().expect("valid world");
    println!(
        "BENCH articulation_ragdolls as_trees={as_trees} figures=100 links=16 steps={steps} ms_per_step={ms:.3} contacts={} hash={:#018x}",
        world.touching_contact_count(),
        world.state_hash()
    );
    ms
}

/// Run with
/// `cargo test --release -p regia_phys_core --test articulation_contacts -- --ignored --nocapture --test-threads 1`.
#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture"]
fn bench_ragdoll_trees_against_ordinary_joints() {
    const STEPS: u32 = 300;
    let trees = figure_pile_ms(true, STEPS);
    let joints = figure_pile_ms(false, STEPS);
    println!(
        "BENCH articulation_ragdolls trees_ms_per_step={trees:.3} joints_ms_per_step={joints:.3} ratio={:.2}",
        trees / joints
    );
}

/// A subset step (`World::step_body_subset`) advances a marked tree exactly as a full step does and
/// leaves the joint state and the link bodies of an unmarked tree as they were.
#[test]
fn a_subset_step_advances_marked_trees_and_leaves_the_others() {
    let half = Vec3::new(0.5, 0.1, 0.4);
    let build = || {
        let mut world = new_world(Mode::Strict, false);
        add_floor(&mut world);
        let near = hinged_board(&mut world, Vec3::new(0.0, 0.6, 0.0), half, 500.0);
        let far = hinged_board(&mut world, Vec3::new(50.0, 3.0, 0.0), half, 500.0);
        for _ in 0..10 {
            world.step(DT);
        }
        (world, near, far)
    };
    let (mut full, near, far) = build();
    let (mut subset, ..) = build();
    assert_eq!(full.state_hash(), subset.state_hash());

    let joint_bits = |world: &World, id: ArticulationId| -> Vec<u32> {
        let tree = world.articulation(id).unwrap();
        let state = tree.positions().iter().chain(tree.velocities());
        state.map(|x| x.to_bits()).collect()
    };
    let body_bits = |world: &World, id: ArticulationId| -> Vec<[u32; 3]> {
        let mut bits = Vec::new();
        for key in 0..2 {
            let body = world.articulation_link_body(id, key).unwrap();
            for v in [world.position(body), world.linear_velocity(body)] {
                bits.push(v.to_array().map(f32::to_bits));
            }
        }
        bits
    };

    let mut mask = vec![false; subset.body_count()];
    for key in 0..2 {
        mask[subset.articulation_link_body(near, key).unwrap().index()] = true;
    }
    let far_joints = joint_bits(&subset, far);
    let far_bodies = body_bits(&subset, far);
    for _ in 0..60 {
        full.step(DT);
        subset.step_body_subset(DT, &mask);
    }
    assert_eq!(joint_bits(&subset, near), joint_bits(&full, near));
    assert_eq!(body_bits(&subset, near), body_bits(&full, near));
    assert_eq!(joint_bits(&subset, far), far_joints);
    assert_eq!(body_bits(&subset, far), far_bodies);
    assert_ne!(
        joint_bits(&full, far),
        far_joints,
        "the far tree is still falling"
    );

    // The unmarked tree resumes from where it was left.
    for _ in 0..10 {
        subset.step(DT);
    }
    assert_ne!(joint_bits(&subset, far), far_joints);
    assert_links_match_bodies(&subset, far, &[0, 1]);
}

/// An octahedron: corners at ±0.5 on each axis, one outward triangle per octant.
fn octahedron() -> Shape {
    let corners = [
        Vec3::X.scale(0.5),
        Vec3::X.scale(-0.5),
        Vec3::Y.scale(0.5),
        Vec3::Y.scale(-0.5),
        Vec3::Z.scale(0.5),
        Vec3::Z.scale(-0.5),
    ];
    let mut faces = Vec::new();
    for x in [0u32, 1] {
        for y in [2u32, 3] {
            for z in [4u32, 5] {
                faces.push(if (x + y + z) % 2 == 0 {
                    [x, y, z]
                } else {
                    [x, z, y]
                });
            }
        }
    }
    Shape::Hull(Hull::from_triangles(&corners, &faces).unwrap())
}

/// A link is posed by its articulation. The recovery out of static faces must not move a link's
/// body away from its link when a corner of its hull crosses a face within one step.
#[test]
fn a_link_crossing_a_static_face_stays_on_its_body() {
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
    let hull = octahedron();
    let free = LinkJoint::new(
        JointKind::Free,
        at(Vec3::new(0.0, 0.54, 0.0)),
        Transform::IDENTITY,
    );
    let def = WorldArticulationDef {
        links: vec![link(0, None, free, dynamic(hull, 1000.0, 0.6))],
        positions: Vec::new(),
    };
    let id = world.create_articulation(&def).expect("one free link");
    let body = world.articulation_link_body(id, 0).unwrap();
    world.set_linear_velocity(body, Vec3::new(0.0, -4.8, 0.0));
    for _ in 0..10 {
        world.step(DT);
        assert_links_match_bodies(&world, id, &[0]);
    }
}

/// A free link and a plain body fall at a thin static plate, fast enough to cross it in one step.
#[test]
fn a_link_stopped_at_an_impact_moves_like_a_plain_body() {
    let fall = |as_link: bool| {
        let mut world = World::new(WorldDef::default());
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::cuboid(3.0, 0.02, 3.0)),
            ))
            .unwrap();
        let start = Vec3::new(0.0, 2.0, 0.0);
        let mut def = dynamic(octahedron(), 1000.0, 0.6);
        let body = if as_link {
            let free = LinkJoint::new(JointKind::Free, at(start), Transform::IDENTITY);
            let id = world
                .create_articulation(&WorldArticulationDef {
                    links: vec![link(0, None, free, def)],
                    positions: Vec::new(),
                })
                .expect("one free link");
            world.articulation_link_body(id, 0).unwrap()
        } else {
            def.position = start;
            world.create_body(&def).unwrap()
        };
        world.set_linear_velocity(body, Vec3::new(0.0, -75.0, 0.0));
        for _ in 0..10 {
            world.step(DT);
            let moved = world
                .body_events()
                .moved
                .iter()
                .find(|event| event.body_id == body)
                .expect("the body moved");
            assert_eq!(moved.transform, world.transform(body), "the move event is stale");
            if world.had_time_of_impact(body) {
                return (world.linear_velocity(body), world.transform(body).p);
            }
        }
        panic!("the body never reached the plate");
    };
    let (link_velocity, link_place) = fall(true);
    let (body_velocity, body_place) = fall(false);
    assert!(
        (link_velocity - body_velocity).length() < 1.0e-3,
        "{link_velocity:?} against {body_velocity:?}"
    );
    assert!(
        (link_place - body_place).length() < 1.0e-3,
        "{link_place:?} against {body_place:?}"
    );
}

/// The heights of an octahedron and of a ball half a meter above its center while both fall onto a
/// static box, after each step.
fn falling_pair(joined: impl Fn(&mut World, BodyId, BodyId)) -> Vec<(f32, f32)> {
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
    let mut add = |shape: Shape, height: f32| {
        let mut def = dynamic(shape, 1000.0, 0.6);
        def.position = Vec3::new(0.0, height, 0.0);
        let body = world.create_body(&def).unwrap();
        world.set_linear_velocity(body, Vec3::new(0.0, -4.8, 0.0));
        body
    };
    let lower = add(octahedron(), 0.54);
    let upper = add(Shape::sphere(Vec3::ZERO, 0.1), 1.54);
    joined(&mut world, lower, upper);
    (0..10)
        .map(|_| {
            world.step(DT);
            (world.transform(lower).p.y, world.transform(upper).p.y)
        })
        .collect()
}

/// The recovery out of static faces moves one body after the solve. A body an enabled joint holds
/// must stay where the solver put it, or the joint opens and pulls the pair together in the next step.
#[test]
fn a_jointed_body_crossing_a_static_face_keeps_its_joint_closed() {
    let welded = falling_pair(|world, lower, upper| {
        let base = JointDef {
            local_frame_b: at(Vec3::new(0.0, -1.0, 0.0)),
            ..JointDef::default()
        };
        world
            .create_weld_joint(
                lower,
                upper,
                &WeldJointDef {
                    base,
                    ..WeldJointDef::default()
                },
            )
            .unwrap();
    });
    // The hard rows are soft, so the contact's push shows as a gap of under a centimeter. Moving the
    // octahedron alone opens it by the 4 cm its corner went through the face.
    for (step, (lower, upper)) in welded.iter().enumerate() {
        let gap = upper - lower - 1.0;
        assert!(
            gap.abs() < 0.015,
            "step {step}: the weld opened by {gap} m: {welded:?}"
        );
    }
}

/// A filter joint only turns collision off between its bodies, so it changes nothing here.
#[test]
fn a_filter_joint_does_not_stop_the_recovery_out_of_a_static_face() {
    let free = falling_pair(|_, _, _| {});
    let filtered = falling_pair(|world, lower, upper| {
        world
            .create_filter_joint(lower, upper, &JointDef::default())
            .unwrap();
    });
    // The corner crosses the face in the first step; the ball reaches the free octahedron later.
    assert_eq!(free[0].0.to_bits(), filtered[0].0.to_bits());
    assert!(
        free[0].0 > 0.499,
        "the free octahedron is put back on the face: {free:?}"
    );
}

#[test]
fn a_link_stopped_by_a_continuous_hit_keeps_the_speed_of_a_free_body() {
    // One free link and one plain body, the same shape and the same fall onto a thin plate.
    let ball = || dynamic(Shape::sphere(Vec3::ZERO, 0.1), 1000.0, 0.0);
    let run = |linked: bool| {
        let mut world = new_world(Mode::Strict, false);
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::cuboid(2.0, 0.05, 2.0)),
            ))
            .unwrap();
        let start = Vec3::new(0.0, 1.0, 0.0);
        let body = if linked {
            let def = WorldArticulationDef {
                links: vec![link(
                    0,
                    None,
                    LinkJoint::new(JointKind::Free, at(start), Transform::IDENTITY),
                    ball(),
                )],
                positions: Vec::new(),
            };
            let id = world.create_articulation(&def).unwrap();
            world.articulation_link_body(id, 0).unwrap()
        } else {
            let mut def = ball();
            def.position = start;
            world.create_body(&def).unwrap()
        };
        world.set_linear_velocity(body, Vec3::new(0.0, -90.0, 0.0));
        world.step(DT);
        assert!(world.had_time_of_impact(body));
        let hit = world.linear_velocity(body);
        world.step(DT);
        (hit, world.linear_velocity(body))
    };
    let (free_hit, free_next) = run(false);
    let (link_hit, link_next) = run(true);
    assert!(
        (link_hit - free_hit).length() < 1.0e-4,
        "{link_hit:?} against {free_hit:?}"
    );
    assert!(
        (link_next - free_next).length() < 1.0e-3,
        "{link_next:?} against {free_next:?}"
    );
}

#[test]
fn a_subset_step_that_leaves_out_one_link_keeps_the_speed_of_the_tree() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    });
    let id = hinged_board(
        &mut world,
        Vec3::new(0.0, 5.0, 0.0),
        Vec3::new(0.5, 0.05, 0.2),
        400.0,
    );
    let links = [0, 1].map(|key| world.articulation_link_body(id, key).unwrap());
    let speed = Vec3::new(0.0, 0.0, 2.0);
    for body in links {
        world.set_linear_velocity(body, speed);
    }
    world.step(DT);
    let before = links.map(|body| (world.position(body), world.linear_velocity(body)));

    let mut mask = vec![false; world.body_count()];
    mask[links[0].index()] = true;
    world.step_body_subset(DT, &mask);
    let after = links.map(|body| (world.position(body), world.linear_velocity(body)));
    assert_eq!(after, before);

    world.step(DT);
    for body in links {
        let v = world.linear_velocity(body);
        assert!((v - speed).length() < 1.0e-3, "{v:?}");
    }
}
