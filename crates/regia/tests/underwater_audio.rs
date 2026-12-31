// SPDX-License-Identifier: MPL-2.0
//! Crossing the waterline flips the under-water camera flag on that tick and engages the
//! underwater audio snapshot (ADR-14838), end to end with the real camera component, transform
//! propagation and the headless mixer. No device.

use std::time::Duration;

use regia::underwater_audio::UnderwaterAudioPlugin;
use regia_app::{App, TimeUpdateStrategy};
use regia_audio::{Audio, AudioPlugin, AudioSettings, UNDERWATER_SNAPSHOT, UnderwaterAudio};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_render::{
    Camera, FogSettings, RenderSettings, UnderwaterFog, UnderwaterOpticsPlugin, WaterCamera, WaterVolume,
};
use regia_scene::{ScenePlugin, Transform};

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.add_plugins((
        ScenePlugin,
        AudioPlugin,
        UnderwaterOpticsPlugin,
        UnderwaterAudioPlugin,
    ));
    app
}

/// A lake whose surface is at y = 0.
fn lake() -> WaterVolume {
    WaterVolume::new(
        [0.0, -40.0, 0.0],
        [200.0, 40.0, 200.0],
        [0.3, 0.07, 0.05],
        [0.0, 0.08, 0.15],
    )
}

fn put(app: &mut App, camera: Entity, y: f32) {
    app.world_mut()
        .entity_mut(camera)
        .insert(Transform::from_translation(Vec3::new(5.0, y, 5.0)));
}

#[test]
fn crossing_the_waterline_flips_the_flag_and_the_snapshot_on_that_tick() {
    let mut app = app();
    app.world_mut().spawn(lake());
    let camera = app
        .world_mut()
        .spawn((
            Camera::default(),
            Transform::from_translation(Vec3::new(5.0, 2.0, 5.0)),
        ))
        .id();
    app.update();
    {
        let water = app.world().resource::<WaterCamera>();
        assert!(!water.is_underwater());
        assert_eq!(app.world().resource::<Audio>().active_snapshot(), None);
    }

    // Down through the surface: the flag and the snapshot flip on this update.
    put(&mut app, camera, -0.5);
    app.update();
    let water = *app.world().resource::<WaterCamera>();
    assert!(water.is_underwater() && water.just_entered(), "{water:?}");
    assert!((water.depth_m() - 0.5).abs() < 1e-5);
    let mix = app.world().resource::<UnderwaterAudio>().clone();
    let audio = app.world().resource::<Audio>();
    assert_eq!(audio.active_snapshot(), Some(UNDERWATER_SNAPSHOT));
    assert_eq!(audio.snapshot_filter_cutoff("World"), Some(mix.low_pass_hz));

    // Staying under: no new transition.
    put(&mut app, camera, -3.0);
    app.update();
    let water = *app.world().resource::<WaterCamera>();
    assert!(water.is_underwater() && !water.just_changed());
    assert_eq!(
        app.world().resource::<Audio>().active_snapshot(),
        Some(UNDERWATER_SNAPSHOT)
    );

    // Up through the surface: both flip back on this update.
    put(&mut app, camera, 0.25);
    app.update();
    let water = *app.world().resource::<WaterCamera>();
    assert!(!water.is_underwater() && water.just_exited(), "{water:?}");
    assert_eq!(water.crossings(), 2);
    let audio = app.world().resource::<Audio>();
    assert_eq!(audio.active_snapshot(), None);
    assert_eq!(audio.snapshot_filter_cutoff("World"), None);
}

#[test]
fn a_map_wide_underwater_fog_counts_as_under_water() {
    let mut app = app();
    app.insert_resource(RenderSettings {
        fog: FogSettings {
            underwater: UnderwaterFog::new([0.3, 0.07, 0.05], [0.0, 0.08, 0.15]),
            ..FogSettings::default()
        },
        ..RenderSettings::default()
    });
    app.world_mut().spawn((
        Camera::default(),
        Transform::from_translation(Vec3::new(0.0, 30.0, 0.0)),
    ));
    app.update();
    assert!(app.world().resource::<WaterCamera>().is_underwater());
    assert_eq!(
        app.world().resource::<Audio>().active_snapshot(),
        Some(UNDERWATER_SNAPSHOT)
    );
}

#[test]
fn the_snapshot_follows_the_state_and_not_the_crossing() {
    let mut app = app();
    app.world_mut().spawn(lake());
    app.world_mut().spawn((
        Camera::default(),
        Transform::from_translation(Vec3::new(5.0, -2.0, 5.0)),
    ));
    app.update();
    let active = |app: &App| {
        app.world()
            .resource::<Audio>()
            .active_snapshot()
            .map(String::from)
    };
    assert_eq!(active(&app).as_deref(), Some(UNDERWATER_SNAPSHOT));

    // Game code takes the snapshot off during the dive: the next update puts it back.
    let removed = app
        .world_mut()
        .resource_mut::<Audio>()
        .remove_snapshot(UNDERWATER_SNAPSHOT, Duration::ZERO);
    assert!(removed);
    assert_eq!(active(&app), None);
    app.update();
    assert!(!app.world().resource::<WaterCamera>().just_changed());
    assert_eq!(active(&app).as_deref(), Some(UNDERWATER_SNAPSHOT));

    // Clearing `enabled` during the dive releases it, and setting it again brings it back.
    app.world_mut().resource_mut::<UnderwaterAudio>().enabled = false;
    app.update();
    assert!(app.world().resource::<WaterCamera>().is_underwater());
    assert_eq!(active(&app), None);
    app.world_mut().resource_mut::<UnderwaterAudio>().enabled = true;
    app.update();
    assert_eq!(active(&app).as_deref(), Some(UNDERWATER_SNAPSHOT));
}
