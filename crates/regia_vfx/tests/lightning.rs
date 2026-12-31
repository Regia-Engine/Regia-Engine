// SPDX-License-Identifier: MPL-2.0
//! Lightning strikes (ADR-16458): the seeded bolt is the same bit for bit wherever it is drawn, and
//! a strike made on frame N lights that frame and is gone by frame N + its duration.

use regia_app::prelude::*;
use regia_render::{MeshRenderer, PointLight};
use regia_scene::weather::SkyFlash;
use regia_vfx::weather::{
    LightningBolt, Strike, WeatherPlugin, bolt_channels, bolt_geometry_hash, bolt_mesh, sky_flash,
};
use regia_vfx::{Weather, WeatherState};

/// 50 ms frames: a 0.4 s strike lasts eight of them.
const STEP_MS: u64 = 50;

fn strike(seed: u64) -> Strike {
    Strike {
        position: [120.0, 0.0, -340.0],
        seed,
        ..Strike::default()
    }
}

/// The same strike, built twice, gives bit-equal channels and mesh bytes; another seed gives
/// another bolt.
#[test]
fn same_seed_gives_bit_equal_bolt_geometry() {
    let a = strike(0x5EED_0001);
    let b = strike(0x5EED_0001);
    let channels_a = bolt_channels(&a);
    let channels_b = bolt_channels(&b);
    let bits =
        |c: &[Vec<[f32; 3]>]| -> Vec<u32> { c.iter().flatten().flatten().map(|v| v.to_bits()).collect() };
    assert_eq!(bits(&channels_a), bits(&channels_b), "same seed, same channels");
    let mesh_a = bolt_mesh(&a);
    let mesh_b = bolt_mesh(&b);
    assert!(!mesh_a.indices.is_empty(), "the bolt has triangles");
    assert_eq!(
        bytemuck::cast_slice::<_, u8>(&mesh_a.vertices),
        bytemuck::cast_slice::<_, u8>(&mesh_b.vertices),
        "same seed, bit-equal vertices"
    );
    assert_eq!(mesh_a.indices, mesh_b.indices, "same seed, same indices");
    assert_eq!(bolt_geometry_hash(&a), bolt_geometry_hash(&b));
    let other = strike(0x5EED_0002);
    assert_ne!(
        bits(&channels_a),
        bits(&bolt_channels(&other)),
        "another seed draws another bolt"
    );
}

/// The bolt runs from the cloud base down to the strike point, one main channel plus the
/// requested branches, every coordinate finite.
#[test]
fn bolt_reaches_from_the_cloud_base_to_the_ground() {
    let s = strike(7);
    let channels = bolt_channels(&s);
    assert_eq!(channels.len(), 1 + s.branches as usize);
    let main = &channels[0];
    assert_eq!(main.len(), (1 << s.detail) + 1);
    assert_eq!(main[0], s.channel_top());
    assert_eq!(*main.last().expect("main channel"), s.position);
    assert!((s.channel_top()[1] - s.position[1] - s.cloud_base_m).abs() < 1.0e-3);
    for p in channels.iter().flatten() {
        assert!(p.iter().all(|v| v.is_finite()), "non-finite bolt point {p:?}");
    }
    let mesh = bolt_mesh(&s);
    let segments: usize = channels.iter().map(|c| c.len() - 1).sum();
    assert_eq!(mesh.vertices.len(), segments * 8);
    assert_eq!(mesh.indices.len(), segments * 24);
}

/// The flash is full on the strike's first instant, positive while it lasts, and exactly zero
/// from its duration on; the sky radiance is `tint × intensity / π` at the peak.
#[test]
fn envelope_peaks_at_the_strike_and_is_zero_at_its_end() {
    let s = strike(11);
    assert_eq!(s.envelope(0.0), 1.0);
    let duration = s.duration();
    for k in 1..40 {
        let age = duration * f64::from(k) / 40.0;
        let e = s.envelope(age);
        assert!(e > 0.0 && e <= 1.0, "envelope {e} at {age}");
    }
    assert_eq!(s.envelope(duration).to_bits(), 0.0_f32.to_bits());
    assert_eq!(s.envelope(duration + 1.0).to_bits(), 0.0_f32.to_bits());
    assert_eq!(s.envelope(-0.1), 0.0);
    assert_eq!(s.envelope(f64::NAN), 0.0);
    let peak = s.sky_radiance(0.0);
    let luma = 0.2126 * peak[0] + 0.7152 * peak[1] + 0.0722 * peak[2];
    assert!((luma - s.intensity / std::f32::consts::PI).abs() < 1.0e-3 * luma);
    assert!(Strike { duration_s: 0.0, ..s }.envelope(0.0) == 0.0);
}

/// A strike with no duration is ignored; past the live limit the oldest one ends.
#[test]
fn weather_keeps_the_live_strikes() {
    let mut weather = Weather::new(WeatherState::OVERCAST);
    assert_eq!(
        weather.strike(Strike {
            duration_s: 0.0,
            ..strike(1)
        }),
        None
    );
    assert_eq!(
        weather.strike(Strike {
            duration_s: f32::NAN,
            ..strike(1)
        }),
        None
    );
    let first = weather.strike(strike(1)).expect("strike");
    for k in 0..regia_vfx::weather::MAX_LIVE_STRIKES {
        weather.strike(strike(2 + k as u64));
    }
    assert_eq!(weather.strikes().count(), regia_vfx::weather::MAX_LIVE_STRIKES);
    assert!(
        weather.strikes().all(|(id, _, _)| id != first),
        "the oldest ended"
    );
    assert!(sky_flash(&weather).is_lit());
    weather.step_strikes(10.0);
    assert_eq!(weather.strikes().count(), 0);
    assert_eq!(sky_flash(&weather), SkyFlash::NONE);
}

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
        std::time::Duration::from_millis(STEP_MS),
    ));
    app.add_plugins((regia_app::MinimalPlugins, WeatherPlugin));
    app.insert_resource(Weather::new(WeatherState::OVERCAST));
    app
}

/// Lit bolt meshes and lights in the world, as `(meshes, lights)`.
fn bolts(app: &mut App) -> (usize, usize) {
    let world = app.world_mut();
    let meshes = world
        .query::<(&LightningBolt, &MeshRenderer)>()
        .iter(world)
        .filter(|(b, r)| !b.light && r.material.emissive_intensity > 0.0)
        .count();
    let lights = world
        .query::<(&LightningBolt, &PointLight)>()
        .iter(world)
        .filter(|(b, l)| b.light && l.intensity > 0.0)
        .count();
    (meshes, lights)
}

fn all_bolts(app: &mut App) -> usize {
    let world = app.world_mut();
    world.query::<&LightningBolt>().iter(world).count()
}

/// A strike made before frame N's update lights frame N (sky flash, emissive bolt, point light),
/// stays lit every frame of its duration, and on frame N + duration the flash is off and the bolt
/// entities are gone.
#[test]
fn strike_lights_frame_n_and_is_gone_by_n_plus_duration() {
    let mut app = app();
    for _ in 0..4 {
        app.update();
    }
    assert!(
        !app.world()
            .get_resource::<SkyFlash>()
            .is_some_and(SkyFlash::is_lit)
    );
    assert_eq!(all_bolts(&mut app), 0);
    let s = strike(42);
    let frames = (s.duration() / (STEP_MS as f64 / 1000.0)).round() as usize;
    assert_eq!(frames, 8);
    let id = app
        .world_mut()
        .resource_mut::<Weather>()
        .strike(s)
        .expect("strike");
    for k in 0..frames {
        app.update();
        let flash = *app.world().resource::<SkyFlash>();
        assert!(flash.is_lit(), "frame N + {k}: the sky flash is lit");
        assert_eq!(
            bolts(&mut app),
            (1, 1),
            "frame N + {k}: one lit bolt and one light"
        );
        if k == 0 {
            let expected = s.sky_radiance(0.0);
            assert_eq!(flash.radiance, expected, "frame N is the flash's peak");
            assert_eq!(flash.source, s.channel_top());
            let world = app.world_mut();
            let (bolt, light, global) = world
                .query::<(&LightningBolt, &PointLight, &regia_scene::GlobalTransform)>()
                .single(world)
                .expect("one light");
            assert_eq!(bolt.strike, id);
            assert_eq!(light.intensity, s.light_lumens);
            assert_eq!(global.translation().to_array(), s.light_position());
        }
    }
    app.update();
    let flash = app.world().resource::<SkyFlash>();
    assert!(!flash.is_lit(), "frame N + duration: the flash is over");
    assert_eq!(*flash, SkyFlash::NONE);
    assert_eq!(all_bolts(&mut app), 0, "frame N + duration: the bolt is gone");
    assert_eq!(app.world().resource::<Weather>().strikes().count(), 0);
}

/// Two apps given the same strike on the same frame draw the same bolt mesh, bit for bit.
#[test]
fn two_clients_draw_the_same_bolt() {
    let mut meshes = Vec::new();
    for _ in 0..2 {
        let mut app = app();
        app.update();
        app.world_mut().resource_mut::<Weather>().strike(strike(0xB0_17));
        app.update();
        let world = app.world_mut();
        let renderer = world
            .query::<(&LightningBolt, &MeshRenderer)>()
            .single(world)
            .expect("one bolt mesh")
            .1
            .clone();
        meshes.push(renderer.mesh);
    }
    assert_eq!(
        bytemuck::cast_slice::<_, u8>(&meshes[0].vertices),
        bytemuck::cast_slice::<_, u8>(&meshes[1].vertices)
    );
    assert_eq!(meshes[0].indices, meshes[1].indices);
}

/// The bolt's bytes for a fixed strike, pinned: every platform draws this exact bolt.
#[test]
fn bolt_geometry_is_pinned_across_platforms() {
    let hash = bolt_geometry_hash(&strike(0x0123_4567_89AB_CDEF));
    eprintln!("bolt mesh hash {hash:#018x}");
    assert_eq!(hash, PINNED_BOLT_HASH, "bolt geometry changed: {hash:#018x}");
}

const PINNED_BOLT_HASH: u64 = 0xD640_D7B9_DCE5_8E8E;

/// Weather taken out of the world mid-strike takes the flash with it: the sky does not stay lit.
#[test]
fn removing_the_weather_ends_the_flash() {
    let mut app = app();
    app.update();
    app.world_mut().resource_mut::<Weather>().strike(strike(3));
    app.update();
    assert!(app.world().resource::<SkyFlash>().is_lit());
    app.world_mut().remove_resource::<Weather>();
    app.update();
    assert_eq!(*app.world().resource::<SkyFlash>(), SkyFlash::NONE);
}
