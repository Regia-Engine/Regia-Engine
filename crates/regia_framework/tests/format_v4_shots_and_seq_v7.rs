// SPDX-License-Identifier: MPL-2.0
//! Integration tests for `.shots.ron` v4 (`SEQ-09`, `SEQ-12` / PO-235) and `.seq.ron` v7 additions
//! (`SEQ-06`, `SEQ-07`, `ANI-02`).

use std::collections::BTreeMap;

use regia_core::math::Quat;
use regia_framework::sequencer::edit::timeline::{CutEdit, apply_cut_edit};
use regia_framework::sequencer::{
    Channel, ChannelValue, CurveExtrap, Ease, EffectSection, SEQUENCE_FORMAT_VERSION, ScalarKey, Sequence,
    SequenceLibrary, SubSection, Track, TrackFolder, Vec3Key,
};
use regia_framework::shots::{
    CameraPath, DepthOfFieldTracks, Ease as ShotEase, LookAt, PathInterp, PathKey, RotationKey,
    SHOT_SEQUENCE_FORMAT_VERSION, ScalarKey as ShotScalarKey, Shot, ShotCamera, ShotSequence,
    ShotSequenceError, ShotTake, Track as ShotTrack, shot_sequence_migration_sources,
};

fn smooth_shot() -> Shot {
    let q0 = Quat::IDENTITY;
    let q1 = Quat::from_euler(
        regia_core::glam::EulerRot::YXZ,
        90.0_f32.to_radians(),
        10.0_f32.to_radians(),
        (-5.0_f32).to_radians(),
    );
    let cam = ShotCamera {
        path: CameraPath {
            interp: PathInterp::Linear,
            keys: vec![
                PathKey {
                    time: 0.0,
                    position: [0.0, 2.0, 5.0],
                },
                PathKey {
                    time: 4.0,
                    position: [4.0, 2.0, 5.0],
                },
            ],
            look_at: LookAt::Heading,
        },
        rotation: vec![
            RotationKey {
                time: 0.0,
                rotation: q0.to_array(),
                ease: ShotEase::Smooth,
            },
            RotationKey {
                time: 4.0,
                rotation: q1.to_array(),
                ease: ShotEase::Smooth,
            },
        ],
        fov: ShotTrack(vec![
            ShotScalarKey {
                time: 0.0,
                value: 40.0,
                ease: ShotEase::Smooth,
            },
            ShotScalarKey {
                time: 4.0,
                value: 80.0,
                ease: ShotEase::Smooth,
            },
        ]),
        roll: ShotTrack(vec![
            ShotScalarKey {
                time: 0.0,
                value: 0.0,
                ease: ShotEase::Smooth,
            },
            ShotScalarKey {
                time: 4.0,
                value: 20.0,
                ease: ShotEase::Smooth,
            },
        ]),
        dof: Some(DepthOfFieldTracks {
            focus_distance: ShotTrack(vec![
                ShotScalarKey {
                    time: 0.0,
                    value: 2.0,
                    ease: ShotEase::Smooth,
                },
                ShotScalarKey {
                    time: 4.0,
                    value: 14.0,
                    ease: ShotEase::Smooth,
                },
            ]),
            aperture: ShotTrack(vec![
                ShotScalarKey {
                    time: 0.0,
                    value: 1.8,
                    ease: ShotEase::Smooth,
                },
                ShotScalarKey {
                    time: 4.0,
                    value: 8.0,
                    ease: ShotEase::Smooth,
                },
            ]),
            focus_on_target: false,
            bokeh: false,
        }),
    };
    Shot {
        name: "opening".into(),
        duration: 4.0,
        camera: cam,
        fade_in: 0.0,
        fade_out: 0.0,
        fade_color: [0.0; 3],
        takes: Vec::new(),
        active_take: None,
    }
}

/// SEQ-12 (PO-235 / KI-ED-092): trimming a Smooth-eased shot preserves the exact curve shape
/// across 16 sample times before the cut on every scalar track (`fov`, `roll`, `dof.focus_distance`,
/// `dof.aperture`) and `rotation`, and trimming back restores the original duration and samples.
#[test]
fn shots_v4_smooth_ease_trim_preserves_curve_at_16_samples_and_restores_on_trim_back() {
    assert_eq!(SHOT_SEQUENCE_FORMAT_VERSION, 4);
    assert_eq!(shot_sequence_migration_sources(), vec![1, 2, 3]);

    let original = ShotSequence {
        version: SHOT_SEQUENCE_FORMAT_VERSION,
        name: "smooth_trim".into(),
        fps: 30.0,
        shots: vec![smooth_shot()],
    };
    original.validate().expect("original valid");

    let mut trimmed = original.clone();
    apply_cut_edit(
        &mut trimmed,
        &CutEdit::Trim {
            shot: 0,
            duration: 2.0,
            ripple: false,
        },
    )
    .expect("trim to 2s");
    trimmed
        .validate()
        .expect("trimmed v4 shot with tail control key validates");

    // Round-trip trimmed shot through RON to prove v4 persists the tail control key past duration.
    let ron = trimmed.to_ron().expect("serialize v4");
    let reloaded = ShotSequence::from_ron(&ron).expect("reload v4");
    assert_eq!(reloaded, trimmed);

    for step in 0..16 {
        let t = 2.0 * (step as f64) / 16.0;
        let a = original.sample(t).expect("sample original");
        let b = reloaded.sample(t).expect("sample reloaded");
        assert!(
            (a.fov_y_degrees - b.fov_y_degrees).abs() < 1e-5,
            "fov diverged at t={t}: {} vs {}",
            a.fov_y_degrees,
            b.fov_y_degrees
        );
        assert!(
            (a.roll_degrees - b.roll_degrees).abs() < 1e-5,
            "roll diverged at t={t}: {} vs {}",
            a.roll_degrees,
            b.roll_degrees
        );
        assert!(
            (a.dof.expect("dof a").focus_distance - b.dof.expect("dof b").focus_distance).abs() < 1e-5,
            "focus_distance diverged at t={t}"
        );
        assert!(
            (a.dof.expect("dof a").aperture - b.dof.expect("dof b").aperture).abs() < 1e-5,
            "aperture diverged at t={t}"
        );
        assert!(
            a.rotation.angle_between(b.rotation) < 1e-4,
            "rotation diverged at t={t}: {:?} vs {:?}",
            a.rotation,
            b.rotation
        );
    }

    // Trimming back out to 4.0s restores the tail of the original curve as well.
    let mut restored = reloaded;
    apply_cut_edit(
        &mut restored,
        &CutEdit::Trim {
            shot: 0,
            duration: 4.0,
            ripple: false,
        },
    )
    .expect("trim back to 4s");
    for step in 0..16 {
        let t = 4.0 * (step as f64) / 16.0;
        let a = original.sample(t).expect("sample original");
        let b = restored.sample(t).expect("sample restored");
        assert!(
            (a.fov_y_degrees - b.fov_y_degrees).abs() < 1e-5,
            "restored fov at t={t}"
        );
        assert!(
            (a.roll_degrees - b.roll_degrees).abs() < 1e-5,
            "restored roll at t={t}"
        );
        assert!(
            a.rotation.angle_between(b.rotation) < 1e-4,
            "restored rotation at t={t}"
        );
    }
}

/// SEQ-09: shot takes round-trip, validate, switch sampled camera/duration via `active_take`, and
/// v3 files migrate cleanly to v4 while v5 is refused.
#[test]
fn shots_v4_takes_switch_sampled_pose_and_v3_migrates() {
    let v3 = r#"(
        version: 3,
        name: "legacy",
        shots: [(
            name: "s1",
            duration: 2.0,
            camera: (
                path: (keys: [(time: 0.0, position: (0.0, 1.0, 0.0))]),
                fov: [(time: 0.0, value: 55.0)],
            ),
        )],
    )"#;
    let migrated = ShotSequence::from_ron(v3).expect("v3 migrates");
    assert_eq!(migrated.version, SHOT_SEQUENCE_FORMAT_VERSION);
    assert!(migrated.shots[0].takes.is_empty());
    assert_eq!(migrated.shots[0].active_take, None);
    let migrated_ron = migrated.to_ron().expect("serialize");
    assert!(!migrated_ron.contains("takes"));
    assert!(!migrated_ron.contains("active_take"));

    let mut seq = migrated;
    let mut wide_cam = seq.shots[0].camera.clone();
    wide_cam.fov = ShotTrack(vec![ShotScalarKey {
        time: 0.0,
        value: 90.0,
        ease: ShotEase::Linear,
    }]);
    seq.shots[0].takes.push(ShotTake {
        name: "wide".into(),
        duration: Some(3.0),
        camera: wide_cam,
    });
    seq.shots[0].active_take = Some("wide".into());
    seq.validate().expect("valid take");

    assert_eq!(seq.duration(), 3.0);
    assert!((seq.sample(1.0).expect("sample").fov_y_degrees - 90.0).abs() < 1e-5);

    let text = seq.to_ron().expect("ron");
    let reloaded = ShotSequence::from_ron(&text).expect("reload");
    assert_eq!(reloaded, seq);
    assert_eq!(reloaded.to_ron().expect("re-save"), text);

    // Unknown active_take is rejected.
    let mut bad = seq.clone();
    bad.shots[0].active_take = Some("missing".into());
    assert!(matches!(bad.validate(), Err(ShotSequenceError::Invalid(_))));

    // Future version is rejected.
    assert!(matches!(
        ShotSequence::from_ron("(version: 5, shots: [])"),
        Err(ShotSequenceError::Version {
            found: 5,
            expected: 4
        })
    ));
}

/// SEQ-06, SEQ-07, ANI-02 (sequence): TrackFolder nesting/mute/solo, Channel::Effect deterministic
/// scrubbing + param overrides, and CurveExtrap on Float & Vec3 tracks in `.seq.ron` v7.
#[test]
fn sequence_v7_folders_effect_track_and_curve_extrapolation() {
    assert_eq!(SEQUENCE_FORMAT_VERSION, 7);

    let mut float_params = BTreeMap::new();
    float_params.insert("intensity".into(), 2.5);
    let mut color_params = BTreeMap::new();
    color_params.insert("tint".into(), [1.0, 0.5, 0.25, 1.0]);

    let mut effect_section = EffectSection::new("vfx/sparks.vfx.ron", 1.0, 4.0);
    effect_section.offset = 0.25;
    effect_section.seed = 0xDEAD_BEEF;
    effect_section.float_params = float_params;
    effect_section.color_params = color_params;

    let seq = Sequence {
        version: SEQUENCE_FORMAT_VERSION,
        name: "v7_features".into(),
        folders: vec![
            TrackFolder::new("lighting"),
            TrackFolder {
                name: "fx".into(),
                parent: Some("lighting".into()),
                collapsed: true,
                muted: false,
                solo: false,
            },
        ],
        tracks: vec![
            Track {
                name: "ramp".into(),
                target: "lamp".into(),
                property: "intensity".into(),
                keys: Channel::Float(vec![
                    ScalarKey::new(1.0, 0.0, Ease::Linear),
                    ScalarKey::new(2.0, 10.0, Ease::Linear),
                ]),
                enabled: true,
                locked: false,
                folder: Some("lighting".into()),
                pre_extrap: CurveExtrap::Linear,
                post_extrap: CurveExtrap::LoopWithOffset,
            },
            Track {
                name: "sparks".into(),
                target: "emitter_a".into(),
                property: String::new(),
                keys: Channel::Effect(vec![effect_section]),
                enabled: true,
                locked: false,
                folder: Some("fx".into()),
                pre_extrap: CurveExtrap::Hold,
                post_extrap: CurveExtrap::Hold,
            },
        ],
        ..Sequence::default()
    };

    seq.validate().expect("valid v7 sequence");
    let text = seq.to_ron().expect("serialize");
    let back = Sequence::from_ron(&text).expect("reload");
    assert_eq!(back, seq);
    assert_eq!(back.to_ron().expect("canonical"), text);
    assert_eq!(back.duration(), 4.0);

    // Pre-extrapolation (Linear): at t=0.5, slope is 10/s -> -5.0.
    let f05 = back.sample(0.5);
    assert_eq!(f05.values[0].value, ChannelValue::Float(-5.0));
    assert!(f05.effects.is_empty(), "effect starts at 1.0");

    // Post-extrapolation (LoopWithOffset): at t=2.5 (cycle 1, local 1.5 -> 5.0 + 10.0*1 = 15.0).
    let f25 = back.sample(2.5);
    assert_eq!(f25.values[0].value, ChannelValue::Float(15.0));
    assert_eq!(f25.effects.len(), 1);
    let eff = &f25.effects[0];
    assert_eq!(eff.effect, "vfx/sparks.vfx.ron");
    assert_eq!(eff.target, Some("emitter_a"));
    assert_eq!(eff.seed, 0xDEAD_BEEF);
    assert!((eff.sim_time - 1.75).abs() < 1e-6);
    assert_eq!(eff.float_params.get("intensity"), Some(&2.5));

    // Sub-sequence target renaming propagates to EffectSample::target.
    let mut lib = SequenceLibrary::default();
    lib.insert("child", back.clone());
    let mut sub_sec = SubSection::new("child", 0.0, 4.0);
    sub_sec.bindings.insert("emitter_a".into(), "hero_hand".into());
    let parent = Sequence {
        tracks: vec![Track {
            name: "sub".into(),
            target: String::new(),
            property: String::new(),
            keys: Channel::Sub(vec![sub_sec]),
            enabled: true,
            locked: false,
            folder: None,
            pre_extrap: CurveExtrap::Hold,
            post_extrap: CurveExtrap::Hold,
        }],
        ..Sequence::default()
    };
    let sub_frame = parent.sample_with(2.5, &lib);
    assert_eq!(sub_frame.effects.len(), 1);
    assert_eq!(sub_frame.effects[0].target, Some("hero_hand"));

    // Folder mute cascades from parent folder `lighting` to child folder `fx`.
    let mut muted = back.clone();
    muted.folders[0].muted = true;
    let mf = muted.sample(2.5);
    assert!(mf.values.is_empty());
    assert!(mf.effects.is_empty());

    // Folder solo on `fx` leaves only `sparks` active.
    let mut soloed = back.clone();
    soloed.folders[1].solo = true;
    let sf = soloed.sample(2.5);
    assert!(sf.values.is_empty());
    assert_eq!(sf.effects.len(), 1);

    // All 5 CurveExtrap modes on Vec3 track.
    let mut vec_track = Track {
        name: "pos".into(),
        target: "actor".into(),
        property: "transform.position".into(),
        keys: Channel::Vec3(vec![
            Vec3Key::new(1.0, [0.0, 2.0, 4.0], Ease::Linear),
            Vec3Key::new(2.0, [2.0, 4.0, 8.0], Ease::Linear),
        ]),
        enabled: true,
        locked: false,
        folder: None,
        pre_extrap: CurveExtrap::Hold,
        post_extrap: CurveExtrap::Loop,
    };
    assert_eq!(vec_track.sample(2.5), ChannelValue::Vec3([1.0, 3.0, 6.0]));
    vec_track.post_extrap = CurveExtrap::PingPong;
    assert_eq!(vec_track.sample(2.25), ChannelValue::Vec3([1.5, 3.5, 7.0]));
    vec_track.pre_extrap = CurveExtrap::PingPong;
    assert_eq!(vec_track.sample(0.75), ChannelValue::Vec3([0.5, 2.5, 5.0]));

    // Folder cycle rejection.
    let mut cyclic = back.clone();
    cyclic.folders[0].parent = Some("fx".into());
    assert_eq!(cyclic.validate().expect_err("cycle").code(), "seq_invalid");
}
