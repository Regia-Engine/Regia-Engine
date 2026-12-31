// SPDX-License-Identifier: MIT-0
//! One-knob overrides for a measurement run.
//!
//! The process environment is read once ([`install_from_env`]) and applied on top of the
//! chosen render profile ([`apply`]) and the window ([`WindowAdjust`]). Unset variables leave
//! the profile and the window alone. A set variable with a bad value is an error, so a run
//! cannot silently measure the wrong knob.
//!
//! [`OFFSCREEN`] (`WxH`) draws that many physical pixels with no window surface. The camera
//! walks [`orbit_eye`] by frame index, so two runs with the same warm-up and frame count see
//! the same poses.

use std::sync::OnceLock;

use regia_render::{GiMode, RenderSettings};

/// Environment keys this module reads.
pub const RENDER_SCALE: &str = "REGIA_MEASURE_RENDER_SCALE";
/// `1` presents without waiting for vertical blank.
pub const NO_VSYNC: &str = "REGIA_MEASURE_NO_VSYNC";
/// `WxH` logical pixels for the window (the OS backing scale still applies).
pub const LOGICAL: &str = "REGIA_MEASURE_LOGICAL";
/// `1` lowers the sun-cascade count by one preset step (4 → 2, 2 → 1).
pub const SHADOW_STEP: &str = "REGIA_MEASURE_SHADOW_STEP";
/// `off` selects ambient lighting and turns off screen-space GI and GI probes.
pub const GI: &str = "REGIA_MEASURE_GI";
/// `WxH` physical pixels. Set: draw offscreen and do not open a window.
pub const OFFSCREEN: &str = "REGIA_MEASURE_OFFSCREEN";
/// Backing scale for a draw that has no window. `1` keeps the physical size. Above 1 renders
/// at 1/S unless a render scale is also set (ADR-16436).
pub const BACKING_SCALE: &str = "REGIA_MEASURE_BACKING_SCALE";
/// Frames drawn and dropped before the measured run. Unset is [`DEFAULT_WARMUP`].
pub const WARMUP: &str = "REGIA_MEASURE_WARMUP";
/// Measured frames. Unset is [`DEFAULT_FRAMES`].
pub const FRAMES: &str = "REGIA_MEASURE_FRAMES";

/// Frames dropped before a timed run when [`WARMUP`] is unset.
pub const DEFAULT_WARMUP: u32 = 60;
/// Frames in a timed run when [`FRAMES`] is unset.
pub const DEFAULT_FRAMES: u32 = 300;

/// Knobs a measurement run asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Measure {
    /// Explicit render scale in `0.05..=1`. Clears a quality-mode scale so this value is used.
    pub render_scale: Option<f32>,
    /// Present without vertical blank.
    pub no_vsync: bool,
    /// Requested window size in logical pixels.
    pub logical_size: Option<(f64, f64)>,
    /// Drop the cascade count one preset step.
    pub shadow_step_down: bool,
    /// Ambient only: no screen-space GI and no GI probes.
    pub gi_off: bool,
    /// Offscreen target in physical pixels. `None` keeps the window or headless app.
    pub offscreen: Option<(u32, u32)>,
    /// Frames drawn and discarded before samples are kept.
    pub warmup: u32,
    /// Frames whose times are kept.
    pub frames: u32,
    /// OS backing scale for an offscreen draw. `None` leaves the policy at 1.
    pub backing_scale: Option<f32>,
}

impl Default for Measure {
    fn default() -> Self {
        Self {
            render_scale: None,
            no_vsync: false,
            logical_size: None,
            shadow_step_down: false,
            gi_off: false,
            offscreen: None,
            warmup: DEFAULT_WARMUP,
            frames: DEFAULT_FRAMES,
            backing_scale: None,
        }
    }
}

/// Window fields [`Measure`] changes. `None` keeps the caller's value.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindowAdjust {
    /// Logical size, when [`Measure::logical_size`] is set.
    pub logical_size: Option<(f64, f64)>,
    /// `Some(true)` selects immediate presentation.
    pub no_vsync: bool,
}

static INSTALLED: OnceLock<Measure> = OnceLock::new();

/// The measurement installed for this process, or the default (no overrides).
#[must_use]
pub fn current() -> Measure {
    INSTALLED.get().copied().unwrap_or_default()
}

/// Installs `measure` for later [`apply`] and [`window_adjust`] calls.
///
/// A second call is ignored. Tests that need a value call [`apply`] directly.
pub fn install(measure: Measure) {
    let _ = INSTALLED.set(measure);
}

/// Reads the process environment and installs the result.
///
/// # Errors
/// A `REGIA_MEASURE_*` variable is set to a value this module does not accept.
pub fn install_from_env() -> Result<Measure, String> {
    let measure = parse(std::env::vars())?;
    install(measure);
    Ok(measure)
}

/// Parses `REGIA_MEASURE_*` pairs. Other keys are ignored.
///
/// # Errors
/// A recognized key has a value outside its range.
pub fn parse<I, K, V>(vars: I) -> Result<Measure, String>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    let mut measure = Measure::default();
    for (key, value) in vars {
        let key = key.as_ref();
        let value = value.as_ref();
        match key {
            RENDER_SCALE => {
                let scale: f32 = value
                    .parse()
                    .map_err(|_| format!("{RENDER_SCALE}={value} is not a number"))?;
                if !scale.is_finite() || !(0.05..=1.0).contains(&scale) {
                    return Err(format!("{RENDER_SCALE} must be within 0.05..=1, got {value}"));
                }
                measure.render_scale = Some(scale);
            }
            NO_VSYNC => {
                if value != "1" {
                    return Err(format!("{NO_VSYNC} must be 1, got {value}"));
                }
                measure.no_vsync = true;
            }
            LOGICAL => measure.logical_size = Some(parse_logical(value)?),
            SHADOW_STEP => {
                if value != "1" {
                    return Err(format!("{SHADOW_STEP} must be 1, got {value}"));
                }
                measure.shadow_step_down = true;
            }
            GI => {
                if value != "off" {
                    return Err(format!("{GI} must be off, got {value}"));
                }
                measure.gi_off = true;
            }
            OFFSCREEN => measure.offscreen = Some(parse_offscreen(value)?),
            BACKING_SCALE => {
                let scale: f32 = value
                    .parse()
                    .map_err(|_| format!("{BACKING_SCALE}={value} is not a number"))?;
                if !scale.is_finite() || !(1.0..=8.0).contains(&scale) {
                    return Err(format!("{BACKING_SCALE} must be within 1..=8, got {value}"));
                }
                measure.backing_scale = Some(scale);
            }
            WARMUP => measure.warmup = parse_count(WARMUP, value, 0, 10_000)?,
            FRAMES => measure.frames = parse_count(FRAMES, value, 1, 100_000)?,
            _ => {}
        }
    }
    Ok(measure)
}

fn parse_count(key: &str, value: &str, min: u32, max: u32) -> Result<u32, String> {
    let count: u32 = value
        .parse()
        .map_err(|_| format!("{key}={value} is not a whole number"))?;
    if !(min..=max).contains(&count) {
        return Err(format!("{key} must be within {min}..={max}, got {value}"));
    }
    Ok(count)
}

fn parse_offscreen(value: &str) -> Result<(u32, u32), String> {
    let Some((w, h)) = value.split_once('x') else {
        return Err(format!("{OFFSCREEN} wants WxH, got {value}"));
    };
    let width: u32 = w
        .parse()
        .map_err(|_| format!("{OFFSCREEN} width {w} is not a whole number"))?;
    let height: u32 = h
        .parse()
        .map_err(|_| format!("{OFFSCREEN} height {h} is not a whole number"))?;
    if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) {
        return Err(format!(
            "{OFFSCREEN} must be within 1x1 and 8192x8192, got {value}"
        ));
    }
    Ok((width, height))
}

/// Eye on a horizontal circle around `target`, at `eye`'s height.
///
/// Frame 0 is `eye`. Frame `cycle` is `eye` again. `cycle` of 0 is treated as one frame,
/// so the eye stays put. The angle is `atan2(dz, dx)` plus `frame / cycle` turns, so the
/// same index is the same pose in every run.
#[must_use]
pub fn orbit_eye(eye: [f32; 3], target: [f32; 3], frame: u32, cycle: u32) -> [f32; 3] {
    let cycle = cycle.max(1);
    let dx = eye[0] - target[0];
    let dz = eye[2] - target[2];
    let radius = (dx * dx + dz * dz).sqrt();
    if radius < 1.0e-4 {
        return eye;
    }
    let start = dz.atan2(dx);
    let turns = (frame % cycle) as f32 / cycle as f32;
    let angle = start + std::f32::consts::TAU * turns;
    [
        target[0] + radius * angle.cos(),
        eye[1],
        target[2] + radius * angle.sin(),
    ]
}

/// Mean and nearest-rank percentiles of frame times, in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimeStats {
    /// Samples that went into the figures.
    pub count: u32,
    /// Arithmetic mean. Zero when `count` is 0.
    pub mean_ms: f64,
    /// Nearest-rank 50th percentile.
    pub p50_ms: f64,
    /// Nearest-rank 95th percentile.
    pub p95_ms: f64,
}

impl TimeStats {
    /// Percentiles of `samples_ms`. An empty slice is all zeros.
    ///
    /// Nearest rank is `ceil(percent / 100 * n)`, the same rank the renderer's offscreen
    /// bench uses, so a row lines up with that report.
    #[must_use]
    pub fn from_samples(samples_ms: &[f64]) -> Self {
        if samples_ms.is_empty() {
            return Self {
                count: 0,
                mean_ms: 0.0,
                p50_ms: 0.0,
                p95_ms: 0.0,
            };
        }
        let mut sorted = samples_ms.to_vec();
        sorted.sort_by(f64::total_cmp);
        let rank = |percent: usize| -> f64 {
            let index = (percent * sorted.len()).div_ceil(100).clamp(1, sorted.len()) - 1;
            sorted[index]
        };
        let sum: f64 = sorted.iter().sum();
        Self {
            count: u32::try_from(sorted.len()).unwrap_or(u32::MAX),
            mean_ms: sum / sorted.len() as f64,
            p50_ms: rank(50),
            p95_ms: rank(95),
        }
    }
}

/// Frames per second implied by a mean frame time. Zero when the mean is not positive.
#[must_use]
pub fn implied_fps(mean_ms: f64) -> f64 {
    if mean_ms.is_finite() && mean_ms > 0.0 {
        1000.0 / mean_ms
    } else {
        0.0
    }
}

fn parse_logical(value: &str) -> Result<(f64, f64), String> {
    let Some((w, h)) = value.split_once('x') else {
        return Err(format!("{LOGICAL} wants WxH, got {value}"));
    };
    let width: f64 = w
        .parse()
        .map_err(|_| format!("{LOGICAL} width {w} is not a number"))?;
    let height: f64 = h
        .parse()
        .map_err(|_| format!("{LOGICAL} height {h} is not a number"))?;
    if !width.is_finite()
        || !height.is_finite()
        || width < 1.0
        || height < 1.0
        || width > 8192.0
        || height > 8192.0
    {
        return Err(format!("{LOGICAL} must be within 1x1 and 8192x8192, got {value}"));
    }
    Ok((width, height))
}

/// Writes the measurement knobs onto `settings`.
///
/// A render scale clears `upscale_quality`, so the explicit scale is the one drawn (the
/// profile's temporal upscaler still runs). Shadow step-down follows the preset ladder:
/// a count of 4 or more becomes 2, and a count of 2 or 3 becomes 1. A count of 0 or 1
/// stays. The translucent cascade count uses the same steps. GI off selects
/// `GiMode::Ambient` and clears the screen-space GI and probe flags.
pub fn apply(measure: &Measure, settings: &mut RenderSettings) {
    if let Some(scale) = measure.render_scale {
        settings.profile.render_scale = scale;
        settings.profile.upscale_quality = None;
    }
    if measure.shadow_step_down {
        settings.profile.csm_cascade_count = step_down_count(settings.profile.csm_cascade_count);
        settings.profile.translucent_shadow_cascades =
            step_down_count(settings.profile.translucent_shadow_cascades);
    }
    if measure.gi_off {
        settings.profile.gi = GiMode::Ambient;
        settings.profile.screen_space_gi = false;
        settings.profile.gi_probes = false;
    }
}

/// The next lower cascade count on the preset ladder (4 → 2, 2 → 1).
#[must_use]
pub fn step_down_count(count: u32) -> u32 {
    match count {
        0 | 1 => count,
        2 | 3 => 1,
        _ => 2,
    }
}

/// The window changes `measure` asks for.
#[must_use]
pub fn window_adjust(measure: &Measure) -> WindowAdjust {
    WindowAdjust {
        logical_size: measure.logical_size,
        no_vsync: measure.no_vsync,
    }
}

/// One JSON object describing the knobs and the profile fields they touch.
#[must_use]
pub fn summary(measure: &Measure, settings: &RenderSettings) -> String {
    let profile = &settings.profile;
    format!(
        "{{\"render_scale\":{:.4},\"upscale_quality\":{},\"temporal_upscaler\":\"{:?}\",\"spatial_upscaler\":\"{:?}\",\"anti_aliasing\":\"{:?}\",\"csm_cascades\":{},\"csm_resolution\":{},\"shadow_filter\":\"{:?}\",\"translucent_shadow_cascades\":{},\"gi\":\"{:?}\",\"screen_space_gi\":{},\"gi_probes\":{},\"ssao\":\"{:?}\",\"bloom\":{},\"volumetric_fog\":{},\"volumetric_clouds\":{},\"ssr\":{},\"contact_shadows\":{},\"no_vsync\":{},\"logical\":{},\"shadow_step_down\":{},\"gi_off\":{},\"offscreen\":{},\"warmup\":{},\"frames\":{},\"backing_scale\":{}}}",
        profile.render_scale,
        profile
            .upscale_quality
            .map(|mode| format!("\"{}\"", mode.name()))
            .unwrap_or_else(|| "null".to_string()),
        profile.temporal_upscaler,
        profile.spatial_upscaler,
        profile.anti_aliasing,
        profile.csm_cascade_count,
        profile.csm_resolution,
        profile.shadow_filter,
        profile.translucent_shadow_cascades,
        profile.gi,
        profile.screen_space_gi,
        profile.gi_probes,
        profile.ssao,
        profile.bloom,
        profile.volumetric_fog,
        profile.volumetric_clouds,
        profile.ssr,
        profile.contact_shadows,
        measure.no_vsync,
        measure
            .logical_size
            .map(|(w, h)| format!("\"{w}x{h}\""))
            .unwrap_or_else(|| "null".to_string()),
        measure.shadow_step_down,
        measure.gi_off,
        measure
            .offscreen
            .map(|(w, h)| format!("\"{w}x{h}\""))
            .unwrap_or_else(|| "null".to_string()),
        measure.warmup,
        measure.frames,
        measure
            .backing_scale
            .map(|scale| format!("{scale:.3}"))
            .unwrap_or_else(|| "null".to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::RenderProfilePreset;

    fn high() -> RenderSettings {
        RenderSettings::from_profile(RenderProfilePreset::DesktopHigh)
    }

    #[test]
    fn unset_keys_leave_desktop_high_alone() {
        let measure = parse([("OTHER", "1")]).expect("parse");
        let mut settings = high();
        let before = settings.profile.render_scale;
        apply(&measure, &mut settings);
        assert_eq!(settings.profile.render_scale, before);
        assert_eq!(settings.profile.csm_cascade_count, 4);
        assert_eq!(settings.profile.gi, GiMode::Probes);
        assert!(!measure.no_vsync);
    }

    #[test]
    fn render_scale_clears_the_quality_mode() {
        let measure = parse([(RENDER_SCALE, "0.75")]).expect("parse");
        let mut settings = high();
        settings.profile.upscale_quality = Some(regia_render::UpscaleQuality::Quality);
        apply(&measure, &mut settings);
        assert!((settings.profile.render_scale - 0.75).abs() < 1e-6);
        assert!(settings.profile.upscale_quality.is_none());
    }

    #[test]
    fn shadow_step_follows_the_preset_ladder() {
        assert_eq!(step_down_count(4), 2);
        assert_eq!(step_down_count(2), 1);
        assert_eq!(step_down_count(1), 1);
        let measure = parse([(SHADOW_STEP, "1")]).expect("parse");
        let mut settings = high();
        apply(&measure, &mut settings);
        assert_eq!(settings.profile.csm_cascade_count, 2);
        assert_eq!(settings.profile.translucent_shadow_cascades, 2);
        assert_eq!(settings.profile.csm_resolution, 2048);
    }

    #[test]
    fn gi_off_selects_ambient_without_screen_or_probes() {
        let measure = parse([(GI, "off")]).expect("parse");
        let mut settings = high();
        apply(&measure, &mut settings);
        assert_eq!(settings.profile.gi, GiMode::Ambient);
        assert!(!settings.profile.screen_space_gi);
        assert!(!settings.profile.gi_probes);
        assert_eq!(settings.profile.csm_cascade_count, 4);
    }

    #[test]
    fn a_bad_value_is_an_error() {
        assert!(parse([(RENDER_SCALE, "2")]).is_err());
        assert!(parse([(NO_VSYNC, "yes")]).is_err());
        assert!(parse([(LOGICAL, "0x720")]).is_err());
        assert!(parse([(SHADOW_STEP, "2")]).is_err());
        assert!(parse([(GI, "none")]).is_err());
        assert!(parse([(OFFSCREEN, "2560")]).is_err());
        assert!(parse([(OFFSCREEN, "0x720")]).is_err());
        assert!(parse([(WARMUP, "-1")]).is_err());
        assert!(parse([(FRAMES, "0")]).is_err());
        assert!(parse([(BACKING_SCALE, "0.5")]).is_err());
        assert!(parse([(BACKING_SCALE, "9")]).is_err());
    }

    #[test]
    fn backing_scale_parses_and_stays_off_the_profile() {
        let measure = parse([(BACKING_SCALE, "2")]).expect("parse");
        assert_eq!(measure.backing_scale, Some(2.0));
        assert!(measure.render_scale.is_none());
        let mut settings = high();
        let before = settings.profile.render_scale;
        apply(&measure, &mut settings);
        assert_eq!(settings.profile.render_scale, before);
    }

    #[test]
    fn offscreen_size_and_counts_parse_and_default() {
        let unset = parse([("OTHER", "1")]).expect("parse");
        assert_eq!(unset.offscreen, None);
        assert_eq!(unset.warmup, DEFAULT_WARMUP);
        assert_eq!(unset.frames, DEFAULT_FRAMES);
        let measure = parse([(OFFSCREEN, "2560x1440"), (WARMUP, "60"), (FRAMES, "300")]).expect("parse");
        assert_eq!(measure.offscreen, Some((2560, 1440)));
        assert_eq!(measure.warmup, 60);
        assert_eq!(measure.frames, 300);
    }

    #[test]
    fn the_orbit_starts_and_ends_on_the_same_eye() {
        let eye = [60.0, 46.0, -170.0];
        let target = [0.0, 36.0, -100.0];
        let start = orbit_eye(eye, target, 0, 360);
        for (got, want) in start.into_iter().zip(eye) {
            assert!((got - want).abs() < 1.0e-3, "{got} vs {want}");
        }
        let again = orbit_eye(eye, target, 360, 360);
        for (got, want) in again.into_iter().zip(eye) {
            assert!((got - want).abs() < 1.0e-3, "{got} vs {want}");
        }
        let mid = orbit_eye(eye, target, 180, 360);
        let dx = mid[0] - eye[0];
        let dz = mid[2] - eye[2];
        assert!(dx * dx + dz * dz > 1.0, "half a turn should leave the start eye");
        assert!((mid[1] - eye[1]).abs() < 1.0e-6);
        assert_eq!(orbit_eye(eye, target, 7, 360), orbit_eye(eye, target, 7, 360));
    }

    #[test]
    fn time_stats_use_the_nearest_rank() {
        let samples: Vec<f64> = (1..=100).map(f64::from).collect();
        let stats = TimeStats::from_samples(&samples);
        assert_eq!(stats.count, 100);
        assert!((stats.mean_ms - 50.5).abs() < 1.0e-9);
        assert!((stats.p50_ms - 50.0).abs() < 1.0e-9);
        assert!((stats.p95_ms - 95.0).abs() < 1.0e-9);
        assert_eq!(TimeStats::from_samples(&[]).count, 0);
        assert!((implied_fps(20.0) - 50.0).abs() < 1.0e-9);
        assert_eq!(implied_fps(0.0), 0.0);
    }

    #[test]
    fn logical_size_and_vsync_reach_the_window_adjust() {
        let measure = parse([(LOGICAL, "640x360"), (NO_VSYNC, "1")]).expect("parse");
        let adjust = window_adjust(&measure);
        assert_eq!(adjust.logical_size, Some((640.0, 360.0)));
        assert!(adjust.no_vsync);
    }
}
