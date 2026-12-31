// SPDX-License-Identifier: MPL-2.0
//! The v2 features of `.vehicleaudio.ron` through the model and the real mixer: boost and the turbo
//! layer, crackle and blow-off at a throttle lift, and the rate-of-change one-shots. Fixed steps, no
//! device, no wall clock.

use regia_audio::{
    Audio, AudioEmitter, AudioSettings, BoostDef, BusLayout, EmitterFrame, EmitterUpdate, ListenerFrame,
    ONE_SHOT_CAPACITY, RateTriggerDef, VehicleAudioDef, VehicleAudioInputs, VehicleAudioModel,
    VehicleEmitterEntities, VehicleEmitterSlot, VehicleOneShot, VehicleOneShotKind, VehicleSoundBank,
    VehicleVoiceMode, VehicleVoiceRole, VehicleVoiceSet, placeholder_sound,
};
use regia_core::math::Vec3;
use regia_ecs::ecs::entity::EntityIndex;
use regia_ecs::prelude::Entity;

const DT: f32 = 1.0 / 120.0;

fn inputs(rpm: f32, throttle: f32) -> VehicleAudioInputs {
    VehicleAudioInputs {
        rpm,
        throttle,
        engine_torque: 300.0 * throttle,
        ..VehicleAudioInputs::default()
    }
}

fn turbo_def() -> VehicleAudioDef {
    VehicleAudioDef::placeholder_turbo()
}

fn model(def: VehicleAudioDef) -> VehicleAudioModel {
    VehicleAudioModel::new(def, 0).expect("valid")
}

/// Steps `secs` seconds with `at(seconds)` as the inputs; returns `(seconds, shot)` in order.
fn drive(
    model: &mut VehicleAudioModel,
    secs: f32,
    at: impl Fn(f32) -> VehicleAudioInputs,
) -> Vec<(f32, VehicleOneShot)> {
    let mut queued = Vec::with_capacity(ONE_SHOT_CAPACITY);
    let mut out = Vec::new();
    for step in 0..(secs / DT).round() as usize {
        let t = step as f32 * DT;
        model.step(&at(t), DT);
        model.drain_one_shots(&mut queued);
        out.extend(queued.iter().map(|shot| (t, *shot)));
    }
    out
}

fn count(shots: &[(f32, VehicleOneShot)], kind: VehicleOneShotKind) -> usize {
    shots.iter().filter(|(_, shot)| shot.kind == kind).count()
}

/// Full throttle at 5,000 rpm for two seconds, then closed.
fn pull_and_lift(t: f32) -> VehicleAudioInputs {
    inputs(5000.0, if t < 2.0 { 1.0 } else { 0.0 })
}

#[test]
fn a_lift_at_high_rpm_crackles_and_fades_out() {
    let mut car = model(turbo_def());
    let shots = drive(&mut car, 5.0, pull_and_lift);
    let pops: Vec<f32> = shots
        .iter()
        .filter(|(_, shot)| shot.kind == VehicleOneShotKind::Crackle)
        .map(|(t, _)| *t)
        .collect();
    let fade = turbo_def().crackle.expect("on").fade_secs;
    assert!(!pops.is_empty());
    assert_eq!(car.lifts(), 1);
    assert_eq!(car.crackles_fired(), pops.len() as u64);
    assert!(
        pops.iter().all(|t| (2.0 - DT / 2.0..2.0 + fade).contains(t)),
        "only from the lift to the end of the fade: {pops:?}"
    );
}

#[test]
fn no_crackle_without_a_lift_at_low_rpm_or_after_the_throttle_opens_again() {
    let crackles = |at: &dyn Fn(f32) -> VehicleAudioInputs| {
        let mut car = model(turbo_def());
        count(&drive(&mut car, 5.0, at), VehicleOneShotKind::Crackle)
    };
    assert_eq!(crackles(&|_| inputs(5000.0, 1.0)), 0, "open throttle");
    assert_eq!(crackles(&|_| inputs(5000.0, 0.0)), 0, "never opened");
    assert_eq!(
        crackles(&|t| inputs(1500.0, if t < 2.0 { 1.0 } else { 0.0 })),
        0,
        "below min_rpm"
    );
    assert_eq!(
        crackles(&|t| inputs(5000.0, (1.0 - (t - 1.0).max(0.0) * 0.5).max(0.0))),
        0,
        "a slow release"
    );
    // The throttle opens again 0.2 s after the lift: every pop is in between.
    let mut car = model(turbo_def());
    let shots = drive(&mut car, 5.0, |t| {
        inputs(5000.0, if (2.0..2.2).contains(&t) { 0.0 } else { 1.0 })
    });
    assert!(
        shots
            .iter()
            .filter(|(_, shot)| shot.kind == VehicleOneShotKind::Crackle)
            .all(|(t, _)| *t < 2.2)
    );
}

#[test]
fn crackle_repeats_exactly_and_follows_the_seed() {
    let run = |seed: u64| {
        let mut def = turbo_def();
        def.crackle.as_mut().expect("on").seed = seed;
        let mut car = model(def);
        let shots = drive(&mut car, 6.0, |t| {
            inputs(5500.0, if t % 2.0 < 1.0 { 1.0 } else { 0.0 })
        });
        (shots, car.parameter_digest())
    };
    assert_eq!(run(3), run(3));
    assert_ne!(run(3).0, run(4).0);
}

#[test]
fn a_gear_change_is_no_lift_unless_the_definition_says_so() {
    let lifts = |on_shift: bool| {
        let mut def = turbo_def();
        def.lift.on_shift = on_shift;
        let mut car = model(def);
        drive(&mut car, 4.0, |t| {
            let shifting = (2.0..2.25).contains(&t);
            VehicleAudioInputs {
                shifting,
                upshifts: u32::from(t >= 2.0),
                ..inputs(5000.0, if shifting { 0.0 } else { 1.0 })
            }
        });
        // The throttle comes back after the cut; that is not a punch either.
        (car.lifts(), car.blow_offs_fired(), car.rate_triggers_fired())
    };
    assert_eq!(lifts(false), (0, 0, 0));
    assert_eq!(lifts(true), (1, 1, 0));
}

#[test]
fn the_blow_off_needs_boost_and_its_level_follows_it() {
    let vent = |boost: f32| {
        let mut car = model(turbo_def());
        let shots = drive(&mut car, 6.0, |t| VehicleAudioInputs {
            // The game's boost is gone the moment the throttle closes, as in a real engine.
            boost: Some(if t < 5.0 { boost } else { 0.0 }),
            ..inputs(5000.0, if t < 5.0 { 1.0 } else { 0.0 })
        });
        let hits: Vec<f32> = shots
            .iter()
            .filter(|(_, shot)| shot.kind == VehicleOneShotKind::BlowOff)
            .map(|(_, shot)| shot.amplitude)
            .collect();
        assert_eq!(car.blow_offs_fired(), hits.len() as u64);
        assert_eq!(car.lifts(), 1);
        hits
    };
    assert!(vent(0.0).is_empty());
    assert!(vent(0.29).is_empty(), "below min_boost 0.3");
    let (some, full) = (vent(0.5), vent(1.0));
    assert_eq!((some.len(), full.len()), (1, 1));
    assert!(some[0] < full[0], "{some:?} {full:?}");
    let level = 10.0_f32.powf(-8.0 / 20.0);
    assert!((full[0] - level).abs() < 0.01 * level, "{} vs {level}", full[0]);
}

#[test]
fn a_ramped_release_still_vents_the_boost_held_before_it() {
    let mut car = model(turbo_def());
    // 1 to 0 in 0.3 s; derived boost has fallen a good way when the throttle passes `lift.to`.
    drive(&mut car, 4.0, |t| {
        inputs(5000.0, (1.0 - ((t - 3.0) / 0.3).max(0.0)).max(0.0))
    });
    assert_eq!(car.blow_offs_fired(), 1);
}

#[test]
fn the_blow_off_cooldown_swallows_a_quick_second_lift() {
    let vents = |cooldown_secs: f32| {
        let mut def = turbo_def();
        def.blow_off.as_mut().expect("on").cooldown_secs = cooldown_secs;
        let mut car = model(def);
        drive(&mut car, 5.0, |t| VehicleAudioInputs {
            boost: Some(1.0),
            // Lifts at 4.0 and 4.2 s.
            ..inputs(
                5000.0,
                if (4.0..4.1).contains(&t) || t >= 4.2 {
                    0.0
                } else {
                    1.0
                },
            )
        });
        assert_eq!(car.lifts(), 2);
        car.blow_offs_fired()
    };
    assert_eq!(vents(0.4), 1);
    assert_eq!(vents(0.1), 2);
}

#[test]
fn boost_spools_with_its_own_time_constants() {
    let mut def = turbo_def();
    def.boost = BoostDef {
        spool_up_secs: 0.8,
        spool_down_secs: 0.2,
        ..BoostDef::default()
    };
    let mut car = model(def);
    let at = |boost: f32| VehicleAudioInputs {
        boost: Some(boost),
        ..inputs(5000.0, 1.0)
    };
    car.step(&at(0.0), DT);
    assert_eq!(car.params().boost, 0.0, "the first step snaps");
    drive(&mut car, 0.8, |_| at(1.0));
    let risen = car.params().boost;
    assert!(
        (risen - 0.632).abs() < 0.01,
        "1 - 1/e after spool_up_secs: {risen}"
    );
    drive(&mut car, 0.2, |_| at(0.0));
    let fallen = car.params().boost / risen;
    assert!(
        (fallen - 0.368).abs() < 0.01,
        "1/e after spool_down_secs: {fallen}"
    );
    car.step(&at(f32::NAN), DT);
    assert!(car.params().boost.is_finite());
}

#[test]
fn the_turbo_layer_follows_boost_and_the_whine_follows_rpm() {
    let voice = |model: &VehicleAudioModel, role: VehicleVoiceRole| {
        let v = model.voices().iter().find(|v| v.role == role).expect("defined");
        (v.amplitude, v.pitch)
    };
    let settled = |rpm: f32, boost: f32| {
        let mut car = model(turbo_def());
        car.settle(&VehicleAudioInputs {
            boost: Some(boost),
            ..inputs(rpm, 1.0)
        });
        (
            voice(&car, VehicleVoiceRole::Turbo),
            voice(&car, VehicleVoiceRole::Whine),
        )
    };
    let (low, whine_low) = settled(4000.0, 0.2);
    let (high, whine_high) = settled(4000.0, 0.9);
    assert!(high.0 > low.0 && high.1 > low.1, "{low:?} {high:?}");
    assert_eq!(whine_low, whine_high, "boost leaves the rpm layer alone");
    let (other_rpm, whine_other) = settled(6000.0, 0.2);
    assert_eq!(low, other_rpm, "rpm leaves the turbo layer alone");
    assert_ne!(whine_low, whine_other);
}

fn with_trigger(input: &str, rate_per_sec: f32) -> VehicleAudioDef {
    let mut def = VehicleAudioDef::placeholder();
    def.rate_triggers = vec![RateTriggerDef {
        input: input.into(),
        sound: "placeholder:punch".into(),
        gain_db: 0.0,
        rate_per_sec,
        full_rate_per_sec: 0.0,
        window_secs: 0.04,
        cooldown_secs: 0.5,
        slot: VehicleEmitterSlot::Engine,
    }];
    def
}

#[test]
fn a_throttle_punch_fires_once_and_a_gentle_throttle_never() {
    let hits = |secs_to_full: f32| {
        let mut car = model(with_trigger("throttle", 4.0));
        let shots = drive(&mut car, 3.0, |t| {
            inputs(2000.0, ((t - 0.5) / secs_to_full).clamp(0.0, 1.0))
        });
        assert_eq!(car.rate_triggers_fired(), shots.len() as u64);
        assert!(
            shots
                .iter()
                .all(|(_, s)| s.kind == VehicleOneShotKind::Rate && s.amplitude == 1.0)
        );
        shots.len()
    };
    assert_eq!(hits(0.05), 1);
    assert_eq!(hits(1.0), 0);
}

#[test]
fn every_named_input_can_be_watched() {
    // Each input jumps at one second, the others hold still.
    for (name, rate) in [
        ("throttle", 4.0),
        ("rpm", 5000.0),
        ("engine_torque", 500.0),
        ("speed", 20.0),
        ("boost", 1.0),
    ] {
        let run = |jumps: &str| {
            let mut car = model(with_trigger(name, rate));
            drive(&mut car, 2.0, |t| {
                let mut i = inputs(2000.0, 0.2);
                i.boost = Some(0.0);
                if t >= 1.0 {
                    match jumps {
                        "throttle" => i.throttle = 1.0,
                        "rpm" => i.rpm = 6000.0,
                        "engine_torque" => i.engine_torque = 400.0,
                        "speed" => i.speed = -30.0,
                        "boost" => i.boost = Some(1.0),
                        _ => {}
                    }
                }
                i
            });
            car.rate_triggers_fired()
        };
        assert_eq!(run(name), 1, "{name}");
        assert_eq!(run("none"), 0, "{name}");
        let other = if name == "rpm" { "speed" } else { "rpm" };
        assert_eq!(run(other), 0, "{name} must not hear {other}");
    }
}

#[test]
fn settling_and_the_first_step_fire_nothing() {
    let mut car = model(turbo_def());
    let mut shots = Vec::new();
    car.step(&inputs(5000.0, 1.0), DT);
    car.settle(&inputs(5000.0, 0.0));
    car.settle(&inputs(5000.0, 1.0));
    car.drain_one_shots(&mut shots);
    assert!(shots.is_empty(), "{shots:?}");
    assert_eq!((car.lifts(), car.rate_triggers_fired()), (0, 0));
}

#[test]
fn a_v1_file_drops_keys_of_v2_fields() {
    let v2 = turbo_def().to_ron().expect("writes");
    let v1 = v2.replacen("format_version: 2", "format_version: 1", 1);
    assert_ne!(v1, v2);
    let mut expected = VehicleAudioDef::placeholder();
    expected.name = turbo_def().name;
    assert_eq!(VehicleAudioDef::from_ron(&v1).expect("migrates"), expected);
    assert_eq!(VehicleAudioDef::from_ron(&v2).expect("reads back"), turbo_def());
}

#[test]
fn bad_v2_values_name_their_field() {
    let field = |edit: &dyn Fn(&mut VehicleAudioDef)| {
        let mut def = turbo_def();
        edit(&mut def);
        let error = def.validate().expect_err("out of range");
        assert_eq!(error.code(), "vehicle_audio_value");
        error.to_string()
    };
    let check = |edit: &dyn Fn(&mut VehicleAudioDef), name: &str| {
        let text = field(edit);
        assert!(text.contains(&format!("`{name}`")), "{name}: {text}");
    };
    check(&|d| d.boost.spool_up_secs = f32::NAN, "boost.spool_up_secs");
    check(&|d| d.boost.full_rpm = d.boost.from_rpm, "boost.full_rpm");
    check(
        &|d| d.turbo.as_mut().expect("the placeholder sets it").sound.clear(),
        "turbo.sound",
    );
    check(
        &|d| d.turbo.as_mut().expect("the placeholder sets it").pitch_curve = vec![(0.0, 0.0)],
        "turbo.pitch_curve[0]",
    );
    check(
        &|d| d.turbo.as_mut().expect("the placeholder sets it").slot = VehicleEmitterSlot::Wheel(0),
        "turbo.slot",
    );
    check(&|d| d.lift.to = 0.6, "lift.to");
    check(
        &|d| {
            d.crackle
                .as_mut()
                .expect("the placeholder sets it")
                .sounds
                .clear()
        },
        "crackle.sounds",
    );
    check(
        &|d| d.crackle.as_mut().expect("the placeholder sets it").sounds = vec!["a".into(); 9],
        "crackle.sounds",
    );
    check(
        &|d| d.crackle.as_mut().expect("the placeholder sets it").fade_secs = 0.0,
        "crackle.fade_secs",
    );
    check(
        &|d| d.blow_off.as_mut().expect("the placeholder sets it").full_boost = 0.1,
        "blow_off.full_boost",
    );
    check(
        &|d| d.rate_triggers[0].input = "steering".into(),
        "rate_triggers[0].input",
    );
    check(
        &|d| d.rate_triggers[0].rate_per_sec = 0.0,
        "rate_triggers[0].rate_per_sec",
    );
    check(
        &|d| d.rate_triggers = vec![d.rate_triggers[0].clone(); 9],
        "rate_triggers",
    );
}

fn entity(index: u32) -> Entity {
    Entity::from_index(EntityIndex::from_raw_u32(index).expect("a valid entity index"))
}

/// Renders five seconds of [`pull_and_lift`] through the headless mixer; stereo frames at 48 kHz.
fn render(def: VehicleAudioDef) -> (Vec<f32>, usize) {
    const TICK: f32 = 1.0 / 60.0;
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        buses: BusLayout::default_tree(),
        ..AudioSettings::default()
    });
    audio.set_listener(ListenerFrame::looking_at(Vec3::ZERO, Vec3::NEG_Z));
    let mut car = model(def);
    let bank = VehicleSoundBank::resolve(&car, |name| placeholder_sound(name).and_then(Result::ok));
    assert!(bank.missing.is_empty(), "{:?}", bank.missing);
    let entities = VehicleEmitterEntities {
        engine: entity(10),
        exhaust: entity(11),
        wheels: Vec::new(),
    };
    let emitter = AudioEmitter {
        min_distance: 2.0,
        max_distance: 200.0,
        ..AudioEmitter::default()
    };
    let at = Vec3::new(0.0, 0.0, -5.0);
    let updates: Vec<EmitterUpdate> = [entities.engine, entities.exhaust]
        .map(|entity| EmitterUpdate {
            entity,
            emitter: emitter.clone(),
            frame: EmitterFrame {
                position: at,
                ..EmitterFrame::default()
            },
        })
        .to_vec();
    audio.sync_emitter_frames(&updates, TICK, None, None, None);
    let mut voices = VehicleVoiceSet::default();
    let (mut out, mut shots, mut played) = (Vec::new(), Vec::new(), 0);
    for tick in 0..300 {
        for half in 0..2 {
            car.step(&pull_and_lift((tick * 2 + half) as f32 * DT), DT);
        }
        car.drain_one_shots(&mut shots);
        played += VehicleVoiceSet::play_one_shots(&mut audio, &shots, &bank, &emitter, |_| Some(at));
        voices.apply(
            &mut audio,
            &car,
            &bank,
            &entities,
            &emitter,
            VehicleVoiceMode::Full,
        );
        audio.sync_emitter_frames(&updates, TICK, None, None, None);
        audio.tick(f64::from(TICK));
        out.extend_from_slice(&audio.render_offline(800).expect("offline backend"));
    }
    (out, played)
}

#[test]
fn the_lift_is_heard_in_the_mix() {
    let mut quiet = turbo_def();
    quiet.turbo = None;
    quiet.crackle = None;
    quiet.blow_off = None;
    quiet.rate_triggers.clear();
    let (plain, plain_shots) = render(quiet);
    let (turbo, turbo_shots) = render(turbo_def());
    assert!(turbo.iter().all(|s| s.is_finite()));
    assert!(turbo_shots > plain_shots + 1, "{turbo_shots} vs {plain_shots}");
    // Energy of the difference, per second of the drive: the turbo layer while pulling, the
    // blow-off and the pops in the second after the lift, nothing once they are over.
    let added = |from: f32, to: f32| {
        let range = (from * 96_000.0) as usize..(to * 96_000.0) as usize;
        let sum: f64 = turbo[range.clone()]
            .iter()
            .zip(&plain[range.clone()])
            .map(|(a, b)| f64::from(a - b).powi(2))
            .sum();
        (sum / range.len() as f64).sqrt()
    };
    let (pull, lift, after) = (added(1.0, 1.9), added(2.0, 2.6), added(4.5, 5.0));
    assert!(pull > 1.0e-3, "turbo layer: {pull}");
    assert!(lift > 1.0e-3, "blow-off and crackle: {lift}");
    assert!(after < lift * 0.02, "quiet again: {after} vs {lift}");
}
