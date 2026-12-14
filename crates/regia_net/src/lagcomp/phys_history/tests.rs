// SPDX-License-Identifier: MPL-2.0

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_detsim::history::{HitHistory, HitHistorySettings, HitSample};

use super::*;

#[test]
fn view_ticks_split_into_tick_and_fraction() {
    assert_eq!(hit_time_at(NetTick(40)), HitTime::at(40));
    assert_eq!(hit_time(NetTickFrac(12.25)), HitTime::new(12, 0.25));
    assert_eq!(view_hit_time(0.0), Some(HitTime::at(0)));
    // Just under the next tick in f64 rounds to it in f32.
    assert_eq!(view_hit_time(7.0 - 1.0e-12), Some(HitTime::at(7)));
    for bad in [-0.5, f64::NAN, f64::INFINITY, u32::MAX as f64 + 1.0] {
        assert_eq!(view_hit_time(bad), None, "{bad}");
    }
}

#[test]
fn ids_and_math_types_round_trip() {
    assert_eq!(entity_id(NetId(9)), 9);
    assert_eq!(net_id(9), Some(NetId(9)));
    assert_eq!(net_id(u64::from(u32::MAX) + 1), None);
    let v = Vec3::new(1.0, -2.0, 3.5);
    assert_eq!(glam_vec3(vec3(v)), v);
    let q = Quat::from_xyzw(0.0, 0.6, 0.0, 0.8);
    assert_eq!(glam_quat(quat(q)), q);
    let mut t = Transform::from_translation(v);
    t.scale = Vec3::splat(3.0);
    let p = scene_pose(&t);
    assert_eq!(glam_vec3(p.p), v);
    assert_eq!(glam_quat(p.q), Quat::IDENTITY);
}

#[test]
fn shapes_become_parts_and_joint_shapes_are_refused() {
    let sphere = HitShape::new(HitShapeKind::Sphere { radius: 0.3 }, "head").at(Vec3::new(0.0, 1.6, 0.0));
    let part = hit_part(&sphere, 7).unwrap();
    assert_eq!(part.tag, 7);
    assert_eq!(part.volume, HitVolume::Sphere { radius: 0.3 });
    assert_eq!(glam_vec3(part.offset.p), Vec3::new(0.0, 1.6, 0.0));

    let capsule = HitShapeKind::Capsule {
        radius: 0.25,
        half_height: 0.5,
    };
    assert_eq!(
        hit_volume(capsule),
        HitVolume::Capsule {
            radius: 0.25,
            half_height: 0.5
        }
    );
    let boxed = HitShapeKind::Box {
        half_extents: Vec3::new(0.5, 1.0, 0.25),
    };
    assert_eq!(
        hit_volume(boxed),
        HitVolume::Box {
            half_extents: vec3(Vec3::new(0.5, 1.0, 0.25))
        }
    );

    assert_eq!(hit_part(&sphere.clone().on_joint("neck"), 7), None);
    assert_eq!(
        hit_part(&HitShape::new(HitShapeKind::Sphere { radius: 0.0 }, "x"), 1),
        None
    );
    let mut nan = sphere;
    nan.offset.translation.x = f32::NAN;
    assert_eq!(hit_part(&nan, 1), None);
}

#[test]
fn a_rewound_shot_through_the_adapter_hits_the_old_pose() {
    let shapes = [
        HitShape::new(HitShapeKind::Sphere { radius: 0.3 }, "head").at(Vec3::new(0.0, 1.6, 0.0)),
        HitShape::new(
            HitShapeKind::Capsule {
                radius: 0.35,
                half_height: 0.5,
            },
            "body",
        )
        .at(Vec3::new(0.0, 0.9, 0.0)),
    ];
    let parts: Vec<HitPart> = shapes
        .iter()
        .zip([1u32, 2])
        .filter_map(|(s, tag)| hit_part(s, tag))
        .collect();
    assert_eq!(parts.len(), 2);

    let mut history = HitHistory::new(HitHistorySettings::default()).unwrap();
    let target = NetId(4);
    for tick in 0..10u32 {
        // The target runs along +X at one metre per tick.
        let t = Transform::from_translation(Vec3::new(tick as f32, 0.0, 0.0));
        history
            .record(
                hit_time_at(NetTick(tick)).tick,
                &[HitSample {
                    id: entity_id(target),
                    pose: scene_pose(&t),
                    parts: &parts,
                }],
            )
            .unwrap();
    }

    // A shooter on the Z axis aims at head height through x = 3.5: the target was there at view
    // tick 3.5, not at the present tick 9.
    let ray = Ray {
        origin: Vec3::new(3.5, 1.6, -10.0),
        direction: Vec3::Z,
    };
    let ray = hit_ray(&ray, 50.0).unwrap();
    let then = hit_time(NetTickFrac(3.5)).unwrap();
    let hit = history.raycast(then, ray, |_| true).unwrap().unwrap();
    assert_eq!(net_id(hit.id), Some(target));
    assert_eq!(hit.tag, 1);
    assert!((hit.distance - 9.7).abs() < 1.0e-4, "{}", hit.distance);
    assert_eq!(
        history.raycast(hit_time_at(NetTick(9)), ray, |_| true).unwrap(),
        None
    );

    let zero = Ray {
        origin: Vec3::ZERO,
        direction: Vec3::ZERO,
    };
    assert_eq!(hit_ray(&zero, 1.0), None);
}

#[test]
fn adapter_rejects_invalid_rotations_and_overflow_sized_offsets() {
    let mut sphere = HitShape::new(HitShapeKind::Sphere { radius: 0.5 }, "body");
    sphere.offset.rotation = Quat::from_xyzw(0.0, 0.0, 0.0, 0.0);
    assert!(hit_part(&sphere, 1).is_none());
    sphere.offset.rotation = Quat::IDENTITY;
    sphere.offset.translation.x = f32::MAX;
    assert!(hit_part(&sphere, 1).is_none());
    sphere.offset.translation.x = 0.0;
    sphere.kind = HitShapeKind::Sphere { radius: f32::MAX };
    assert!(hit_part(&sphere, 1).is_none());
}
