// SPDX-License-Identifier: MPL-2.0
//! Rain and grit on the lens of one camera (`book/agents/lens-weather.md`, ADR-16458).
//!
//! [`LensWeather`] is screen-space weather on the glass in front of a camera: water droplets that
//! refract the frame and run along a wipe direction, and grit that dims the frame under small
//! specks and veils it slightly. It lives in [`PostSettings::lens_weather`]; `None` (the default)
//! records nothing, so the frame is byte-identical to a build without the pass. A camera entity
//! carrying the [`LensWeather`] component sets it for that camera's view only.
//!
//! [`LensWeatherPass`] draws it at [`crate::GraphSlot::BeforePost`], on the scene-referred HDR
//! image before the camera lens and the post stack, so exposure and tonemapping treat the bent
//! light like the rest of the frame.

use regia_app::prelude::*;

use crate::post::PostSettings;

pub mod gpu;

pub use gpu::{LENS_WEATHER_PASS_NAME, LensWeatherCounters, LensWeatherPass, lens_weather_counters};

/// Range of [`LensWeather::rain`]: 0 is dry glass, 1 a downpour.
pub const RAIN_RANGE: (f32, f32) = (0.0, 1.0);
/// Range of [`LensWeather::grit`]: 0 is clean glass, 1 heavy dust.
pub const GRIT_RANGE: (f32, f32) = (0.0, 1.0);
/// Longest [`LensWeather::wipe_dir`] the pass uses: droplets run at most this many times the
/// nominal speed.
pub const MAX_WIPE_SPEED: f32 = 4.0;

/// Rain and grit on the lens of one camera.
///
/// Put it in [`PostSettings::lens_weather`] for every view built from those settings, or on a
/// camera entity for that camera alone (it replaces the project's for that view). Values outside
/// their ranges are clamped and non-finite values read as 0 ([`Self::sanitized`]).
#[derive(Component, Debug, Clone, Copy, PartialEq, Default)]
pub struct LensWeather {
    /// Water on the glass, [`RAIN_RANGE`]: how many droplets there are and how large they grow.
    /// Each droplet bends the frame behind it into a small inverted image of its surroundings.
    pub rain: f32,
    /// Dust and grit on the glass, [`GRIT_RANGE`]: dark specks and a slight veil over the frame.
    pub grit: f32,
    /// Where droplets run across the frame, in viewport space with x right and y up (`[0, -1]`
    /// runs them down, as on still glass; `[0, 1]` up, as airflow pushes them over a moving
    /// canopy). Its length scales the speed: 1 is the nominal speed, about a seventh of the view's
    /// height per second, up to [`MAX_WIPE_SPEED`]. `[0, 0]` leaves droplets beading in place.
    /// Grit does not move.
    pub wipe_dir: [f32; 2],
}

impl LensWeather {
    /// Dry, clean glass: records nothing.
    pub const OFF: Self = Self {
        rain: 0.0,
        grit: 0.0,
        wipe_dir: [0.0, 0.0],
    };

    /// The weather with every value finite and in range: strengths clamped to their ranges, a
    /// non-finite strength 0, a non-finite wipe direction `[0, 0]` and a longer one shortened to
    /// [`MAX_WIPE_SPEED`].
    #[must_use]
    pub fn sanitized(&self) -> Self {
        let strength = |v: f32, (lo, hi): (f32, f32)| if v.is_finite() { v.clamp(lo, hi) } else { 0.0 };
        let [x, y] = self.wipe_dir;
        let wipe_dir = if x.is_finite() && y.is_finite() {
            let len = (x * x + y * y).sqrt();
            if len > MAX_WIPE_SPEED {
                [x * MAX_WIPE_SPEED / len, y * MAX_WIPE_SPEED / len]
            } else {
                [x, y]
            }
        } else {
            [0.0, 0.0]
        };
        Self {
            rain: strength(self.rain, RAIN_RANGE),
            grit: strength(self.grit, GRIT_RANGE),
            wipe_dir,
        }
    }

    /// Whether the sanitized weather draws anything (rain or grit above 0).
    #[must_use]
    pub fn is_active(&self) -> bool {
        let s = self.sanitized();
        s.rain > 0.0 || s.grit > 0.0
    }

    /// The unit direction droplets run in and their speed relative to the nominal one; `None`
    /// when they bead in place (`wipe_dir` shorter than 1e-4).
    #[must_use]
    pub fn wipe(&self) -> Option<([f32; 2], f32)> {
        let [x, y] = self.sanitized().wipe_dir;
        let len = (x * x + y * y).sqrt();
        (len >= 1.0e-4).then(|| ([x / len, y / len], len))
    }

    /// Sets this weather for a camera's view: replaces the project's
    /// [`PostSettings::lens_weather`] (what the runtime does for a camera with the component).
    pub fn apply_camera(&self, post: &mut PostSettings) {
        post.lens_weather = Some(*self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_post_settings_carry_no_lens_weather() {
        assert_eq!(PostSettings::default().lens_weather, None);
        assert_eq!(PostSettings::golden_deterministic().lens_weather, None);
        assert_eq!(LensWeather::default(), LensWeather::OFF);
        assert!(!LensWeather::OFF.is_active());
    }

    #[test]
    fn rain_on_still_glass_runs_down() {
        let weather = LensWeather {
            rain: 0.6,
            grit: 0.0,
            wipe_dir: [0.0, -1.0],
        };
        assert!(weather.is_active());
        assert_eq!(weather.wipe(), Some(([0.0, -1.0], 1.0)));
        let mut post = PostSettings::default();
        weather.apply_camera(&mut post);
        assert_eq!(post.lens_weather, Some(weather));
    }

    #[test]
    fn bad_values_are_sanitized() {
        let weather = LensWeather {
            rain: f32::NAN,
            grit: 7.0,
            wipe_dir: [f32::INFINITY, 0.0],
        }
        .sanitized();
        assert_eq!(weather.rain, 0.0);
        assert_eq!(weather.grit, 1.0);
        assert_eq!(weather.wipe_dir, [0.0, 0.0]);
        assert_eq!(weather.wipe(), None);
        let fast = LensWeather {
            wipe_dir: [30.0, 40.0],
            ..LensWeather::OFF
        };
        let (dir, speed) = fast.wipe().unwrap_or(([0.0; 2], 0.0));
        assert!((speed - MAX_WIPE_SPEED).abs() < 1.0e-5);
        assert!((dir[0] - 0.6).abs() < 1.0e-6 && (dir[1] - 0.8).abs() < 1.0e-6);
        let negative = LensWeather {
            rain: -1.0,
            grit: -0.5,
            ..LensWeather::OFF
        };
        assert!(!negative.is_active());
    }
}
