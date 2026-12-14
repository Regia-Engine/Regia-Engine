// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 14 "Shelter" bars on the CPU mirror (ADR-11116).

use super::*;
use crate::wind_field::WindField;

/// A calm-turbulence field blowing `mean` with `shelter` installed.
fn field_with(mean: [f32; 2], shelter: WindShelter) -> WindField {
    let mut field = WindField::with_mean(mean);
    field.turbulence_override = Some(0.0);
    field.gustiness_override = Some(0.0);
    field.set_shelter(shelter);
    field
}

fn speed(field: &WindField, p: [f32; 3]) -> f32 {
    let v = field.sample(p, 600).velocity;
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

/// Flat ground at 0 over x ∈ [0, 640), z ∈ [−96, 96) and a 10 m wall, 2 m thick, across the
/// whole width at x = 100 (spec 121 geometry rasterized at 2 m).
pub(super) fn wall_inputs() -> ShelterInputs {
    let terrain = HeightGrid::filled([0.0, -96.0], 8.0, 80, 24, 0.0);
    let mut geometry = HeightGrid::filled([0.0, -96.0], GEOMETRY_CELL_DEFAULT_M, 320, 96, 0.0);
    geometry.raise_box([99.0, -96.0], [101.0, 96.0], 10.0);
    ShelterInputs {
        terrain,
        geometry: Some(geometry),
        canopy: None,
        settings: ShelterSettings::default(),
        generation: 1,
    }
}

/// Spec 141 § 14 Shelter: behind a 10 m wall the wind is at most 0.5 of the free stream at 3 `H`
/// and at least 0.8 by 15 `H` (and after). The GPU half of the bar is
/// `regia_render/tests/foliage_weather.rs::wall_shelters_the_lee`.
#[test]
fn wall_shelters_the_lee() {
    let field = field_with([10.0, 0.0], wall_inputs().build());
    let h = 10.0f32;
    let at = |x: f32| speed(&field, [x, 2.0, 0.0]);
    let free = at(40.0);
    assert!(free > 1.0, "free stream {free}");
    let upwind = at(80.0) / free;
    println!("upwind of the wall at 2 H: {upwind:.3} of free stream");
    assert!((upwind - 1.0).abs() < 1e-6, "no shelter upwind: {upwind}");
    let mut rows = Vec::new();
    for xh in [1.0f32, 2.0, 3.0, 5.0, 8.0, 10.0, 15.0, 20.0, 25.0] {
        let ratio = at(100.0 + xh * h) / free;
        rows.push((xh, ratio));
        println!("x = {xh:>4} H: {ratio:.3} of free stream");
    }
    let ratio_at = |xh: f32| rows.iter().find(|r| r.0 == xh).map_or(f32::NAN, |r| r.1);
    assert!(ratio_at(3.0) <= 0.5, "3 H: {}", ratio_at(3.0));
    for xh in [15.0, 20.0, 25.0] {
        assert!(ratio_at(xh) >= 0.8, "{xh} H: {}", ratio_at(xh));
    }
    // Recovery is monotone past the quiet zone.
    for pair in rows.windows(2).filter(|w| w[0].0 >= 5.0) {
        assert!(pair[1].1 >= pair[0].1 - 1e-6, "{pair:?}");
    }
    // Wake turbulence: raised in the lee, by at most 1.5×.
    let (_, wake) = field.shelter_at([130.0, 2.0, 0.0]);
    assert!(wake > 1.2 && wake <= SHELTER_WAKE_MAX, "wake {wake}");
    // The shelter fades above the wall: at 2 H up the lee is free.
    let high = speed(&field, [130.0, 25.0, 0.0]) / speed(&field, [40.0, 25.0, 0.0]);
    assert!((high - 1.0).abs() < 1e-5, "above 2 H: {high}");
    // A wind from the other side is not sheltered at x = 130 (the wall is downwind of it).
    let reverse = field_with([-10.0, 0.0], wall_inputs().build());
    let back = speed(&reverse, [130.0, 2.0, 0.0]) / speed(&reverse, [300.0, 2.0, 0.0]);
    assert!((back - 1.0).abs() < 1e-5, "wall downwind: {back}");
}

/// Spec 141 § 5.3: a hilltop speeds the wind up by the low-hill relation `Δu/u ≈ 2 h / L_half`,
/// capped at 1.6×.
#[test]
fn hilltop_speeds_up() {
    let (h, sigma, top) = (40.0f32, 200.0f32, 400.0f32);
    let terrain = HeightGrid::from_fn([0.0, -64.0], 4.0, 200, 32, |x, _| {
        let d = (x - top) / sigma;
        h * (-(d * d)).exp()
    });
    let shelter = ShelterInputs {
        terrain: terrain.clone(),
        geometry: None,
        canopy: None,
        settings: ShelterSettings::default(),
        generation: 1,
    }
    .build();
    let field = field_with([10.0, 0.0], shelter);
    let ground = |x: f32| terrain.bilinear(x, 0.0).unwrap_or(0.0);
    let at = |x: f32| speed(&field, [x, ground(x) + 10.0, 0.0]);
    let flat = at(8.0);
    let crest = at(top);
    let ratio = crest / flat;
    let l_half = sigma * std::f32::consts::LN_2.sqrt();
    println!(
        "crest/flat at 10 m: {ratio:.3} (2 h / L_half = {:.3} at the ground)",
        2.0 * h / l_half
    );
    assert!(ratio > 1.2, "the crest is windier: {ratio}");
    assert!(ratio <= 1.0 + SHELTER_HILL_MAX + 1e-5, "capped: {ratio}");
    // The ground under the crest is the terrain's: the profile measures from it.
    assert!((field.ground_at(top, 0.0) - h).abs() < 0.5);
    // The lee foot of the hill is sheltered.
    let lee = at(top + 1.2 * sigma) / flat;
    println!("lee foot: {lee:.3}");
    assert!(lee < 1.0, "lee {lee}");
}

/// Spec 141 § 5.3 Canopy: a clearing is windier than the forest floor around it.
#[test]
fn clearing_is_windier_than_forest_floor() {
    let (cx, cz, radius) = (200.0f32, 0.0f32, 40.0f32);
    let mut canopy = CanopyMap::open([0.0, -200.0], CANOPY_CELL_DEFAULT_M, 100, 100);
    let mut x = 2.0;
    while x < 400.0 {
        let mut z = -198.0;
        while z < 200.0 {
            let (dx, dz) = (x - cx, z - cz);
            if (dx * dx + dz * dz).sqrt() > radius {
                canopy.add_plant(x, z, 3.0, 20.0);
            }
            z += 6.0;
        }
        x += 6.0;
    }
    let (h_forest, d_forest) = canopy.at(100.0, 0.0).expect("forest cell");
    assert!(h_forest == 20.0 && d_forest > 0.3, "{h_forest} {d_forest}");
    assert_eq!(canopy.at(cx, cz), Some((0.0, 0.0)), "the clearing is open");
    let shelter = ShelterInputs {
        terrain: HeightGrid::filled([0.0, -200.0], 8.0, 50, 50, 0.0),
        geometry: None,
        canopy: Some(canopy),
        settings: ShelterSettings::default(),
        generation: 1,
    }
    .build();
    let field = field_with([8.0, 0.0], shelter);
    let clearing = speed(&field, [cx, 2.0, cz]);
    let floor = speed(&field, [100.0, 2.0, 0.0]);
    let floor_downwind = speed(&field, [300.0, 2.0, 0.0]);
    let open = speed(&field_with([8.0, 0.0], WindShelter::default()), [cx, 2.0, cz]);
    println!(
        "2 m up: open ground {open:.2}, clearing {clearing:.2}, forest floor {floor:.2} / {floor_downwind:.2} m/s"
    );
    assert!(clearing > 2.0 * floor, "clearing {clearing} vs floor {floor}");
    assert!(clearing > 2.0 * floor_downwind);
    assert!(clearing < open, "the forest edge still shelters the clearing");
    // Above the canopy the forest's own wind is not calmed by the profile.
    assert!(speed(&field, [100.0, 40.0, 0.0]) > 4.0 * floor);
}

/// The table stays inside its ranges and a missing table changes nothing.
#[test]
fn shelter_factors_stay_in_range() {
    let shelter = wall_inputs().build();
    let table = shelter.table.as_deref().expect("table");
    assert!(table.is_valid());
    for chunk in table.entries.as_chunks::<SHELTER_ENTRY_FLOATS>().0 {
        assert!(chunk.iter().all(|v| v.is_finite() && *v >= 0.0), "{chunk:?}");
        assert!(chunk[2] <= 1.0 && chunk[3] <= SHELTER_HILL_MAX);
    }
    for deg in (0..360).step_by(7) {
        let a = (deg as f32).to_radians();
        let blend = sector_blend([a.cos(), a.sin()]);
        for x in (0..640).step_by(13) {
            let (s, w) = shelter.factors([x as f32, 3.0, 5.0], blend, 0.0);
            assert!((SHELTER_MIN_SPEED..=1.0 + SHELTER_HILL_MAX).contains(&s), "{s}");
            assert!((1.0..=SHELTER_WAKE_MAX).contains(&w), "{w}");
        }
    }
    let none = WindShelter::default();
    assert_eq!(none.factors([1.0, 2.0, 3.0], (0, 1, 0.5), 0.0), (1.0, 1.0));
    let plain = WindField::with_mean([6.0, 1.0]);
    let mut with_empty = plain.clone();
    with_empty.set_shelter(WindShelter::default());
    assert_eq!(
        plain.sample([3.0, 4.0, 5.0], 77),
        with_empty.sample([3.0, 4.0, 5.0], 77)
    );
}

/// The sector blend picks the two sectors around the wind and is exact on a sector's axis.
#[test]
fn sector_blend_brackets_the_wind() {
    assert_eq!(sector_blend([1.0, 0.0]), (0, 1, 0.0));
    let (a, b, t) = sector_blend([0.0, 1.0]);
    assert_eq!((a, b), (4, 5));
    assert!(t.abs() < 1e-5);
    let (a, b, t) = sector_blend([1.0, -1.0e-3]);
    assert_eq!((a, b), (15, 0));
    assert!(t > 0.99);
    assert_eq!(sector_blend([0.0, 0.0]), (0, 1, 0.0));
}

/// The windbreak curve: quiet to 5 H, 0.8 by 15 H, monotone recovery.
#[test]
fn windbreak_curve_matches_its_bars() {
    assert_eq!(windbreak_speed(0.0), 1.0);
    assert!(windbreak_speed(3.0) <= 0.5);
    assert!(windbreak_speed(15.0) >= 0.8);
    assert!(windbreak_speed(60.0) > 0.99);
    let mut last = 0.0;
    for i in 0..400 {
        let s = windbreak_speed(i as f32 * 0.25);
        if i as f32 * 0.25 > SHELTER_QUIET_END_H {
            assert!(s >= last);
        }
        last = s;
    }
}

/// Spec 141 § 5.3: the table is rebuilt by a background job after an edit (the inputs'
/// generation changes); frames never wait for it.
#[test]
fn shelter_rebuilds_in_the_background_after_an_edit() {
    use regia_app::prelude::*;
    let mut app = App::new();
    app.add_plugins(crate::wind_field::WindFieldPlugin);
    app.insert_resource(crate::weather::SceneWind::manual([10.0, 0.0]));
    app.insert_resource(field_with([10.0, 0.0], WindShelter::default()));
    app.insert_resource(wall_inputs());
    fn wait(app: &mut App, builds: u64) {
        for _ in 0..1_000_000 {
            app.update();
            if app.world().resource::<ShelterJob>().builds >= builds {
                return;
            }
            std::thread::yield_now();
        }
        panic!("the shelter build never finished");
    }
    wait(&mut app, 1);
    let lee = |app: &App| {
        app.world()
            .resource::<WindField>()
            .shelter_at([130.0, 2.0, 0.0])
            .0
    };
    assert!(lee(&app) < 0.5, "the wall shelters: {}", lee(&app));
    assert_eq!(app.world().resource::<WindField>().shelter.generation, 1);
    // An edit: the wall is gone.
    {
        let mut inputs = app.world_mut().resource_mut::<ShelterInputs>();
        inputs.geometry = None;
        inputs.generation = 2;
    }
    wait(&mut app, 2);
    assert_eq!(lee(&app), 1.0, "rebuilt without the wall");
    assert!(!app.world().resource::<ShelterJob>().running());
}
