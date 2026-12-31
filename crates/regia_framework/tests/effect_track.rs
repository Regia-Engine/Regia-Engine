// SPDX-License-Identifier: MPL-2.0
//! SEQ-07 integration tests: effect track kind, non-overlapping sections, deterministic scrubbing,
//! forward-play equivalence, 600-step re-simulation cap, uncapped external clock, stop modes,
//! parameter overrides / keyed input tracks, and wall-clock isolation.

use std::collections::BTreeMap;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_framework::sequencer::edit::tracks::{
    TrackEdit, TrackKind, TrackSpec, apply_track_edit, starter_track,
};
use regia_framework::sequencer::sections::{Section, SectionEdit, apply_section_edit};
use regia_framework::sequencer::{
    Channel, CurveExtrap, Ease, EffectEvalParams, EffectSection, EffectStopMode, MAX_RESIM_STEPS, ScalarKey,
    Sequence, SequenceEffects, SequencePlayer, Track, effective_seed,
};
use regia_vfx::format::{
    EmitterDef, FloatKey, InitModule, RangeDef, RenderMode, RenderModule, ShapeDef, SpawnMode, SpawnModule,
    SystemModule, UpdateModule, VFX_FORMAT_VERSION, VelocityDef, VelocityMode, VfxParamBinding, VfxParamDef,
    VfxParamValue, VfxSystemDef,
};
use regia_vfx::scene::{VfxLibrary, VfxScene};
use regia_vfx::sim::LodInput;

fn sample_effect_def() -> VfxSystemDef {
    VfxSystemDef {
        version: VFX_FORMAT_VERSION,
        name: "seq_sparks".into(),
        system: SystemModule {
            budget: 512,
            lod: None,
            bounds: None,
            parameters: vec![
                VfxParamDef {
                    name: "rate".into(),
                    default: VfxParamValue::Float(60.0),
                    range: Some(RangeDef { min: 0.0, max: 240.0 }),
                },
                VfxParamDef {
                    name: "tint".into(),
                    default: VfxParamValue::Color([1.0, 0.8, 0.2, 1.0]),
                    range: None,
                },
            ],
            param_bindings: vec![
                VfxParamBinding {
                    param: "rate".into(),
                    emitter: String::new(),
                    target: "spawn.rate".into(),
                },
                VfxParamBinding {
                    param: "tint".into(),
                    emitter: String::new(),
                    target: "init.color".into(),
                },
            ],
        },
        emitters: vec![EmitterDef {
            name: "sparks".into(),
            delay: 0.0,
            duration: None,
            spawn: SpawnModule {
                mode: SpawnMode::Rate(60.0),
                lifetime: RangeDef { min: 0.4, max: 0.8 },
                count_scale: 1.0,
            },
            init: InitModule {
                shape: ShapeDef::Point,
                velocity: VelocityDef {
                    mode: VelocityMode::Directional {
                        dir: (0.0, 1.0, 0.0),
                        spread: 25.0,
                        speed: RangeDef { min: 2.0, max: 5.0 },
                    },
                    inherit: 0.0,
                },
                size: RangeDef::from(0.25),
                rotation: RangeDef::from(0.0),
                spin: RangeDef::from(0.0),
                color: vec![regia_vfx::format::ColorKey {
                    t: 0.0,
                    color: "#ffcc33ff".into(),
                }],
            },
            update: UpdateModule {
                gravity: (0.0, -4.0, 0.0),
                drag: 0.2,
                size_over_life: vec![FloatKey { t: 0.0, v: 1.0 }, FloatKey { t: 1.0, v: 0.2 }],
                ..UpdateModule::default()
            },
            render: RenderModule {
                mode: RenderMode::Billboard,
                ..RenderModule::default()
            },
        }],
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// SEQ-07: TrackKind::Effect authoring, non-overlapping sections, distinct duplicate seeds,
/// deterministic scrub from any prior playhead (AC #6), forward-play equivalence (AC #7),
/// 600-step interactive cap vs uncapped external clock (AC #8), stop modes, parameter modulation,
/// and wall-clock isolation.
#[test]
fn seq07_effect_track_kind_and_deterministic_scrub() {
    // 1. TrackKind::Effect exists and authors a Channel::Effect track.
    assert_eq!(TrackKind::parse("effect"), Some(TrackKind::Effect));
    assert_eq!(TrackKind::Effect.name(), "effect");
    assert!(!TrackKind::Effect.needs_binding());
    assert!(TrackKind::Effect.needs_asset());

    let mut missing_asset = TrackSpec::new(TrackKind::Effect, "sparks", "");
    assert_eq!(
        starter_track(&missing_asset).expect_err("asset required").code,
        "seq_track_needs_asset"
    );
    missing_asset.asset = "seq_sparks".into();
    missing_asset.time = 0.0;
    missing_asset.end = 30.0;
    let mut track = starter_track(&missing_asset).expect("effect track");
    assert!(matches!(track.keys, Channel::Effect(_)));

    // 2. Section editing: overlap refusal, touching endpoints allowed, distinct duplicate seed,
    // explicit seed pinning, and parameter overrides.
    assert_eq!(
        apply_section_edit(
            &mut track.keys,
            SectionEdit::Add(Section::Effect(EffectSection::new("seq_sparks", 5.0, 10.0)))
        )
        .expect_err("overlapping section refused")
        .code,
        "seq_section_overlap"
    );
    apply_section_edit(&mut track.keys, SectionEdit::TrimEnd { index: 0, end: 4.0 }).expect("trim to 4s");
    // Touching endpoint [4.0, 8.0) is allowed.
    let dup = apply_section_edit(&mut track.keys, SectionEdit::Duplicate { index: 0, start: 4.0 })
        .expect("duplicate at touching start")
        .expect("new section index");
    assert_eq!(dup, 1);

    // Derived seeds differ for section 0 vs section 1 (duplicate).
    let Channel::Effect(ref secs) = track.keys else {
        unreachable!();
    };
    let s0 = effective_seed(&[0, 0], &track.name, secs[0].seed);
    let s1 = effective_seed(&[0, 1], &track.name, secs[1].seed);
    assert_ne!(s0, s1, "duplicated section derives a different seed");

    // Explicit seed pinning overrides derived seed.
    apply_section_edit(
        &mut track.keys,
        SectionEdit::EffectSeed {
            index: 0,
            seed: 0xCAFE_1234,
        },
    )
    .expect("pin explicit seed");
    let Channel::Effect(ref secs) = track.keys else {
        unreachable!();
    };
    assert_eq!(effective_seed(&[0, 0], &track.name, secs[0].seed), 0xCAFE_1234);

    // Removing section 1 and extending section 0 back to [0.0, 30.0) for scrub tests.
    apply_section_edit(&mut track.keys, SectionEdit::Remove { index: 1 }).expect("remove dup");
    apply_section_edit(&mut track.keys, SectionEdit::TrimEnd { index: 0, end: 30.0 }).expect("extend to 30s");

    let mut sequence = Sequence {
        fps: 30.0,
        ..Sequence::default()
    };
    apply_track_edit(&mut sequence, TrackEdit::Add { at: None, track }).expect("add effect track");

    let def = sample_effect_def();
    let player = Entity::from_bits(77);
    let eval_at = |fx: &mut SequenceEffects, time: f64, uncapped: bool, stop_mode: EffectStopMode| {
        let params = EffectEvalParams {
            player,
            sequence: &sequence,
            library: None,
            time,
            rate: 30.0,
            uncapped,
            stop_mode,
        };
        fx.evaluate(
            &params,
            |name| (name == "seq_sparks").then(|| def.clone()),
            |_| (Vec3::ZERO, Vec3::Z),
            None,
        )
    };
    let render = |fx: &SequenceEffects| -> Vec<u8> {
        fx.render_section_rgba(
            player,
            &[0, 0],
            (64, 64),
            Vec3::new(0.0, 2.0, 6.0),
            Vec3::new(0.0, 1.0, 0.0),
            45f32.to_radians(),
        )
        .expect("rendered particles")
    };

    // 3. Acceptance #6: jumping to t = 1.5 s from t = 0, from t = 3.0, and from t = 1.49 gives
    // three identical rendered frames (image hash), state hashes, and live particle counts.
    let mut fx = SequenceEffects::default();
    eval_at(&mut fx, 0.0, false, EffectStopMode::ClearImmediately);
    let st_from_0 = eval_at(&mut fx, 1.5, false, EffectStopMode::ClearImmediately);
    let img_from_0 = render(&fx);
    assert_eq!(st_from_0.len(), 1);
    assert!(
        st_from_0[0].live_particles > 0,
        "effect must have live particles at 1.5s"
    );
    assert!(!st_from_0[0].capped);

    eval_at(&mut fx, 3.0, false, EffectStopMode::ClearImmediately);
    let st_from_3 = eval_at(&mut fx, 1.5, false, EffectStopMode::ClearImmediately);
    let img_from_3 = render(&fx);

    eval_at(&mut fx, 1.49, false, EffectStopMode::ClearImmediately);
    let st_from_149 = eval_at(&mut fx, 1.5, false, EffectStopMode::ClearImmediately);
    let img_from_149 = render(&fx);

    assert_eq!(st_from_0[0].live_particles, st_from_3[0].live_particles);
    assert_eq!(st_from_0[0].live_particles, st_from_149[0].live_particles);
    assert_eq!(st_from_0[0].state_hash, st_from_3[0].state_hash);
    assert_eq!(st_from_0[0].state_hash, st_from_149[0].state_hash);
    assert_eq!(fnv1a64(&img_from_0), fnv1a64(&img_from_3));
    assert_eq!(fnv1a64(&img_from_0), fnv1a64(&img_from_149));
    assert_eq!(img_from_0, img_from_3);
    assert_eq!(img_from_0, img_from_149);

    // 4. Acceptance #7: continuous forward play from 0 to 1.5 s yields the exact same frame and
    // particle count as jumping directly to 1.5 s.
    let mut fx_forward = SequenceEffects::default();
    for step in 0..=45 {
        let t = f64::from(step) / 30.0;
        eval_at(&mut fx_forward, t, false, EffectStopMode::ClearImmediately);
    }
    let forward_status = fx_forward.sections(player);
    assert_eq!(forward_status.len(), 1);
    assert_eq!(forward_status[0].live_particles, st_from_0[0].live_particles);
    assert_eq!(forward_status[0].state_hash, st_from_0[0].state_hash);
    assert_eq!(render(&fx_forward), img_from_0);

    // 5. Re-simulation cap (600 steps) interactively vs uncapped external clock (Acceptance #8).
    assert_eq!(MAX_RESIM_STEPS, 600);
    let mut fx_cap = SequenceEffects::default();
    let st_cap_a = eval_at(&mut fx_cap, 25.0, false, EffectStopMode::ClearImmediately);
    assert!(
        st_cap_a[0].capped,
        "750 steps > 600 must flag capped interactively"
    );
    assert!(st_cap_a[0].live_particles > 0);
    eval_at(&mut fx_cap, 0.0, false, EffectStopMode::ClearImmediately);
    let st_cap_b = eval_at(&mut fx_cap, 25.0, false, EffectStopMode::ClearImmediately);
    assert!(st_cap_b[0].capped);
    assert_eq!(st_cap_a[0].state_hash, st_cap_b[0].state_hash);
    assert_eq!(st_cap_a[0].live_particles, st_cap_b[0].live_particles);

    let mut fx_render_a = SequenceEffects::default();
    let st_uncap_a = eval_at(&mut fx_render_a, 25.0, true, EffectStopMode::ClearImmediately);
    let img_uncap_a = render(&fx_render_a);
    assert!(!st_uncap_a[0].capped, "render-out (uncapped) is never capped");
    let mut fx_render_b = SequenceEffects::default();
    let st_uncap_b = eval_at(&mut fx_render_b, 25.0, true, EffectStopMode::ClearImmediately);
    let img_uncap_b = render(&fx_render_b);
    assert_eq!(st_uncap_a[0].state_hash, st_uncap_b[0].state_hash);
    assert_eq!(img_uncap_a, img_uncap_b);

    // 6. Outside sections: ClearImmediately clears immediately; StopSpawning tails out live particles.
    let mut short_seq = Sequence {
        fps: 30.0,
        length: Some(4.0),
        tracks: vec![Track {
            name: "burst".into(),
            target: "emitter".into(),
            property: String::new(),
            keys: Channel::Effect(vec![EffectSection::new("seq_sparks", 0.5, 1.5)]),
            enabled: true,
            locked: false,
            folder: None,
            pre_extrap: CurveExtrap::Hold,
            post_extrap: CurveExtrap::Hold,
        }],
        ..Sequence::default()
    };
    let mut fx_clear = SequenceEffects::default();
    let eval_short = |fx: &mut SequenceEffects, seq: &Sequence, time: f64, mode: EffectStopMode| {
        let params = EffectEvalParams {
            player,
            sequence: seq,
            library: None,
            time,
            rate: 30.0,
            uncapped: false,
            stop_mode: mode,
        };
        fx.evaluate(
            &params,
            |name| (name == "seq_sparks").then(|| def.clone()),
            |_| (Vec3::ZERO, Vec3::Z),
            None,
        )
    };
    assert!(eval_short(&mut fx_clear, &short_seq, 0.2, EffectStopMode::ClearImmediately).is_empty());
    let active_st = eval_short(&mut fx_clear, &short_seq, 1.2, EffectStopMode::ClearImmediately);
    assert!(active_st[0].live_particles > 0);
    assert!(eval_short(&mut fx_clear, &short_seq, 1.6, EffectStopMode::ClearImmediately).is_empty());

    // StopSpawning keeps existing particles alive just after section end, then decays to 0.
    let mut fx_stop = SequenceEffects::default();
    let active_stop = eval_short(&mut fx_stop, &short_seq, 1.4, EffectStopMode::StopSpawning);
    assert!(active_stop[0].live_particles > 0);
    let tail_st = eval_short(&mut fx_stop, &short_seq, 1.55, EffectStopMode::StopSpawning);
    assert_eq!(tail_st.len(), 1);
    assert!(
        tail_st[0].live_particles > 0,
        "live particles finish their lifetimes under StopSpawning"
    );
    let finished_st = eval_short(&mut fx_stop, &short_seq, 3.0, EffectStopMode::StopSpawning);
    assert!(finished_st.is_empty(), "all particles expired after max lifetime");

    // 7. Keyed effect-input track (`vfx.param.rate`) sampled per step modulates output deterministically.
    short_seq.tracks.push(Track {
        name: "rate_drive".into(),
        target: "emitter".into(),
        property: "vfx.param.rate".into(),
        keys: Channel::Float(vec![
            ScalarKey::new(0.5, 180.0, Ease::Linear),
            ScalarKey::new(1.5, 180.0, Ease::Linear),
        ]),
        enabled: true,
        locked: false,
        folder: None,
        pre_extrap: CurveExtrap::Hold,
        post_extrap: CurveExtrap::Hold,
    });
    let mut fx_mod = SequenceEffects::default();
    let st_mod = eval_short(&mut fx_mod, &short_seq, 1.2, EffectStopMode::ClearImmediately);
    assert!(
        st_mod[0].live_particles > active_st[0].live_particles,
        "driven spawn.rate=180 spawns more particles than default rate=60 ({} vs {})",
        st_mod[0].live_particles,
        active_st[0].live_particles
    );

    // 8. Wall-clock isolation: externally driven instances in VfxScene do not advance on VfxScene::update.
    let mut vfx_lib = VfxLibrary::new();
    vfx_lib.add(def.clone()).expect("add def");
    let mut vfx_scene = VfxScene::new(vfx_lib);
    let mut fx_scene = SequenceEffects::default();
    let params = EffectEvalParams {
        player,
        sequence: &sequence,
        library: None,
        time: 1.0,
        rate: 30.0,
        uncapped: false,
        stop_mode: EffectStopMode::ClearImmediately,
    };
    let _ = fx_scene.evaluate(
        &params,
        |name| (name == "seq_sparks").then(|| def.clone()),
        |_| (Vec3::ZERO, Vec3::Z),
        Some(&mut vfx_scene),
    );
    assert_eq!(vfx_scene.live_instances(), 1);
    let age_before = vfx_scene.instances().next().expect("inst").age();
    vfx_scene.update(
        0.5,
        &LodInput {
            camera_pos: Vec3::ZERO,
        },
        4096,
    );
    let age_after = vfx_scene.instances().next().expect("inst").age();
    assert_eq!(
        age_before, age_after,
        "sequence-driven VFX instance must not advance on wall-clock VfxScene::update"
    );

    // 9. Explicit parameter overrides via SectionEdit::EffectFloatParam / EffectColorParam round-trip.
    let mut overrides = BTreeMap::new();
    overrides.insert("rate".to_string(), 15.0);
    let mut sec = EffectSection::new("seq_sparks", 0.0, 2.0);
    sec.float_params = overrides;
    let mut ch = Channel::Effect(vec![sec]);
    apply_section_edit(
        &mut ch,
        SectionEdit::EffectColorParam {
            index: 0,
            name: "tint".into(),
            value: Some([0.1, 0.9, 0.3, 1.0]),
        },
    )
    .expect("set color param");
    let Channel::Effect(list) = ch else { unreachable!() };
    assert_eq!(list[0].color_params.get("tint"), Some(&[0.1, 0.9, 0.3, 1.0]));

    // Ensure SequencePlayer reports has_effect_sections.
    let seq_player = SequencePlayer::new(sequence);
    assert!(seq_player.has_effect_sections());
}

/// An app that syncs effect sections, with `seq_sparks` in the scene's library.
fn effect_app() -> App {
    let mut library = VfxLibrary::new();
    library.add(sample_effect_def()).expect("valid effect");
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        regia_scene::ScenePlugin,
        regia_framework::sequencer::SequencerPlugin,
    ))
    .insert_resource(VfxScene::new(library));
    app
}

/// Effect sections follow the player's own library, as its other tracks do. The global resource can
/// hold other content at the same revision.
#[test]
fn effects_in_a_sub_sequence_play_from_the_players_library() {
    use regia_framework::sequencer::{SequenceLibrary, SubSection};
    let track = |name: &str, keys: Channel| Track {
        name: name.into(),
        target: String::new(),
        property: String::new(),
        keys,
        enabled: true,
        locked: false,
        folder: None,
        pre_extrap: CurveExtrap::Hold,
        post_extrap: CurveExtrap::Hold,
    };
    let sequence = |track: Track| Sequence {
        tracks: vec![track],
        ..Sequence::default()
    };
    let effect = Channel::Effect(vec![EffectSection::new("seq_sparks", 0.0, 2.0)]);
    let mut own = SequenceLibrary::default();
    own.insert("fx", sequence(track("sparks", effect)));
    let mut app = effect_app();
    app.world_mut()
        .resource_mut::<SequenceLibrary>()
        .insert("other", Sequence::default());
    let sub = Channel::Sub(vec![SubSection::new("fx", 0.0, 2.0)]);
    let mut player = SequencePlayer::new(sequence(track("sub", sub)));
    player.set_library(&own);
    player.play();
    let player = app.world_mut().spawn(player).id();
    app.update();
    let now = app.world().get::<SequencePlayer>(player).expect("player");
    assert!(now.library().is_some_and(|l| l.get("fx").is_some()));
    let sections = app.world().resource::<SequenceEffects>().sections(player);
    assert_eq!(sections.len(), 1, "{sections:?}");
}

/// An effect on a bound entity sits where that entity is on this frame, so the sync reads the world
/// transforms after they are propagated.
#[test]
fn a_bound_effect_reads_this_frames_world_transform() {
    use regia_framework::sequencer::{Binding, SequenceBindings};
    use regia_scene::{GlobalTransform, Transform};
    let mut app = effect_app();
    let at = Vec3::new(10.0, 0.0, 0.0);
    let hand = app
        .world_mut()
        .spawn((Transform::from_translation(at), GlobalTransform::IDENTITY))
        .id();
    let mut player = SequencePlayer::new(Sequence {
        tracks: vec![Track {
            name: "sparks".into(),
            target: "hand".into(),
            property: String::new(),
            keys: Channel::Effect(vec![EffectSection::new("seq_sparks", 0.0, 2.0)]),
            enabled: true,
            locked: false,
            folder: None,
            pre_extrap: CurveExtrap::Hold,
            post_extrap: CurveExtrap::Hold,
        }],
        ..Sequence::default()
    });
    player.play();
    app.world_mut().spawn((
        player,
        SequenceBindings::default().with("hand", Binding::Entity(hand)),
    ));
    app.update();
    let origins: Vec<Vec3> = app
        .world()
        .resource::<VfxScene>()
        .instances()
        .map(regia_vfx::sim::VfxInstance::origin)
        .collect();
    assert_eq!(origins, [at]);
    // The run above can land on the right order by luck: the schedule has to fix it.
    let report = app.ambiguity_report();
    let unordered: Vec<_> = report
        .ranked()
        .into_iter()
        .filter(|(_, pair)| {
            let has = |name: &str| pair.a.contains(name) || pair.b.contains(name);
            has("sync_effects") && has("propagate_transforms")
        })
        .collect();
    assert!(unordered.is_empty(), "{unordered:?}");
}
