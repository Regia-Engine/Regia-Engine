// SPDX-License-Identifier: MPL-2.0
//! Weather volumes in an app (ADR-14625): a camera moving into a box volume reaches the volume's
//! weather `blend_m` inside its edge, overlapping volumes resolve by priority, and the global
//! weather and its transitions are left alone.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_render::{Camera, RenderTarget};
use regia_scene::{GlobalTransform, Transform};
use regia_vfx::weather::{
    PrecipitationKind, WeatherConfig, WeatherPlugin, WeatherVolume, WeatherVolumeProbe, WeatherVolumeShape,
};
use regia_vfx::{Weather, WeatherState};

/// A hot, dry, gusty state standing in for a dust storm: thin high cloud, strong wind.
const DUST: WeatherState = WeatherState {
    coverage: 0.15,
    cloud_type: 0.2,
    density: 0.02,
    wind_m_per_s: [16.0, 4.0],
    precipitation: 0.0,
    genus: None,
    temperature_c: 38.0,
    precipitation_kind: PrecipitationKind::Auto,
    gustiness: 0.9,
};

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
        std::time::Duration::from_millis(50),
    ));
    app.add_plugins((regia_app::MinimalPlugins, WeatherPlugin));
    app.insert_resource(Weather::new(WeatherState::FAIR));
    app
}

fn at(x: f32, y: f32, z: f32) -> GlobalTransform {
    GlobalTransform::IDENTITY.mul_transform(&Transform::from_translation(Vec3::new(x, y, z)))
}

fn spawn_camera(app: &mut App, x: f32) -> Entity {
    app.world_mut()
        .spawn((
            Camera {
                target: RenderTarget::Window,
                ..Camera::default()
            },
            at(x, 0.0, 0.0),
        ))
        .id()
}

fn move_camera(app: &mut App, camera: Entity, x: f32) {
    *app.world_mut()
        .get_mut::<GlobalTransform>(camera)
        .expect("camera transform") = at(x, 0.0, 0.0);
    app.update();
}

fn dust_box(priority: i32) -> WeatherVolume {
    WeatherVolume {
        shape: WeatherVolumeShape::Box {
            half_extents: [50.0, 20.0, 50.0],
        },
        blend_m: 10.0,
        state: DUST,
        priority,
        ..WeatherVolume::default()
    }
}

fn current(app: &App) -> WeatherState {
    app.world().resource::<Weather>().current()
}

#[test]
fn camera_entering_a_box_reaches_its_dust_state_blend_m_inside_the_edge() {
    let mut app = app();
    app.world_mut().spawn((dust_box(1), GlobalTransform::IDENTITY));
    let camera = spawn_camera(&mut app, 100.0);
    app.update();
    assert_eq!(current(&app), WeatherState::FAIR, "outside: the global weather");

    move_camera(&mut app, camera, 50.0);
    assert_eq!(
        current(&app),
        WeatherState::FAIR,
        "on the edge: still the global weather"
    );

    move_camera(&mut app, camera, 45.0);
    let half = current(&app);
    let expected_wind = 6.0 + (DUST.wind_m_per_s[0] - 6.0) * 0.5;
    assert!(
        (half.wind_m_per_s[0] - expected_wind).abs() < 1e-4,
        "halfway through the band the weight is 0.5: {half:?}"
    );
    assert!(half.temperature_c > 15.0 && half.temperature_c < DUST.temperature_c);

    let mut last = half.gustiness;
    for x in [44.0, 43.0, 42.0, 41.0] {
        move_camera(&mut app, camera, x);
        let g = current(&app).gustiness;
        assert!(
            g > last,
            "the blend rises monotonically into the box ({x}: {g} after {last})"
        );
        last = g;
    }

    move_camera(&mut app, camera, 40.0);
    assert_eq!(
        current(&app),
        DUST,
        "blend_m inside the edge: exactly the volume's state"
    );
    move_camera(&mut app, camera, 0.0);
    assert_eq!(current(&app), DUST, "deep inside: the volume's state");

    let config = WeatherConfig::default();
    let weather = app.world().resource::<Weather>();
    assert_eq!(
        weather.rates(&config),
        DUST.rates(&config),
        "rates follow the camera too"
    );
    assert_eq!(
        weather.global_current(),
        WeatherState::FAIR,
        "the global weather is unchanged"
    );
    assert_eq!(
        weather.cloud_values(),
        DUST,
        "fully inside and settled, the cloud layer gets the state exactly"
    );

    move_camera(&mut app, camera, 120.0);
    assert_eq!(
        current(&app),
        WeatherState::FAIR,
        "leaving restores the global weather exactly"
    );
    assert!(app.world().resource::<Weather>().volume_shares().is_empty());
}

#[test]
fn overlapping_volumes_resolve_by_priority() {
    let rain = WeatherVolume {
        shape: WeatherVolumeShape::Sphere { radius: 30.0 },
        blend_m: 5.0,
        state: WeatherState::RAIN,
        priority: 5,
        ..WeatherVolume::default()
    };
    let mut app = app();
    let dust = app
        .world_mut()
        .spawn((dust_box(1), GlobalTransform::IDENTITY))
        .id();
    let rain_e = app.world_mut().spawn((rain, GlobalTransform::IDENTITY)).id();
    let camera = spawn_camera(&mut app, 0.0);
    app.update();
    assert_eq!(
        current(&app),
        WeatherState::RAIN.sanitized(),
        "both full: the higher priority wins"
    );

    app.world_mut()
        .get_mut::<WeatherVolume>(rain_e)
        .expect("rain")
        .priority = -5;
    app.update();
    assert_eq!(current(&app), DUST, "swap the priorities and the other wins");

    app.world_mut()
        .get_mut::<WeatherVolume>(rain_e)
        .expect("rain")
        .priority = 5;
    move_camera(&mut app, camera, 27.5);
    let mixed = current(&app);
    let mid = 0.5 * (DUST.coverage + WeatherState::RAIN.coverage);
    assert!(
        (mixed.coverage - mid).abs() < 1e-4,
        "the higher tier half in over the full lower tier: {mixed:?}"
    );
    assert_eq!(
        mixed.precipitation_kind,
        WeatherState::RAIN.precipitation_kind,
        "the discrete kind switches at half weight"
    );

    move_camera(&mut app, camera, 35.0);
    assert_eq!(current(&app), DUST, "outside the sphere only the box remains");

    let mut probe = WeatherVolumeProbe {
        eye: Some([0.0, 0.0, 0.0]),
        ..WeatherVolumeProbe::default()
    };
    app.insert_resource(probe.clone());
    app.update();
    probe = app.world().resource::<WeatherVolumeProbe>().clone();
    assert_eq!(
        probe.sampled_eye,
        Some([0.0, 0.0, 0.0]),
        "a pinned eye beats the camera"
    );
    assert_eq!(probe.volume_count, 2);
    assert_eq!(
        probe.reached,
        vec![(dust, 1.0), (rain_e, 1.0)],
        "blend order: priority, then entity"
    );
    assert_eq!(current(&app), WeatherState::RAIN.sanitized());
}

#[test]
fn global_transition_inside_a_volume_starts_from_the_global_weather() {
    let mut app = app();
    app.world_mut().spawn((dust_box(0), GlobalTransform::IDENTITY));
    spawn_camera(&mut app, 0.0);
    app.update();
    assert_eq!(current(&app), DUST);
    app.world_mut()
        .resource_mut::<Weather>()
        .transition_to(WeatherState::OVERCAST, 10.0);
    app.update();
    let weather = app.world().resource::<Weather>();
    let global = weather.global_current();
    assert!(
        global.coverage >= WeatherState::FAIR.coverage && global.coverage < WeatherState::OVERCAST.coverage,
        "the transition starts from FAIR, not from the dust at the camera: {global:?}"
    );
    assert_eq!(
        weather.current(),
        DUST,
        "a full-weight volume still holds the camera's weather"
    );
}

#[test]
fn disabled_volumes_and_offscreen_cameras_do_nothing() {
    let mut app = app();
    let volume = app
        .world_mut()
        .spawn((dust_box(0), GlobalTransform::IDENTITY))
        .id();
    app.world_mut().spawn((
        Camera {
            target: RenderTarget::Texture { asset_id: 7 },
            ..Camera::default()
        },
        at(0.0, 0.0, 0.0),
    ));
    app.update();
    assert_eq!(
        current(&app),
        WeatherState::FAIR,
        "a texture camera is not the eye"
    );

    spawn_camera(&mut app, 0.0);
    app.world_mut()
        .get_mut::<WeatherVolume>(volume)
        .expect("volume")
        .enabled = false;
    app.update();
    assert_eq!(
        current(&app),
        WeatherState::FAIR,
        "a disabled volume weighs nothing"
    );
}
