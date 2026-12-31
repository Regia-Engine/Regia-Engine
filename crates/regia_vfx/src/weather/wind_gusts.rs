// SPDX-License-Identifier: MPL-2.0
//! The weather side of the wind field (spec 141 § 5.4, ADR-11450): gust fronts drawn from a
//! seeded Poisson process, and blast fronts turned into `Blast` wind sources.
//!
//! Every simulation tick, after `regia_scene::wind_field::advance_wind_field`,
//! [`drive_wind_gusts`] copies the weather's gustiness into the [`WindField`] and draws at most
//! one new [`GustFront`]: a Bernoulli trial per tick with probability `λ / hz` (the discrete
//! form of a Poisson process of rate `λ`), whose uniform numbers are a hash of the field's seed
//! and the tick, so a replay or a client with the same seed and weather draws the same fronts.
//! The rate is one front per 20 s at gustiness 0.15 and 8 m/s, proportional to the gustiness
//! and to the mean speed (clamped to 0.25-3 times); each front's direction is the mean veered
//! by up to ±20°, its lateral extent 100-400 m, rise 10-20 m, decay 40-80 m, gust factor
//! 1.2-1.8 (higher in storms, gustiness above 0.5) and travel speed 1.0-1.2 times the mean. It
//! spawns on a line 400 m upwind of the field's focus, offset up to 150 m across.
//!
//! [`blast_fronts_to_wind_sources`] gives every crash blast front (`vfx.blast_gust`,
//! [`crate::crash::BlastGusts`]) a `Blast` wind source once, at its origin, with the crash's
//! TNT equivalent and its decaying front, so the field's front reaches each point on the
//! tick the crash's own front does.
//!
//! Provenance: the Poisson process and its Bernoulli discretisation are textbook; the gust
//! parameter ranges are spec 141 § 5.4. The code is original.

use std::collections::BTreeSet;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_scene::Transform;
use regia_scene::wind_field::{
    GustFront, WIND_BLAST_DECAYING_FRONT, WindField, WindFieldAdvance, WindFieldPlugin, WindSource,
    WindSourceKind, lowbias32,
};

use super::{Weather, WeatherConfig};
use crate::crash::{BlastGusts, SURFACE_BURST_FACTOR};

/// Gust fronts per second at gustiness 0.15 and an 8 m/s mean.
pub const GUST_BASE_RATE_PER_S: f32 = 1.0 / 20.0;
/// How far upwind of the focus a front spawns, meters.
pub const GUST_SPAWN_UPWIND_M: f32 = 400.0;
/// Below this mean speed no fronts are drawn, m/s.
pub const GUST_MIN_MEAN_M_PER_S: f32 = 0.5;

fn unit(seed: u64, tick: u64, draw: u32) -> f32 {
    let h = lowbias32(
        (seed as u32)
            ^ lowbias32(
                ((seed >> 32) as u32)
                    ^ lowbias32((tick as u32) ^ lowbias32(((tick >> 32) as u32) ^ lowbias32(draw))),
            ),
    );
    (h >> 8) as f32 / 16_777_216.0
}

/// The gust front the weather draws on `tick`, if any (a pure function of its inputs).
#[must_use]
pub fn draw_gust_front(
    seed: u64,
    tick: u64,
    hz: f32,
    mean_m_per_s: [f32; 2],
    gustiness: f32,
    focus_m: [f32; 3],
) -> Option<GustFront> {
    let speed = mean_m_per_s[0].hypot(mean_m_per_s[1]);
    if !(speed.is_finite() && speed >= GUST_MIN_MEAN_M_PER_S && gustiness > 0.0 && hz > 0.0) {
        return None;
    }
    let g = gustiness.min(1.0);
    let rate = GUST_BASE_RATE_PER_S * (g / 0.15) * (speed / 8.0).clamp(0.25, 3.0);
    if unit(seed, tick, 0) >= rate / hz {
        return None;
    }
    let veer = (unit(seed, tick, 1) * 2.0 - 1.0) * 20.0_f32.to_radians();
    let (sin, cos) = veer.sin_cos();
    let mean_dir = [mean_m_per_s[0] / speed, mean_m_per_s[1] / speed];
    let dir = [
        mean_dir[0] * cos - mean_dir[1] * sin,
        mean_dir[0] * sin + mean_dir[1] * cos,
    ];
    let storm = (g - 0.5).max(0.0) * 1.2;
    let factor = 1.2 + 0.6 * unit(seed, tick, 5) + storm;
    let across = (unit(seed, tick, 7) * 2.0 - 1.0) * 150.0;
    Some(GustFront {
        spawn_tick: tick,
        origin_m: [
            focus_m[0] - dir[0] * GUST_SPAWN_UPWIND_M - dir[1] * across,
            focus_m[2] - dir[1] * GUST_SPAWN_UPWIND_M + dir[0] * across,
        ],
        direction: dir,
        speed_m_per_s: (1.0 + 0.2 * unit(seed, tick, 6)) * speed,
        strength_m_per_s: speed * (factor - 1.0),
        lateral_extent_m: 100.0 + 300.0 * unit(seed, tick, 2),
        rise_m: 10.0 + 10.0 * unit(seed, tick, 3),
        decay_m: 40.0 + 40.0 * unit(seed, tick, 4),
    })
}

/// `FixedUpdate`, after the field advanced: copies the weather's gustiness (times the config's
/// `gust_scale`) into the [`WindField`] and draws this tick's gust front.
pub fn drive_wind_gusts(
    weather: Option<Res<Weather>>,
    config: Option<Res<WeatherConfig>>,
    field: Option<ResMut<WindField>>,
) {
    let Some(mut field) = field else {
        return;
    };
    let _span = tracing::trace_span!("drive_wind_gusts").entered();
    if let Some(weather) = weather.as_deref() {
        let scale = config.as_deref().map_or(1.0, |c| c.wind.gust_scale);
        let g = (weather.current().gustiness * scale).clamp(0.0, 1.0);
        if g.is_finite() && field.gustiness != g {
            field.gustiness = g;
        }
    }
    if field.off {
        return;
    }
    let gust = draw_gust_front(
        field.seed,
        field.tick,
        field.tick_hz,
        field.mean_m_per_s,
        field.effective_gustiness(),
        field.focus_m,
    );
    if let Some(gust) = gust {
        field.push_gust(gust);
    }
}

/// `Update`, after the crash fronts are published: gives every new blast front a `Blast` wind
/// source at its origin (while a [`WindField`] exists). Each front converts once.
pub fn blast_fronts_to_wind_sources(
    gusts: Option<Res<BlastGusts>>,
    field: Option<Res<WindField>>,
    mut converted: Local<BTreeSet<Entity>>,
    mut commands: Commands,
) {
    let (Some(gusts), Some(field)) = (gusts, field) else {
        return;
    };
    let live: BTreeSet<Entity> = gusts.fronts().iter().map(|f| f.source).collect();
    converted.retain(|e| live.contains(e));
    for front in gusts.fronts() {
        if !converted.insert(front.source) {
            continue;
        }
        let charge_kg = front.scale.tonnes() * 1_000.0 * SURFACE_BURST_FACTOR;
        if !(charge_kg.is_finite() && charge_kg > 0.0) {
            continue;
        }
        let back = (front.elapsed.max(0.0) * f64::from(field.tick_hz)).round() as u64;
        commands.spawn((
            Transform::from_translation(front.origin),
            WindSource {
                kind: WindSourceKind::Blast {
                    charge_kg,
                    front_speed_m_per_s: WIND_BLAST_DECAYING_FRONT,
                    start_tick: field.tick.saturating_sub(back),
                },
                gameplay: false,
            },
        ));
    }
}

/// The wind field driven by the weather: adds [`WindFieldPlugin`], [`drive_wind_gusts`] after the
/// field's advance and [`blast_fronts_to_wind_sources`]. Opt-in (not part of
/// [`crate::VfxPlugin`]): insert a [`WindField`] to turn the field on.
#[derive(Default)]
pub struct WindFieldWeatherPlugin;

impl Plugin for WindFieldWeatherPlugin {
    fn build(&self, app: &mut App) {
        // A host that added `WindFieldPlugin` itself gets one copy (the app skips the duplicate).
        app.add_plugins(WindFieldPlugin);
        app.add_systems(FixedUpdate, drive_wind_gusts.after(WindFieldAdvance))
            .add_systems(Update, blast_fronts_to_wind_sources);
    }
}

/// A gust as a velocity vector at its peak (for tests and tools): direction times strength.
#[must_use]
pub fn gust_peak_vector(gust: &GustFront) -> Vec3 {
    Vec3::new(
        gust.direction[0] * gust.strength_m_per_s,
        0.0,
        gust.direction[1] * gust.strength_m_per_s,
    )
}

#[cfg(test)]
mod tests {
    use super::super::WeatherState;
    use super::*;

    fn draws(seed: u64, ticks: u64, mean: [f32; 2], g: f32) -> Vec<GustFront> {
        (0..ticks)
            .filter_map(|t| draw_gust_front(seed, t, 60.0, mean, g, [0.0; 3]))
            .collect()
    }

    /// Spec 141 § 5.4: the draws are a pure function of the seed and the tick, arrive at the
    /// configured rate, and every parameter stays in its range.
    #[test]
    fn gust_draws_are_seeded_poisson_within_the_spec_ranges() {
        let mean = [8.0, 0.0];
        let a = draws(42, 360_000, mean, 0.15);
        assert_eq!(
            a,
            draws(42, 360_000, mean, 0.15),
            "the same seed draws the same fronts"
        );
        assert_ne!(a, draws(43, 360_000, mean, 0.15), "another seed draws others");
        // 6000 s at one per 20 s: 300 expected, Poisson σ ≈ 17.
        let n = a.len() as f32;
        assert!((n - 300.0).abs() < 4.0 * 17.3, "{n} fronts");
        for g in &a {
            let angle = g.direction[1].atan2(g.direction[0]).to_degrees();
            assert!(angle.abs() <= 20.0 + 1.0e-3, "{angle}");
            assert!((100.0..=400.0).contains(&g.lateral_extent_m));
            assert!((10.0..=20.0).contains(&g.rise_m));
            assert!((40.0..=80.0).contains(&g.decay_m));
            let factor = 1.0 + g.strength_m_per_s / 8.0;
            assert!((1.2 - 1.0e-4..=1.8 + 1.0e-4).contains(&factor), "{factor}");
            assert!((8.0 - 1.0e-4..=9.6 + 1.0e-3).contains(&g.speed_m_per_s));
            // Upwind of the focus.
            let along = -(g.origin_m[0] * g.direction[0] + g.origin_m[1] * g.direction[1]);
            assert!((along - GUST_SPAWN_UPWIND_M).abs() < 1.0e-2, "{along}");
        }
        // Twice the gustiness, about twice the fronts; calm air draws none.
        let stormy = draws(42, 360_000, mean, 0.3).len() as f32;
        assert!((stormy / n - 2.0).abs() < 0.4, "{stormy} vs {n}");
        assert!(draws(42, 100_000, [0.2, 0.0], 0.5).is_empty());
        assert!(draws(42, 100_000, mean, 0.0).is_empty());
    }

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins(WindFieldWeatherPlugin);
        app
    }

    /// The driver copies the weather's gustiness and fills the field's gust list on its own
    /// ticks; an off field draws nothing.
    #[test]
    fn the_weather_drives_the_field_gusts() {
        let mut app = app();
        let mut state = WeatherState::CLEAR;
        state.gustiness = 0.6;
        app.insert_resource(Weather::new(state));
        app.insert_resource(WindField::with_mean([10.0, 2.0]));
        app.insert_resource(regia_scene::weather::SceneWind::manual([10.0, 2.0]));
        let mut seen = 0usize;
        for _ in 0..6_000 {
            app.world_mut().run_schedule(FixedUpdate);
            seen = seen.max(app.world().resource::<WindField>().gusts.len());
        }
        let field = app.world().resource::<WindField>();
        assert_eq!(field.gustiness, 0.6);
        assert!(seen > 0, "fronts were drawn in 100 s of storm");
        assert!(field.gusts.len() <= regia_scene::wind_field::WIND_GUSTS_MAX);
        app.insert_resource(regia_scene::weather::SceneWind {
            mode: regia_scene::weather::SceneWindMode::Off,
            ..regia_scene::weather::SceneWind::CALM
        });
        app.world_mut().resource_mut::<WindField>().gusts.clear();
        for _ in 0..6_000 {
            app.world_mut().run_schedule(FixedUpdate);
        }
        assert!(app.world().resource::<WindField>().gusts.is_empty());
    }

    #[test]
    fn the_peak_vector_points_along_the_front() {
        let g = draws(7, 100_000, [0.0, 9.0], 0.5)[0];
        let v = gust_peak_vector(&g);
        assert!(v.z > 0.0 && v.y == 0.0, "{v:?}");
    }

    /// A 6 m/s trade (gustiness 0.08) draws fronts, and fewer of them than the same speed at
    /// the open-land gustiness 0.15. A zero mean draws none.
    #[test]
    fn a_trade_draws_fewer_fronts_than_the_same_speed_with_an_open_gust() {
        let mean = [6.0, 0.0];
        let trade = draws(7, 216_000, mean, 0.08).len();
        let open = draws(7, 216_000, mean, 0.15).len();
        assert!(trade > 0, "{trade}");
        assert!(trade < open, "trade {trade} open {open}");
        assert!(draws(7, 216_000, [0.0, 0.0], 0.08).is_empty());
    }
}
