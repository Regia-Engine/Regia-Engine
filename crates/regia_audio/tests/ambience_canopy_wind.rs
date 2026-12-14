// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 6.6 (ADR-11116): the ambience `Rustle` layer reads the canopy wind at the listener
//! from the wind field's CPU mirror, so a gust front is heard arriving through the trees.

use regia_audio::{AmbienceBed, AmbienceInputs, canopy_wind_at};
use regia_scene::weather::SceneWind;
use regia_scene::wind_field::{GustFront, WindField};

const HZ: u64 = 60;

/// A steady 4 m/s breeze along +X with one gust front leaving a line 240 m upwind of the
/// listener at tick 0, travelling at 8 m/s: its peak reaches the listener after about 30 s.
fn field() -> WindField {
    let mut field = WindField::with_mean([4.0, 0.0]);
    field.turbulence_override = Some(0.0);
    field.gustiness_override = Some(0.0);
    field.tick_hz = HZ as f32;
    assert!(field.push_gust(GustFront {
        spawn_tick: 0,
        origin_m: [-240.0, 0.0],
        direction: [1.0, 0.0],
        speed_m_per_s: 8.0,
        strength_m_per_s: 8.0,
        lateral_extent_m: 200.0,
        rise_m: 15.0,
        decay_m: 60.0,
    }));
    field
}

/// Spec 141 § 14 (`ambience_hears_the_front`): the rustle layer's level rises as the gust front
/// reaches the listener, while the scene wind (the global vector) stays the same.
#[test]
fn ambience_hears_the_front() {
    let mut field = field();
    let scene = SceneWind::manual([4.0, 0.0]);
    let listener = [0.0f32, 1.7, 0.0];
    let mut bed = AmbienceBed::forest();
    let mut levels = Vec::new();
    let mut winds = Vec::new();
    let arrival = field.gusts[0]
        .peak_tick_at([listener[0], listener[2]], HZ as f32)
        .expect("the front reaches the listener");
    println!("the front's peak reaches the listener at tick {arrival}");
    let end = arrival + 2 * HZ;
    for tick in 0..=end {
        field.tick = tick;
        let inputs = bed
            .hear(Some(&scene), None)
            .with_canopy_wind(Some(&field), listener);
        bed.step(&inputs, 1.0 / HZ as f32);
        if tick % HZ == 0 || tick == arrival {
            let level = bed.level_db("rustle").expect("the forest bed has a rustle layer");
            levels.push((tick, level));
            winds.push((tick, inputs.canopy_wind_m_per_s.expect("sampled")));
        }
    }
    for ((tick, db), (_, w)) in levels.iter().zip(&winds) {
        println!(
            "t = {:>5.1} s: canopy wind {w:5.2} m/s, rustle {db:6.1} dB",
            *tick as f32 / HZ as f32
        );
    }
    let at = |t: u64| levels.iter().find(|(k, _)| *k == t).map_or(f32::NAN, |(_, l)| *l);
    let before = at(arrival - 10 * HZ - arrival % HZ);
    let peak = levels
        .iter()
        .filter(|(t, _)| *t >= arrival)
        .map(|(_, l)| *l)
        .fold(f32::NEG_INFINITY, f32::max);
    println!("10 s before the front {before:.1} dB, at the front {peak:.1} dB");
    assert!(
        peak > before + 3.0,
        "the rustle rises as the front arrives: {before} -> {peak}"
    );
    // The canopy wind itself rose with the front; the global scene wind did not change.
    let w_before = winds
        .iter()
        .find(|(t, _)| *t == arrival - 10 * HZ - arrival % HZ)
        .map_or(0.0, |w| w.1);
    let w_peak = winds
        .iter()
        .filter(|(t, _)| *t >= arrival)
        .map(|w| w.1)
        .fold(0.0f32, f32::max);
    assert!(w_peak > w_before + 4.0, "{w_before} -> {w_peak}");
    assert_eq!(scene.speed(), 4.0);
    // The helper reads the same mirror sample.
    field.tick = arrival;
    let direct = canopy_wind_at(&field, listener);
    assert!((direct - w_peak).abs() < 2.0, "{direct} vs {w_peak}");
}

/// Without a wind field the rustle layer follows the scene wind exactly as before.
#[test]
fn rustle_without_a_field_follows_the_scene_wind() {
    let scene = SceneWind::manual([6.0, 0.0]);
    let bed = AmbienceBed::forest();
    let plain = bed.hear(Some(&scene), None);
    let with = plain.with_canopy_wind(None, [0.0, 0.0, 0.0]);
    assert_eq!(plain, with);
    assert_eq!(with.canopy_wind_m_per_s, None);
    assert_eq!(with.rustle_wind_m_per_s(), 6.0);
    let field = WindField {
        off: true,
        ..WindField::with_mean([6.0, 0.0])
    };
    let off = AmbienceInputs::default().with_canopy_wind(Some(&field), [0.0, 1.0, 0.0]);
    assert_eq!(off.canopy_wind_m_per_s, Some(0.0));
}
