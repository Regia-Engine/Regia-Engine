// SPDX-License-Identifier: MPL-2.0
//! Motion trails, the tween key and selection sets (ADR-11447).

use regia_animation::anim_tools::{
    SelectionSets, TrailCache, TrailKey, TrailSpace, base_bits, motion_trails, motion_trails_with,
    tween_joint, tween_rotation,
};
use regia_animation::clip::{AnimationClip, JointTrack, RootMotionMode, RootMotionTrack, TrackCurve};
use regia_animation::pose::translated;
use regia_animation::skeleton::Skeleton;
use regia_core::math::{Mat4, Quat, Vec3};

/// A three-joint arm: root at the origin, elbow 0.3 m along +X, hand 0.25 m further.
fn arm() -> Skeleton {
    Skeleton::from_local_bind(
        vec!["root".into(), "elbow".into(), "hand".into()],
        vec![None, Some(0), Some(1)],
        vec![
            translated(Vec3::ZERO),
            translated(Vec3::new(0.3, 0.0, 0.0)),
            translated(Vec3::new(0.25, 0.0, 0.0)),
        ],
    )
    .expect("valid skeleton")
}

/// A 2 s clip at 30 fps (60 frames): the root slides and turns, the elbow bends, keyed every 10
/// frames.
fn swing() -> AnimationClip {
    let mut clip = AnimationClip::empty("swing", 2.0);
    clip.sample_rate = 30.0;
    let times: Vec<f32> = (0..=6).map(|k| k as f32 / 3.0).collect();
    clip.tracks.push(JointTrack {
        joint: 0,
        translations: TrackCurve::Animated {
            values: times
                .iter()
                .map(|t| Vec3::new(0.1 * t, 0.02 * (t * 4.0).sin(), -0.5 * t))
                .collect(),
            times: times.clone(),
            exact_rotation: false,
        },
        rotations: TrackCurve::Animated {
            values: times.iter().map(|t| Quat::from_rotation_y(0.4 * t)).collect(),
            times: times.clone(),
            exact_rotation: true,
        },
        scales: TrackCurve::Static(Vec3::ONE),
    });
    clip.tracks.push(JointTrack {
        joint: 1,
        translations: TrackCurve::Static(Vec3::new(0.3, 0.0, 0.0)),
        rotations: TrackCurve::Animated {
            values: times
                .iter()
                .map(|t| Quat::from_rotation_z(1.2 * (t * 2.0).sin()))
                .collect(),
            times,
            exact_rotation: false,
        },
        scales: TrackCurve::Static(Vec3::ONE),
    });
    clip
}

/// The joint position a direct evaluation gives at `time`: bind pose, the clip sampled over it,
/// forward kinematics.
fn direct(skeleton: &Skeleton, clip: &AnimationClip, joint: usize, time: f32, base: Option<Mat4>) -> Vec3 {
    let mut pose = skeleton.bind_pose_pose();
    clip.sample_pose(time, &mut pose);
    skeleton.globals(&pose, base)[joint].w_axis.truncate()
}

#[test]
fn motion_trail_matches_evaluated_pose() {
    let skeleton = arm();
    let clip = swing();
    let base = Mat4::from_rotation_translation(Quat::from_rotation_y(0.7), Vec3::new(4.0, 0.0, -2.0));
    for base in [None, Some(base)] {
        let trails = motion_trails(&skeleton, &clip, &[2, 1], 0, 59, 30.0, base).expect("trails");
        assert_eq!(trails.len(), 2);
        for trail in &trails {
            assert_eq!(trail.points.len(), 60);
            for (i, point) in trail.points.iter().enumerate() {
                assert_eq!(point.frame, i as u32);
                let time = (f64::from(point.frame) / 30.0) as f32;
                assert_eq!(point.time.to_bits(), time.to_bits());
                let expected = direct(&skeleton, &clip, trail.joint as usize, time, base);
                // Exact: the same bits as the direct evaluation.
                assert_eq!(
                    point.position.to_array().map(f32::to_bits),
                    expected.to_array().map(f32::to_bits),
                    "joint {} frame {}",
                    trail.joint,
                    point.frame
                );
                // The elbow is keyed every 10 frames; the hand has no track of its own.
                let keyed = trail.joint == 1 && point.frame.is_multiple_of(10);
                assert_eq!(point.key, keyed, "joint {} frame {}", trail.joint, point.frame);
            }
        }
    }
    let refused = [
        motion_trails(&skeleton, &clip, &[2], 10, 5, 30.0, None),
        motion_trails(&skeleton, &clip, &[9], 0, 5, 30.0, None),
        motion_trails(&skeleton, &clip, &[2], 0, 10_000, 30.0, None),
        motion_trails(&skeleton, &clip, &[2], 0, 5, 0.0, None),
    ];
    let codes: Vec<&str> = refused
        .iter()
        .map(|r| r.as_ref().err().map_or("ok", |e| e.code))
        .collect();
    assert_eq!(codes, ["bad_range", "unknown_joint", "bad_range", "bad_setting"]);
}

#[test]
fn motion_trail_invalidates_on_key_edit() {
    let skeleton = arm();
    let mut clip = swing();
    let original = clip.clone();
    let mut cache = TrailCache::default();
    let key = |revision: u64| TrailKey {
        revision,
        clip: "swing".into(),
        joints: vec![2],
        from: 0,
        to: 59,
        fps_bits: 30.0_f32.to_bits(),
        base_bits: base_bits(None),
    };
    let before = cache
        .get_or_compute(key(0), &skeleton, &clip, None)
        .expect("trail");
    let again = cache
        .get_or_compute(key(0), &skeleton, &clip, None)
        .expect("trail");
    assert_eq!(cache.computes(), 1, "an unchanged revision reuses the trail");
    assert_eq!(before, again);

    // A breakdown on the elbow at frame 15 (0.5 s, between the keys at frames 10 and 20).
    let time = 0.5;
    tween_joint(&mut clip, 1, time, 0.8).expect("tween");
    let after = cache
        .get_or_compute(key(1), &skeleton, &clip, None)
        .expect("trail");
    assert_eq!(cache.computes(), 2, "a key edit's revision evaluates again");
    let mut changed = Vec::new();
    for (a, b) in before[0].points.iter().zip(after[0].points.iter()) {
        if a.position != b.position {
            changed.push(a.frame);
        }
    }
    assert!(!changed.is_empty(), "the edit moved the trail");
    assert!(
        changed.iter().all(|f| (11..=19).contains(f)),
        "only frames between the neighbor keys move: {changed:?}"
    );

    // Undo: the clip restored, a new revision, the original trail bit for bit.
    clip = original;
    let undone = cache
        .get_or_compute(key(2), &skeleton, &clip, None)
        .expect("trail");
    assert_eq!(cache.computes(), 3);
    assert_eq!(*undone, *before);
}

#[test]
fn tween_half_is_midpoint() {
    let q0 = Quat::from_rotation_y(0.2);
    let q1 = (Quat::from_rotation_x(1.1) * Quat::from_rotation_z(-0.4)).normalize();
    let make = || {
        let mut clip = AnimationClip::empty("pose", 1.0);
        clip.tracks.push(JointTrack {
            joint: 0,
            translations: TrackCurve::Animated {
                times: vec![0.0, 1.0],
                values: vec![Vec3::ZERO, Vec3::new(2.0, -4.0, 1.0)],
                exact_rotation: false,
            },
            rotations: TrackCurve::Animated {
                times: vec![0.0, 1.0],
                values: vec![q0, q1],
                exact_rotation: false,
            },
            scales: TrackCurve::Static(Vec3::ONE),
        });
        clip
    };

    let mut clip = make();
    let keys = tween_joint(&mut clip, 0, 0.5, 0.5).expect("tween");
    let rotation = keys.rotation.expect("rotation keyed");
    let reference = q0.slerp(q1, 0.5);
    let error = (rotation - reference)
        .length()
        .min((rotation + reference).length());
    assert!(
        error < 1e-6,
        "50 % is slerp(q0, q1, 0.5): {rotation:?} vs {reference:?}"
    );
    assert_eq!(keys.translation, Some(Vec3::new(1.0, -2.0, 0.5)));
    assert_eq!(keys.scale, None, "a static channel is left alone");
    let TrackCurve::Animated { times, values, .. } = &clip.tracks[0].rotations else {
        panic!("rotations stay animated");
    };
    assert_eq!(times, &vec![0.0, 0.5, 1.0]);
    assert_eq!(values[1], rotation);

    // 120 %: past the next key along the same arc.
    let mut clip = make();
    let keys = tween_joint(&mut clip, 0, 0.5, 1.2).expect("overshoot");
    let over = keys.rotation.expect("rotation keyed");
    assert_eq!(over, tween_rotation(q0, q1, 1.2));
    let full = q0.angle_between(q1);
    assert!(
        (q0.angle_between(over) - 1.2 * full).abs() < 1e-4,
        "overshoot angle"
    );
    assert!(
        (q1.angle_between(over) - 0.2 * full).abs() < 1e-4,
        "past q1 by 20 %"
    );
    let t = keys.translation.expect("translation keyed");
    assert!((t - Vec3::new(2.4, -4.8, 1.2)).length() < 1e-6);

    // A second tween at the same time replaces the key (its neighbors are still 0 and 1 s).
    let keys = tween_joint(&mut clip, 0, 0.5, 0.0).expect("re-tween");
    assert_eq!(keys.rotation, Some(tween_rotation(q0, q1, 0.0)));
    assert_eq!(clip.tracks[0].rotations.key_count(), 3);

    // Refusals change nothing.
    let mut clip = make();
    let untouched = clip.clone();
    for (time, t, code) in [
        (0.0, 0.5, "no_neighbor_keys"),
        (0.5, 2.5, "bad_setting"),
        (f32::NAN, 0.5, "bad_setting"),
    ] {
        assert_eq!(
            tween_joint(&mut clip, 0, time, t).err().map(|e| e.code),
            Some(code)
        );
    }
    assert_eq!(
        tween_joint(&mut clip, 7, 0.5, 0.5).err().map(|e| e.code),
        Some("no_neighbor_keys")
    );
    assert_eq!(clip, untouched);
}

#[test]
fn selection_set_selects_controls() {
    let mut sets = SelectionSets::default();
    let left: Vec<String> = ["hand_l_ik", "upperarm_l", "lowerarm_l"]
        .map(String::from)
        .to_vec();
    let spine: Vec<String> = ["pelvis", "spine_01", "chest"].map(String::from).to_vec();
    sets.create("left hand", Some([255, 0, 0]), &left)
        .expect("create");
    sets.create("spine", None, &spine).expect("create");
    assert_eq!(sets.select("left hand").expect("select"), left.as_slice());
    assert_eq!(sets.select("spine").expect("select"), spine.as_slice());
    assert_eq!(sets.get("left hand").map(|s| s.color), Some([255, 0, 0]));
    let names: Vec<&str> = sets.list().iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["left hand", "spine"]);
}

#[test]
fn motion_trail_with_root_motion_pins_root_before_world_base() {
    let skeleton = arm();
    let mut clip = swing();
    clip.root_motion = Some(RootMotionTrack {
        joint: 0,
        mode: RootMotionMode::XZ,
    });
    let base = Mat4::from_translation(Vec3::new(1.0, 0.0, -3.0));
    let pinned = motion_trails_with(
        &skeleton,
        &clip,
        &[0, 2],
        0,
        59,
        30.0,
        TrailSpace {
            base: Some(base),
            pin: RootMotionMode::XZ,
        },
    )
    .expect("pinned trails");
    for (i, point) in pinned[0].points.iter().enumerate() {
        let time = (f64::from(i as u32) / 30.0) as f32;
        let mut pose = skeleton.bind_pose_pose();
        clip.sample_pose(time, &mut pose);
        clip.pin_root_in_place(&mut pose, RootMotionMode::XZ);
        let expected = skeleton.globals(&pose, Some(base))[0].w_axis.truncate();
        assert_eq!(
            point.position.to_array().map(f32::to_bits),
            expected.to_array().map(f32::to_bits),
            "pinned root frame {i}"
        );
    }
}
