// SPDX-License-Identifier: MPL-2.0
//! ADR-17526: every reader of a blast's front (the crash's arrival and shake, the dust wall, the
//! shock ring, the trees, the wind on bodies, the grass, the scheduled shakes) sees it on the same
//! step, at five distances, three scales and three rates.
#![cfg(feature = "client")]

use regia_app::prelude::*;
use regia_core::blast_front::SURFACE_BURST_FACTOR;
use regia_core::math::Vec3;
use regia_framework::camera::shock_wave::ShockWaveProfile;
use regia_framework::ground_shock::GroundShock;
use regia_framework::physics_wind::{WindDrag, air_velocity_at, drag_velocity};
use regia_framework::shock_shake::ShockShake;
use regia_render::foliage_dynamics::{FoliageForceKind, FoliageForceSources};
use regia_scene::wind_field::{
    WIND_BLAST_DECAYING_FRONT, WindField, WindSource, WindSourceInstance, WindSourceKind,
};
use regia_vfx::crash::{
    ActiveFront, CrashBurst, CrashEventKind, CrashScale, CrashSequence, CrashTier, GroundClass,
    SHOCK_FRONT_SPEED, WALL_EMITTER_PREFIX, advance_crash_sequence, blast_arrival_seconds,
    blast_arrival_step, blast_front_reached, crash_dust, grass_gust_for,
};
use regia_vfx::impact_fx::ShockFrontRingSpec;
use regia_vfx::scene::VfxLibrary;
use regia_vfx::{VfxMedium, VfxScene};

const TONNES: [f32; 3] = [1.0, 250.0, 1_000.0];
const RATES: [f32; 3] = [30.0, 60.0, 120.0];
/// Metres per `W^(1/3)` of the crash: inside the dust wall out to the showcase camera and past it.
const REACHES: [f32; 5] = [3.0, 6.0, 15.0, 52.5, 90.0];

/// Two metres up: the wind field is calm at the ground itself.
const SITE: Vec3 = Vec3::new(0.0, 2.0, 0.0);

fn effective_kg(scale: CrashScale) -> f32 {
    scale.tonnes() * 1_000.0 * SURFACE_BURST_FACTOR
}

fn blast_field(scale: CrashScale, hz: f32) -> WindField {
    let mut field = WindField {
        turbulence_override: Some(0.0),
        tick_hz: hz,
        ..WindField::default()
    };
    field.set_sources(vec![WindSourceInstance {
        id: 1,
        position: SITE.to_array(),
        source: WindSource {
            kind: WindSourceKind::Blast {
                charge_kg: effective_kg(scale),
                front_speed_m_per_s: WIND_BLAST_DECAYING_FRONT,
                start_tick: 0,
            },
            gameplay: false,
        },
    }]);
    field
}

/// The first step at or after `from` on which `seen` holds (`None` within 200 steps).
fn first_step(from: u64, mut seen: impl FnMut(u64) -> bool) -> Option<u64> {
    (from..from + 200).find(|&n| seen(n))
}

fn crash_arrival_step(scale: CrashScale, listener: Vec3, hz: f32) -> u64 {
    let mut scene = VfxScene::new(VfxLibrary::new());
    let crash = CrashBurst {
        position: SITE,
        scale,
        fires: false,
        column: false,
        ..CrashBurst::default()
    };
    let mut seq = CrashSequence::new(crash, 0.0);
    (0..10_000u64)
        .find(|_| {
            advance_crash_sequence(&mut scene, &mut seq, 1.0 / hz, CrashTier::Lite, Some(listener))
                .iter()
                .any(|k| matches!(k, CrashEventKind::BlastArrived { .. }))
        })
        .expect("the blast arrives")
}

#[test]
fn every_reader_sees_the_front_on_one_step() {
    for tonnes in TONNES {
        let scale = CrashScale::from_tonnes(tonnes);
        let kg = effective_kg(scale);
        let mut last = 0.0;
        for reach in REACHES {
            let d = reach * (scale.tonnes() * 1_000.0).cbrt();
            let arrival = blast_arrival_seconds(scale, d);
            assert!(arrival > last, "arrivals are ordered by distance");
            assert!(arrival < f64::from(d / SHOCK_FRONT_SPEED), "ahead of sound");
            last = arrival;
            let at = SITE + Vec3::X * d;
            for hz in RATES {
                let what = format!("{tonnes} t, {d} m, {hz} Hz");
                let want = blast_arrival_step(scale, d, hz);
                let from = want.saturating_sub(100);
                let time = |n: u64| n as f64 / f64::from(hz);

                assert_eq!(
                    crash_arrival_step(scale, at, hz),
                    want,
                    "shake and sound event: {what}"
                );
                assert_eq!(
                    first_step(from, |n| blast_front_reached(scale, time(n), d)),
                    Some(want),
                    "front test: {what}"
                );

                // Grass: the gust's radius reaches the blades.
                let grass = first_step(from, |n| {
                    let front = ActiveFront {
                        source: Entity::PLACEHOLDER,
                        origin: SITE,
                        normal: Vec3::Y,
                        scale,
                        elapsed: time(n),
                        prev_elapsed: time(n),
                    };
                    grass_gust_for(&[front], at).is_some_and(|g| g.radius >= d)
                });
                assert_eq!(grass, Some(want), "grass: {what}");

                // Wind field, and the push it gives a body. The arrival step blows outward at
                // every rate, near a small blast too.
                let mut field = blast_field(scale, hz);
                let wind = first_step(from, |n| field.sample(at.to_array(), n).velocity_vec3().x > 0.0);
                assert_eq!(wind, Some(want), "wind: {what}");
                let body = first_step(from, |n| {
                    field.tick = n;
                    let air = air_velocity_at(None, Some(&field), at);
                    drag_velocity(Vec3::ZERO, air, &WindDrag::default(), 1.225, 1.0, 1.0 / hz).x > 0.0
                });
                assert_eq!(body, Some(want), "body push: {what}");

                // Trees.
                let mut forces = FoliageForceSources::default();
                forces.add(SITE.to_array(), FoliageForceKind::blast_front(kg, 0.5, 0), None);
                let trees = first_step(from, |n| {
                    forces.sample(at.to_array(), n, hz).overpressure_pa > 0.0
                });
                assert_eq!(trees, Some(want), "trees: {what}");

                // The impact set's shock ring.
                let ring = ShockFrontRingSpec {
                    initial_radius_m: 0.0,
                    speed_mps: 0.0,
                    charge_kg: kg,
                    max_radius_m: 2.0 * d,
                    ..ShockFrontRingSpec::default()
                };
                let ring = first_step(from, |n| ring.radius_and_speed_at(time(n) as f32).0 >= d);
                assert_eq!(ring, Some(want), "ring: {what}");

                // Scheduled shakes.
                let shake = ShockShake {
                    speed_m_s: 0.0,
                    charge_kg: kg,
                    ..ShockShake::default()
                };
                assert_eq!(shake.arrival_frame(d, hz, 0), want, "shock shake: {what}");
                let steps = |delay: f64| (delay * f64::from(hz) - 1.0e-9).ceil() as u64;
                let ground = GroundShock {
                    yield_kt: scale.tonnes() * 1.0e-3,
                    ..GroundShock::default()
                };
                assert_eq!(steps(ground.air_delay_f64(d)), want, "airblast: {what}");
                let wave = ShockWaveProfile {
                    speed_m_s: 0.0,
                    charge_kg: kg,
                    ..ShockWaveProfile::crater_blast()
                };
                assert_eq!(steps(wave.delay_f64(d)), want, "camera wave: {what}");
            }
        }
        // The dust wall's rings leave just ahead of the front that reaches them.
        for tier in CrashTier::ALL {
            let dust = crash_dust(GroundClass::Mud, scale, tier, &VfxMedium::earth());
            let walls = dust
                .emitters
                .iter()
                .filter(|e| e.name.starts_with(WALL_EMITTER_PREFIX));
            for (e, r) in walls.zip(scale.wall_rings(tier)) {
                let lead = blast_arrival_seconds(scale, r) as f32 - e.delay;
                assert!((0.0..=0.03).contains(&lead), "{tonnes} t, {}: {lead}", e.name);
            }
        }
    }
}

/// What a constant speed gives is what it gave: distance over speed, in every reader.
#[test]
fn a_constant_speed_is_untouched() {
    let d = 3_308.9f32;
    let sound = f64::from(d) / 343.0;
    assert_eq!(
        f64::from(ShockShake::default().arrival_delay_s(d)),
        f64::from(sound as f32)
    );
    assert_eq!(ShockShake::default().arrival_frame(d, 60.0, 0), 579);
    assert_eq!(GroundShock::legacy().air_delay_f64(d), sound);
    let set = GroundShock {
        air_speed_m_s: 343.0,
        ..GroundShock::default()
    };
    assert_eq!(set.air_delay_f64(d), sound);
    assert_eq!(ShockWaveProfile::crater_blast().delay_f64(d), sound);
    assert_eq!(
        ShockFrontRingSpec::default().radius_and_speed_at(0.5),
        (3.0 + 343.0 * 0.5, 343.0)
    );
}

/// A blast pushes bodies and fells trees, so the decaying path has the same bits on every target.
#[test]
fn the_blast_wind_and_tree_load_bits_are_pinned() {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut feed = |v: f32| hash = (hash ^ u64::from(v.to_bits())).wrapping_mul(0x0000_0100_0000_01b3);
    let scale = CrashScale::SHOWCASE;
    let field = blast_field(scale, 60.0);
    let mut forces = FoliageForceSources::default();
    forces.add(
        [0.0; 3],
        FoliageForceKind::blast_front(effective_kg(scale), 0.5, 0),
        None,
    );
    for i in 1..60u16 {
        let d = 30.0 * f32::from(i);
        let step = blast_arrival_step(scale, d, 60.0);
        for n in step..step + 20 {
            field
                .sample([d, SITE.y, 0.0], n)
                .velocity
                .into_iter()
                .for_each(&mut feed);
            let load = forces.sample([d, SITE.y, 0.0], n, 60.0);
            load.velocity.into_iter().for_each(&mut feed);
            feed(load.overpressure_pa);
        }
    }
    assert_eq!(hash, 0x18d9_5a73_9019_9fe8, "{hash:#018x}");
}
