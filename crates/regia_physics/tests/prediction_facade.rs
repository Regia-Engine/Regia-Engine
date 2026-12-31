// SPDX-License-Identifier: MPL-2.0
//! Integration tests for [`PhysicsPrediction`] pushed-prop subset stepping, checkpoints and
//! rate-limited smoothing (ADR-16963).

use glam::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_physics::components::{ColliderShape, ShapeAxis};
use regia_physics::prediction::{
    PhysicsPrediction, PredictedBodySpec, SmoothingSettings, phys_shape_from_collider,
};

fn box_spec(dynamic: bool, position: Vec3) -> PredictedBodySpec {
    PredictedBodySpec {
        shape: ColliderShape::Box {
            half_extents: Vec3::splat(0.25),
        },
        dynamic,
        position,
        rotation: Quat::IDENTITY,
        linear_velocity: Vec3::ZERO,
        angular_velocity: Vec3::ZERO,
        friction: 0.5,
        restitution: 0.0,
        density: 1.0,
        linear_damping: 0.0,
        angular_damping: 0.0,
        gravity_scale: 1.0,
        can_sleep: true,
    }
}

#[test]
fn phys_shape_conversion_covers_primitives_and_rejects_degenerate_shapes() {
    assert!(
        phys_shape_from_collider(&ColliderShape::Box {
            half_extents: Vec3::splat(0.5),
        })
        .is_some()
    );
    assert!(phys_shape_from_collider(&ColliderShape::Sphere { radius: 0.4 }).is_some());
    assert!(
        phys_shape_from_collider(&ColliderShape::Capsule {
            half_height: 0.5,
            radius: 0.25,
            axis: ShapeAxis::Y,
        })
        .is_some()
    );
    for axis in [ShapeAxis::X, ShapeAxis::Y, ShapeAxis::Z] {
        assert!(
            phys_shape_from_collider(&ColliderShape::Cylinder {
                half_height: 0.4,
                radius: 0.3,
                axis,
            })
            .is_some(),
            "{axis:?}"
        );
    }
    assert!(phys_shape_from_collider(&ColliderShape::Sphere { radius: 0.0 }).is_none());
    assert!(
        phys_shape_from_collider(&ColliderShape::Box {
            half_extents: Vec3::new(0.5, f32::NAN, 0.5),
        })
        .is_none()
    );
    assert!(
        phys_shape_from_collider(&ColliderShape::TriMesh {
            vertices: vec![],
            indices: vec![],
        })
        .is_none()
    );
}

#[test]
fn subset_stepping_and_checkpoint_replay_are_bit_exact() {
    let dt = 1.0 / 60.0;
    let mut pred =
        PhysicsPrediction::new_strict(Vec3::new(0.0, -9.81, 0.0), dt, 32, SmoothingSettings::default())
            .expect("strict prediction world");
    assert!(
        pred.spawn_static_collider(
            &ColliderShape::Box {
                half_extents: Vec3::new(50.0, 0.5, 50.0),
            },
            Vec3::new(0.0, -0.5, 0.0),
            Quat::IDENTITY,
            0.5,
            0.0,
        )
        .is_some()
    );

    let e_active = Entity::from_bits(10);
    let e_proxy = Entity::from_bits(20);
    pred.upsert_entity_body(e_active, &box_spec(true, Vec3::new(0.0, 0.26, 0.0)))
        .expect("spawn active");
    pred.upsert_entity_body(e_proxy, &box_spec(false, Vec3::new(2.0, 0.26, 0.0)))
        .expect("spawn proxy");

    // Settle for 5 ticks, capture checkpoint, then push for 10 ticks.
    for _ in 0..5 {
        pred.step_active_subset(dt, &[e_active]);
    }
    let cp = pred.capture_checkpoint(5).expect("capture checkpoint");
    for tick in 0..10 {
        if tick < 4 {
            assert!(pred.apply_entity_impulse(e_active, Vec3::new(0.2, 0.0, 0.0)));
        }
        assert!(pred.set_kinematic_target(
            e_proxy,
            Vec3::new(2.0 - tick as f32 * 0.01, 0.26, 0.0),
            Quat::IDENTITY,
            dt,
        ));
        pred.step_active_subset(dt, &[e_active]);
    }
    let hash_before = pred.state_hash();
    let kin_before = pred.entity_kinematics(e_active).expect("kin before");
    assert!(
        kin_before.0.x > 0.1,
        "active body moved under push: {kin_before:?}"
    );

    // Restore checkpoint and replay the exact same 10 ticks.
    pred.restore_checkpoint(&cp).expect("restore checkpoint");
    for tick in 0..10 {
        if tick < 4 {
            assert!(pred.apply_entity_impulse(e_active, Vec3::new(0.2, 0.0, 0.0)));
        }
        assert!(pred.set_kinematic_target(
            e_proxy,
            Vec3::new(2.0 - tick as f32 * 0.01, 0.26, 0.0),
            Quat::IDENTITY,
            dt,
        ));
        pred.step_active_subset(dt, &[e_active]);
    }
    assert_eq!(pred.state_hash(), hash_before);
    let kin_after = pred.entity_kinematics(e_active).expect("kin after");
    assert_eq!(
        kin_after.0.to_array().map(f32::to_bits),
        kin_before.0.to_array().map(f32::to_bits)
    );
    assert_eq!(
        kin_after.2.to_array().map(f32::to_bits),
        kin_before.2.to_array().map(f32::to_bits)
    );
}

#[test]
fn smooth_entity_transition_caps_per_frame_visual_step() {
    let dt = 1.0 / 60.0;
    let max_step_m = 0.005;
    let mut pred = PhysicsPrediction::new_strict(
        Vec3::new(0.0, -9.81, 0.0),
        dt,
        16,
        SmoothingSettings {
            snap_distance: 2.0,
            blend_seconds: 0.1,
            ..SmoothingSettings::default()
        },
    )
    .expect("strict prediction world");
    let e = Entity::from_bits(42);
    let shown = (Vec3::ZERO, Quat::IDENTITY);
    let target = (Vec3::new(0.25, 0.0, 0.0), Quat::IDENTITY);
    let (_, err_m) = pred.smooth_entity_transition(e, shown, target, max_step_m, dt);
    assert!((err_m - 0.25).abs() < 1e-5);

    let mut prev = pred.display_for(e, target).0;
    assert!(prev.distance(shown.0) < 1e-5, "starts at shown pose without jump");
    for _ in 0..80 {
        pred.advance_presentation(dt);
        let cur = pred.display_for(e, target).0;
        let step = cur.distance(prev);
        assert!(
            step <= max_step_m + 1e-4,
            "single frame visual step {step} exceeded cap {max_step_m}"
        );
        prev = cur;
    }
    assert!(
        prev.distance(target.0) < 1e-4,
        "converged to target pose: {prev:?}"
    );
}

#[path = "prediction_facade/rewind.rs"]
mod rewind;
