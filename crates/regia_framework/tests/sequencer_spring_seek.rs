// SPDX-License-Identifier: MPL-2.0
//! Seek-deterministic spring bones driven by [`SequencePlayer`] (timeline scrubbing and
//! external-clock render-out): playing forward to `t`, seeking directly to `t`, reverse-scrubbing
//! back to `t`, and stepping at 30 / 60 / 144 fps all land on bit-identical joint poses and chain
//! positions.

use std::sync::Arc;
use std::time::Duration;

use regia_animation::clip::{JointTrack, TrackCurve};
use regia_animation::prelude::*;
use regia_animation::skeleton::LocalBind;
use regia_animation::spring::{SpringChain, SpringCollider};
use regia_animation::{ColliderShape, JointGlobals};
use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_framework::sequencer::{
    Binding, ClockSource, Sequence, SequenceBindings, SequenceClips, SequencePlayer, SequencerPlugin,
};
use regia_scene::Transform;

fn rope_skeleton() -> Skeleton {
    let names: Vec<String> = ["anchor", "c0", "c1", "c2", "c3"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let binds = (0..5)
        .map(|i| LocalBind {
            translation: if i == 0 { Vec3::ZERO } else { Vec3::X * 0.5 },
            ..LocalBind::default()
        })
        .collect();
    Skeleton::from_local_bind(names, vec![None, Some(0), Some(1), Some(2), Some(3)], binds)
        .expect("valid skeleton")
}

fn swinging_clip() -> AnimationClip {
    let mut clip = AnimationClip::empty("sway", 2.0);
    clip.tracks.push(JointTrack {
        joint: 0,
        translations: TrackCurve::Animated {
            times: vec![0.0, 0.5, 1.0, 1.5, 2.0],
            values: vec![
                Vec3::new(0.0, 0.0, 0.0),
                Vec3::new(0.0, 0.25, 0.4),
                Vec3::new(0.0, 0.0, -0.35),
                Vec3::new(0.0, -0.2, 0.3),
                Vec3::new(0.0, 0.0, 0.0),
            ],
            exact_rotation: false,
        },
        rotations: TrackCurve::Animated {
            times: vec![0.0, 0.5, 1.0, 1.5, 2.0],
            values: vec![
                Quat::IDENTITY,
                Quat::from_rotation_y(0.5),
                Quat::from_rotation_y(-0.6),
                Quat::from_rotation_z(0.35),
                Quat::IDENTITY,
            ],
            exact_rotation: false,
        },
        scales: TrackCurve::Static(Vec3::ONE),
    });
    clip
}

fn spring_setup() -> SpringBoneSetup {
    SpringBoneSetup {
        step_hz: 60.0,
        chains: vec![SpringChain {
            name: "tail".into(),
            joints: vec!["c0".into(), "c1".into(), "c2".into(), "c3".into()],
            stiffness: 0.12,
            damping: 0.1,
            gravity_power: 9.81,
            hit_radius: 0.04,
            colliders: vec!["body".into()],
            ..SpringChain::default()
        }],
        colliders: vec![SpringCollider {
            name: "body".into(),
            joint: "anchor".into(),
            offset: Vec3::new(0.4, -0.8, 0.0),
            shape: ColliderShape::Sphere { radius: 0.25 },
        }],
        ..SpringBoneSetup::default()
    }
}

fn test_sequence() -> Sequence {
    Sequence::from_ron(
        r#"(
            version: 5,
            name: "spring_seek_test",
            tracks: [
                (
                    name: "move_rig",
                    target: "hero",
                    property: "transform.position",
                    keys: Vec3([
                        (time: 0.0, value: (0.0, 0.0, 0.0)),
                        (time: 1.0, value: (0.0, 0.0, 1.5)),
                        (time: 2.0, value: (0.5, 0.2, 0.5)),
                    ]),
                ),
                (
                    name: "sway_clip",
                    target: "hero",
                    keys: Clip([
                        (
                            clip: "sway",
                            start: 0.0,
                            end: 2.0,
                            offset: 0.0,
                            speed: 1.0,
                            looping: true,
                            blend_in: 0.0,
                            blend_out: 0.0,
                            weight: 1.0,
                        ),
                    ]),
                ),
            ],
        )"#,
    )
    .expect("valid sequence")
}

fn build_app(step: Duration, clock: ClockSource) -> (App, Entity, Entity) {
    let mut app = App::new();
    app.add_plugins((regia_app::MinimalPlugins, AnimationPlugin, SequencerPlugin));
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(step));
    app.world_mut()
        .resource_mut::<SequenceClips>()
        .insert("sway", swinging_clip());

    let skeleton = Arc::new(rope_skeleton());
    let rig = app.world_mut().spawn(Transform::default()).id();
    let binding = regia_animation::components::spawn_skeleton(app.world_mut(), skeleton);
    app.world_mut().entity_mut(rig).insert((
        binding,
        Animator::single(AnimationClip::empty("rest", 1.0), true),
        SpringBones::new(spring_setup()),
    ));

    let mut player = SequencePlayer::new(test_sequence());
    player.clock = clock;
    player.play();
    let bindings = SequenceBindings::default().with("hero", Binding::Entity(rig));
    let player_entity = app.world_mut().spawn((player, bindings)).id();
    (app, rig, player_entity)
}

fn chain_bits(app: &App, rig: Entity) -> Vec<u32> {
    let springs = app.world().get::<SpringBones>(rig).expect("springs");
    springs
        .chain_positions("tail")
        .into_iter()
        .flat_map(|v| [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()])
        .collect()
}

fn globals_bits(app: &App, rig: Entity) -> Vec<u32> {
    let globals = &app
        .world()
        .get::<JointGlobals>(rig)
        .expect("JointGlobals")
        .globals;
    globals
        .iter()
        .flat_map(|m| m.to_cols_array())
        .map(f32::to_bits)
        .collect()
}

#[test]
fn sequencer_play_seek_and_reverse_scrub_are_bit_identical() {
    let target = 1.0_f64;

    // 1. Play forward from 0.0 to 1.0 at 60 fps using the external clock.
    let (mut play_app, play_rig, play_seq) =
        build_app(Duration::from_nanos(16_666_667), ClockSource::External);
    for frame in 0..=60 {
        let t = f64::from(frame) / 60.0;
        play_app
            .world_mut()
            .get_mut::<SequencePlayer>(play_seq)
            .expect("player")
            .set_external_time(t);
        play_app.update();
    }
    let play_chain = chain_bits(&play_app, play_rig);
    let play_globals = globals_bits(&play_app, play_rig);
    assert!(!play_chain.is_empty(), "spring chain was simulated");

    // 2. Direct seek straight to t = 1.0 (e.g. render-out starting mid-sequence).
    let (mut seek_app, seek_rig, seek_seq) =
        build_app(Duration::from_nanos(16_666_667), ClockSource::External);
    seek_app
        .world_mut()
        .get_mut::<SequencePlayer>(seek_seq)
        .expect("player")
        .set_external_time(target);
    seek_app.update();
    let seek_chain = chain_bits(&seek_app, seek_rig);
    let seek_globals = globals_bits(&seek_app, seek_rig);
    assert_eq!(
        seek_chain, play_chain,
        "direct seek to t={target} must match playing forward to t={target} bit for bit"
    );
    assert_eq!(
        seek_globals, play_globals,
        "direct seek JointGlobals must match playing forward bit for bit"
    );

    // 3. Play to t = 2.0, then reverse-scrub back to t = 1.0.
    let (mut scrub_app, scrub_rig, scrub_seq) =
        build_app(Duration::from_nanos(16_666_667), ClockSource::External);
    for frame in 0..=120 {
        let t = f64::from(frame) / 60.0;
        scrub_app
            .world_mut()
            .get_mut::<SequencePlayer>(scrub_seq)
            .expect("player")
            .set_external_time(t);
        scrub_app.update();
    }
    for &t in &[1.75_f64, 1.25, 0.5, 1.5, target] {
        scrub_app
            .world_mut()
            .get_mut::<SequencePlayer>(scrub_seq)
            .expect("player")
            .seek(t);
        scrub_app.update();
    }
    let scrub_chain = chain_bits(&scrub_app, scrub_rig);
    let scrub_globals = globals_bits(&scrub_app, scrub_rig);
    assert_eq!(
        scrub_chain, play_chain,
        "reverse scrub back to t={target} must match playing forward bit for bit"
    );
    assert_eq!(
        scrub_globals, play_globals,
        "reverse scrub JointGlobals must match playing forward bit for bit"
    );

    // 4. Paused timeline scrubbing with `seek(t)` must also match playing forward bit for bit.
    let (mut paused_app, paused_rig, paused_seq) =
        build_app(Duration::from_nanos(16_666_667), ClockSource::Gameplay);
    {
        let mut p = paused_app
            .world_mut()
            .get_mut::<SequencePlayer>(paused_seq)
            .expect("player");
        p.pause();
        p.seek(target);
    }
    paused_app.update();
    assert_eq!(
        chain_bits(&paused_app, paused_rig),
        play_chain,
        "paused seek to t={target} must match playing forward bit for bit"
    );
    assert_eq!(
        globals_bits(&paused_app, paused_rig),
        play_globals,
        "paused seek JointGlobals must match playing forward bit for bit"
    );
}

#[test]
fn sequencer_spring_bones_are_frame_rate_independent_30_60_144() {
    let mut results = Vec::new();
    for fps in [30u32, 60, 144] {
        let step = Duration::from_secs_f64(1.0 / f64::from(fps));
        let (mut app, rig, seq) = build_app(step, ClockSource::External);
        for frame in 0..=fps {
            let t = f64::from(frame) / f64::from(fps);
            app.world_mut()
                .get_mut::<SequencePlayer>(seq)
                .expect("player")
                .set_external_time(t);
            app.update();
        }
        results.push((fps, chain_bits(&app, rig), globals_bits(&app, rig)));
    }
    let (ref_fps, ref_chain, ref_globals) = &results[0];
    for (fps, chain, globals) in &results[1..] {
        assert_eq!(
            chain, ref_chain,
            "spring chain positions at {fps} fps must equal {ref_fps} fps bit for bit"
        );
        assert_eq!(
            globals, ref_globals,
            "JointGlobals at {fps} fps must equal {ref_fps} fps bit for bit"
        );
    }
}

#[test]
fn sequencer_scrub_uses_bounded_checkpoints_and_supports_no_animator_rigs() {
    use regia_animation::SpringSeekConfig;

    let (mut app, rig, seq) = build_app(Duration::from_nanos(16_666_667), ClockSource::External);
    app.world_mut()
        .get_mut::<SpringBones>(rig)
        .expect("springs")
        .set_seek_config(SpringSeekConfig {
            checkpoint_interval: 30,
            max_cache_bytes: 16 * 1024,
            ..SpringSeekConfig::default()
        });

    for frame in 0..=120 {
        let t = f64::from(frame) / 60.0;
        app.world_mut()
            .get_mut::<SequencePlayer>(seq)
            .expect("player")
            .set_external_time(t);
        app.update();
    }
    // Scrub back to t = 1.25 (step 75): should restore checkpoint 60 and resimulate 15 steps.
    app.world_mut()
        .get_mut::<SequencePlayer>(seq)
        .expect("player")
        .seek(1.25);
    app.update();
    let report = app
        .world()
        .get::<SpringBones>(rig)
        .expect("springs")
        .bake_report();
    assert_eq!(report.current_step, 75);
    assert_eq!(report.last_restored_step, Some(60));
    assert_eq!(report.last_resim_steps, 15);
    assert!(report.cached_bytes <= 16 * 1024);

    // A rig with SkinnedMesh + SpringBones and no Animator also seeks deterministically.
    let build_no_anim = || {
        let mut app = App::new();
        app.add_plugins((regia_app::MinimalPlugins, SequencerPlugin));
        app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
            Duration::from_nanos(16_666_667),
        ));
        app.world_mut()
            .resource_mut::<SequenceClips>()
            .insert("sway", swinging_clip());
        let skeleton = Arc::new(rope_skeleton());
        let rig = app.world_mut().spawn(Transform::default()).id();
        let binding = regia_animation::components::spawn_skeleton(app.world_mut(), skeleton);
        let joints = binding.joints.clone();
        app.world_mut()
            .entity_mut(rig)
            .insert((binding, SpringBones::new(spring_setup())));
        let mut player = SequencePlayer::new(test_sequence());
        player.clock = ClockSource::External;
        player.play();
        let bindings = SequenceBindings::default().with("hero", Binding::Entity(rig));
        let seq = app.world_mut().spawn((player, bindings)).id();
        (app, rig, seq, joints)
    };

    let (mut play_app, play_rig, play_seq, play_joints) = build_no_anim();
    for frame in 0..=60 {
        play_app
            .world_mut()
            .get_mut::<SequencePlayer>(play_seq)
            .expect("player")
            .set_external_time(f64::from(frame) / 60.0);
        play_app.update();
    }
    let (mut seek_app, seek_rig, seek_seq, seek_joints) = build_no_anim();
    seek_app
        .world_mut()
        .get_mut::<SequencePlayer>(seek_seq)
        .expect("player")
        .set_external_time(1.0);
    seek_app.update();

    assert_eq!(chain_bits(&play_app, play_rig), chain_bits(&seek_app, seek_rig));
    for (&ja, &jb) in play_joints.iter().zip(&seek_joints) {
        let ra = play_app.world().get::<Transform>(ja).expect("joint a").rotation;
        let rb = seek_app.world().get::<Transform>(jb).expect("joint b").rotation;
        assert_eq!(
            [ra.x.to_bits(), ra.y.to_bits(), ra.z.to_bits(), ra.w.to_bits()],
            [rb.x.to_bits(), rb.y.to_bits(), rb.z.to_bits(), rb.w.to_bits()],
            "no-animator joint rotation must be bit-identical between play and seek"
        );
    }
}

/// A rig without an animator gets its own pose back when its clip track lets go, spring joints
/// included: what the springs wrote is the sequence's pose, not a move by something else.
#[test]
fn a_no_animator_rig_with_springs_gets_its_pose_back_after_the_clip() {
    let mut app = App::new();
    app.add_plugins((regia_app::MinimalPlugins, SequencerPlugin));
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
        Duration::from_nanos(16_666_667),
    ));
    app.world_mut()
        .resource_mut::<SequenceClips>()
        .insert("sway", swinging_clip());
    let rig = app.world_mut().spawn(Transform::default()).id();
    let binding = regia_animation::components::spawn_skeleton(app.world_mut(), Arc::new(rope_skeleton()));
    let joints = binding.joints.clone();
    app.world_mut()
        .entity_mut(rig)
        .insert((binding, SpringBones::new(spring_setup())));
    let poses = |app: &App| -> Vec<Transform> {
        joints
            .iter()
            .map(|&j| *app.world().get::<Transform>(j).expect("joint"))
            .collect()
    };
    let own = poses(&app);
    let mut player = SequencePlayer::new(test_sequence());
    player.play();
    let bindings = SequenceBindings::default().with("hero", Binding::Entity(rig));
    let seq = app.world_mut().spawn((player, bindings)).id();
    for _ in 0..30 {
        app.update();
    }
    let moved = poses(&app);
    assert!(
        (1..5).any(|i| moved[i].rotation.angle_between(own[i].rotation) > 0.01),
        "the springs deflect the chain"
    );
    app.world_mut()
        .get_mut::<SequencePlayer>(seq)
        .expect("player")
        .stop();
    app.update();
    assert_eq!(poses(&app), own);
}
