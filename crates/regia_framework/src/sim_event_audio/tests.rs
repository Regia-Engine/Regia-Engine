// SPDX-License-Identifier: MPL-2.0
//! End-to-end integration tests for [`super::SimEventAudioPlugin`] (ADR-15931).

use std::sync::Arc;
use std::time::Duration;

use regia_app::prelude::*;
use regia_audio::sim_sounds::{CoolingTickSpec, FireSoundSpec, SimEventKind, SimEventRecord};
use regia_audio::{
    Audio, AudioListener, AudioPlugin, AudioSettings, CueEntry, SoundAsset, SoundAssets, SoundClip, SoundCue,
};
use regia_core::math::Vec3;
use regia_core::math::wake::{WakeBody, WakeShape};
use regia_render::foliage_dynamics::{
    ClusterGroupBounds, FoliageClock, FoliageDynamics, FoliageDynamicsPlugin, FoliagePlantModel,
    MAX_WIND_SAMPLES, NO_PARENT, PlantBone, PlantCylinder, PlantDynamics, PlantMode, PlantRuntimeParams,
    VertexBinding, perpendicular_axes,
};
use regia_scene::weather::SceneWind;
use regia_scene::{GlobalTransform, Transform};
use regia_vfx::crash::{CrashTier, FireSize, crash_ground_fire};
use regia_vfx::format::{RangeDef, SystemModule, VfxParamDef, VfxParamValue, VfxSystemDef};
use regia_vfx::inputs::EffectInputState;
use regia_vfx::{FireLight, FireLightInstance, FireLights, VfxMedium, VfxScene};

use crate::bird::{Bird, BirdFlock, BirdPlugin, BirdSpec};
use crate::camera::{CameraDirector, CameraRig};
use crate::camera_body::{CameraBody, CameraBodyPlugin};
use crate::effect_input_drive::EffectInputDrive;
use crate::ground_shock::GroundShock;
use crate::shock_shake::{BlastShock, ShockShake, ShockShakePlugin, ShockShakeSchedule};

use super::*;

fn make_tone_clip(freq_hz: f32, samples: usize) -> SoundClip {
    let rate = 48_000u32;
    let pcm: Vec<f32> = (0..samples)
        .map(|i| {
            let t = i as f32 / rate as f32;
            0.25 * (std::f32::consts::TAU * freq_hz * t).sin()
        })
        .collect();
    SoundClip::new(pcm, rate).expect("valid tone clip")
}

fn register_test_audio_bank(app: &mut App) {
    let clip = make_tone_clip(440.0, 2400);
    let asset = SoundAsset::from_clip(&clip);
    {
        let mut sounds = app.world_mut().resource_mut::<SoundAssets>();
        sounds.add("fire_roar", asset.clone());
    }
    let mut audio = app.world_mut().resource_mut::<Audio>();
    for cue_name in [
        "fire_crackle",
        "metal_cool_tick",
        "air_wake_whoosh",
        "creature_startle",
        "bird_startle",
        "shock_blast",
        "shock_seismic",
        "shock_airblast",
        "limb_creak",
    ] {
        audio.register_cue(SoundCue::new(
            cue_name,
            vec![CueEntry {
                asset: asset.clone(),
                weight: 1.0,
            }],
        ));
    }
}

fn headless_sim_app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.insert_resource(FixedTime::default());
    app.insert_resource(AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    app.add_plugins((MinimalPlugins, AudioPlugin, SimEventAudioPlugin));
    register_test_audio_bank(&mut app);
    app.world_mut().spawn((
        AudioListener::default(),
        Transform::default(),
        GlobalTransform::IDENTITY,
    ));
    app
}

fn test_plant_model() -> PlantDynamics {
    let nb = 4usize;
    let nk = 6usize;
    let ns = nb.min(MAX_WIND_SAMPLES);
    let (a0, _) = perpendicular_axes([0.0, 1.0, 0.0]);
    let bones = (0..nb)
        .map(|b| {
            let y0 = 0.6 * b as f32;
            PlantBone {
                parent: if b == 0 { NO_PARENT } else { (b - 1) as u16 },
                pivot: [0.0, y0, 0.0],
                tip: [0.0, y0 + 0.6, 0.0],
                axis0: a0.map(|c| c as f32),
                radius_m: 0.06,
                capsule_radius_m: 0.1,
                mass_kg: (1.5 - 0.15 * b as f32).max(0.2),
                stiffness: 350.0,
                drag_area_m2: 0.25 + 0.1 * b as f32,
                center_of_pressure: [0.0, y0 + 0.3, 0.0],
                section_modulus_m3: 2.0e-5,
                sample: ((b * ns) / nb) as u8,
                depth: b as u8,
            }
        })
        .collect();
    let modes = (0..nk)
        .map(|k| PlantMode {
            omega: std::f32::consts::TAU * (0.7 + 1.1 * k as f32),
            zeta: 0.08 + 0.01 * k as f32,
            participation: [0.35 / (k + 1) as f32, 0.0, 0.25 / (k + 1) as f32],
        })
        .collect();
    let mut angle_shapes = Vec::new();
    let mut displacement_shapes = Vec::new();
    for k in 0..nk {
        for b in 0..nb {
            let phi = [0.45 / (k + 1) as f32, 0.15 / (k + 1) as f32];
            angle_shapes.push(phi);
            let h = 0.6 * (b + 1) as f32;
            displacement_shapes.push([h * phi[0], 0.0, h * phi[1]]);
        }
    }
    let wind_projections: Vec<[f32; 3]> = (0..nk)
        .flat_map(|k| {
            (0..ns).map(move |s| {
                let w = 0.9 * (s + 1) as f32 / (k + 1) as f32;
                [w, 0.0, 0.3 * w]
            })
        })
        .collect();
    let height = 0.6 * nb as f32;
    PlantDynamics {
        preset: "broadleaf_tree".into(),
        params: PlantRuntimeParams {
            drag_coefficient: 1.0,
            reconfiguration_exponent: -0.4,
            leaf_width_m: 0.05,
            alpha_max_rad: 1.2,
            modulus_of_rupture_pa: 4.0e7,
            breakable: false,
        },
        bones,
        total_mass_kg: 4.0,
        cylinder: PlantCylinder {
            base: [0.0; 3],
            radius: 0.6,
            height,
        },
        sample_points: (0..ns)
            .map(|s| [0.0, (s as f32 + 0.5) * (height / ns as f32), 0.0])
            .collect(),
        modes,
        angle_shapes,
        displacement_shapes,
        wind_projections,
        residual: vec![[[2.0e-3, 0.0, 0.0], [0.0, 0.0, 2.0e-3]]; nb * ns],
        cluster_groups: ClusterGroupBounds::default(),
        binding: (0..nb)
            .map(|b| VertexBinding {
                bone: b as u16,
                parent_weight: if b == 0 { 0 } else { 96 },
            })
            .collect(),
    }
}

#[test]
fn fire_emitter_binds_to_vfx_instance_size_and_airspeed() {
    let mut app = headless_sim_app();
    let medium = VfxMedium::earth();
    let mut library = regia_vfx::scene::VfxLibrary::new();
    library
        .add(crash_ground_fire(FireSize::Small, CrashTier::Full, &medium))
        .expect("small fire");
    library
        .add(crash_ground_fire(FireSize::Large, CrashTier::Full, &medium))
        .expect("large fire");
    let mut vfx = VfxScene::new(library);
    let small_id = vfx
        .spawn(FireSize::Small.effect(), Vec3::new(-4.0, 0.0, -4.0), Vec3::Y, 1)
        .expect("spawn small");
    let large_id = vfx
        .spawn(FireSize::Large.effect(), Vec3::new(4.0, 0.0, -4.0), Vec3::Y, 2)
        .expect("spawn large");
    app.insert_resource(vfx);
    app.insert_resource(SceneWind::manual([0.0, 0.0]));

    let e_small = app
        .world_mut()
        .spawn((
            FireSoundEmitter {
                binding: FireVfxBinding::VfxInstance {
                    instance_id: small_id,
                    size_scale: 1.0,
                },
                seed: 10,
                ..FireSoundEmitter::default()
            },
            Transform::from_translation(Vec3::new(-4.0, 0.0, -4.0)),
        ))
        .id();
    let e_large = app
        .world_mut()
        .spawn((
            FireSoundEmitter {
                binding: FireVfxBinding::VfxInstance {
                    instance_id: large_id,
                    size_scale: 1.0,
                },
                seed: 11,
                ..FireSoundEmitter::default()
            },
            Transform::from_translation(Vec3::new(4.0, 0.0, -4.0)),
        ))
        .id();

    for _ in 0..30 {
        app.update();
    }
    let state = app.world().resource::<SimEventAudioState>();
    let eval_small_calm = state.fire_eval(e_small).expect("small eval");
    let eval_large_calm = state.fire_eval(e_large).expect("large eval");
    assert!(eval_small_calm.active && eval_large_calm.active);
    assert!(
        eval_large_calm.fire_size_m > eval_small_calm.fire_size_m,
        "bound VFX size: {eval_large_calm:?} vs {eval_small_calm:?}"
    );
    assert!(eval_large_calm.roar_db > eval_small_calm.roar_db);
    assert!(eval_large_calm.roar_pitch < eval_small_calm.roar_pitch);
    assert!(eval_large_calm.crackle_hz > eval_small_calm.crackle_hz);
    assert!(state.fire_roar_playing(e_small) && state.fire_roar_playing(e_large));

    // Raise crossflow air speed across the large fire (e.g. burning body falling at 135 m/s).
    {
        let mut vfx = app.world_mut().resource_mut::<VfxScene>();
        let inst = vfx.instance_mut(large_id).expect("large inst");
        inst.set_transform(Vec3::new(4.0, 0.0, -4.0), Vec3::Y, 1.0 / 60.0);
        inst.set_transform(Vec3::new(4.0, -2.25, -4.0), Vec3::Y, 1.0 / 60.0); // 135 m/s downward
    }
    for _ in 0..30 {
        app.update();
    }
    let state = app.world().resource::<SimEventAudioState>();
    let eval_large_fast = state.fire_eval(e_large).expect("large fast eval");
    assert!(
        eval_large_fast.airspeed_m_s > 100.0,
        "airspeed tracked: {}",
        eval_large_fast.airspeed_m_s
    );
    assert!(eval_large_fast.roar_db > eval_large_calm.roar_db);
    assert!(eval_large_fast.roar_pitch > eval_large_calm.roar_pitch);
    assert!(eval_large_fast.crackle_hz > eval_large_calm.crackle_hz);
    assert!(state.stats().fire_crackles > 0);
}

#[test]
fn fire_emitter_binds_to_effect_inputs_and_fire_lights() {
    let mut app = headless_sim_app();
    let def = VfxSystemDef {
        version: 9,
        name: "burner".into(),
        system: SystemModule {
            parameters: vec![
                VfxParamDef {
                    name: "fire_size".into(),
                    default: VfxParamValue::Float(3.0),
                    range: Some(RangeDef { min: 0.0, max: 20.0 }),
                },
                VfxParamDef {
                    name: "airspeed".into(),
                    default: VfxParamValue::Float(45.0),
                    range: Some(RangeDef { min: 0.0, max: 300.0 }),
                },
            ],
            ..SystemModule::default()
        },
        emitters: Vec::new(),
    };
    let mut lights = FireLights::default();
    lights.spawn(FireLightInstance {
        position: Vec3::new(0.0, 0.0, -6.0),
        radius: 30.0,
        light: FireLight {
            base_intensity: 1.0,
            flicker_depth: 0.0,
            lifetime_frames: 600,
            ..FireLight::default()
        },
        start_frame: 0,
    });
    app.insert_resource(lights);

    let e_inputs = app
        .world_mut()
        .spawn((
            EffectInputDrive {
                state: EffectInputState::from_def(&def),
            },
            FireSoundEmitter {
                binding: FireVfxBinding::EffectInputs {
                    size_input: "fire_size".into(),
                    airspeed_input: Some("airspeed".into()),
                },
                ..FireSoundEmitter::default()
            },
            Transform::from_translation(Vec3::new(0.0, 0.0, -3.0)),
        ))
        .id();
    let e_light = app
        .world_mut()
        .spawn((
            FireSoundEmitter {
                binding: FireVfxBinding::FireLight {
                    index: 0,
                    radius_to_size: 10.0,
                },
                ..FireSoundEmitter::default()
            },
            Transform::from_translation(Vec3::new(0.0, 0.0, -6.0)),
        ))
        .id();

    app.update();
    app.update();

    let state = app.world().resource::<SimEventAudioState>();
    let ev_in = state.fire_eval(e_inputs).expect("input eval");
    assert!((ev_in.fire_size_m - 3.0).abs() < 1e-4);
    assert!((ev_in.airspeed_m_s - 45.0).abs() < 1e-4);
    let ev_light = state.fire_eval(e_light).expect("light eval");
    assert!((ev_light.fire_size_m - 3.0).abs() < 1e-3);
}

#[test]
fn cooling_metal_emitter_rate_falls_and_stops_when_cool() {
    let mut app = headless_sim_app();
    let metal = app
        .world_mut()
        .spawn((
            CoolingTickEmitter {
                spec: CoolingTickSpec {
                    ambient_temp_c: 20.0,
                    stop_temp_c: 55.0,
                    reference_temp_c: 500.0,
                    time_constant_s: 5.0,
                    ..CoolingTickSpec::default()
                },
                temperature_c: 500.0,
                auto_cool: true,
                seed: 2026,
                enabled: true,
            },
            Transform::from_translation(Vec3::new(0.0, 0.0, -4.0)),
        ))
        .id();

    let mut early_ticks = 0u64;
    let mut late_cool_ticks = 0u64;
    for frame in 0..(60 * 30) {
        app.update();
        if frame == 60 * 4 {
            early_ticks = app.world().resource::<SimEventAudioState>().cooling_ticks(metal);
        }
        if frame == 60 * 18 {
            late_cool_ticks = app.world().resource::<SimEventAudioState>().cooling_ticks(metal);
        }
    }
    let final_ticks = app.world().resource::<SimEventAudioState>().cooling_ticks(metal);
    let eval = app
        .world()
        .resource::<SimEventAudioState>()
        .cooling_eval(metal)
        .expect("cooling eval");
    assert!(
        !eval.active,
        "metal must be cool after 6 time constants: {eval:?}"
    );
    assert_eq!(eval.tick_rate_hz, 0.0);
    assert!(early_ticks > 0, "ticks fired while hot");
    assert_eq!(
        final_ticks, late_cool_ticks,
        "zero ticks fired after metal cooled below stop_temp_c"
    );
    assert!(
        app.world()
            .resource::<SimEventAudioState>()
            .stats()
            .voices_started
            > 0,
        "tick cues played audible voices"
    );
}

#[test]
fn air_wake_past_fast_body_fires_cue_and_respects_cooldown() {
    let mut app = headless_sim_app();
    let flyer = app
        .world_mut()
        .spawn((
            AirWakeSource {
                wake: WakeShape::default(),
                velocity_override: Some(Vec3::new(120.0, 0.0, 0.0)),
                enabled: true,
            },
            // Just past the listener at origin so the wake front sweeps over origin now.
            Transform::from_translation(Vec3::new(10.0, 0.0, 12.0)),
            GlobalTransform(Transform::from_translation(Vec3::new(10.0, 0.0, 12.0)).compute_affine()),
        ))
        .id();

    for _ in 0..10 {
        app.update();
        let mut t = app.world_mut().get_mut::<Transform>(flyer).expect("flyer");
        t.translation.x += 120.0 / 60.0;
        let affine = t.compute_affine();
        *app.world_mut().get_mut::<GlobalTransform>(flyer).expect("gt") = GlobalTransform(affine);
    }
    let state = app.world().resource::<SimEventAudioState>();
    assert_eq!(
        state.stats().air_wake_cues,
        1,
        "one pass fires once within cooldown window"
    );
    let rec = state
        .recent()
        .find(|r| r.kind == SimEventKind::AirWake)
        .expect("air wake record");
    assert_eq!(rec.cue, "air_wake_whoosh");
    assert!(rec.started, "air wake cue started an audible voice");
}

#[test]
fn startle_event_makes_test_creature_flee_and_plays_cue() {
    let mut app = headless_sim_app();
    let start_pos = Vec3::new(10.0, 0.0, 0.0);
    let creature = app
        .world_mut()
        .spawn((
            StartleableCreature {
                kind: "bird".into(),
                flee_speed_m_s: 15.0,
                climb_speed_m_s: 5.0,
                loudness_threshold_db: -24.0,
                ..StartleableCreature::default()
            },
            Transform::from_translation(start_pos),
            GlobalTransform(Transform::from_translation(start_pos).compute_affine()),
        ))
        .id();

    // Quiet far stimulus does not startle.
    app.world_mut().write_message(StartleStimulus {
        source_id: 1,
        position: Vec3::new(1000.0, 0.0, 0.0),
        velocity: Vec3::ZERO,
        loudness_db: -30.0,
        max_range_m: None,
    });
    app.update();
    assert!(
        !app.world()
            .get::<StartleableCreature>(creature)
            .expect("c")
            .is_fleeing()
    );

    // Loud nearby stimulus startles the creature into fleeing away from the stimulus and plays its cue.
    app.world_mut().write_message(StartleStimulus {
        source_id: 2,
        position: Vec3::new(0.0, 0.0, 0.0),
        velocity: Vec3::new(80.0, 0.0, 0.0),
        loudness_db: 12.0,
        max_range_m: None,
    });
    for _ in 0..30 {
        app.update();
    }
    let c = app
        .world()
        .get::<StartleableCreature>(creature)
        .expect("creature");
    assert!(c.is_fleeing(), "creature should be fleeing after startle");
    let new_pos = app.world().get::<Transform>(creature).expect("tf").translation;
    assert!(
        new_pos.x > start_pos.x + 5.0 && new_pos.y > start_pos.y + 1.5,
        "creature fled away and climbed: {start_pos} -> {new_pos}"
    );
    let state = app.world().resource::<SimEventAudioState>();
    assert_eq!(state.stats().startle_cues, 1);
    let rec = state
        .recent()
        .find(|r| r.kind == SimEventKind::Startle)
        .expect("startle record");
    assert_eq!(rec.cue, "bird_startle");
    assert!(rec.started, "bird_startle cue played audibly");
}

#[test]
fn startle_hook_integrates_with_adr1502_bird() {
    let mut app = headless_sim_app();
    app.add_plugins((CameraBodyPlugin, BirdPlugin));
    app.world_mut().resource_mut::<BirdFlock>().spawn(BirdSpec {
        name: "crow_1".into(),
        position: [12.0, 0.0, 0.0],
        ..BirdSpec::default()
    });
    app.update();
    // Loud stimulus next to the perched ADR-1502 bird startles it into flight and plays its cue.
    app.world_mut().write_message(StartleStimulus {
        source_id: 99,
        position: Vec3::new(0.0, 0.0, 0.0),
        velocity: Vec3::new(50.0, 0.0, 0.0),
        loudness_db: 18.0,
        max_range_m: None,
    });
    app.update();
    let mut birds = app.world_mut().query::<&Bird>();
    let bird = birds.iter(app.world()).next().expect("spawned bird");
    assert!(
        bird.sim().trigger().is_some(),
        "ADR-1502 bird triggered by startle hook"
    );
    let state = app.world().resource::<SimEventAudioState>();
    assert_eq!(state.stats().startle_cues, 1, "bird startle cue fired once");
}

#[test]
fn shock_shake_arrival_fires_cues_on_exact_arrival_fixed_step() {
    let mut app = headless_sim_app();
    app.init_resource::<CameraDirector>();
    app.add_plugins(ShockShakePlugin);
    app.world_mut()
        .spawn((CameraRig::default(), Transform::default()));

    // 343 m at 343 m/s -> 1.0 s -> arrives on fixed step 60.
    app.world_mut().write_message(BlastShock {
        position: Vec3::new(343.0, 0.0, 0.0),
        shock: ShockShake::default(),
    });
    app.world_mut()
        .resource_mut::<ShockShakeSchedule>()
        .schedule_ground(&GroundShock::default(), 343.0, 0);

    for _ in 0..60 {
        app.update();
    }
    let before = app.world().resource::<SimEventAudioState>().stats().shock_cues;
    // Seismic wave (faster than sound) has already arrived; airblast/blast arrive on step 60.
    assert!(before >= 1, "seismic wave arrived before airblast");
    let has_blast_before = app
        .world()
        .resource::<SimEventAudioState>()
        .recent()
        .any(|r| r.kind == SimEventKind::ShockShake && r.cue == "shock_blast");
    assert!(!has_blast_before, "blast cue must not arrive early");

    // Step 60: blast and airblast arrive.
    app.update();
    let state = app.world().resource::<SimEventAudioState>();
    let blast_rec = state
        .recent()
        .find(|r| r.kind == SimEventKind::ShockShake && r.cue == "shock_blast")
        .expect("shock_blast arrived on step 60");
    assert!(blast_rec.started, "shock_blast played audibly");
    assert!(
        state
            .recent()
            .any(|r| r.kind == SimEventKind::ShockShake && r.cue == "shock_airblast"),
        "shock_airblast arrived on step 60"
    );
}

#[test]
fn plant_dynamics_limb_bend_creaks_fire_above_threshold() {
    let mut app = headless_sim_app();
    app.add_plugins(FoliageDynamicsPlugin);
    app.world_mut().resource_mut::<FoliageClock>().auto_advance = true;
    app.insert_resource(SceneWind::manual([0.0, 0.0]));

    let model = Arc::new(test_plant_model());
    app.world_mut().spawn((
        FoliageDynamics::default(),
        FoliagePlantModel(model),
        Transform::from_translation(Vec3::new(0.0, 0.0, -5.0)),
        GlobalTransform(Transform::from_translation(Vec3::new(0.0, 0.0, -5.0)).compute_affine()),
    ));

    // Calm wind: below bend threshold -> zero creaks.
    for _ in 0..20 {
        app.update();
    }
    assert_eq!(
        app.world()
            .resource::<SimEventAudioState>()
            .stats()
            .limb_creak_cues,
        0,
        "calm wind must not trigger limb creaks"
    );

    // Strong gust bends limbs past bend_threshold_rad -> creak cues fire audibly.
    app.insert_resource(SceneWind::manual([45.0, 0.0]));
    for _ in 0..45 {
        app.update();
    }
    let state = app.world().resource::<SimEventAudioState>();
    assert!(
        state.stats().limb_creak_cues > 0,
        "strong wind should bend plant limbs past threshold and fire creak cues"
    );
    let rec = state
        .recent()
        .find(|r| r.kind == SimEventKind::LimbCreak)
        .expect("limb creak record");
    assert_eq!(rec.cue, "limb_creak");
    assert!(rec.started, "limb_creak played audibly");
}

#[test]
fn fixed_step_event_timing_is_deterministic_across_runs() {
    let run = || -> Vec<SimEventRecord> {
        let mut app = headless_sim_app();
        app.init_resource::<CameraDirector>();
        app.add_plugins((ShockShakePlugin, CameraBodyPlugin));
        app.world_mut()
            .spawn((CameraRig::default(), Transform::default()));
        app.world_mut().spawn((
            FireSoundEmitter {
                spec: FireSoundSpec::default(),
                fire_size_m: 2.5,
                airspeed_m_s: 30.0,
                seed: 101,
                ..FireSoundEmitter::default()
            },
            Transform::from_translation(Vec3::new(2.0, 0.0, -4.0)),
        ));
        app.world_mut().spawn((
            CoolingTickEmitter {
                spec: CoolingTickSpec {
                    time_constant_s: 8.0,
                    ..CoolingTickSpec::default()
                },
                temperature_c: 450.0,
                seed: 202,
                ..CoolingTickEmitter::default()
            },
            Transform::from_translation(Vec3::new(-2.0, 0.0, -4.0)),
        ));
        app.world_mut().spawn((
            StartleableCreature {
                seed: 303,
                ..StartleableCreature::default()
            },
            Transform::from_translation(Vec3::new(15.0, 0.0, 0.0)),
        ));
        app.world_mut().write_message(BlastShock {
            position: Vec3::new(68.6, 0.0, 0.0), // 0.2 s -> step 12
            shock: ShockShake::default(),
        });

        for frame in 0..90u64 {
            if frame == 5 {
                app.world_mut().resource_mut::<CameraBody>().drive(
                    frame as f64 / 60.0,
                    WakeBody {
                        position: Vec3::new(6.0, 0.0, 4.0),
                        velocity: Vec3::new(90.0, 0.0, 0.0),
                    },
                );
            }
            if frame == 20 {
                app.world_mut().write_message(LimbBendEvent {
                    source_id: 77,
                    bone: 2,
                    position: Vec3::new(0.0, 2.0, -5.0),
                    bend_rad: 0.32,
                    bend_rate_rad_s: 0.4,
                    stress_ratio: 0.5,
                    radius_m: 0.07,
                });
            }
            app.update();
        }
        app.world()
            .resource::<SimEventAudioState>()
            .recent()
            .cloned()
            .collect()
    };

    let a = run();
    let b = run();
    assert_eq!(
        a, b,
        "all event timings, seeds, levels, and pitches must match identically"
    );
    assert!(a.iter().any(|r| r.kind == SimEventKind::FireCrackle));
    assert!(a.iter().any(|r| r.kind == SimEventKind::CoolingTick));
    assert!(a.iter().any(|r| r.kind == SimEventKind::ShockShake));
    assert!(a.iter().any(|r| r.kind == SimEventKind::Startle));
    assert!(a.iter().any(|r| r.kind == SimEventKind::LimbCreak));
}

/// Diagnostic timing harness (no wall-clock assert): measures steady-state fixed-step cost for
/// 64 fire emitters, 64 cooling-metal emitters, 32 startleable creatures, and active event hooks.
#[test]
#[ignore]
fn bench_sim_event_audio_step_cost() {
    let mut app = headless_sim_app();
    app.init_resource::<CameraDirector>();
    app.add_plugins((ShockShakePlugin, CameraBodyPlugin));
    app.world_mut()
        .spawn((CameraRig::default(), Transform::default()));
    for i in 0..64u64 {
        app.world_mut().spawn((
            FireSoundEmitter {
                spec: FireSoundSpec::default(),
                fire_size_m: 1.5 + (i % 5) as f32 * 0.5,
                airspeed_m_s: 15.0 + (i % 7) as f32 * 5.0,
                seed: 1000 + i,
                ..FireSoundEmitter::default()
            },
            Transform::from_translation(Vec3::new((i as f32) * 1.5, 0.0, -10.0)),
        ));
        app.world_mut().spawn((
            CoolingTickEmitter {
                spec: CoolingTickSpec::default(),
                temperature_c: 450.0,
                seed: 2000 + i,
                ..CoolingTickEmitter::default()
            },
            Transform::from_translation(Vec3::new(-(i as f32) * 1.5, 0.0, -10.0)),
        ));
    }
    for i in 0..32u64 {
        app.world_mut().spawn((
            StartleableCreature {
                seed: 3000 + i,
                ..StartleableCreature::default()
            },
            Transform::from_translation(Vec3::new(20.0 + (i as f32), 0.0, 5.0)),
        ));
    }
    // Warm up voice allocations and caches.
    for _ in 0..10 {
        app.update();
    }
    let steps = 300u64;
    let t0 = std::time::Instant::now();
    for frame in 0..steps {
        if frame.is_multiple_of(30) {
            app.world_mut().write_message(LimbBendEvent {
                source_id: 900 + frame,
                bone: 1,
                position: Vec3::new(0.0, 2.0, -4.0),
                bend_rad: 0.35,
                bend_rate_rad_s: 0.5,
                stress_ratio: 0.6,
                radius_m: 0.07,
            });
        }
        app.update();
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let ms_per_step = elapsed_ms / steps as f64;
    let stats = app.world().resource::<SimEventAudioState>().stats();
    println!(
        "SIM_EVENT_AUDIO_BENCH: steps={steps} total_ms={elapsed_ms:.3} ms_per_step={ms_per_step:.4} crackles={} ticks={} creaks={}",
        stats.fire_crackles, stats.cooling_ticks, stats.limb_creak_cues
    );
}
