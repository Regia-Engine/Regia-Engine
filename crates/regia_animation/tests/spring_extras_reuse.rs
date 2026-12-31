// SPDX-License-Identifier: MPL-2.0
//! A chain with tuning, stretch, root travel and impulses repeats exactly and reuses its buffers.
//!
//! The buffer counter is shared by the whole process, so this test has a binary to itself.

use regia_animation::hot_count::{self, spring_buffer_allocs};
use regia_animation::pose::Pose;
use regia_animation::skeleton::LocalBind;
use regia_animation::{Skeleton, SpringBoneSetup, SpringBones, SpringChain, SpringTuning};
use regia_core::math::Vec3;
use regia_scene::Transform;

const HZ: f32 = 60.0;

/// anchor (origin) -> c0 -> c1 -> c2, each 1 m along +X of its parent.
fn rope() -> Skeleton {
    let bind = |translation| LocalBind {
        translation,
        ..LocalBind::default()
    };
    Skeleton::from_local_bind(
        ["anchor", "c0", "c1", "c2"].map(String::from).to_vec(),
        vec![None, Some(0), Some(1), Some(2)],
        vec![bind(Vec3::ZERO), bind(Vec3::X), bind(Vec3::X), bind(Vec3::X)],
    )
    .expect("skeleton")
}

fn one_bone() -> SpringChain {
    SpringChain {
        name: "bone".into(),
        joints: vec!["c0".into(), "c1".into()],
        ..SpringChain::default()
    }
}

fn tuned(frequency_hz: f32, damping_ratio: f32) -> SpringChain {
    SpringChain {
        tuning: Some(SpringTuning {
            frequency_hz,
            damping_ratio,
        }),
        ..one_bone()
    }
}

fn springs(chain: SpringChain, step_hz: f32) -> SpringBones {
    SpringBones::new(SpringBoneSetup {
        step_hz,
        chains: vec![chain],
        ..SpringBoneSetup::default()
    })
}

/// One frame over the bind pose; returns the written pose.
fn frame(springs: &mut SpringBones, skeleton: &Skeleton, rig: &Transform, delta: f32) -> Pose {
    let mut pose = skeleton.bind_pose_pose();
    springs.update(skeleton, &mut pose, rig, delta, None);
    pose
}

#[test]
fn a_run_with_every_extra_is_repeatable_and_reuses_its_buffers() {
    let _guard = hot_count::lock_for_test();
    let skeleton = rope();
    let run = || {
        let chain = SpringChain {
            joints: vec!["c0".into(), "c1".into(), "c2".into()],
            stretch: 0.2,
            root_travel: 0.1,
            gravity_power: 9.81,
            ..tuned(2.5, 0.3)
        };
        let mut springs = springs(chain, HZ);
        let mut poses = Vec::new();
        for i in 0..120 {
            let rig = Transform::from_translation(Vec3::new((i as f32 * 0.2).sin(), 0.0, 0.0));
            let before = spring_buffer_allocs();
            if i % 30 == 1 {
                assert_eq!(springs.apply_impulse(None, Vec3::new(1.0, -3.0, 0.5)), 3);
            }
            poses.push(frame(&mut springs, &skeleton, &rig, 1.0 / HZ));
            if i > 0 {
                assert_eq!(spring_buffer_allocs(), before, "frame {i} allocated");
            }
        }
        poses
    };
    for (i, (a, b)) in run().iter().zip(&run()).enumerate() {
        assert_eq!(a.translations, b.translations, "frame {i}");
        assert_eq!(a.rotations, b.rotations, "frame {i}");
    }
}
