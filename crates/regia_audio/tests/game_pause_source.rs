// SPDX-License-Identifier: MPL-2.0
//! Host-driven gameplay pause (ADR-14509): under `GamePauseSource::Host` the `AudioSync` system
//! stops copying `Time::paused` into the mixer, so a hold the host set survives unpaused frames
//! and a paused `Time` does not hold the world voices. The default source still follows `Time`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_app::{App, Time, TimeUpdateStrategy};
use regia_audio::{
    Audio, AudioPlugin, AudioSettings, GamePauseSource, PlaybackParams, SoundAsset, SoundClip,
};

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.insert_resource(AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    app.add_plugins(AudioPlugin);
    app.update();
    app
}

fn start_world_voice(app: &mut App) {
    let clip = SoundClip::new(vec![0.1; 48_000 * 10], 48_000).expect("clip");
    let params = PlaybackParams {
        bus: Some("World".into()),
        ..PlaybackParams::default()
    };
    app.world_mut()
        .resource_mut::<Audio>()
        .start_asset(&SoundAsset::from_clip(&clip), params)
        .expect("world voice");
}

fn audio(app: &App) -> &Audio {
    app.world().resource::<Audio>()
}

#[test]
fn the_time_source_is_the_default_and_an_unpaused_time_releases_the_hold() {
    let mut app = app();
    assert_eq!(audio(&app).game_pause_source(), GamePauseSource::Time);
    start_world_voice(&mut app);
    app.world_mut().resource_mut::<Audio>().set_game_paused(true);
    assert_eq!(audio(&app).held_voice_count(), 1);
    app.update();
    assert!(!audio(&app).game_paused(), "Time drives the pause by default");
    assert_eq!(audio(&app).held_voice_count(), 0);
}

#[test]
fn under_the_host_source_an_unpaused_time_keeps_the_host_hold() {
    let mut app = app();
    start_world_voice(&mut app);
    {
        let mut audio = app.world_mut().resource_mut::<Audio>();
        audio.set_game_pause_source(GamePauseSource::Host);
        audio.set_game_paused(true);
    }
    assert!(!app.world().resource::<Time>().paused);
    for _ in 0..5 {
        app.update();
    }
    assert!(
        audio(&app).game_paused(),
        "Time::paused = false must not release a host hold"
    );
    assert_eq!(audio(&app).held_voice_count(), 1, "the world voice stays held");

    app.world_mut().resource_mut::<Audio>().set_game_paused(false);
    app.update();
    assert!(!audio(&app).game_paused());
    assert_eq!(audio(&app).held_voice_count(), 0, "the host releases the hold");
}

#[test]
fn under_the_host_source_a_paused_time_does_not_hold_the_world() {
    let mut app = app();
    start_world_voice(&mut app);
    app.world_mut()
        .resource_mut::<Audio>()
        .set_game_pause_source(GamePauseSource::Host);
    app.world_mut().resource_mut::<Time>().paused = true;
    for _ in 0..3 {
        app.update();
    }
    assert!(!audio(&app).game_paused());
    assert_eq!(audio(&app).held_voice_count(), 0);

    // Back to the default source: the next frame copies `Time::paused` again.
    app.world_mut()
        .resource_mut::<Audio>()
        .set_game_pause_source(GamePauseSource::Time);
    app.update();
    assert!(audio(&app).game_paused());
    assert_eq!(audio(&app).held_voice_count(), 1);
}
