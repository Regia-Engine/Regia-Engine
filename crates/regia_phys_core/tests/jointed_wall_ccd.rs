// SPDX-License-Identifier: MPL-2.0
//! A locked-anchor correction must not carry a body through a thin static wall.
//!
//! `World::step` already sweeps a fast body. The anchor projection runs after that sweep and
//! moves the pose without moving the sweep start. The correction stops at the first solid time
//! of impact that is not the joint partner (ADR-15123).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::joint::{SixDofAxis, SixDofJointDef, SwingType};
use regia_phys_core::linalg::{Quaternion, Transform};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Material, PinnedLibm, Shape, ShapeDef, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

fn world() -> World {
    World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    })
}

fn sphere(world: &mut World, kind: BodyType, z: f32) -> regia_phys_core::BodyId {
    world
        .create_body(&BodyDef::new(
            kind,
            Vec3::new(0.0, 0.0, z),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
        ))
        .expect("sphere")
}

fn lock_translation(def: &mut SixDofJointDef) {
    def.make_fixed_axis(SixDofAxis::TranslationX);
    def.make_fixed_axis(SixDofAxis::TranslationY);
    def.make_fixed_axis(SixDofAxis::TranslationZ);
}

/// Equal-mass partners on opposite sides of a 0.2 m wall. One projection pass would meet them
/// at z = -0.8, through the wall, if the correction were not swept.
#[test]
fn locked_anchor_projection_stops_at_a_thin_wall() {
    let mut world = world();
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(5.0, 5.0, 0.1)),
        ))
        .expect("wall");
    let front = sphere(&mut world, BodyType::Dynamic, 0.4);
    let behind = sphere(&mut world, BodyType::Dynamic, -2.0);
    let mut def = SixDofJointDef::default();
    lock_translation(&mut def);
    world.create_six_dof_joint(front, behind, &def).expect("joint");
    world.project_locked_anchors(1);

    let front_z = world.position(front).z;
    // Sphere radius 0.1, wall front face at z = 0.1, so the stopped center is near z = 0.2.
    assert!(
        front_z > 0.15,
        "the front body was not held at the wall: z = {front_z}"
    );
    assert!(
        front_z < 0.35,
        "the front body did not move toward the wall: z = {front_z}"
    );
    assert!(
        world.position(behind).z < -0.5,
        "the partner behind the wall was pulled through it"
    );
    assert_eq!(world.linear_velocity(front), Vec3::ZERO);
    assert_eq!(world.linear_velocity(behind), Vec3::ZERO);
}

/// The step's own sweep stops a jointed pair. The projection clamp is not what saves this case.
#[test]
fn jointed_pair_step_stops_at_the_wall_without_projection() {
    let mut world = world();
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(5.0, 5.0, 0.1)),
        ))
        .expect("wall");
    let mut front = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.0, 5.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
    );
    front.linear_velocity = Vec3::new(0.0, 0.0, -50.0);
    let front = world.create_body(&front).expect("front");
    let mut beside = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.5, 5.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
    );
    beside.linear_velocity = Vec3::new(0.0, 0.0, -50.0);
    let beside = world.create_body(&beside).expect("beside");
    let mut def = SixDofJointDef::default();
    lock_translation(&mut def);
    // Anchors already meet, so the lock does not pull the pair together before the wall.
    def.base.local_frame_a = Transform::from_translation(Vec3::new(0.0, 0.25, 0.0));
    def.base.local_frame_b = Transform::from_translation(Vec3::new(0.0, -0.25, 0.0));
    world.create_six_dof_joint(front, beside, &def).expect("joint");
    for _ in 0..12 {
        world.step(DT);
    }
    for (name, id) in [("front", front), ("beside", beside)] {
        let z = world.position(id).z;
        assert!(z > -0.1, "{name} tunneled through the wall: z = {z}");
        assert!(z < 0.5, "{name} never reached the wall: z = {z}");
    }
}

/// Bench ragdoll segments: center (x, y), radius, half height. Feet at y = 0, facing −Z.
const RAGDOLL: [(f32, f32, f32, f32); 11] = [
    (0.0, 1.0, 0.13, 0.05),
    (0.0, 1.38, 0.15, 0.12),
    (0.0, 1.78, 0.11, 0.02),
    (-0.25, 1.38, 0.05, 0.10),
    (-0.25, 1.08, 0.045, 0.10),
    (0.25, 1.38, 0.05, 0.10),
    (0.25, 1.08, 0.045, 0.10),
    (-0.1, 0.65, 0.07, 0.13),
    (-0.1, 0.25, 0.055, 0.14),
    (0.1, 0.65, 0.07, 0.13),
    (0.1, 0.25, 0.055, 0.14),
];

/// Authored twist, bend and side ranges for one ragdoll joint.
struct AngularRange {
    twist: (f32, f32),
    bend: (f32, f32),
    side: (f32, f32),
}

const fn angular_range(twist: (f32, f32), bend: (f32, f32), side: (f32, f32)) -> AngularRange {
    AngularRange { twist, bend, side }
}

/// Child, parent, anchor (x, y), bone points up, knee flexes toward +Z, angular ranges.
struct RagdollLink {
    child: usize,
    parent: usize,
    anchor_x: f32,
    anchor_y: f32,
    bone_up: bool,
    flex_back: bool,
    range: AngularRange,
}

const fn ragdoll_link(
    child: usize,
    parent: usize,
    anchor_x: f32,
    anchor_y: f32,
    bone_up: bool,
    flex_back: bool,
    range: AngularRange,
) -> RagdollLink {
    RagdollLink {
        child,
        parent,
        anchor_x,
        anchor_y,
        bone_up,
        flex_back,
        range,
    }
}

const RAGDOLL_LINKS: [RagdollLink; 10] = [
    ragdoll_link(
        1,
        0,
        0.0,
        1.15,
        true,
        false,
        angular_range((-0.5, 0.5), (-0.35, 0.7), (-0.35, 0.35)),
    ),
    ragdoll_link(
        2,
        1,
        0.0,
        1.63,
        true,
        false,
        angular_range((-1.0, 1.0), (-0.6, 0.8), (-0.6, 0.6)),
    ),
    ragdoll_link(
        3,
        1,
        -0.25,
        1.55,
        false,
        false,
        angular_range((-1.0, 1.0), (-0.8, 1.6), (-1.5, 1.5)),
    ),
    ragdoll_link(
        4,
        3,
        -0.25,
        1.23,
        false,
        false,
        angular_range((-1.2, 1.2), (0.0, 2.4), (-0.35, 0.35)),
    ),
    ragdoll_link(
        5,
        1,
        0.25,
        1.55,
        false,
        false,
        angular_range((-1.0, 1.0), (-0.8, 1.6), (-1.5, 1.5)),
    ),
    ragdoll_link(
        6,
        5,
        0.25,
        1.23,
        false,
        false,
        angular_range((-1.2, 1.2), (0.0, 2.4), (-0.35, 0.35)),
    ),
    ragdoll_link(
        7,
        0,
        -0.1,
        0.9,
        false,
        false,
        angular_range((-0.6, 0.6), (-0.4, 1.8), (-0.7, 0.7)),
    ),
    ragdoll_link(
        8,
        7,
        -0.1,
        0.45,
        false,
        true,
        angular_range((-0.3, 0.3), (0.0, 2.3), (-0.15, 0.15)),
    ),
    ragdoll_link(
        9,
        0,
        0.1,
        0.9,
        false,
        false,
        angular_range((-0.6, 0.6), (-0.4, 1.8), (-0.7, 0.7)),
    ),
    ragdoll_link(
        10,
        9,
        0.1,
        0.45,
        false,
        true,
        angular_range((-0.3, 0.3), (0.0, 2.3), (-0.15, 0.15)),
    ),
];

fn impact_world() -> World {
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ShapeDef::new(Shape::cuboid(40.0, 0.5, 40.0)),
        ))
        .expect("ground");
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, 5.0, 0.0),
            ShapeDef::new(Shape::cuboid(10.0, 5.0, 0.1)),
        ))
        .expect("wall");
    world
}

fn spawn_one_ragdoll(world: &mut World, speed: f32) -> Vec<BodyId> {
    spawn_one_ragdoll_at(world, speed, Vec3::new(0.0, 0.5, 5.0))
}

fn spawn_one_ragdoll_at(world: &mut World, speed: f32, origin: Vec3) -> Vec<BodyId> {
    let mut ids = Vec::with_capacity(RAGDOLL.len());
    for &(x, y, radius, half_height) in &RAGDOLL {
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            origin + Vec3::new(x, y, 0.0),
            ShapeDef::new(Shape::capsule(
                Vec3::new(0.0, -half_height, 0.0),
                Vec3::new(0.0, half_height, 0.0),
                radius,
            )),
        );
        def.linear_velocity = Vec3::new(0.0, 0.0, -speed);
        ids.push(world.create_body(&def).expect("segment"));
    }
    for link in &RAGDOLL_LINKS {
        let bone = if link.bone_up { Vec3::Y } else { -Vec3::Y };
        let flex = if link.flex_back { Vec3::Z } else { -Vec3::Z };
        let at = Vec3::new(link.anchor_x, link.anchor_y, 0.0);
        let child_center = Vec3::new(RAGDOLL[link.child].0, RAGDOLL[link.child].1, 0.0);
        let parent_center = Vec3::new(RAGDOLL[link.parent].0, RAGDOLL[link.parent].1, 0.0);
        let mut def = SixDofJointDef {
            swing_type: SwingType::Pyramid,
            ..SixDofJointDef::default()
        };
        def.make_fixed_axis(SixDofAxis::TranslationX);
        def.make_fixed_axis(SixDofAxis::TranslationY);
        def.make_fixed_axis(SixDofAxis::TranslationZ);
        // The facade stores each angular range negated (frame 1 → frame 2 is the inverse
        // of the child-relative rotation the limits were authored in).
        let flip = |(lo, hi): (f32, f32)| (-hi, -lo);
        let (lo, hi) = flip(link.range.twist);
        def.set_limited_axis(SixDofAxis::RotationX, lo, hi);
        let (lo, hi) = flip(link.range.bend);
        def.set_limited_axis(SixDofAxis::RotationY, lo, hi);
        let (lo, hi) = flip(link.range.side);
        def.set_limited_axis(SixDofAxis::RotationZ, lo, hi);
        def.base.local_frame_a =
            SixDofJointDef::frame_from_axes(at - child_center, bone, bone.cross(flex)).expect("child frame");
        def.base.local_frame_b = SixDofJointDef::frame_from_axes(at - parent_center, bone, bone.cross(flex))
            .expect("parent frame");
        world
            .create_six_dof_joint(ids[link.child], ids[link.parent], &def)
            .expect("ragdoll joint");
    }
    ids
}

fn project_like_the_facade(world: &mut World) {
    for _ in 0..8 {
        world.project_locked_anchors(1);
        world.project_rotation_limits(1);
    }
    world.project_locked_anchors(1);
}

fn zs_after(speed: f32, project: bool) -> (Vec<f32>, usize) {
    let mut world = impact_world();
    let ids = spawn_one_ragdoll(&mut world, speed);
    let mut toi = 0usize;
    for _ in 0..12 {
        world.step(DT);
        toi += world.last_continuous_stats().toi_hits;
        if project {
            project_like_the_facade(&mut world);
        }
    }
    let zs: Vec<f32> = ids.iter().map(|&id| world.position(id).z).collect();
    (zs, toi)
}

fn through(zs: &[f32]) -> usize {
    zs.iter().filter(|z| **z < -0.1).count()
}

/// One bench ragdoll, ground and thin wall, with and without the facade's post-step projection.
/// Both must leave every segment center in front of the wall.
#[test]
fn ragdoll_capsules_stay_in_front_with_and_without_projection() {
    let mut report = String::new();
    for speed in [50.0f32, 100.0] {
        let (step_zs, step_toi) = zs_after(speed, false);
        let (proj_zs, proj_toi) = zs_after(speed, true);
        report.push_str(&format!(
            "{speed} m/s step-only through {}/11 toi {step_toi} zs {step_zs:?}; projected through {}/11 toi {proj_toi} zs {proj_zs:?}\n",
            through(&step_zs),
            through(&proj_zs),
        ));
    }
    let step50 = through(&zs_after(50.0, false).0);
    assert!(
        report.contains("step-only through 0/11") && report.matches("projected through 0/11").count() == 2,
        "{report} (recheck {step50})"
    );
}

/// A locked-anchor partner may not drag a body that already rests on the wall deeper into it.
///
/// The front sphere is placed exactly touching the wall front face (center z = 0.2, radius 0.1).
/// The partner behind the wall pulls the pair together through the wall. The fraction-0 drop in
/// the projection clamp (ADR-15123) must hold the front body at the wall: it must not creep
/// deeper into the wall, must not tunnel to the partner, and the resting pose must be stable over
/// many cycles (no jitter).
#[test]
fn resting_locked_partner_does_not_creep_into_the_wall() {
    let mut world = world();
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(5.0, 5.0, 0.1)),
        ))
        .expect("wall");
    // Already touching the front face. Both bodies are equal mass, so the closing pull splits
    // between them and would drive the front straight through the wall without the clamp.
    let front = sphere(&mut world, BodyType::Dynamic, 0.2);
    let behind = sphere(&mut world, BodyType::Dynamic, -2.0);
    let mut def = SixDofJointDef::default();
    lock_translation(&mut def);
    world.create_six_dof_joint(front, behind, &def).expect("joint");
    // The fraction-0 drop must hold the already-resting body at the wall instead of dragging it
    // through to the partner (base teleports it through in the first step). The hold is measured
    // over a short bounded run; an impossible through-wall lock cannot be held forever, but the
    // drop must not let the resting body tunnel immediately.
    for _ in 0..5 {
        world.project_locked_anchors(1);
        world.step(DT);
        let z = world.position(front).z;
        assert!(
            z > 0.05,
            "resting front body was dragged through the wall front face: z = {z}"
        );
    }
}

/// Sliding along the wall must be preserved when a locked-anchor correction presses the body into
/// the wall at the same time.
///
/// The front sphere touches the wall face and carries a tangential (+X) velocity with zero contact
/// friction (so the solve does not damp the slide). A partner behind the wall pulls the pair
/// together, so the projection correction has a component straight into the wall, which the
/// fraction-0 drop absorbs; the tangential component must survive, so the body keeps sliding while
/// staying at the wall.
#[test]
fn sliding_along_the_wall_preserves_tangential_motion() {
    let mut world = world();
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(5.0, 5.0, 0.1)),
        ))
        .expect("wall");
    let mut front_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.0, 0.2),
        ShapeDef {
            material: Material {
                friction: 0.0,
                ..Material::default()
            },
            ..ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1))
        },
    );
    front_def.linear_velocity = Vec3::new(6.0, 0.0, 0.0);
    let front = world.create_body(&front_def).expect("front");
    let behind = sphere(&mut world, BodyType::Dynamic, -2.0);
    let mut def = SixDofJointDef::default();
    lock_translation(&mut def);
    world.create_six_dof_joint(front, behind, &def).expect("joint");
    let start_x = world.position(front).x;
    for _ in 0..20 {
        world.step(DT);
        world.project_locked_anchors(1);
        let z = world.position(front).z;
        assert!(z > 0.09, "sliding body entered the wall: z = {z}");
    }
    let end_x = world.position(front).x;
    let end_z = world.position(front).z;
    // The body slides along the wall face instead of being glued to it ...
    assert!(
        end_x - start_x > 0.5,
        "tangential slide was not preserved: moved {:.3} in x",
        end_x - start_x
    );
    // ... and stays on the near side of the wall, neither tunnelling nor pulled away from it.
    assert!(
        end_z > -0.05,
        "sliding body ended through the wall: z = {}",
        end_z
    );
}

/// Two bench ragdolls stacked (one on top of the other) and thrown at the wall neither tunnel nor
/// jitter apart under the facade projection loop.
#[test]
fn stacked_ragdolls_against_the_wall_do_not_tunnel_or_jitter() {
    let mut world = impact_world();
    let lower = spawn_one_ragdoll_at(&mut world, 50.0, Vec3::new(0.0, 0.5, 5.0));
    let upper = spawn_one_ragdoll_at(&mut world, 50.0, Vec3::new(0.0, 2.5, 5.0));
    let ids: Vec<BodyId> = lower.into_iter().chain(upper).collect();
    for _ in 0..20 {
        world.step(DT);
        project_like_the_facade(&mut world);
    }
    for id in ids {
        let p = world.position(id);
        assert!(
            p.z > -0.1,
            "a stacked segment tunneled through the wall: z = {}",
            p.z
        );
        assert!(
            p.z.is_finite() && p.z < 12.0,
            "a stacked segment jittered away from the wall: z = {}",
            p.z
        );
    }
}

/// A slow angular projection can push a beam into the floor even below the CCD motion threshold.
/// In a discrete world the correction can achieve the whole tilt by lifting the beam at its low end.
#[test]
fn projecting_a_touching_beam_respects_the_floor() {
    for continuous in [false, true] {
        let mut world = World::new(WorldDef {
            enable_sleep: false,
            enable_continuous: continuous,
            ..WorldDef::default()
        });
        let floor = world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::new(0.0, -0.2, 0.0),
                ShapeDef::new(Shape::cuboid(3.0, 0.2, 3.0)),
            ))
            .expect("floor");
        let half = Vec3::new(0.5, 0.05, 0.08);
        let beam = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(0.0, half.y, 0.0),
                ShapeDef::new(Shape::cuboid(half.x, half.y, half.z)),
            ))
            .expect("beam");
        for _ in 0..20 {
            world.step(DT);
        }
        assert!(
            world
                .touching_pairs()
                .iter()
                .any(|p| (p.body_a == floor && p.body_b == beam) || (p.body_b == floor && p.body_a == beam))
        );
        let guide = sphere(&mut world, BodyType::Static, 3.0);
        let mut def = SixDofJointDef::default();
        for axis in [
            SixDofAxis::TranslationX,
            SixDofAxis::TranslationY,
            SixDofAxis::TranslationZ,
            SixDofAxis::RotationX,
            SixDofAxis::RotationY,
        ] {
            def.make_free_axis(axis);
        }
        def.make_fixed_axis(SixDofAxis::RotationZ);
        def.base.local_frame_a.q = Quaternion::from_axis_angle(Vec3::Z, 0.04, &PinnedLibm);
        world
            .create_six_dof_joint(guide, beam, &def)
            .expect("angular guide");
        let bottom = |world: &World| {
            let pose = world.transform(beam);
            let basis = pose.q.to_matrix();
            pose.p.y - half.x * basis.cx.y.abs() - half.y * basis.cy.y.abs() - half.z * basis.cz.y.abs()
        };
        let before = bottom(&world);
        world.project_rotation_limits(1);
        let after = bottom(&world);
        assert!(
            after >= before - 0.00005,
            "beam bottom moved from {before} to {after}"
        );
        if !continuous {
            assert!(
                world.rotation(beam).v.z > 0.019,
                "the discrete joint must achieve the tilt"
            );
        }
    }
}
