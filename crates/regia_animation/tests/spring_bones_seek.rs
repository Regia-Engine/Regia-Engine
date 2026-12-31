// SPDX-License-Identifier: MPL-2.0
//! Seek-deterministic spring bones tests (ADR-15347):
//! - play-to vs direct seek-to vs reverse-scrub bitwise equality on the same platform,
//! - frame-rate independence across 30 / 60 / 144 fps (exact fractions and accumulated deltas),
//! - bounded checkpoint cache memory invariant and deterministic eviction,
//! - checkpoint restore efficiency, parameter/skeleton invalidation and non-finite timestamp safety.

use regia_animation::clip::{JointTrack, TrackCurve};
use regia_animation::prelude::*;
use regia_animation::skeleton::LocalBind;
use regia_animation::spring::{SpringChain, SpringCollider, SpringSeekConfig, SpringTuning};
use regia_animation::{ColliderShape, step_index_at};
use regia_core::math::{Quat, Vec3};
use regia_scene::Transform;

fn multi_chain_skeleton() -> Skeleton {
    // anchor (0) -> a0 (1) -> a1 (2) -> a2 (3) -> a3 (4)
    //            -> b0 (5) -> b1 (6) -> b2 (7)
    let names = ["anchor", "a0", "a1", "a2", "a3", "b0", "b1", "b2"]
        .into_iter()
        .map(String::from)
        .collect();
    let parents = vec![
        None,
        Some(0),
        Some(1),
        Some(2),
        Some(3),
        Some(0),
        Some(5),
        Some(6),
    ];
    let binds = vec![
        LocalBind::default(),
        LocalBind {
            translation: Vec3::new(0.4, 0.0, 0.0),
            ..LocalBind::default()
        },
        LocalBind {
            translation: Vec3::new(0.4, 0.0, 0.0),
            ..LocalBind::default()
        },
        LocalBind {
            translation: Vec3::new(0.4, 0.0, 0.0),
            ..LocalBind::default()
        },
        LocalBind {
            translation: Vec3::new(0.4, 0.0, 0.0),
            ..LocalBind::default()
        },
        LocalBind {
            translation: Vec3::new(-0.3, 0.2, 0.0),
            ..LocalBind::default()
        },
        LocalBind {
            translation: Vec3::new(-0.3, 0.0, 0.0),
            ..LocalBind::default()
        },
        LocalBind {
            translation: Vec3::new(-0.3, 0.0, 0.0),
            ..LocalBind::default()
        },
    ];
    Skeleton::from_local_bind(names, parents, binds).expect("valid skeleton")
}

fn swinging_clip() -> AnimationClip {
    let mut clip = AnimationClip::empty("sway", 2.0);
    clip.tracks.push(JointTrack {
        joint: 0,
        translations: TrackCurve::Animated {
            times: vec![0.0, 0.5, 1.0, 1.5, 2.0],
            values: vec![
                Vec3::new(0.0, 0.0, 0.0),
                Vec3::new(0.1, 0.3, 0.5),
                Vec3::new(-0.2, 0.0, -0.4),
                Vec3::new(0.15, -0.25, 0.35),
                Vec3::new(0.0, 0.0, 0.0),
            ],
            exact_rotation: false,
        },
        rotations: TrackCurve::Animated {
            times: vec![0.0, 0.5, 1.0, 1.5, 2.0],
            values: vec![
                Quat::IDENTITY,
                Quat::from_rotation_y(0.65),
                Quat::from_rotation_y(-0.55),
                Quat::from_rotation_z(0.4),
                Quat::IDENTITY,
            ],
            exact_rotation: false,
        },
        scales: TrackCurve::Static(Vec3::ONE),
    });
    clip
}

fn multi_chain_setup() -> SpringBoneSetup {
    SpringBoneSetup {
        step_hz: 60.0,
        chains: vec![
            SpringChain {
                name: "tail".into(),
                joints: vec!["a0".into(), "a1".into(), "a2".into(), "a3".into()],
                stiffness: 0.12,
                damping: 0.1,
                gravity_power: 9.81,
                hit_radius: 0.04,
                colliders: vec!["torso".into()],
                ..SpringChain::default()
            },
            SpringChain {
                name: "ribbon".into(),
                joints: vec!["b0".into(), "b1".into(), "b2".into()],
                stiffness: 0.25,
                damping: 0.18,
                gravity_power: 6.5,
                hit_radius: 0.03,
                colliders: vec!["torso".into(), "shoulder".into()],
                ..SpringChain::default()
            },
        ],
        colliders: vec![
            SpringCollider {
                name: "torso".into(),
                joint: "anchor".into(),
                offset: Vec3::new(0.2, -0.7, 0.0),
                shape: ColliderShape::Capsule {
                    radius: 0.2,
                    tail: Vec3::new(0.2, -1.4, 0.0),
                },
            },
            SpringCollider {
                name: "shoulder".into(),
                joint: "anchor".into(),
                offset: Vec3::new(-0.3, -0.4, 0.0),
                shape: ColliderShape::Sphere { radius: 0.18 },
            },
        ],
        ..SpringBoneSetup::default()
    }
}

fn rig_motion_at(t: f64) -> Transform {
    let tf = t as f32;
    Transform {
        translation: Vec3::new((tf * 1.7).sin() * 0.6, (tf * 0.9).cos() * 0.2, tf * 0.85),
        rotation: Quat::from_rotation_y((tf * 1.1).sin() * 0.5),
        scale: Vec3::ONE,
    }
}

fn pose_rot_bits(pose: &Pose) -> Vec<u32> {
    pose.rotations
        .iter()
        .flat_map(|q| [q.x.to_bits(), q.y.to_bits(), q.z.to_bits(), q.w.to_bits()])
        .collect()
}

fn chain_pos_bits(springs: &SpringBones) -> Vec<u32> {
    ["tail", "ribbon"]
        .into_iter()
        .flat_map(|name| springs.chain_positions(name))
        .flat_map(|v| [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()])
        .collect()
}

#[test]
fn play_to_vs_seek_to_vs_reverse_scrub_are_bit_identical() {
    let skeleton = multi_chain_skeleton();
    let clip = swinging_clip();
    let targets = [0.0_f64, 0.25, 0.731, 1.0, 1.5, 2.25];

    // 1. Reference: play forward monotonically at 60 Hz, recording snapshots at every target time.
    let mut play = SpringBones::new(multi_chain_setup());
    let mut play_refs = Vec::new();
    let mut play_pose = Pose::default();
    let mut t_idx = 0usize;
    for frame in 0..=150 {
        let t = f64::from(frame) / 60.0;
        while t_idx < targets.len() && targets[t_idx] <= t + 1e-12 {
            let target = targets[t_idx];
            play.evaluate_clip_at_time(&skeleton, &clip, true, target, rig_motion_at, &mut play_pose);
            play_refs.push((
                target,
                pose_rot_bits(&play_pose),
                chain_pos_bits(&play),
                play.state_digest(),
            ));
            t_idx += 1;
        }
        play.evaluate_clip_at_time(&skeleton, &clip, true, t, rig_motion_at, &mut play_pose);
    }
    assert_eq!(play_refs.len(), targets.len());

    // Confirm motion actually happened (not trivially stuck at bind pose).
    assert_ne!(play_refs[0].1, play_refs[3].1, "chain moved by t = 1.0");

    // 2. Cold direct seek to each target on a brand-new SpringBones instance.
    for (target, ref_rot, ref_pos, ref_digest) in &play_refs {
        let mut seek = SpringBones::new(multi_chain_setup());
        let mut seek_pose = Pose::default();
        seek.evaluate_clip_at_time(&skeleton, &clip, true, *target, rig_motion_at, &mut seek_pose);
        assert_eq!(
            &pose_rot_bits(&seek_pose),
            ref_rot,
            "cold seek to t={target} rotation bits must match play-to"
        );
        assert_eq!(
            &chain_pos_bits(&seek),
            ref_pos,
            "cold seek to t={target} chain position bits must match play-to"
        );
        assert_eq!(
            seek.state_digest(),
            *ref_digest,
            "cold seek to t={target} digest must match play-to"
        );
    }

    // 3. Play to t = 3.0, then reverse-scrub and ping-pong back across every target.
    let mut scrub = SpringBones::new(multi_chain_setup());
    let mut scrub_pose = Pose::default();
    for frame in 0..=180 {
        scrub.evaluate_clip_at_time(
            &skeleton,
            &clip,
            true,
            f64::from(frame) / 60.0,
            rig_motion_at,
            &mut scrub_pose,
        );
    }
    for (target, ref_rot, ref_pos, ref_digest) in play_refs.iter().rev() {
        scrub.evaluate_clip_at_time(&skeleton, &clip, true, *target, rig_motion_at, &mut scrub_pose);
        assert_eq!(
            &pose_rot_bits(&scrub_pose),
            ref_rot,
            "reverse scrub to t={target} rotation bits must match play-to"
        );
        assert_eq!(
            &chain_pos_bits(&scrub),
            ref_pos,
            "reverse scrub to t={target} chain position bits must match play-to"
        );
        assert_eq!(
            scrub.state_digest(),
            *ref_digest,
            "reverse scrub to t={target} digest must match play-to"
        );
    }
    // Scrub forward again across cached checkpoints.
    for (target, ref_rot, ref_pos, ref_digest) in &play_refs {
        scrub.evaluate_clip_at_time(&skeleton, &clip, true, *target, rig_motion_at, &mut scrub_pose);
        assert_eq!(&pose_rot_bits(&scrub_pose), ref_rot);
        assert_eq!(&chain_pos_bits(&scrub), ref_pos);
        assert_eq!(scrub.state_digest(), *ref_digest);
    }
}

#[test]
fn frame_rate_independence_30_60_144_is_bit_identical() {
    let skeleton = multi_chain_skeleton();
    let clip = swinging_clip();
    let check_times = [0.5_f64, 1.0, 1.5, 2.0];

    let mut runs = Vec::new();
    for fps in [30u32, 60, 144] {
        let mut springs = SpringBones::new(multi_chain_setup());
        let mut pose = Pose::default();
        let mut snapshots = Vec::new();
        let dt = 1.0 / f64::from(fps);
        let mut acc_t = 0.0_f64;
        let total_frames = fps * 2;
        for frame in 0..=total_frames {
            // Test realistic accumulated frame delta (with f64 addition rounding), not just exact fractions.
            if frame > 0 {
                acc_t += dt;
            }
            springs.evaluate_clip_at_time(&skeleton, &clip, true, acc_t, rig_motion_at, &mut pose);
            for &check in &check_times {
                if (acc_t - check).abs() < 1e-6 {
                    snapshots.push((
                        check,
                        pose_rot_bits(&pose),
                        chain_pos_bits(&springs),
                        springs.state_digest(),
                    ));
                }
            }
        }
        assert_eq!(snapshots.len(), check_times.len(), "fps={fps}");
        runs.push((fps, snapshots));
    }

    let (ref_fps, ref_snaps) = &runs[0];
    for (fps, snaps) in &runs[1..] {
        for (a, b) in ref_snaps.iter().zip(snaps.iter()) {
            assert_eq!(
                a.1, b.1,
                "rotation bits at t={} differ between {ref_fps} fps and {fps} fps",
                a.0
            );
            assert_eq!(
                a.2, b.2,
                "chain position bits at t={} differ between {ref_fps} fps and {fps} fps",
                a.0
            );
            assert_eq!(
                a.3, b.3,
                "state digest at t={} differs between {ref_fps} fps and {fps} fps",
                a.0
            );
        }
    }
}

#[test]
fn checkpoint_cache_honors_memory_bound_and_preserves_determinism() {
    let skeleton = multi_chain_skeleton();
    let clip = swinging_clip();

    // First measure one checkpoint size via an unbounded run.
    let mut probe = SpringBones::new(multi_chain_setup());
    probe.set_seek_config(SpringSeekConfig {
        checkpoint_interval: 15,
        max_cache_bytes: 1024 * 1024,
        ..SpringSeekConfig::default()
    });
    let mut pose = Pose::default();
    probe.evaluate_clip_at_time(&skeleton, &clip, true, 0.0, rig_motion_at, &mut pose);
    let one_cp_bytes = probe.bake_report().cached_bytes;
    assert!(one_cp_bytes > 0, "at least one checkpoint is cached");

    // Cap cache to ~3 checkpoints across multiple timelines and long playback.
    let budget = one_cp_bytes * 3 + 16;
    let mut bounded = SpringBones::new(multi_chain_setup());
    bounded.set_seek_config(SpringSeekConfig {
        checkpoint_interval: 10,
        max_cache_bytes: budget,
        ..SpringSeekConfig::default()
    });
    let mut ref_pose = Pose::default();
    for timeline_id in [11_u64, 22, 33] {
        for step in 0..=180 {
            let t = f64::from(step) / 60.0;
            bounded.evaluate_at_time(&skeleton, timeline_id, t, &mut pose, |sim_t, out| {
                clip.sample_pose((sim_t % 2.0) as f32, out);
                rig_motion_at(sim_t)
            });
            let report = bounded.bake_report();
            assert!(
                report.cached_bytes <= budget,
                "cached_bytes {} exceeded budget {} at timeline {timeline_id} step {step}",
                report.cached_bytes,
                budget
            );
        }
    }
    let report = bounded.bake_report();
    assert!(report.evictions > 0, "tight budget must trigger evictions");
    assert!(report.checkpoint_count <= 3, "count={}", report.checkpoint_count);

    // Even after heavy eviction, reverse-scrubbing still matches an unbounded cold run bit-for-bit.
    for &t in &[2.75_f64, 1.35, 0.45, 0.0, 2.0] {
        bounded.evaluate_at_time(&skeleton, 33, t, &mut pose, |sim_t, out| {
            clip.sample_pose((sim_t % 2.0) as f32, out);
            rig_motion_at(sim_t)
        });
        assert!(bounded.bake_report().cached_bytes <= budget);

        let mut cold = SpringBones::new(multi_chain_setup());
        cold.evaluate_at_time(&skeleton, 33, t, &mut ref_pose, |sim_t, out| {
            clip.sample_pose((sim_t % 2.0) as f32, out);
            rig_motion_at(sim_t)
        });
        assert_eq!(pose_rot_bits(&pose), pose_rot_bits(&ref_pose), "t={t}");
        assert_eq!(bounded.state_digest(), cold.state_digest(), "t={t}");
    }

    // Lowering max_cache_bytes to 0 immediately drops all cached bytes and still stays exact.
    bounded.set_seek_config(SpringSeekConfig {
        checkpoint_interval: 10,
        max_cache_bytes: 0,
        ..SpringSeekConfig::default()
    });
    assert_eq!(bounded.bake_report().cached_bytes, 0);
    assert_eq!(bounded.bake_report().checkpoint_count, 0);

    bounded.evaluate_at_time(&skeleton, 33, 1.25, &mut pose, |sim_t, out| {
        clip.sample_pose((sim_t % 2.0) as f32, out);
        rig_motion_at(sim_t)
    });
    assert_eq!(bounded.bake_report().cached_bytes, 0);
    let mut cold = SpringBones::new(multi_chain_setup());
    cold.evaluate_at_time(&skeleton, 33, 1.25, &mut ref_pose, |sim_t, out| {
        clip.sample_pose((sim_t % 2.0) as f32, out);
        rig_motion_at(sim_t)
    });
    assert_eq!(pose_rot_bits(&pose), pose_rot_bits(&ref_pose));
}

#[test]
fn checkpoint_restore_minimizes_resimulation_and_invalidates_on_edit() {
    let skeleton = multi_chain_skeleton();
    let clip = swinging_clip();
    let mut springs = SpringBones::new(multi_chain_setup());
    springs.set_seek_config(SpringSeekConfig {
        checkpoint_interval: 30,
        max_cache_bytes: 1024 * 1024,
        ..SpringSeekConfig::default()
    });

    // Bake [0, 2.0] -> populates checkpoints at 0, 30, 60, 90, 120.
    let baked = springs.bake_range(&skeleton, 7, 2.0, |sim_t, out| {
        clip.sample_pose((sim_t % 2.0) as f32, out);
        rig_motion_at(sim_t)
    });
    assert_eq!(baked.current_step, 120);
    assert_eq!(baked.checkpoint_count, 5);
    assert_eq!(baked.last_resim_steps, 120);

    // Seek back to t = 1.25 (step 75): must restore checkpoint 60 and resimulate only 15 steps.
    let mut pose = Pose::default();
    springs.evaluate_at_time(&skeleton, 7, 1.25, &mut pose, |sim_t, out| {
        clip.sample_pose((sim_t % 2.0) as f32, out);
        rig_motion_at(sim_t)
    });
    let back = springs.bake_report();
    assert_eq!(back.current_step, 75);
    assert_eq!(back.last_restored_step, Some(60));
    assert_eq!(back.last_resim_steps, 15);

    // Re-evaluating the same instant resimulates 0 steps.
    springs.evaluate_at_time(&skeleton, 7, 1.25, &mut pose, |sim_t, out| {
        clip.sample_pose((sim_t % 2.0) as f32, out);
        rig_motion_at(sim_t)
    });
    assert_eq!(springs.bake_report().last_resim_steps, 0);

    // Seek forward to t = 1.75 (step 105): restores cached checkpoint 90 (closer than live 75).
    springs.evaluate_at_time(&skeleton, 7, 1.75, &mut pose, |sim_t, out| {
        clip.sample_pose((sim_t % 2.0) as f32, out);
        rig_motion_at(sim_t)
    });
    let fwd = springs.bake_report();
    assert_eq!(fwd.last_restored_step, Some(90));
    assert_eq!(fwd.last_resim_steps, 15);

    // Editing chain stiffness must invalidate stale checkpoints and match a fresh simulation.
    springs.setup_mut().chains[0].stiffness = 0.85;
    springs.evaluate_at_time(&skeleton, 7, 1.0, &mut pose, |sim_t, out| {
        clip.sample_pose((sim_t % 2.0) as f32, out);
        rig_motion_at(sim_t)
    });
    let after_edit = springs.bake_report();
    assert_eq!(after_edit.last_restored_step, None);
    assert_eq!(after_edit.last_resim_steps, 60);

    let mut fresh_setup = multi_chain_setup();
    fresh_setup.chains[0].stiffness = 0.85;
    let mut fresh = SpringBones::new(fresh_setup);
    let mut fresh_pose = Pose::default();
    fresh.evaluate_at_time(&skeleton, 7, 1.0, &mut fresh_pose, |sim_t, out| {
        clip.sample_pose((sim_t % 2.0) as f32, out);
        rig_motion_at(sim_t)
    });
    assert_eq!(pose_rot_bits(&pose), pose_rot_bits(&fresh_pose));
    assert_eq!(springs.state_digest(), fresh.state_digest());
}

#[test]
fn non_finite_negative_and_extreme_times_clamp_deterministically() {
    let skeleton = multi_chain_skeleton();
    let clip = swinging_clip();
    let mut springs = SpringBones::new(multi_chain_setup());
    springs.set_seek_config(SpringSeekConfig {
        checkpoint_interval: 10,
        max_cache_bytes: 1024 * 1024,
        max_sim_steps: 90,
    });
    assert_eq!(step_index_at(-5.0, 60.0, 90), 0);
    assert_eq!(step_index_at(f64::NAN, 60.0, 90), 0);
    assert_eq!(step_index_at(f64::INFINITY, 60.0, 90), 0);
    assert_eq!(step_index_at(1000.0, 60.0, 90), 90);

    let mut p_zero = Pose::default();
    let mut p_neg = Pose::default();
    let mut p_nan = Pose::default();
    springs.evaluate_clip_at_time(&skeleton, &clip, true, 0.0, rig_motion_at, &mut p_zero);
    springs.evaluate_clip_at_time(&skeleton, &clip, true, -3.5, rig_motion_at, &mut p_neg);
    springs.evaluate_clip_at_time(&skeleton, &clip, true, f64::NAN, rig_motion_at, &mut p_nan);
    assert_eq!(pose_rot_bits(&p_zero), pose_rot_bits(&p_neg));
    assert_eq!(pose_rot_bits(&p_zero), pose_rot_bits(&p_nan));

    let mut p_cap_a = Pose::default();
    let mut p_cap_b = Pose::default();
    springs.evaluate_clip_at_time(&skeleton, &clip, true, 1.5, rig_motion_at, &mut p_cap_a);
    springs.evaluate_clip_at_time(&skeleton, &clip, true, 1e9, rig_motion_at, &mut p_cap_b);
    assert_eq!(pose_rot_bits(&p_cap_a), pose_rot_bits(&p_cap_b));
    assert_eq!(springs.bake_report().current_step, 90);
}

/// `multi_chain_setup` with frequency tuning, stretch and root travel on "tail" and stretch on
/// "ribbon".
fn travelling_setup() -> SpringBoneSetup {
    let mut setup = multi_chain_setup();
    setup.chains[0].tuning = Some(SpringTuning {
        frequency_hz: 3.0,
        damping_ratio: 0.25,
    });
    setup.chains[0].stretch = 0.15;
    setup.chains[0].root_travel = 0.08;
    setup.chains[1].stretch = 0.1;
    setup
}

/// Rotation, translation and simulated position bits: `state_digest` does not cover translations.
fn full_bits(springs: &SpringBones, pose: &Pose) -> Vec<u32> {
    let mut bits = pose_rot_bits(pose);
    bits.extend(
        pose.translations
            .iter()
            .flat_map(|v| [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()]),
    );
    bits.extend(chain_pos_bits(springs));
    bits
}

#[test]
fn stretch_and_root_travel_match_across_play_seek_and_scrub() {
    let skeleton = multi_chain_skeleton();
    let clip = swinging_clip();
    let targets = [0.25_f64, 0.75, 1.25, 2.0];
    let eval = |springs: &mut SpringBones, t: f64| {
        let mut pose = Pose::default();
        springs.evaluate_clip_at_time(&skeleton, &clip, true, t, rig_motion_at, &mut pose);
        (full_bits(springs, &pose), pose)
    };

    let cold: Vec<Vec<u32>> = targets
        .iter()
        .map(|&t| {
            let (bits, pose) = eval(&mut SpringBones::new(travelling_setup()), t);
            // The animation leaves a0 (the first simulated joint) and a2 at their bind translation.
            for joint in [1, 3] {
                let bind = skeleton.bind_pose[joint].translation;
                assert_ne!(pose.translations[joint], bind, "joint {joint} moves at t={t}");
            }
            bits
        })
        .collect();

    for fps in [30u32, 60, 144] {
        let mut play = SpringBones::new(travelling_setup());
        for frame in 0..=fps * 2 {
            let t = f64::from(frame) / f64::from(fps);
            let (bits, _) = eval(&mut play, t);
            if let Some(i) = targets.iter().position(|&target| (target - t).abs() < 1e-9) {
                assert!(
                    bits == cold[i],
                    "{fps} fps play differs from a cold seek at t={t}"
                );
            }
        }
    }

    // Checkpoints away from the targets: each seek restores one and simulates on from it, so the
    // root's own motion has to be part of it.
    let mut scrub = SpringBones::new(travelling_setup());
    scrub.set_seek_config(SpringSeekConfig {
        checkpoint_interval: 7,
        ..SpringSeekConfig::default()
    });
    eval(&mut scrub, 2.5);
    for (i, &t) in targets.iter().enumerate().rev() {
        let (bits, _) = eval(&mut scrub, t);
        let report = scrub.bake_report();
        assert!(report.last_restored_step.is_some_and(|step| step > 0), "t={t}");
        assert!(report.last_resim_steps > 0, "t={t}");
        assert!(bits == cold[i], "a scrub back to t={t} differs from a cold seek");
    }
}

/// One authoring change to a chain, with the name a failure reports.
type NamedEdit = (&'static str, fn(&mut SpringChain));

#[test]
fn editing_tuning_stretch_or_root_travel_invalidates_checkpoints() {
    let skeleton = multi_chain_skeleton();
    let clip = swinging_clip();
    let edits: [NamedEdit; 3] = [
        ("tuning", |c| {
            c.tuning = Some(SpringTuning {
                frequency_hz: 5.0,
                damping_ratio: 0.6,
            });
        }),
        ("stretch", |c| c.stretch = 0.3),
        ("root_travel", |c| c.root_travel = 0.03),
    ];
    for (name, edit) in edits {
        let mut edited = SpringBones::new(travelling_setup());
        let mut pose = Pose::default();
        edited.evaluate_clip_at_time(&skeleton, &clip, true, 2.0, rig_motion_at, &mut pose);
        edit(&mut edited.setup_mut().chains[0]);
        edited.evaluate_clip_at_time(&skeleton, &clip, true, 1.5, rig_motion_at, &mut pose);
        assert_eq!(edited.bake_report().last_restored_step, None, "{name}");

        let mut setup = travelling_setup();
        edit(&mut setup.chains[0]);
        let mut fresh = SpringBones::new(setup);
        let mut fresh_pose = Pose::default();
        fresh.evaluate_clip_at_time(&skeleton, &clip, true, 1.5, rig_motion_at, &mut fresh_pose);
        assert!(
            full_bits(&edited, &pose) == full_bits(&fresh, &fresh_pose),
            "{name}"
        );
    }
}

#[test]
fn a_waiting_impulse_does_not_reach_a_seek() {
    let skeleton = multi_chain_skeleton();
    let clip = swinging_clip();
    let mut plain = SpringBones::new(travelling_setup());
    let mut hit = SpringBones::new(travelling_setup());
    let mut plain_pose = Pose::default();
    let mut hit_pose = Pose::default();
    for t in [0.5_f64, 0.75] {
        plain.evaluate_clip_at_time(&skeleton, &clip, true, t, rig_motion_at, &mut plain_pose);
        hit.evaluate_clip_at_time(&skeleton, &clip, true, t, rig_motion_at, &mut hit_pose);
        assert!(
            full_bits(&plain, &plain_pose) == full_bits(&hit, &hit_pose),
            "t={t}"
        );
        assert!(hit.apply_impulse(None, Vec3::new(0.0, 4.0, 0.0)) > 0);
    }
}
