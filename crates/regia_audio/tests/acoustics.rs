// SPDX-License-Identifier: MPL-2.0
//! Spatial acoustics (`docs/specs/16-audio.md` § 3g, ADR-11235) through an `App` on the offline
//! backend, and the listening demo's before/after measurements.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use regia_app::{App, TimeUpdateStrategy};
use regia_audio::acoustics::{
    AcousticGeometry, AcousticHit, AcousticMaterial, AcousticPrimitives, AcousticsTier, AudioAcoustics,
    AudioExtendedSource, CreekScenario, Crossing, ExtendedSource, OpenFace, RenderMode, render_scenario,
};
use regia_audio::{
    AcousticsPlugin, Audio, AudioEmitter, AudioListener, AudioOcclusion, AudioPlugin, AudioReverbZone,
    AudioSettings, ReverbZoneShape, RolloffCurve, SoundAsset, SoundAssets, SoundClip,
};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_scene::{ScenePlugin, Transform};

const RATE: u32 = 48_000;
const DT: f64 = 1.0 / 60.0;

fn app(tier: AcousticsTier, geometry: Option<AcousticPrimitives>) -> App {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(DT)));
    let mut acoustics = AudioAcoustics::new(tier);
    if let Some(g) = geometry {
        acoustics.set_geometry(Arc::new(g));
    }
    app.insert_resource(acoustics);
    app.add_plugins((ScenePlugin, AudioPlugin, AcousticsPlugin));
    let mut state = 0x1234_5678u32;
    let samples: Vec<f32> = (0..RATE as usize * 2)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((state >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0) * 0.5
        })
        .collect();
    app.world_mut().resource_mut::<SoundAssets>().add(
        "creek",
        SoundAsset::from_clip(&SoundClip::new(samples, RATE).expect("noise")),
    );
    app
}

fn emitter() -> AudioEmitter {
    AudioEmitter {
        sound_name: "creek".into(),
        min_distance: 1.0,
        max_distance: 80.0,
        rolloff: RolloffCurve::Inverse,
        spatial_blend: 1.0,
        occlusion: true,
        ..AudioEmitter::default()
    }
}

fn creek() -> AudioExtendedSource {
    AudioExtendedSource(ExtendedSource::line(
        (0..=20).map(|i| Vec3::new(-30.0 + 3.0 * i as f32, 0.3, 0.0)),
    ))
}

fn boulder_world() -> AcousticPrimitives {
    AcousticPrimitives::new()
        .with_ground(0.0, AcousticMaterial::Earth)
        .with_sphere(Vec3::new(0.0, 1.0, 2.5), 1.6, AcousticMaterial::Rock)
}

fn cave_world() -> AcousticPrimitives {
    AcousticPrimitives::new()
        .with_ground(0.0, AcousticMaterial::Earth)
        .with_cave(
            Vec3::new(0.0, 2.0, 22.0),
            Vec3::new(3.0, 2.0, 8.0),
            3.0,
            AcousticMaterial::WetRock,
            OpenFace::NegZ,
        )
}

fn spawn_scene(app: &mut App, listener: Vec3, extended: bool) -> Entity {
    app.world_mut()
        .spawn((AudioListener::default(), Transform::from_translation(listener)));
    let mut e = app
        .world_mut()
        .spawn((emitter(), Transform::from_translation(Vec3::new(0.0, 0.3, 0.0))));
    if extended {
        e.insert(creek());
    }
    e.id()
}

fn run(app: &mut App, frames: usize) -> Vec<f32> {
    let per = (f64::from(RATE) * DT).round() as usize;
    let mut out = Vec::new();
    for _ in 0..frames {
        app.update();
        let r = app
            .world_mut()
            .resource_mut::<Audio>()
            .render_offline(per)
            .expect("render");
        out.extend_from_slice(&r);
    }
    out
}

fn rms(samples: &[f32]) -> f32 {
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt()
}

#[test]
fn a_boulder_between_the_listener_and_the_creek_dulls_and_thins_it_in_the_mixer() {
    let listener = Vec3::new(0.0, 1.7, 5.0);
    let mut blocked = app(AcousticsTier::Desktop, Some(boulder_world()));
    let e = spawn_scene(&mut blocked, listener, true);
    let out_blocked = run(&mut blocked, 90);
    let occ = blocked
        .world()
        .resource::<AudioOcclusion>()
        .spectral(e)
        .expect("the acoustics system reported a spectral loss");
    let [lo, _, hi] = occ.band_db;
    // The boulder hides the middle of the creek, not its flanks: partly blocked, thinner, and the
    // highs drop at least as much as the lows; never silenced.
    assert!(
        occ.fraction_blocked > 0.2 && occ.fraction_blocked < 1.0,
        "a line is partly hidden: {occ:?}"
    );
    assert!(hi <= lo + 0.01, "highs drop first: {:?}", occ.band_db);
    assert!(lo < -1.5 && lo > -10.0, "thinned, not killed: {:?}", occ.band_db);
    // The extended source plays at its nearest point.
    let placed = blocked
        .world()
        .resource::<Audio>()
        .extended_override(e)
        .expect("extended placement");
    assert!(
        placed.position.distance(Vec3::new(0.0, 0.3, 0.0)) < 0.2,
        "{:?}",
        placed.position
    );
    assert!(
        placed.spread > 0.3,
        "near a long creek the image is wide: {}",
        placed.spread
    );
    let stats = blocked.world().resource::<AudioAcoustics>().stats();
    assert!(stats.occlusion_queries <= AcousticsTier::Desktop.budget().queries_per_frame);
    assert_eq!(stats.extended_sources, 1);

    let mut open = app(
        AcousticsTier::Desktop,
        Some(AcousticPrimitives::new().with_ground(0.0, AcousticMaterial::Earth)),
    );
    spawn_scene(&mut open, listener, true);
    let out_open = run(&mut open, 90);
    let (b, o) = (
        rms(&out_blocked[out_blocked.len() / 2..]),
        rms(&out_open[out_open.len() / 2..]),
    );
    assert!(o > 0.0 && b > 0.0, "both audible");
    let ratio = b / o;
    assert!(
        ratio < 0.9 && ratio > 0.1,
        "behind the boulder quieter but not silent: {ratio}"
    );
}

#[test]
fn deep_in_a_cave_the_room_reverb_is_on_and_longer_than_at_the_mouth() {
    let reverb_at = |z: f32| {
        let mut a = app(AcousticsTier::Desktop, Some(cave_world()));
        spawn_scene(&mut a, Vec3::new(0.0, 1.7, z), true);
        run(&mut a, 120);
        a.world().resource::<Audio>().room_reverb().expect("room reverb")
    };
    let outside = reverb_at(-5.0);
    let mouth = reverb_at(15.0);
    let deep = reverb_at(28.0);
    assert!(outside.weight < 0.2, "{outside:?}");
    assert!(deep.weight > 0.8, "{deep:?}");
    assert!(mouth.weight > outside.weight);
    assert!(deep.feedback > mouth.feedback, "mouth {mouth:?} deep {deep:?}");
}

#[test]
fn an_authored_zone_overrides_the_derived_room() {
    let mut a = app(AcousticsTier::Desktop, Some(cave_world()));
    spawn_scene(&mut a, Vec3::new(0.0, 1.7, 28.0), false);
    let mut zone = AudioReverbZone::with_preset(regia_audio::ReverbPreset::Open, ReverbZoneShape::Global);
    zone.feedback = 0.3;
    a.world_mut().spawn((zone, Transform::default()));
    run(&mut a, 60);
    let audio = a.world().resource::<Audio>();
    let applied = audio.reverb_mix().expect("a mix");
    assert!(
        (applied.feedback - 0.3).abs() < 1e-3,
        "the zone wins: {applied:?}"
    );
    assert!(
        audio.room_reverb().is_some_and(|r| r.feedback > 0.5),
        "the room is still estimated"
    );
}

#[test]
fn the_budget_holds_with_a_crowd_and_the_nearest_get_states() {
    let mut a = app(AcousticsTier::Phone, Some(boulder_world()));
    a.world_mut().spawn((
        AudioListener::default(),
        Transform::from_translation(Vec3::new(0.0, 1.7, 5.0)),
    ));
    for i in 0..100 {
        let x = -50.0 + i as f32;
        a.world_mut()
            .spawn((emitter(), Transform::from_translation(Vec3::new(x, 0.5, -2.0))));
    }
    let budget = AcousticsTier::Phone.budget();
    for _ in 0..30 {
        run(&mut a, 1);
        let stats = a.world().resource::<AudioAcoustics>().stats();
        assert!(stats.occlusion_queries <= budget.queries_per_frame, "{stats:?}");
        assert!(stats.room_rays <= budget.room.rays_per_frame);
        assert_eq!(stats.occluded_emitters, budget.max_occluded_emitters);
    }
    let acoustics = a.world().resource::<AudioAcoustics>();
    assert_eq!(acoustics.occlusions().len(), budget.max_occluded_emitters);
}

#[test]
fn the_off_tier_leaves_the_mixer_alone() {
    let mut a = app(AcousticsTier::Off, Some(boulder_world()));
    let e = spawn_scene(&mut a, Vec3::new(0.0, 1.7, 5.0), true);
    run(&mut a, 20);
    let world = a.world();
    assert!(world.resource::<AudioOcclusion>().spectral(e).is_none());
    assert!(world.resource::<Audio>().extended_override(e).is_none());
    assert!(world.resource::<Audio>().room_reverb().is_none());
    assert_eq!(world.resource::<AudioAcoustics>().stats().occlusion_queries, 0);
}

/// The listening demo's A/B, measured: a line source keeps its level along the bank where the
/// single point does not; behind the boulder the creek gets darker and quieter but stays; the cave
/// adds a reverb the old model never had; no render has a zipper step.
#[test]
fn the_listening_demo_measures_the_difference() {
    let along = CreekScenario::along_creek().shortened(12.0);
    let before = render_scenario(&along, RenderMode::Before).metrics;
    let after = render_scenario(&along, RenderMode::After).metrics;
    let spread = |v: &[f32]| {
        let inner = &v[1..v.len() - 1];
        inner.iter().copied().fold(f32::MIN, f32::max) - inner.iter().copied().fold(f32::MAX, f32::min)
    };
    assert!(
        spread(&before.second_rms_db) > 10.0,
        "a point swells and fades: {:?}",
        before.second_rms_db
    );
    assert!(
        spread(&after.second_rms_db) < 8.0,
        "a line stays: {:?}",
        after.second_rms_db
    );

    let boulder = CreekScenario::boulder();
    let after = render_scenario(&boulder, RenderMode::After).metrics;
    // Seconds 0-1: in the open; 4-6: behind the boulder (x from -3.6 to 0.4).
    // Brightness of the direct path (the ground reflection's comb filter makes the mixed output's
    // brightness wander by about a decibel from second to second).
    let open_bright = after.second_dry_brightness_db[0];
    let behind_bright = after.second_dry_brightness_db[5];
    assert!(
        behind_bright < open_bright - 0.5,
        "darker behind: {:?}",
        after.second_dry_brightness_db
    );
    let drop = after.second_rms_db[0] - after.second_rms_db[5];
    assert!(
        drop > 1.5 && drop < 15.0,
        "thinner, not killed: {:?}",
        after.second_rms_db
    );
    assert!(
        after.max_gain_step_db < 0.05,
        "zipper: {}",
        after.max_gain_step_db
    );
    assert!(
        after.max_cutoff_step_oct < 0.01,
        "zipper: {}",
        after.max_cutoff_step_oct
    );

    let cave = CreekScenario::cave();
    let before = render_scenario(&cave, RenderMode::Before).metrics;
    let after = render_scenario(&cave, RenderMode::After).metrics;
    assert!(before.second_wet_db.iter().all(|w| *w <= -99.0), "no room before");
    let n = after.second_wet_db.len();
    assert!(
        after.second_wet_db[n - 2] > after.second_wet_db[0] + 6.0,
        "confined deep inside: {:?}",
        after.second_wet_db
    );
}

/// The analytic acoustics scene does not contain a wall that the physics
/// provider reports (`report_obstacles`). A clear spectral fan (`SpectralLoss` with nothing
/// blocked) must not zero the physics obstacle amount.
#[test]
fn a_clear_spectral_fan_keeps_the_physics_obstacle_amount() {
    let ground_only = AcousticPrimitives::new().with_ground(0.0, AcousticMaterial::Earth);
    let mut a = app(AcousticsTier::Desktop, Some(ground_only));
    a.world_mut().spawn((
        AudioListener::default(),
        Transform::from_translation(Vec3::new(0.0, 1.7, 5.0)),
    ));
    // At head height, so the whole 0.5 m fan disk stays above the ground plane.
    let e = a
        .world_mut()
        .spawn((emitter(), Transform::from_translation(Vec3::new(0.0, 1.7, 0.0))))
        .id();
    for _ in 0..60 {
        // What `PhysicsAudioOcclusionPlugin` does each frame for a physics wall in between.
        a.world_mut()
            .resource_mut::<AudioOcclusion>()
            .report_obstacles(e, 2);
        run(&mut a, 1);
    }
    let world = a.world();
    let occ = world.resource::<AudioOcclusion>();
    let spectral = occ.spectral(e).expect("the acoustics system tracks the emitter");
    assert_eq!(
        spectral.fraction_blocked, 0.0,
        "precondition: the analytic scene is clear: {spectral:?}"
    );
    let want = occ.tuning.amount_for_obstacles(2);
    let status = world
        .resource::<Audio>()
        .emitter_status()
        .into_iter()
        .find(|s| s.entity == e)
        .expect("emitter status");
    assert!(
        (status.occlusion - want).abs() < 0.02,
        "the physics wall still occludes: applied {} want {want}",
        status.occlusion
    );
}

struct CountingGeometry {
    inner: AcousticPrimitives,
    segments: Arc<AtomicUsize>,
}

impl AcousticGeometry for CountingGeometry {
    fn raycast(&self, origin: Vec3, dir: Vec3, max_m: f32) -> Option<AcousticHit> {
        self.inner.raycast(origin, dir, max_m)
    }

    fn segment(&self, from: Vec3, to: Vec3, out: &mut Vec<Crossing>) {
        self.segments.fetch_add(1, Ordering::Relaxed);
        self.inner.segment(from, to, out);
    }
}

#[test]
fn frame_query_budget_and_published_counter_match_actual_segment_casts() {
    let wall = AcousticPrimitives::new().with_box(
        Vec3::new(0.0, 1.5, 0.0),
        Vec3::new(100.0, 100.0, 0.5),
        AcousticMaterial::Rock,
    );
    for tier in [AcousticsTier::Phone, AcousticsTier::Desktop] {
        let segments = Arc::new(AtomicUsize::new(0));
        let mut a = app(tier, None);
        a.world_mut()
            .resource_mut::<AudioAcoustics>()
            .set_geometry(Arc::new(CountingGeometry {
                inner: wall.clone(),
                segments: Arc::clone(&segments),
            }));
        a.world_mut().spawn((
            AudioListener::default(),
            Transform::from_translation(Vec3::new(0.0, 1.5, 5.0)),
        ));
        let budget = tier.budget();
        for i in 0..budget.max_occluded_emitters {
            let x = (i as f32 - budget.max_occluded_emitters as f32 * 0.5) * 0.5;
            a.world_mut()
                .spawn((emitter(), Transform::from_translation(Vec3::new(x, 1.5, -5.0))));
        }
        for frame in 0..12 {
            segments.store(0, Ordering::Relaxed);
            run(&mut a, 1);
            let actual = segments.load(Ordering::Relaxed);
            let stats = a.world().resource::<AudioAcoustics>().stats();
            assert!(
                actual <= budget.queries_per_frame,
                "{tier:?} frame {frame}: actual segment casts {actual} > budget {} (stats reported {})",
                budget.queries_per_frame,
                stats.occlusion_queries
            );
            assert_eq!(
                stats.occlusion_queries, actual,
                "{tier:?} frame {frame}: stats.occlusion_queries ({}) != actual segment casts ({actual})",
                stats.occlusion_queries
            );
        }
    }
}
