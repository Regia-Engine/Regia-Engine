// SPDX-License-Identifier: MPL-2.0
//! End-to-end foliage blowdown acceptance tests (ADR-15928):
//! - Shock front fractures respect [`DebrisBudget`] and spawn dynamic debris bodies.
//! - [`FoliageFractureEvent`] carries position, size, and species and routes through
//!   `DestructionFxMessage` so both [`PhysicsAudioPlugin`] (`ImpactBank`) and
//!   [`DestructionFxPlugin`] trigger break audio cues.
//! - Terrain grass flattens radially via [`GrassTramplePlugin`] and survives camera recentering.
#![cfg(feature = "client")]

use std::time::Duration;

use regia_app::TimeUpdateStrategy;
use regia_app::prelude::*;
use regia_audio::{
    AudioListener, AudioPlugin, AudioSettings, ImpactBank, ImpactBankDef, ImpactSet, SoundAsset, SoundAssets,
    SoundClip,
};
use regia_core::math::Vec3;
use regia_framework::destruction_debris::DebrisBudget;
use regia_framework::destruction_fx::{
    DESTRUCTION_FX_FORMAT_VERSION, DestructionFxPlugin, DestructionFxRow, DestructionFxState,
    DestructionFxTable,
};
use regia_framework::foliage_breaks::{
    FoliageBlowdownTotals, FoliageFractureEvent, FoliageWeatherPlugin, FoliageWeatherTotals,
};
use regia_framework::physics_audio::{PhysicsAudioPlugin, PhysicsAudioState};
use regia_physics::PhysicsPlugin;
use regia_physics::destruction::{Authority, Destruction, FxKind};
use regia_render::Camera;
use regia_render::foliage_dynamics::blowdown::{
    BlowdownForest, BlowdownSpecies, FoliageForceKind, FoliageForceSources,
};
use regia_render::foliage_dynamics::system::{FoliageClock, FoliageDynamicsPlugin};
use regia_scene::Transform;
use regia_scene::propagate::propagate_transforms;
use regia_terrain::grass::trample_run::{GrassTrample, GrassTramplePlugin};

fn synthetic_crack_clip() -> SoundAsset {
    let samples: Vec<f32> = (0..1920)
        .map(|i| {
            let t = i as f32 / 48_000.0;
            (t * 1_600.0 * std::f32::consts::TAU).sin() * (-t * 60.0).exp() * 0.6
        })
        .collect();
    SoundAsset::from_clip(&SoundClip::new(samples, 48_000).expect("clip"))
}

fn timber_impact_bank() -> (ImpactBank, SoundAssets) {
    let mut def = ImpactBankDef::default();
    let names = |p: &str| (0..3).map(|i| format!("{p}_{i}")).collect::<Vec<_>>();
    def.materials.insert(
        "wood".into(),
        ImpactSet {
            breaks: names("wood_break"),
            pitch_jitter: 0.0,
            volume_jitter_db: 0.0,
            ..ImpactSet::new(names("wood_hit"))
        },
    );
    def.materials.insert(
        "conifer".into(),
        ImpactSet {
            breaks: names("conifer_snap"),
            pitch_jitter: 0.0,
            volume_jitter_db: 0.0,
            ..ImpactSet::new(names("conifer_hit"))
        },
    );
    def.materials.insert(
        "default".into(),
        ImpactSet {
            pitch_jitter: 0.0,
            volume_jitter_db: 0.0,
            ..ImpactSet::new(names("wood_hit"))
        },
    );
    def.validate().expect("valid impact bank");

    let mut sounds = SoundAssets::default();
    for prefix in ["wood_break", "wood_hit", "conifer_snap", "conifer_hit"] {
        for i in 0..3 {
            sounds.add(format!("{prefix}_{i}"), synthetic_crack_clip());
        }
    }
    (ImpactBank::new(def), sounds)
}

fn timber_fx_table() -> DestructionFxTable {
    DestructionFxTable {
        format_version: DESTRUCTION_FX_FORMAT_VERSION,
        name: "foliage_blowdown_test".into(),
        max_per_step: 32,
        fallback: Some("wood".into()),
        rows: vec![
            DestructionFxRow {
                tag: "conifer".into(),
                kinds: vec![FxKind::BondBreak],
                sound: Some("conifer_snap_0".into()),
                vfx: None,
                decal: None,
                max_per_step: 16,
                min_magnitude: 0.0,
                scale_jitter: 0.0,
            },
            DestructionFxRow {
                tag: "wood".into(),
                kinds: vec![FxKind::BondBreak],
                sound: Some("wood_break_0".into()),
                vfx: None,
                decal: None,
                max_per_step: 16,
                min_magnitude: 0.0,
                scale_jitter: 0.0,
            },
        ],
    }
}

#[derive(Resource, Default)]
struct CapturedFractures(Vec<FoliageFractureEvent>);

fn capture_fracture_events(
    mut reader: MessageReader<FoliageFractureEvent>,
    mut log: ResMut<CapturedFractures>,
) {
    for ev in reader.read() {
        log.0.push(ev.clone());
    }
}

#[test]
fn shock_front_fractures_respect_debris_budget_and_trigger_break_sound_bank() {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_plugins((
        PhysicsPlugin,
        AudioPlugin,
        PhysicsAudioPlugin,
        DestructionFxPlugin {
            table: Some(timber_fx_table()),
        },
        FoliageDynamicsPlugin,
        FoliageWeatherPlugin,
    ));
    app.insert_resource(Destruction::new(Authority::Server));
    // Strict debris budget: at most 1 body per break and 2 bodies per frame, so a simultaneous
    // shock-front burst exercises both allowed spawns and budget drops.
    app.insert_resource(DebrisBudget::try_new(1.0, 2.0).expect("budget"));

    let (bank, sounds) = timber_impact_bank();
    app.insert_resource(bank);
    app.insert_resource(sounds);
    app.init_resource::<CapturedFractures>();
    app.add_systems(
        PostUpdate,
        capture_fracture_events.after(regia_framework::foliage_breaks::foliage_weather_sync),
    );
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(150.0, 2.0, 0.0)),
        Camera::default(),
        AudioListener::default(),
    ));

    // Populate BlowdownForest with 60 trees on a single ring at r = 150 m so many break together.
    {
        let mut forest = app.world_mut().resource_mut::<BlowdownForest>();
        let conifer = forest.add_species(BlowdownSpecies::from_preset("conifer", 18.0, 0.24));
        let broadleaf = forest.add_species(BlowdownSpecies::from_preset("broadleaf_tree", 15.0, 0.22));
        for i in 0..60u32 {
            let theta = (i as f32 / 60.0) * std::f32::consts::TAU;
            let pos = [150.0 * theta.cos(), 0.0, 150.0 * theta.sin()];
            let sp = if i.is_multiple_of(2) { conifer } else { broadleaf };
            forest.add_instance(sp, pos, 1.0);
        }
    }

    // Fire shock front from origin on tick 1.
    app.world_mut().resource_mut::<FoliageForceSources>().add(
        [0.0, 0.0, 0.0],
        FoliageForceKind::shock_front(343.0, 650_000.0, 0.9, 1),
        None,
    );

    for _ in 0..100 {
        app.world_mut().resource_mut::<DebrisBudget>().reset_frame();
        app.update();
    }

    let captured = &app.world().resource::<CapturedFractures>().0;
    assert!(
        captured.len() >= 10,
        "expected >= 10 fracture events from 60-tree shock ring, got {}",
        captured.len()
    );
    for ev in captured {
        assert!(ev.size_m > 0.0 && ev.mass_kg > 0.0);
        assert!(ev.species == "conifer" || ev.species == "broadleaf_tree");
        let dist = ev.position[0].hypot(ev.position[2]);
        assert!(
            (dist - 150.0).abs() < 2.0,
            "fracture event world position should match tree ring: {:?}",
            ev.position
        );
    }

    let weather_totals = *app.world().resource::<FoliageWeatherTotals>();
    let blowdown_totals = *app.world().resource::<FoliageBlowdownTotals>();
    let budget = app.world().resource::<DebrisBudget>();
    assert!(
        weather_totals.debris >= 2 && blowdown_totals.forest_debris_spawned >= 2,
        "debris bodies must spawn within budget: weather={weather_totals:?}, blowdown={blowdown_totals:?}"
    );
    assert!(
        blowdown_totals.debris_budget_dropped > 0 && budget.dropped() > 0,
        "strict per-frame DebrisBudget cap must throttle excess debris bodies: dropped={}, budget={}",
        blowdown_totals.debris_budget_dropped,
        budget.dropped()
    );
    assert!(
        blowdown_totals.audio_fx_sent >= 10,
        "fractures must forward audio FX messages: {blowdown_totals:?}"
    );

    // Verify both the ImpactBank (PhysicsAudioPlugin) and DestructionFxPlugin played break cues!
    let audio_stats = app.world().resource::<PhysicsAudioState>().stats;
    let bank_breaks = app.world().resource::<ImpactBank>().breaks_played();
    let fx_stats = app.world().resource::<DestructionFxState>().player.stats();
    assert!(
        audio_stats.breaks >= 1 && bank_breaks >= 1,
        "break sound bank must play foliage fracture cues: audio_stats={audio_stats:?}, bank_breaks={bank_breaks}"
    );
    assert!(
        fx_stats.planned >= 1,
        "DestructionFxPlugin must plan cues for foliage fractures: {fx_stats:?}"
    );

    // Verify debris bodies exist as dynamic free bodies in Destruction.
    let destruction = app.world().resource::<Destruction>();
    let free_count = destruction
        .world
        .instances()
        .filter(|(id, _)| destruction.physics.is_free_body(*id))
        .count();
    assert!(
        free_count >= 2,
        "spawned fracture debris must be live dynamic bodies, found {free_count}"
    );
}

#[test]
fn shock_front_and_downwash_flatten_terrain_grass_radially() {
    let mut app = App::new();
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_plugins((FoliageDynamicsPlugin, GrassTramplePlugin));
    {
        let mut clock = app.world_mut().resource_mut::<FoliageClock>();
        clock.hz = 60.0;
        clock.auto_advance = true;
    }
    let cam = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(1000.0, 2.0, 0.0)),
            Camera::default(),
        ))
        .id();

    // Prime camera window at +X 1000 m.
    app.update();

    // Detonate a 1.5 km shock front at the origin.
    app.world_mut().resource_mut::<FoliageForceSources>().add(
        [0.0, 0.0, 0.0],
        FoliageForceKind::shock_front(343.0, 420_000.0, 0.85, 1),
        None,
    );

    // Step past 1.5 km arrival (1500 / 343 * 60 ~= 263 ticks).
    for _ in 0..290 {
        app.update();
    }

    {
        let trample = app.world().resource::<GrassTrample>();
        let sample = trample
            .field
            .texel_at(1000.0, 0.0)
            .expect("grass at 1000 m flattened by shock front");
        assert!(sample.crushed, "shock front must crush/flatten terrain grass");
        assert!(
            sample.direction[0] > 0.98 && sample.direction[1].abs() < 0.1,
            "grass must flatten radially away from shock center (+X): {:?}",
            sample.direction
        );
    }

    // Fly the camera to another quadrant in the aftermath (0, -1350 m) and confirm grass there
    // is also flattened radially away from the center (-Z).
    app.world_mut()
        .get_mut::<Transform>(cam)
        .expect("camera")
        .translation = Vec3::new(0.0, 2.0, -1350.0);
    app.update();

    let trample = app.world().resource::<GrassTrample>();
    let south = trample
        .field
        .texel_at(0.0, -1350.0)
        .expect("aftermath grass at -Z 1350 m flattened");
    assert!(south.crushed);
    assert!(
        south.direction[1] < -0.98 && south.direction[0].abs() < 0.1,
        "aftermath grass at -Z must point along -Z: {:?}",
        south.direction
    );
}
