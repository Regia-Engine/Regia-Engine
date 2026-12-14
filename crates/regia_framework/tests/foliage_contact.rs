// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 14 "Automatic pushers" (ADR-11019): a dynamic ball, a kinematic platform and a
//! character, none with a foliage component, each move a bush; `FoliageContact::Off` does not.
//! Also the collider proxies of spec 141 § 6.1, and the automatic wind wake of a passing body
//! (spec 141 § 5.5 `Vehicle`, ADR-11113).

use std::sync::Arc;

use regia_app::prelude::*;
use regia_core::math::{Affine3A, Vec3};
use regia_framework::character::CharacterState;
use regia_framework::foliage_contact::{FoliageContactPlugin, collider_proxy};
use regia_physics::{CharacterBody, Collider, ColliderShape, RigidBody, ShapeAxis, Velocity};
use regia_render::foliage_dynamics::contact::{
    FoliageContact, FoliageContactState, RigidStem, rigid_stem_plant,
};
use regia_render::foliage_dynamics::{FoliageDynamics, FoliageDynamicsPlugin, FoliagePlantModel};
use regia_render::{Camera, SkinJoints};
use regia_scene::propagate::propagate_transforms;
use regia_scene::{GlobalTransform, Transform};

fn app() -> App {
    let mut app = App::new();
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_plugins(FoliageDynamicsPlugin);
    app.add_plugins(FoliageContactPlugin);
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::default(),
        Camera::default(),
    ));
    let stems: Vec<RigidStem> = (0..3)
        .map(|i| {
            let a = std::f32::consts::TAU * i as f32 / 3.0;
            RigidStem {
                root: [0.05 * a.cos(), 0.0, 0.05 * a.sin()],
                tip: [0.2 * a.cos(), 1.0, 0.2 * a.sin()],
                radius_m: 0.015,
                mass_kg: 0.4,
                stiffness: 30.0,
            }
        })
        .collect();
    let model = Arc::new(rigid_stem_plant(&stems, 0.08, 1.2));
    let at = Vec3::new(0.0, 0.0, -5.0);
    app.world_mut().spawn((
        Transform::from_translation(at),
        GlobalTransform(Affine3A::from_translation(at)),
        FoliageDynamics {
            plant: "plants/bush.plantdyn.bin".into(),
            ..FoliageDynamics::default()
        },
        FoliagePlantModel(model),
        PlantMarker,
    ));
    app
}

#[derive(Component)]
struct PlantMarker;

/// Spawns one kind of pusher; `true` gives it `FoliageContact::Off`.
type Spawner<'a> = dyn Fn(&mut App, bool) + 'a;

#[derive(Component)]
struct Mover {
    from: Vec3,
    velocity: Vec3,
}

/// The largest sway of the bush's three stems over the run.
fn run(app: &mut App, frames: usize) -> f32 {
    let mut peak = 0.0f32;
    for f in 0..frames {
        let t = f as f32 / 60.0;
        let mut q = app.world_mut().query::<(&Mover, &mut Transform)>();
        for (m, mut tr) in q.iter_mut(app.world_mut()) {
            tr.translation = m.from + m.velocity * t;
        }
        app.update();
        let mut plants = app.world_mut().query_filtered::<&SkinJoints, With<PlantMarker>>();
        for skin in plants.iter(app.world()) {
            for m in &skin.palette {
                peak = peak
                    .max(m.m[0][1].abs())
                    .max(m.m[2][1].abs())
                    .max(m.m[1][0].abs());
            }
        }
    }
    peak
}

#[test]
fn pushers_need_no_component() {
    let from = Vec3::new(-1.5, 0.0, -5.0);
    let v = Vec3::new(1.5, 0.0, 0.0);
    // A dynamic ball (its velocity from the Velocity component).
    let ball = |app: &mut App, off: bool| {
        let mut e = app.world_mut().spawn((
            Transform::from_translation(from + Vec3::new(0.0, 0.6, 0.0)),
            GlobalTransform::default(),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.25 },
                ..Collider::default()
            },
            Velocity {
                linear: v,
                angular: Vec3::ZERO,
            },
            Mover {
                from: from + Vec3::new(0.0, 0.6, 0.0),
                velocity: v,
            },
        ));
        if off {
            e.insert(FoliageContact::Off);
        }
    };
    // A kinematic platform (a box; its velocity measured from its motion).
    let platform = |app: &mut App, off: bool| {
        let mut e = app.world_mut().spawn((
            Transform::from_translation(from + Vec3::new(0.0, 0.5, 0.0)),
            GlobalTransform::default(),
            RigidBody::kinematic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(0.3, 0.3, 0.3),
                },
                ..Collider::default()
            },
            Mover {
                from: from + Vec3::new(0.0, 0.5, 0.0),
                velocity: v,
            },
        ));
        if off {
            e.insert(FoliageContact::Off);
        }
    };
    // A character (capsule, CharacterBody, velocity from CharacterState).
    let character = |app: &mut App, off: bool| {
        let mut e = app.world_mut().spawn((
            Transform::from_translation(from + Vec3::new(0.0, 0.9, 0.0)),
            GlobalTransform::default(),
            CharacterBody::default(),
            Collider {
                shape: ColliderShape::Capsule {
                    half_height: 0.6,
                    radius: 0.3,
                    axis: ShapeAxis::Y,
                },
                ..Collider::default()
            },
            CharacterState {
                velocity: v,
                ..CharacterState::default()
            },
            Mover {
                from: from + Vec3::new(0.0, 0.9, 0.0),
                velocity: v,
            },
        ));
        if off {
            e.insert(FoliageContact::Off);
        }
    };
    let spawners: [(&str, &Spawner<'_>); 3] = [
        ("dynamic ball", &ball),
        ("kinematic platform", &platform),
        ("character", &character),
    ];
    for (name, spawn) in spawners {
        let mut on = app();
        spawn(&mut on, false);
        let moved = run(&mut on, 150);
        let mut off = app();
        spawn(&mut off, true);
        let still = run(&mut off, 150);
        println!("{name}: sway {moved:.4} with no component, {still:.6} with FoliageContact::Off");
        assert!(
            !on.world().resource::<FoliageContactState>().ranked.is_empty() || moved > 0.0,
            "{name} was offered as a pusher"
        );
        assert!(
            moved > 0.01,
            "{name} moves the bush without any foliage component ({moved})"
        );
        assert!(still < 1e-6, "{name} with FoliageContact::Off does not ({still})");
    }
}

/// A kinematic body whose only collider sits on a child entity (as the physics allows) is a
/// pusher too; with only a sensor child it is not.
#[test]
fn child_colliders_push_for_their_body() {
    let from = Vec3::new(-1.5, 0.5, -5.0);
    let v = Vec3::new(1.5, 0.0, 0.0);
    let spawn = |app: &mut App, sensor: bool| {
        let body = app
            .world_mut()
            .spawn((
                Transform::from_translation(from),
                GlobalTransform::default(),
                RigidBody::kinematic(),
                Mover { from, velocity: v },
            ))
            .id();
        app.world_mut().spawn((
            Transform::default(),
            GlobalTransform::default(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(0.3, 0.3, 0.3),
                },
                sensor,
                ..Collider::default()
            },
            ChildOf(body),
        ));
    };
    let mut on = app();
    spawn(&mut on, false);
    let moved = run(&mut on, 150);
    let mut off = app();
    spawn(&mut off, true);
    let still = run(&mut off, 150);
    println!("child collider: sway {moved:.4}; sensor child {still:.6}");
    assert!(moved > 0.01, "the child collider pushes for its body ({moved})");
    assert!(still < 1e-6, "a sensor child does not ({still})");
}

#[test]
fn collider_proxies() {
    let caps = collider_proxy(&ColliderShape::Capsule {
        half_height: 0.6,
        radius: 0.3,
        axis: ShapeAxis::Y,
    });
    assert_eq!(caps.len(), 1);
    assert_eq!((caps[0].a.y, caps[0].b.y, caps[0].radius), (-0.6, 0.6, 0.3));
    let s = collider_proxy(&ColliderShape::Sphere { radius: 0.5 });
    assert_eq!(s[0].a, s[0].b);
    // A box: along its longest axis, enclosing every corner.
    let b = collider_proxy(&ColliderShape::Box {
        half_extents: Vec3::new(1.0, 0.2, 0.3),
    })[0];
    for x in [-1.0f32, 1.0] {
        for y in [-0.2f32, 0.2] {
            for z in [-0.3f32, 0.3] {
                let p = Vec3::new(x, y, z);
                let t = ((p - b.a).dot(b.b - b.a) / (b.b - b.a).length_squared()).clamp(0.0, 1.0);
                let d = p.distance(b.a + (b.b - b.a) * t);
                assert!(d <= b.radius + 1e-5, "corner {p:?} inside the box capsule");
            }
        }
    }
    assert!((b.b - b.a).normalize().x.abs() > 0.99, "along x");
    // A compound keeps at most four capsules, largest first.
    let shapes = (0..6)
        .map(|i| {
            (
                Transform::from_translation(Vec3::new(i as f32, 0.0, 0.0)),
                ColliderShape::Sphere {
                    radius: 0.1 * (i + 1) as f32,
                },
            )
        })
        .collect();
    let c = collider_proxy(&ColliderShape::Compound { shapes });
    assert_eq!(c.len(), 4);
    assert!((c[0].radius - 0.6).abs() < 1e-6, "largest first");
    assert!(
        collider_proxy(&ColliderShape::HeightField {
            nx: 2,
            nz: 2,
            heights: vec![0.0; 4],
            scale: Vec3::ONE,
        })
        .is_empty()
    );
}

/// Spec 141 § 5.5 / § 6.1 (ADR-11113): a car passing 2 m beside a bush in calm air never
/// touches it, yet sways it through its automatic wake in the wind field; `WindWake::Off` leaves
/// the bush exactly still.
#[test]
fn a_passing_car_sways_a_bush_through_its_wake() {
    use regia_app::{FixedTime, TimeUpdateStrategy};
    use regia_framework::wind_wakes::WindWake;
    use regia_scene::weather::SceneWind;
    use regia_scene::wind_field::{WindField, WindFieldPlugin};
    use std::time::Duration;

    let drive = |wake: WindWake| {
        let mut app = app();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        let mut fixed = FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed);
        app.add_plugins(WindFieldPlugin);
        app.insert_resource(WindField {
            turbulence_override: Some(0.0),
            ..WindField::default()
        });
        app.insert_resource(SceneWind::manual([0.0, 0.0]));
        // A 4 × 1.5 × 2 m car at 15 m/s along X, its side 1 m from the bush's centre (the stems
        // reach 0.2 m out).
        let from = Vec3::new(-15.0, 0.75, -3.0);
        let v = Vec3::new(15.0, 0.0, 0.0);
        app.world_mut().spawn((
            Transform::from_translation(from),
            GlobalTransform::default(),
            RigidBody::kinematic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(2.0, 0.75, 1.0),
                },
                ..Collider::default()
            },
            Velocity {
                linear: v,
                angular: Vec3::ZERO,
            },
            Mover { from, velocity: v },
            wake,
        ));
        let sway = run(&mut app, 180);
        (sway, app.world().resource::<WindField>().dropped_sources)
    };
    let (blown, dropped) = drive(WindWake::Auto);
    let (still, _) = drive(WindWake::Off);
    println!("bush sway {blown:.5} with the wake, {still:.6} without; dropped sources {dropped}");
    assert_eq!(dropped, 0);
    assert!(blown > 1e-4, "the wake sways the bush ({blown})");
    // The car is a pusher too: exactly zero also shows it never touched the bush.
    assert_eq!(still, 0.0, "calm air and no wake: the bush stays still");
}

/// Passive dynamic body reactions must use the same mass (including child colliders) that pusher
/// extraction used, and accumulate onto any pre-existing `ExternalImpulse`.
#[test]
fn ff_passive_reaction_uses_child_collider_mass_and_accumulates_impulse() {
    use regia_physics::ExternalImpulse;

    // Case 1: dynamic body with collider only on a child entity (volume 1 m³, density 1 -> 1 kg)
    // and a pre-existing ExternalImpulse that must be preserved.
    let mut app1 = app();
    let start = Vec3::new(-0.25, 0.5, -5.0);
    let vel = Vec3::new(3.0, 0.0, 0.0);
    let prior_impulse = Vec3::new(0.0, 5.0, 0.0);
    let prior_torque = Vec3::new(1.0, 2.0, 3.0);
    let body1 = app1
        .world_mut()
        .spawn((
            Transform::from_translation(start),
            GlobalTransform::default(),
            RigidBody::dynamic(),
            Velocity {
                linear: vel,
                angular: Vec3::ZERO,
            },
            ExternalImpulse {
                impulse: prior_impulse,
                torque_impulse: prior_torque,
            },
        ))
        .id();
    app1.world_mut().spawn((
        ChildOf(body1),
        Transform::default(),
        GlobalTransform::default(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::splat(0.5),
            },
            density: 1.0,
            ..Collider::default()
        },
    ));
    let mut reaction_dv = Vec3::ZERO;
    for _ in 0..8 {
        app1.update();
        if let Some(r) = app1
            .world()
            .resource::<FoliageContactState>()
            .reactions
            .iter()
            .find(|r| r.pusher == body1.to_bits() && r.energy_j > 0.0)
        {
            reaction_dv = Vec3::from(r.velocity_change);
            break;
        }
    }
    assert!(
        reaction_dv.length() > 1e-6,
        "child-only collider body must trigger a non-zero passive reaction"
    );
    let imp1 = app1
        .world()
        .get::<ExternalImpulse>(body1)
        .expect("ExternalImpulse on child-only body")
        .clone();
    assert_eq!(
        imp1.torque_impulse, prior_torque,
        "applying foliage reaction must preserve existing torque_impulse"
    );
    let applied1 = imp1.impulse - prior_impulse;
    let expected1 = reaction_dv * 1.0;
    assert!(
        (applied1 - expected1).length() < 1e-4,
        "child-only body reaction impulse must equal dv * 1 kg: got {applied1:?}, expected {expected1:?}"
    );

    // Case 2: dynamic body with own 1 m³ collider plus child 9 m³ collider under Mass::Auto (10 kg total).
    let mut app2 = app();
    let body2 = app2
        .world_mut()
        .spawn((
            Transform::from_translation(start),
            GlobalTransform::default(),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.5),
                },
                density: 1.0,
                ..Collider::default()
            },
            Velocity {
                linear: vel,
                angular: Vec3::ZERO,
            },
        ))
        .id();
    app2.world_mut().spawn((
        ChildOf(body2),
        Transform::default(),
        GlobalTransform::default(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(1.5, 1.5, 0.5),
            },
            density: 1.0,
            ..Collider::default()
        },
    ));
    let mut dv2 = Vec3::ZERO;
    for _ in 0..8 {
        app2.update();
        if let Some(r) = app2
            .world()
            .resource::<FoliageContactState>()
            .reactions
            .iter()
            .find(|r| r.pusher == body2.to_bits() && r.energy_j > 0.0)
        {
            dv2 = Vec3::from(r.velocity_change);
            break;
        }
    }
    assert!(
        dv2.length() > 1e-6,
        "compound auto-mass body must trigger a reaction"
    );
    let imp2 = app2
        .world()
        .get::<ExternalImpulse>(body2)
        .expect("ExternalImpulse on auto-mass body")
        .clone();
    let expected2 = dv2 * 10.0;
    assert!(
        (imp2.impulse - expected2).length() < 1e-3,
        "Mass::Auto reaction must include attached child collider mass (10 kg): got {:?}, expected {:?}",
        imp2.impulse,
        expected2
    );
}
