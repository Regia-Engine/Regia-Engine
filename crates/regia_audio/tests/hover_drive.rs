// SPDX-License-Identifier: MPL-2.0
//! Acceptance controls for a moving hover source and a rate-driven patch.

use regia_audio::{Audio, AudioPatch, AudioPatchDef, AudioSettings, SoundAsset, SoundClip};

fn patch_audio() -> (Audio, u64) {
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        ..Default::default()
    });
    let def = AudioPatchDef::from_ron(r#"(
        version: 4, name: "drive",
        parameters: [
            (name: "rate", min: -100.0, max: 100.0, derivative: Some("command"), smoothing_secs: 0.05),
            (name: "command", min: 0.0, max: 1.0, smoothing_secs: 0.0),
        ],
        layers: [(name: "surge", one_shot: Some((sounds: ["s"], trigger: Rising(parameter: "rate", threshold: 5.0))))],
    )"#).expect("rate declaration");
    let clip = SoundClip::new(vec![0.1; 480], 48_000).expect("clip");
    let patch = AudioPatch::from_def(def, |_| Ok(SoundAsset::from_clip(&clip))).expect("resolve");
    let id = audio.spawn_patch(patch).expect("spawn");
    (audio, id)
}

#[test]
fn rate_crossing_counts_a_slam_and_ignores_a_gentle_ramp() {
    for (ramp, expected) in [(false, 1), (true, 0)] {
        let (mut audio, id) = patch_audio();
        audio.tick(0.01);
        for step in 1..=100 {
            let command = if ramp { step as f32 / 100.0 } else { 1.0 };
            audio.patch_set_param(id, "command", command).expect("set");
            audio.tick(0.01);
            if step == 1 {
                let state = &audio.patch_state()[0];
                let rate = state.parameters[0].value;
                let reference = command / 0.01 * (1.0 - (-0.2_f32).exp());
                assert!((rate - reference).abs() < 1e-4, "{rate} vs {reference}");
            }
        }
        assert_eq!(audio.patch_state()[0].layers[0].fired, expected);
    }
}

#[test]
fn spool_reaches_one_time_constant_on_attack_and_release() {
    use regia_audio::hover_drive::{HoverDrive, HoverDriveInput};
    let mut drive = HoverDrive::default();
    let mut input = HoverDriveInput {
        energy: 1.0,
        thrust: 1.0,
        load: 0.8,
        airspeed: 30.0,
    };
    let idle = drive;
    for _ in 0..20 {
        drive.step(input, 0.2, 0.6, 0.01);
    }
    let attack = 1.0 - (-1.0_f32).exp();
    assert!((drive.spool - attack).abs() < 1e-5);
    assert!(drive.pitch > idle.pitch && drive.loudness > idle.loudness && drive.brightness > idle.brightness);
    assert!((drive.pitch - (idle.pitch + 1.5 * attack)).abs() < 1e-5);
    input.thrust = 0.0;
    for _ in 0..60 {
        drive.step(input, 0.2, 0.6, 0.01);
    }
    assert!((drive.spool - attack * (-1.0_f32).exp()).abs() < 1e-5);
}

#[test]
fn cockpit_rejects_own_doppler_and_exterior_passes_from_approaching_to_receding() {
    use regia_audio::{
        AudioEmitter, AudioPropagation, EmitterCategory, EmitterFrame, ListenerContact, ListenerCoupling,
    };
    use regia_core::math::Vec3;
    use regia_ecs::prelude::World;
    let mut world = World::new();
    let craft = world.spawn_empty().id();
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        ..Default::default()
    });
    let emitter = AudioEmitter {
        doppler_factor: 1.0,
        ..Default::default()
    };
    let source = AudioPropagation {
        vehicle: Some(craft),
        ..AudioPropagation::for_category(EmitterCategory::HullHover)
    };
    for x in [-10.0, 0.0, 10.0] {
        let frame = EmitterFrame {
            position: Vec3::new(x, 0.0, 2.0),
            velocity: Vec3::X * 60.0,
            ..Default::default()
        };
        let radial = frame.velocity.dot(-frame.position.normalize());
        let c = audio.medium().speed_of_sound;
        audio.set_listener_coupling(ListenerCoupling::default());
        let exterior = audio.solve_propagation(&frame, &emitter, &source, "World");
        let air = exterior.airborne.expect("air path");
        assert!(!exterior.bypass && (air.pitch_ratio - c / (c - radial)).abs() < 1e-5);
        assert!(x * air.pan > 0.0 || (x == 0.0 && air.pan == 0.0));
        audio.set_listener_coupling(ListenerCoupling {
            vehicle: Some(craft),
            contact: ListenerContact::Vehicle,
            ..Default::default()
        });
        let cabin = audio.solve_propagation(&frame, &emitter, &source, "World");
        assert!(cabin.bypass);
        let path = cabin.airborne.expect("hull path");
        assert_eq!((path.pitch_ratio, path.delay_secs), (1.0, 0.0));
    }
}

#[test]
fn rendered_attached_loop_has_the_predicted_pass_by_and_direct_cockpit_pitch() {
    use regia_audio::{AudioEmitter, EmitterFrame, ListenerContact, ListenerCoupling};
    use regia_core::math::Vec3;
    use regia_ecs::prelude::World;

    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        ..Default::default()
    });
    let craft = World::new().spawn_empty().id();
    let clip = SoundClip::new(
        (0..48_000)
            .map(|i| 0.2 * (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin())
            .collect::<Vec<_>>(),
        48_000,
    )
    .expect("tone");
    let def = AudioPatchDef::from_ron(
        r#"(version: 3, name: "motor", bus: Some("World"),
        parameters: [], layers: [(name: "hum", sound: Some("tone"))])"#,
    )
    .expect("patch");
    let patch = AudioPatch::from_def(def, |_| Ok(SoundAsset::from_clip(&clip))).expect("resolved");
    let emitter = AudioEmitter {
        doppler_factor: 1.0,
        min_distance: 5.0,
        max_distance: 300.0,
        ..Default::default()
    };
    let pose = |x| EmitterFrame {
        position: Vec3::new(x, 0.0, 1.0),
        velocity: Vec3::X * 65.0,
        ..Default::default()
    };
    let id = audio
        .spawn_attached_patch(patch, craft, pose(-8.0), emitter)
        .expect("attached");
    for (x, seated) in [(-8.0, false), (8.0, false), (8.0, true)] {
        audio.set_listener_coupling(ListenerCoupling {
            vehicle: seated.then_some(craft),
            contact: if seated {
                ListenerContact::Vehicle
            } else {
                ListenerContact::None
            },
            ..Default::default()
        });
        let frame = pose(x);
        audio.step_attached_patch(id, frame, &[], 0.01);
        audio.tick(0.01);
        let _ = audio.render_offline(8192).expect("settle the control tweens");
        let frames = audio.render_offline(24_000).expect("stereo");
        let (mut power, mut crossings, mut last) = ([0.0; 2], 0, 0.0);
        for &[left, right] in frames.as_chunks::<2>().0 {
            power[0] += left * left;
            power[1] += right * right;
            let mono = left + right;
            crossings += usize::from(last <= 0.0 && mono > 0.0);
            last = mono;
        }
        let c = audio.medium().speed_of_sound;
        let radial = frame.velocity.dot(-frame.position.normalize());
        let ratio = if seated { 1.0 } else { c / (c - radial) };
        let measured = crossings as f32 * 2.0;
        assert!(
            (measured - 440.0 * ratio).abs() < 3.0,
            "{measured} Hz, expected {} Hz",
            440.0 * ratio
        );
        assert!(
            if x < 0.0 {
                power[0] > power[1]
            } else {
                power[1] > power[0]
            },
            "{power:?}"
        );
    }
}

#[test]
fn rate_graph_rejects_cycles_missing_sources_and_old_version_labels() {
    let header = r#"(version: 4, name: "bad", layers: [], parameters: ["#;
    for decl in [
        r#"(name: "r", min: -1.0, max: 1.0, derivative: Some("missing"))"#,
        r#"(name: "r", min: -1.0, max: 1.0, derivative: Some("r"))"#,
        r#"(name: "r", min: -1.0, max: 1.0, derivative: Some("s")), (name: "s", min: -1.0, max: 1.0, derivative: Some("r"))"#,
    ] {
        let source = format!("{header}{decl}])");
        let def = AudioPatchDef::from_ron(&source).expect("syntax");
        assert!(AudioPatch::from_def(def, |_| panic!("no sounds")).is_err());
        assert!(AudioPatchDef::from_ron(&source.replace("version: 4", "version: 3")).is_err());
    }
}

#[test]
fn cabin_air_own_body_and_exterior_use_distinct_paths_on_an_airless_level() {
    use regia_audio::{
        AudioEmitter, AudioInteriorVolume, AudioMedium, AudioPropagation, EmitterFrame, InteriorFrame,
        ListenerContact, ListenerCoupling, MediumKind, PathClass,
    };
    use regia_core::math::{Quat, Vec3};
    use regia_ecs::prelude::World;
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        ..Default::default()
    });
    let craft = World::new().spawn_empty().id();
    audio.set_medium(AudioMedium::airless());
    audio.set_interiors(vec![InteriorFrame {
        entity: craft,
        center: Vec3::ZERO,
        rotation: Quat::IDENTITY,
        volume: AudioInteriorVolume {
            half_extents: Vec3::splat(2.0),
            ..Default::default()
        },
    }]);
    let emitter = AudioEmitter {
        doppler_factor: 1.0,
        ..Default::default()
    };
    let mut frame = EmitterFrame {
        position: Vec3::X,
        velocity: -Vec3::X * 30.0,
        ..Default::default()
    };
    let source = AudioPropagation {
        vehicle: Some(craft),
        ..Default::default()
    };
    let cabin = audio.solve_propagation(&frame, &emitter, &source, "World");
    assert_eq!(cabin.air, Some(MediumKind::Interior));
    assert!(cabin.airborne.expect("cabin air").pitch_ratio > 1.0);
    audio.set_listener_coupling(ListenerCoupling {
        vehicle: Some(craft),
        contact: ListenerContact::Vehicle,
        ..Default::default()
    });
    let own = audio.solve_propagation(&frame, &emitter, &source, "World");
    assert!(own.bypass);
    assert_eq!(own.airborne.expect("own hull").pitch_ratio, 1.0);
    audio.set_listener_coupling(ListenerCoupling::default());
    let body = AudioPropagation {
        class: PathClass::Body,
        ..Default::default()
    };
    assert_eq!(
        audio
            .solve_propagation(&frame, &emitter, &body, "World")
            .airborne
            .expect("body path")
            .pitch_ratio,
        1.0
    );
    frame.position = Vec3::X * 3.0;
    assert!(
        audio
            .solve_propagation(&frame, &emitter, &source, "World")
            .airborne
            .is_none()
    );
}

#[test]
fn rate_chains_are_signed_and_use_the_smoothed_source_at_each_fixed_step() {
    use regia_audio::{AudioEmitter, EmitterFrame};
    use regia_ecs::prelude::World;
    let text = r#"(version: 4, name: "rates", layers: [], parameters: [
        (name: "acceleration", min: -1000.0, max: 1000.0, derivative: Some("rate"), smoothing_secs: 0.1),
        (name: "rate", min: -50.0, max: 50.0, derivative: Some("command"), smoothing_secs: 0.05),
        (name: "command", min: 0.0, max: 1.0, smoothing_secs: 0.1),
    ])"#;
    let trace = || {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..Default::default()
        });
        let def = AudioPatchDef::from_ron(text).expect("definition");
        let patch = AudioPatch::from_def(def, |_| panic!("no layers")).expect("acyclic graph");
        let entity = World::new().spawn_empty().id();
        let id = audio
            .spawn_attached_patch(patch, entity, EmitterFrame::default(), AudioEmitter::default())
            .expect("spawn");
        assert!(audio.patch_set_param(id, "rate", 3.0).is_err());
        let mut trace = Vec::new();
        let mut before = [0.0_f64; 3];
        for (tick, command) in [1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0].into_iter().enumerate() {
            audio.step_attached_patch(id, EmitterFrame::default(), &[("command", command)], 0.02);
            let p = &audio.patch_state()[0].parameters;
            let values = [p[0].value, p[1].value, p[2].value];
            let rate = before[1]
                + (1.0 - (-0.4_f64).exp()) * ((f64::from(values[2]) - before[2]) / 0.02 - before[1]);
            let acceleration = before[0]
                + (1.0 - (-0.2_f64).exp()) * ((f64::from(values[1]) - before[1]) / 0.02 - before[0]);
            assert!((f64::from(values[0]) - acceleration).abs() < 1e-4);
            assert!((f64::from(values[1]) - rate).abs() < 1e-5);
            if tick == 0 {
                assert!((values[2] - 0.2).abs() < 1e-5);
            }
            before = values.map(f64::from);
            trace.push(values.map(f32::to_bits));
        }
        assert!(before[1] < 0.0);
        trace
    };
    assert_eq!(trace(), trace());
}
