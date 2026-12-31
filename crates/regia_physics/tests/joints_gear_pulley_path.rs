// SPDX-License-Identifier: MPL-2.0
//! End-to-end ECS integration and determinism tests for `JointKind::{Gear, RackAndPinion, Pulley, Path}`.

use std::time::Duration;

use regia_app::prelude::*;
use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_physics::debug_draw::{PhysicsDebugDraw, PhysicsDebugKinds};
use regia_physics::{
    Collider, ColliderShape, Joint, JointKind, JointNoContacts, PathControlPoint, PathMotorMode,
    PathRotationMode, PhysicsPlugin, PhysicsSettings, PhysicsWorld, RigidBody, Velocity,
};
use regia_scene::Transform;

fn make_app(gravity: Vec3) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed)
        .insert_resource(PhysicsSettings {
            gravity,
            ..PhysicsSettings::default()
        })
        .add_plugins(PhysicsPlugin);
    app
}

fn step_n(app: &mut App, n: usize) {
    for _ in 0..n {
        app.update();
    }
}

fn run_all_four_ecs(steps: usize) -> (u64, Vec3, Vec3, Vec3, Vec3, f32, usize) {
    let mut app = make_app(Vec3::new(0.0, -9.81, 0.0));
    app.world_mut().resource_mut::<PhysicsDebugDraw>().set_on(true);
    app.world_mut()
        .resource_mut::<PhysicsDebugDraw>()
        .set_kinds(PhysicsDebugKinds {
            contacts: false,
            joints: true,
            centers_of_mass: false,
            aero: false,
        });

    let ground = app
        .world_mut()
        .spawn((
            Transform::IDENTITY,
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.2),
                },
                ..Collider::default()
            },
        ))
        .id();

    // 1. Gear pair (ratio 2.0 => w_b = -w_a / 2)
    let gear_a = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(-6.0, 4.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.4),
                },
                ..Collider::default()
            },
            Velocity {
                linear: Vec3::ZERO,
                angular: Vec3::new(0.0, 0.0, 6.0),
            },
            JointNoContacts,
        ))
        .id();
    let gear_b = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(-4.0, 4.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.4),
                },
                ..Collider::default()
            },
            Velocity::default(),
            Joint {
                kind: JointKind::Revolute {
                    axis: Vec3::Z,
                    limits: None,
                    motor: None,
                },
                connected: ground,
                anchor: Vec3::ZERO,
                connected_anchor: Vec3::new(-4.0, 4.0, 0.0),
                break_force: 0.0,
            },
            JointNoContacts,
        ))
        .id();
    // An entity holds one `Joint`, and gear_a's is the gear below, so a static post carries its hinge.
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(-6.0, 4.0, 0.0)),
        RigidBody::static_body(),
        Joint {
            kind: JointKind::Revolute {
                axis: Vec3::Z,
                limits: None,
                motor: None,
            },
            connected: gear_a,
            anchor: Vec3::ZERO,
            connected_anchor: Vec3::ZERO,
            break_force: 0.0,
        },
        JointNoContacts,
    ));
    app.world_mut().entity_mut(gear_a).insert(Joint {
        kind: JointKind::Gear {
            axis_a: Vec3::Z,
            axis_b: Vec3::Z,
            ratio: 2.0,
        },
        connected: gear_b,
        anchor: Vec3::ZERO,
        connected_anchor: Vec3::ZERO,
        break_force: 0.0,
    });

    // 2. Rack and pinion
    let pinion = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 5.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.35),
                },
                ..Collider::default()
            },
            Velocity {
                linear: Vec3::ZERO,
                angular: Vec3::new(0.0, 0.0, 4.0),
            },
        ))
        .id();
    let rack = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 3.5, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(1.5, 0.2, 0.2),
                },
                ..Collider::default()
            },
            Velocity::default(),
            Joint {
                kind: JointKind::Prismatic {
                    axis: Vec3::X,
                    limits: None,
                    motor: None,
                },
                connected: ground,
                anchor: Vec3::ZERO,
                connected_anchor: Vec3::new(0.0, 3.5, 0.0),
                break_force: 0.0,
            },
            JointNoContacts,
        ))
        .id();
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, 5.0, 0.0)),
        RigidBody::static_body(),
        Joint {
            kind: JointKind::Revolute {
                axis: Vec3::Z,
                limits: None,
                motor: None,
            },
            connected: pinion,
            anchor: Vec3::ZERO,
            connected_anchor: Vec3::ZERO,
            break_force: 0.0,
        },
        JointNoContacts,
    ));
    app.world_mut().entity_mut(pinion).insert((
        Joint {
            kind: JointKind::RackAndPinion {
                hinge_axis: Vec3::Z,
                slider_axis: Vec3::X,
                ratio: 2.0,
            },
            connected: rack,
            anchor: Vec3::ZERO,
            connected_anchor: Vec3::ZERO,
            break_force: 0.0,
        },
        JointNoContacts,
    ));

    // 3. Pulley (2:1 lift)
    let pulley_b = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(6.0, 6.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.3),
                },
                ..Collider::default()
            },
            Velocity::default(),
        ))
        .id();
    let pulley_a = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(4.0, 6.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.3),
                },
                ..Collider::default()
            },
            Velocity::default(),
            Joint {
                kind: JointKind::Pulley {
                    fixed_point_a: Vec3::new(4.0, 10.0, 0.0),
                    fixed_point_b: Vec3::new(6.0, 10.0, 0.0),
                    ratio: 2.0,
                    min_length: 0.0,
                    max_length: -1.0,
                },
                connected: pulley_b,
                anchor: Vec3::ZERO,
                connected_anchor: Vec3::ZERO,
                break_force: 0.0,
            },
            JointNoContacts,
        ))
        .id();

    // 4. Path joint (Hermite spline)
    let cart = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.0, 6.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.3),
                },
                ..Collider::default()
            },
            Velocity::default(),
        ))
        .id();
    let track = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.0, 6.0)),
            RigidBody::static_body(),
            Joint {
                kind: JointKind::Path {
                    points: PathControlPoint::catmull_rom(
                        &[
                            Vec3::new(0.0, 0.0, 0.0),
                            Vec3::new(2.0, 1.0, 1.0),
                            Vec3::new(4.0, 0.0, 3.0),
                        ],
                        Vec3::Y,
                        false,
                    ),
                    looped: false,
                    rotation_mode: PathRotationMode::ToPath,
                    motor_mode: PathMotorMode::Velocity,
                    motor_target: 2.5,
                    motor_stiffness: 4.0,
                    motor_damping: 1.0,
                    max_force: 150.0,
                    max_friction: 0.0,
                },
                connected: cart,
                anchor: Vec3::ZERO,
                connected_anchor: Vec3::ZERO,
                break_force: 0.0,
            },
            JointNoContacts,
        ))
        .id();

    step_n(&mut app, steps);

    let digest = app.world().resource::<PhysicsWorld>().state_digest();
    let gear_a_vel = app.world().get::<Velocity>(gear_a).expect("gear_a vel").angular;
    let gear_b_vel = app.world().get::<Velocity>(gear_b).expect("gear_b vel").angular;
    let rack_pos = app.world().get::<Transform>(rack).expect("rack pos").translation;
    let pulley_b_pos = app
        .world()
        .get::<Transform>(pulley_b)
        .expect("pulley_b pos")
        .translation;
    let path_frac = app
        .world()
        .resource::<PhysicsWorld>()
        .path_joint_fraction(track)
        .expect("path fraction");
    let debug_lines = app.world().resource::<PhysicsDebugDraw>().lines().len();
    let _ = pulley_a;
    (
        digest,
        gear_a_vel,
        gear_b_vel,
        rack_pos,
        pulley_b_pos,
        path_frac,
        debug_lines,
    )
}

#[test]
fn ecs_gear_rack_pulley_path_joints_simulate_and_match_digest_across_runs() {
    let (d1, wa, wb, rack_pos, pulley_b_pos, path_frac, debug_lines) = run_all_four_ecs(90);
    assert!(
        (wa.z + 2.0 * wb.z).abs() < 0.05 && wa.z.abs() > 0.2,
        "ECS gear ratio failed: wa={wa:?}, wb={wb:?}"
    );
    assert!(
        rack_pos.x > 0.3,
        "ECS rack-and-pinion did not drive rack: rack_pos={rack_pos:?}"
    );
    assert!(
        pulley_b_pos.y > 6.4,
        "ECS 2:1 pulley did not lift equal-mass side B: pulley_b_pos={pulley_b_pos:?}"
    );
    assert!(
        path_frac > 0.4,
        "ECS path joint motor did not advance cart: path_frac={path_frac}"
    );
    assert!(
        debug_lines > 20,
        "PhysicsDebugDraw should emit lines for extended joints: debug_lines={debug_lines}"
    );

    let (d2, ..) = run_all_four_ecs(90);
    assert_eq!(d1, d2, "two runs must produce identical state_digest");
}

/// A rebase pending for the next fixed step.
#[derive(Resource, Default)]
struct PendingRebase(Option<Vec3>);

/// `StreamSet::Rebase` for the test: shifts root transforms and writes `OriginShifted`.
fn apply_pending_rebase(
    mut pending: ResMut<PendingRebase>,
    mut roots: Query<&mut Transform, Without<ChildOf>>,
    mut shifted: MessageWriter<regia_scene::streaming::OriginShifted>,
) {
    let Some(shift) = pending.0.take() else {
        return;
    };
    for mut transform in &mut roots {
        transform.translation -= shift;
    }
    shifted.write(regia_scene::streaming::OriginShifted {
        rebase: regia_scene::floating_origin::Rebase {
            cell_delta: [1, 0, 0],
            shift: shift.to_array(),
        },
        origin_cell: [1, 0, 0],
    });
}

/// What happens to the scene of [`run_thrown_pulley`] while its rope is slack.
#[derive(Clone, Copy, PartialEq)]
enum Disturb {
    Nothing,
    /// The origin moves to the weights.
    Rebase,
    /// A body that has nothing to do with the rope is despawned.
    DespawnOther,
    /// The jointed weights may touch from now on.
    AllowContacts,
}

/// Two equal weights thrown up on a slack rope 1024 m out, with one disturbance of the scene
/// while the rope is slack. Returns the settled weights and side A's fixed point, all relative to
/// the origin the run ended with.
fn run_thrown_pulley(disturb: Disturb) -> (Vec3, Vec3, Vec3) {
    use regia_scene::streaming::StreamSet;

    const FAR: Vec3 = Vec3::new(1024.0, 0.0, 0.0);
    let mut app = make_app(Vec3::new(0.0, -9.81, 0.0));
    app.configure_sets(
        FixedUpdate,
        (StreamSet::Sources, StreamSet::Rebase, StreamSet::Plan).chain(),
    );
    app.init_resource::<PendingRebase>()
        .add_systems(FixedUpdate, apply_pending_rebase.in_set(StreamSet::Rebase));
    let weight = |x: f32| {
        (
            Transform::from_translation(FAR + Vec3::new(x, 6.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.3),
                },
                ..Collider::default()
            },
            Velocity {
                linear: Vec3::new(0.0, 4.0, 0.0),
                angular: Vec3::ZERO,
            },
        )
    };
    let b = app.world_mut().spawn(weight(2.0)).id();
    let a = app
        .world_mut()
        .spawn((
            weight(-2.0),
            Joint {
                kind: JointKind::Pulley {
                    fixed_point_a: FAR + Vec3::new(-2.0, 10.0, 0.0),
                    fixed_point_b: FAR + Vec3::new(2.0, 10.0, 0.0),
                    ratio: 1.0,
                    min_length: 0.0,
                    max_length: -1.0,
                },
                connected: b,
                anchor: Vec3::ZERO,
                connected_anchor: Vec3::ZERO,
                break_force: 0.0,
            },
            JointNoContacts,
        ))
        .id();
    let other = app
        .world_mut()
        .spawn((
            Transform::from_translation(FAR + Vec3::new(50.0, 0.0, 0.0)),
            RigidBody::static_body(),
            Collider::default(),
        ))
        .id();
    let position = |app: &App, entity| app.world().get::<Transform>(entity).expect("weight").translation;

    step_n(&mut app, 12);
    assert!(
        position(&app, a).y > 6.3 && position(&app, b).y > 6.3,
        "the rope is slack when the origin moves"
    );
    match disturb {
        Disturb::Nothing => {}
        Disturb::Rebase => app.world_mut().resource_mut::<PendingRebase>().0 = Some(FAR),
        Disturb::DespawnOther => {
            app.world_mut().despawn(other);
        }
        Disturb::AllowContacts => {
            app.world_mut().entity_mut(a).remove::<JointNoContacts>();
        }
    }
    step_n(&mut app, 120);

    let JointKind::Pulley { fixed_point_a, .. } = app.world().get::<Joint>(a).expect("joint").kind else {
        panic!("still a pulley");
    };
    (position(&app, a), position(&app, b), fixed_point_a)
}

/// A pulley's fixed points are world positions, so they move with the origin (spec 78 § 12.2). The
/// rope keeps the length it was measured with: measured again while slack, it would hold the
/// weights higher than in the run without a rebase.
#[test]
fn a_pulley_keeps_its_points_and_rope_length_across_an_origin_rebase() {
    let far = Vec3::new(1024.0, 0.0, 0.0);
    let (a, b, point) = run_thrown_pulley(Disturb::Nothing);
    let (shifted_a, shifted_b, shifted_point) = run_thrown_pulley(Disturb::Rebase);
    assert!(
        (shifted_point - (point - far)).length() < 1.0e-3,
        "the joint component moved with the origin: {shifted_point} vs {point}"
    );
    for (name, shifted, still) in [("a", shifted_a, a), ("b", shifted_b, b)] {
        assert!(
            (shifted - (still - far)).length() < 0.02,
            "weight {name} hangs where it does without a rebase: {shifted} vs {still}"
        );
    }
}

/// A joint the backend builds again keeps the rope length measured from the initial poses.
#[test]
fn a_slack_pulley_keeps_its_rope_length_when_its_joint_is_rebuilt() {
    let (a, b, _) = run_thrown_pulley(Disturb::Nothing);
    for disturb in [Disturb::DespawnOther, Disturb::AllowContacts] {
        let (rebuilt_a, rebuilt_b, _) = run_thrown_pulley(disturb);
        for (name, rebuilt, still) in [("a", rebuilt_a, a), ("b", rebuilt_b, b)] {
            assert!(
                (rebuilt - still).length() < 0.02,
                "weight {name} hangs at {rebuilt} instead of {still}"
            );
        }
    }
}
