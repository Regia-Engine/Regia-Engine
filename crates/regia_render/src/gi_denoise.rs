// SPDX-License-Identifier: MPL-2.0
//! Spatio-temporal denoising and accumulation of a noisy per-pixel GI signal (ADR-864).
//!
//! The input is one frame of indirect diffuse irradiance with a few rays per pixel or fewer
//! (the screen-space gather, a stochastic probe lookup, a future per-pixel ray tracer) plus the
//! frame's guides: the shading normal, the linear view depth and the motion of each pixel since
//! the previous frame. The output is a stable, low-noise irradiance image. Three passes run per
//! frame, the same on the CPU ([`GiDenoiser`], the reference) and on the GPU
//! ([`GiDenoiseGpu`], `shaders/gi_denoise.wgsl`):
//!
//! 1. **Temporal accumulation with history validation.** Each pixel reprojects into the
//!    previous frame with its motion vector and reads the history bilinearly. A tap is used only
//!    when its depth is within [`GiDenoiseSettings::depth_tolerance`] (relative) of the pixel's,
//!    its normal within [`GiDenoiseSettings::normal_tolerance`] (cosine), it lies on screen and it
//!    holds history. Disoccluded pixels, pixels revealed at the screen edge, pixels whose surface
//!    changed and every pixel after [`GiDenoiser::reset`] (a camera cut) start a new history.
//!    The new sample blends in with weight `max(1 / n, alpha)` for a history of `n` frames, so a
//!    young history converges as a running mean and a settled one as an exponential average. The
//!    first two luminance moments accumulate beside the colour. **Anti-lag:** per
//!    [`GiDenoiseSettings::antilag_block`]-pixel square, when this frame's mean input and the
//!    reprojected history's mean differ by more than [`GiDenoiseSettings::antilag_sigma`]
//!    standard errors, the square takes the new frame in with at least the relative size of the
//!    change (the history-shortening idea of Schied et al. 2018, from block statistics).
//! 2. **Variance estimate.** The temporal variance `E[l²] − E[l]²` of a settled pixel guides
//!    the spatial filter. A pixel with fewer than
//!    [`GiDenoiseSettings::spatial_variance_frames`] frames of history estimates its moments (and
//!    its colour) over a depth- and normal-weighted window instead, and boosts that variance by
//!    `frames / n`.
//! 3. **Edge-avoiding à-trous wavelet filter.** [`GiDenoiseSettings::atrous_iterations`] passes
//!    of a 5×5 B3-spline kernel with step 1, 2, 4, …, each tap weighted by depth (against the
//!    local depth gradient), normal and luminance. The luminance weight is scaled by the
//!    standard deviation of the pixel, blurred 3×3 over its own surface: where the estimate is
//!    noisy the filter blurs wide, where it has converged it keeps edges. Variance is filtered with the squared
//!    weights so the next pass sees the reduced noise. At pixels whose
//!    history confidence is below 1 the variance prefilter uses the center and four axial
//!    neighbors at spacings below eight pixels, and wider scales use the propagated variance
//!    directly. Full confidence changes nothing (ADR-17127).
//!
//! **History confidence from retraced samples** ([`confidence`], ADR-16976). Where the source of
//! the signal can trace a previous frame's sample again in the current scene, the `denoise_retraced`
//! calls take one such sample per [`GiDenoiseSettings::confidence_divisor`]-pixel cell. The
//! relative difference between the stored and the retraced radiance, spread and smoothed over the
//! cells of the same surface, becomes a confidence in 0..1 that shortens the history in step 1
//! before the new sample is blended in: the light moved, so the old frames are wrong whatever the
//! noise says. The anti-lag above reads the same change out of noisy block means and stays as the
//! fallback, and as the only detector for signals with nothing to retrace.
//!
//! **Signals that hold the surface color.** The filter averages light, not texture: a signal with
//! the surface color multiplied in would lose the texture's contrast. The `denoise_demodulated`
//! calls take the surface's reflectance as well, divide the input by it before step 1 and
//! multiply the output by it after step 3 (Schied et al. 2017; [`demodulate`]). The history and the
//! variance then belong to the divided signal. The plain calls do no division at all.
//! [`grid`] shows every stage of a frame side by side.
//!
//! [`metrics`] scores a sequence (noise against the ground truth, frame-to-frame flicker,
//! bias, edge leak, shadow-edge error, disocclusion error, lag after a lighting change) and
//! [`scenario`] generates the deterministic synthetic sequences the regression tests and the
//! agent method `seeing.gi_denoise_check` (`book/agents/gi-denoise.md`) run through it.
//!
//! ## Provenance
//!
//! Schied, Kaplanyan, Wyman, Patney, Chaitanya, Burgess, Liu, Dachsbacher, Lefohn, Salvi,
//! "Spatiotemporal Variance-Guided Filtering: Real-Time Reconstruction for Path-Traced Global
//! Illumination", HPG 2017: temporal accumulation of colour and luminance moments, reprojection
//! validated by depth and normal, the spatial variance fallback for young histories, the
//! variance-guided luminance edge-stopping weight. Dammertz, Sewtz, Hanika, Lensch,
//! "Edge-Avoiding À-Trous Wavelet Transform for fast Global Illumination Filtering", HPG 2010:
//! the à-trous wavelet with the B3-spline kernel and edge-stopping functions. Schied, Peters,
//! Dachsbacher, "Gradient Estimation for Real-Time Adaptive Temporal Filtering", HPG 2018: a
//! detected change in the shading shortens the temporal history (here detected from per-square
//! means and their standard error instead of re-shaded gradient samples). Written from the
//! papers; the parameter values are the papers' defaults except where ADR-864 records a
//! measured change.
//!
//! The per-pixel short-average change detector ([`GiDenoiseSettings::fast_frames`]) compares a
//! fast exponential average of the input luminance against the long history's mean, as in an
//! exponentially-weighted moving-average control chart: Yang, Greenfield and Blake, "Fast
//! bilateral filtering for natural images" (and its temporal extension), 2009, and the Shewhart
//! / EWMA control-chart detection rules. Written from those public sources; the parameter values
//! are the defaults of the `GiDenoiseSettings` `fast_*` fields.
//!
//! The history confidence ([`confidence`]) is the temporal-gradient idea of Schied, Peters and
//! Dachsbacher 2018 at a fifth of the resolution: a previous sample evaluated again in the current
//! scene, the relative difference filtered over the sparse grid, the history shortened by it.
//! Written from the paper; the filter (a maximum pass, then means, both stopped by the
//! reprojection's depth and normal tests) and the shortening rule are recorded in ADR-16976.

pub mod confidence;
pub mod demodulate;
pub(crate) mod gpu;
pub mod grid;
pub(crate) mod grid_gpu;
pub mod metrics;
pub mod scenario;

pub use confidence::{GiConfidence, GiRetraceSample};
pub use gpu::{GiDenoiseGpu, GiDenoiseGpuTime};
pub use grid::{GiDenoiseGrid, GiDenoiseStages};

use demodulate::Reflectance;

/// Most à-trous passes [`GiDenoiseSettings::atrous_iterations`] accepts (step 32 px).
pub const MAX_ATROUS_ITERATIONS: u32 = 6;
/// Largest window radius [`GiDenoiseSettings::variance_radius`] accepts (9×9).
pub const MAX_VARIANCE_RADIUS: u32 = 4;
/// Largest square [`GiDenoiseSettings::antilag_block`] accepts.
pub const MAX_ANTILAG_BLOCK: u32 = 32;
/// Largest input value kept; anything above (and every NaN, infinity or negative) is
/// sanitized before it can enter the history.
pub const MAX_INPUT: f32 = 65_504.0;

/// The 5×5 B3-spline à-trous kernel, by tap distance from the centre (1/16, 1/4, 3/8).
const B3: [f32; 3] = [3.0 / 8.0, 1.0 / 4.0, 1.0 / 16.0];
/// Fewest summed bilinear weight of valid history taps that still counts as history.
const MIN_HISTORY_WEIGHT: f32 = 0.01;
/// Keeps the luminance weight finite where the variance is exactly zero.
const LUMINANCE_EPSILON: f32 = 1e-10;
/// Fewest pixels with history an anti-lag square needs before its means are compared.
const MIN_ANTILAG_SAMPLES: u32 = 8;
/// A neighbour whose depth differs from the pixel's by more than this fraction is across a
/// depth edge and does not count toward the pixel's depth gradient.
const GRADIENT_EDGE: f32 = 0.25;

/// How the filter accumulates and smooths. The defaults are Schied et al.'s, except
/// [`Self::history_from_first_pass`] (ADR-864).
#[derive(Clone, Debug, PartialEq)]
pub struct GiDenoiseSettings {
    /// Smallest weight of the new sample in the colour history (0.2: about five frames of
    /// memory once settled). Lower is smoother and slower to follow a lighting change.
    pub alpha_color: f32,
    /// Smallest weight of the new sample in the luminance moments.
    pub alpha_moments: f32,
    /// History length cap, frames (the running mean turns into the exponential average at
    /// `1 / alpha_color` anyway; the cap only bounds the stored count).
    pub max_history: f32,
    /// A history tap is rejected when its depth differs from the pixel's by more than this
    /// fraction of the pixel's depth.
    pub depth_tolerance: f32,
    /// A history tap is rejected when the cosine between its normal and the pixel's is below
    /// this.
    pub normal_tolerance: f32,
    /// À-trous passes (0 = temporal accumulation only), at most [`MAX_ATROUS_ITERATIONS`].
    pub atrous_iterations: u32,
    /// Depth edge-stopping: a tap's depth may differ by this many times what the local depth
    /// gradient predicts over its offset.
    pub sigma_depth: f32,
    /// Depth difference always tolerated, as a fraction of the pixel's depth (keeps flat
    /// surfaces seen head-on, whose gradient is zero, from rejecting their own noise).
    pub depth_epsilon: f32,
    /// Normal edge-stopping exponent on `max(0, n_p · n_q)`.
    pub sigma_normal: f32,
    /// Luminance edge-stopping: a tap may differ by this many standard deviations.
    pub sigma_luminance: f32,
    /// Radius of the spatial variance window for young histories (3 = 7×7), at most
    /// [`MAX_VARIANCE_RADIUS`].
    pub variance_radius: u32,
    /// Histories shorter than this many frames use the spatial variance estimate.
    pub spatial_variance_frames: f32,
    /// Feed the first à-trous pass's output back as the colour history (Schied et al.) instead
    /// of the unfiltered temporal average. Off by default: on the regression scenarios the
    /// recursive blur raised the converged error by about a fifth and blurred shadow edges
    /// (ADR-864).
    pub history_from_first_pass: bool,
    /// Anti-lag: per [`Self::antilag_block`]-pixel square, the mean luminance of this frame's
    /// input is compared with the reprojected history's over the pixels that have history.
    /// When they differ by more than this many standard errors of the input's mean (a change in
    /// the lighting, not noise), every pixel of the square blends the new frame in with at least
    /// the relative size of the change and its history length is cut to match. 0 turns it off.
    /// With 5 a light going from 25 % to 100 % settles in 2 frames instead of 9 (ADR-864).
    pub antilag_sigma: f32,
    /// Side of the anti-lag squares, pixels (2..=[`MAX_ANTILAG_BLOCK`]).
    pub antilag_block: u32,
    /// Short-average change detector (rule (a)): a fast exponential average of the input
    /// luminance over this many frames, kept per pixel beside the long history. Where the short
    /// mean and the reprojected history's luminance mean differ by more than `fast_band` standard
    /// errors of the short mean plus `fast_floor` of the value, the pixel's light has changed and
    /// its history is cut to `fast_restart` frames, so the new sample takes over in three or four
    /// frames. Per-pixel where [`Self::antilag_sigma`] acts per square, so it follows a thin
    /// moving shadow edge a block average misses. The short average must be shorter than the long
    /// history (`1 / alpha_moments` frames: 5 at the defaults), or it trails instead of leading the
    /// change. 0 turns it off. (Yang et al. 2009: two exponential averages compared, as in an EWMA
    /// control chart.)
    pub fast_frames: f32,
    /// The change threshold in standard errors of the short mean (default 3, the usual limit of
    /// an EWMA control chart). At 1 the threshold sits inside the noise and still pixels trip about
    /// one frame in ten, which raises the still-area error; at 3 the moving-shadow scenario keeps
    /// the still error at or below the detector-off value while the trail still falls.
    pub fast_band: f32,
    /// The change threshold's floor, as a fraction of the value, so a steady light never trips on
    /// noise.
    pub fast_floor: f32,
    /// The history length a detected change cuts to, frames (at least 1).
    pub fast_restart: f32,
    /// History confidence from retraced samples ([`confidence`], ADR-16976): the `denoise_retraced`
    /// calls shorten the history where a previous sample, traced again in the current scene,
    /// returns a different radiance. Off by default; with it off, or on a call without retraced
    /// samples, the filter is the same bit for bit as without the feature.
    pub confidence: bool,
    /// Side of a confidence cell, pixels
    /// ([`confidence::MIN_CONFIDENCE_DIVISOR`]..=[`confidence::MAX_CONFIDENCE_DIVISOR`]): one
    /// retraced sample per cell, so at 5 a frame retraces at most one ray per 25 pixels.
    pub confidence_divisor: u32,
    /// 5×5 passes over the cells, at most [`confidence::MAX_CONFIDENCE_PASSES`]. The first takes
    /// the largest difference among the cells of the same surface, so one sample that caught a thin
    /// moving shadow edge covers the neighbors that sampled beside it; the rest are weighted means
    /// that soften the border of the shortened region. 0 uses each cell's own sample alone.
    pub confidence_passes: u32,
    /// How much relative difference empties the confidence: confidence is
    /// `1 - clamp(sensitivity × difference, 0, 1)`. At 4 a quarter of the light changing restarts
    /// the history; lower keeps more history through a small change.
    pub confidence_sensitivity: f32,
}

impl Default for GiDenoiseSettings {
    fn default() -> Self {
        Self {
            alpha_color: 0.2,
            alpha_moments: 0.2,
            max_history: 32.0,
            depth_tolerance: 0.1,
            normal_tolerance: 0.9,
            atrous_iterations: 5,
            sigma_depth: 1.0,
            depth_epsilon: 0.01,
            sigma_normal: 128.0,
            sigma_luminance: 4.0,
            variance_radius: 3,
            spatial_variance_frames: 4.0,
            history_from_first_pass: false,
            antilag_sigma: 5.0,
            antilag_block: 8,
            fast_frames: 0.0,
            fast_band: 3.0,
            fast_floor: 0.05,
            fast_restart: 1.0,
            confidence: false,
            confidence_divisor: 5,
            confidence_passes: 2,
            confidence_sensitivity: 4.0,
        }
    }
}

impl GiDenoiseSettings {
    /// Checks every field's range.
    ///
    /// # Errors
    ///
    /// [`GiDenoiseError::InvalidSetting`] naming the first field out of range.
    pub fn validate(&self) -> Result<(), GiDenoiseError> {
        let unit = |name: &'static str, v: f32| {
            if v.is_finite() && v > 0.0 && v <= 1.0 {
                Ok(())
            } else {
                Err(GiDenoiseError::invalid(name, format!("{v} is not in (0, 1]")))
            }
        };
        let positive = |name: &'static str, v: f32| {
            if v.is_finite() && v > 0.0 {
                Ok(())
            } else {
                Err(GiDenoiseError::invalid(
                    name,
                    format!("{v} is not a finite value above 0"),
                ))
            }
        };
        unit("alpha_color", self.alpha_color)?;
        unit("alpha_moments", self.alpha_moments)?;
        if !(self.max_history.is_finite() && self.max_history >= 1.0) {
            return Err(GiDenoiseError::invalid(
                "max_history",
                format!("{} is below 1 frame", self.max_history),
            ));
        }
        positive("depth_tolerance", self.depth_tolerance)?;
        if !(self.normal_tolerance.is_finite() && (-1.0..=1.0).contains(&self.normal_tolerance)) {
            return Err(GiDenoiseError::invalid(
                "normal_tolerance",
                format!("{} is not a cosine in [-1, 1]", self.normal_tolerance),
            ));
        }
        if self.atrous_iterations > MAX_ATROUS_ITERATIONS {
            return Err(GiDenoiseError::invalid(
                "atrous_iterations",
                format!("{} is above {MAX_ATROUS_ITERATIONS}", self.atrous_iterations),
            ));
        }
        positive("sigma_depth", self.sigma_depth)?;
        positive("depth_epsilon", self.depth_epsilon)?;
        positive("sigma_normal", self.sigma_normal)?;
        positive("sigma_luminance", self.sigma_luminance)?;
        if self.variance_radius > MAX_VARIANCE_RADIUS {
            return Err(GiDenoiseError::invalid(
                "variance_radius",
                format!("{} is above {MAX_VARIANCE_RADIUS}", self.variance_radius),
            ));
        }
        if !(self.spatial_variance_frames.is_finite() && self.spatial_variance_frames >= 0.0) {
            return Err(GiDenoiseError::invalid(
                "spatial_variance_frames",
                format!("{} is not a finite count of frames", self.spatial_variance_frames),
            ));
        }
        if !(self.antilag_sigma.is_finite() && self.antilag_sigma >= 0.0) {
            return Err(GiDenoiseError::invalid(
                "antilag_sigma",
                format!("{} is not a finite value of at least 0", self.antilag_sigma),
            ));
        }
        if !(2..=MAX_ANTILAG_BLOCK).contains(&self.antilag_block) {
            return Err(GiDenoiseError::invalid(
                "antilag_block",
                format!("{} is not in 2..={MAX_ANTILAG_BLOCK}", self.antilag_block),
            ));
        }
        if !(self.fast_frames.is_finite() && self.fast_frames >= 0.0) {
            return Err(GiDenoiseError::invalid(
                "fast_frames",
                format!(
                    "{} is not a finite count of frames of at least 0",
                    self.fast_frames
                ),
            ));
        }
        if !(self.fast_band.is_finite() && self.fast_band > 0.0) {
            return Err(GiDenoiseError::invalid(
                "fast_band",
                format!("{} is not a finite value above 0", self.fast_band),
            ));
        }
        if !(self.fast_floor.is_finite() && self.fast_floor >= 0.0) {
            return Err(GiDenoiseError::invalid(
                "fast_floor",
                format!("{} is not a finite value of at least 0", self.fast_floor),
            ));
        }
        if !(self.fast_restart.is_finite() && self.fast_restart >= 1.0) {
            return Err(GiDenoiseError::invalid(
                "fast_restart",
                format!("{} is below 1 frame", self.fast_restart),
            ));
        }
        let divisors = confidence::MIN_CONFIDENCE_DIVISOR..=confidence::MAX_CONFIDENCE_DIVISOR;
        if !divisors.contains(&self.confidence_divisor) {
            return Err(GiDenoiseError::invalid(
                "confidence_divisor",
                format!(
                    "{} is not in {}..={}",
                    self.confidence_divisor,
                    confidence::MIN_CONFIDENCE_DIVISOR,
                    confidence::MAX_CONFIDENCE_DIVISOR
                ),
            ));
        }
        if self.confidence_passes > confidence::MAX_CONFIDENCE_PASSES {
            return Err(GiDenoiseError::invalid(
                "confidence_passes",
                format!(
                    "{} is above {}",
                    self.confidence_passes,
                    confidence::MAX_CONFIDENCE_PASSES
                ),
            ));
        }
        positive("confidence_sensitivity", self.confidence_sensitivity)?;
        Ok(())
    }
}

/// What went wrong in a denoiser call. [`Self::code`] is the agent protocol's error code.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum GiDenoiseError {
    /// A setting is out of range.
    #[error("GI denoise setting `{name}`: {reason}")]
    InvalidSetting {
        /// The field.
        name: &'static str,
        /// Why it was rejected.
        reason: String,
    },
    /// An input buffer's length is not `width × height`.
    #[error("GI denoise input `{buffer}` has {got} pixels, the frame is {width}×{height}")]
    SizeMismatch {
        /// The buffer (`noisy`, `guide`, `motion`, `reflectance` or `retrace`).
        buffer: &'static str,
        /// Its length.
        got: usize,
        /// Frame width.
        width: u32,
        /// Frame height.
        height: u32,
    },
    /// A zero-sized frame.
    #[error("GI denoise frame is empty ({width}×{height})")]
    EmptyFrame {
        /// Frame width.
        width: u32,
        /// Frame height.
        height: u32,
    },
    /// The GPU path could not run (no adapter, a failed readback).
    #[error("GI denoise GPU: {0}")]
    Gpu(String),
    /// History confidence was asked of a signal source that cannot trace a previous sample again
    /// (no ray tracing on the device, or a signal with no sample to reproduce).
    #[error("GI history confidence is not supported here: {0}")]
    ConfidenceUnsupported(String),
}

impl GiDenoiseError {
    fn invalid(name: &'static str, reason: String) -> Self {
        Self::InvalidSetting { name, reason }
    }

    /// The agent protocol's error code for this error (`book/agents/gi-denoise.md`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidSetting { .. } => "gi_denoise_invalid_setting",
            Self::SizeMismatch { .. } => "gi_denoise_size_mismatch",
            Self::EmptyFrame { .. } => "gi_denoise_empty_frame",
            Self::Gpu(_) => "gi_denoise_gpu",
            Self::ConfidenceUnsupported(_) => "gi_confidence_unsupported",
        }
    }
}

/// One frame of input. Every buffer is row-major, `width × height` long.
#[derive(Clone, Copy, Debug)]
pub struct GiDenoiseInput<'a> {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// The noisy irradiance, linear RGB. NaN, infinite and negative values count as 0; values
    /// above [`MAX_INPUT`] are clamped.
    pub noisy: &'a [[f32; 3]],
    /// `[nx, ny, nz, depth]`: the unit shading normal (any space, the same every frame) and the
    /// linear view depth. A depth that is not finite and above 0 marks a pixel with no surface
    /// (sky): its output is 0 and it holds no history.
    pub guide: &'a [[f32; 4]],
    /// Where the pixel was in the previous frame, as an offset in pixels: the previous position
    /// of pixel `(x, y)`'s centre is `(x + 0.5 + mx, y + 0.5 + my)`.
    pub motion: &'a [[f32; 2]],
}

impl GiDenoiseInput<'_> {
    fn check(&self) -> Result<usize, GiDenoiseError> {
        if self.width == 0 || self.height == 0 {
            return Err(GiDenoiseError::EmptyFrame {
                width: self.width,
                height: self.height,
            });
        }
        let pixels = self.width as usize * self.height as usize;
        for (buffer, got) in [
            ("noisy", self.noisy.len()),
            ("guide", self.guide.len()),
            ("motion", self.motion.len()),
        ] {
            if got != pixels {
                return Err(GiDenoiseError::SizeMismatch {
                    buffer,
                    got,
                    width: self.width,
                    height: self.height,
                });
            }
        }
        Ok(pixels)
    }

    fn check_reflectance(&self, reflectance: Reflectance<'_>) -> Result<(), GiDenoiseError> {
        match reflectance {
            Some(r) if r.len() != self.noisy.len() => Err(GiDenoiseError::SizeMismatch {
                buffer: "reflectance",
                got: r.len(),
                width: self.width,
                height: self.height,
            }),
            _ => Ok(()),
        }
    }
}

/// One frame of output.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GiDenoiseOutput {
    /// The filtered irradiance, linear RGB.
    pub color: Vec<[f32; 3]>,
    /// Frames of history behind each pixel after this frame (1 = no usable history, 0 = no
    /// surface). Fractional where the history was read across a bilinear footprint.
    pub history_len: Vec<f32>,
    /// The remaining luminance variance estimate after the last pass. For a demodulated signal
    /// it is the variance of the divided signal, the one the filter works on.
    pub variance: Vec<f32>,
}

/// A denoiser the scenario runner can drive: [`GiDenoiser`] (the CPU reference) or
/// [`GiDenoiseGpu`].
pub trait GiDenoise {
    /// Filters one frame and keeps its history for the next.
    ///
    /// # Errors
    ///
    /// As [`GiDenoiser::denoise`] and [`GiDenoiseGpu::denoise`].
    fn denoise_frame(&mut self, input: &GiDenoiseInput<'_>) -> Result<GiDenoiseOutput, GiDenoiseError>;

    /// Filters one frame of a signal that holds the surface color: `reflectance` (linear RGB,
    /// one per pixel) is divided out before the filter and multiplied back after
    /// ([`demodulate`]). The history belongs to one kind of signal: the first call after a
    /// [`Self::denoise_frame`] starts a new one, and the other way round.
    ///
    /// # Errors
    ///
    /// As [`Self::denoise_frame`]; [`GiDenoiseError::SizeMismatch`] when `reflectance` does not
    /// have one entry per pixel.
    fn denoise_demodulated_frame(
        &mut self,
        input: &GiDenoiseInput<'_>,
        reflectance: &[[f32; 3]],
    ) -> Result<GiDenoiseOutput, GiDenoiseError>;

    /// The settings in use.
    fn denoise_settings(&self) -> &GiDenoiseSettings;

    /// Filters one frame as [`Self::denoise_frame`] does, with the previous frame's retraced
    /// samples: one per confidence cell, row-major
    /// ([`confidence::confidence_cells`]). With [`GiDenoiseSettings::confidence`] off the samples
    /// are ignored.
    ///
    /// # Errors
    ///
    /// As [`Self::denoise_frame`]; [`GiDenoiseError::SizeMismatch`] when `retrace` does not have
    /// one entry per cell.
    fn denoise_retraced_frame(
        &mut self,
        input: &GiDenoiseInput<'_>,
        retrace: &[GiRetraceSample],
    ) -> Result<GiDenoiseOutput, GiDenoiseError>;

    /// The confidence the last frame used: `None` when it ran without retraced samples or with
    /// [`GiDenoiseSettings::confidence`] off.
    ///
    /// # Errors
    ///
    /// [`GiDenoiseError::Gpu`] when the GPU path's readback fails.
    fn last_confidence(&mut self) -> Result<Option<GiConfidence>, GiDenoiseError>;

    /// GPU time of the last frame's passes: `None` for the CPU reference, on a device without
    /// timestamp queries and before the first frame.
    fn last_gpu_time(&self) -> Option<GiDenoiseGpuTime> {
        None
    }
}

impl GiDenoise for GiDenoiser {
    fn denoise_frame(&mut self, input: &GiDenoiseInput<'_>) -> Result<GiDenoiseOutput, GiDenoiseError> {
        self.denoise(input)
    }

    fn denoise_demodulated_frame(
        &mut self,
        input: &GiDenoiseInput<'_>,
        reflectance: &[[f32; 3]],
    ) -> Result<GiDenoiseOutput, GiDenoiseError> {
        self.denoise_demodulated(input, reflectance)
    }

    fn denoise_settings(&self) -> &GiDenoiseSettings {
        self.settings()
    }

    fn denoise_retraced_frame(
        &mut self,
        input: &GiDenoiseInput<'_>,
        retrace: &[GiRetraceSample],
    ) -> Result<GiDenoiseOutput, GiDenoiseError> {
        self.denoise_retraced(input, None, retrace)
    }

    fn last_confidence(&mut self) -> Result<Option<GiConfidence>, GiDenoiseError> {
        Ok(self.confidence().cloned())
    }
}

impl GiDenoise for GiDenoiseGpu {
    fn denoise_frame(&mut self, input: &GiDenoiseInput<'_>) -> Result<GiDenoiseOutput, GiDenoiseError> {
        self.denoise(input)
    }

    fn denoise_demodulated_frame(
        &mut self,
        input: &GiDenoiseInput<'_>,
        reflectance: &[[f32; 3]],
    ) -> Result<GiDenoiseOutput, GiDenoiseError> {
        self.denoise_demodulated(input, reflectance)
    }

    fn denoise_settings(&self) -> &GiDenoiseSettings {
        self.settings()
    }

    fn denoise_retraced_frame(
        &mut self,
        input: &GiDenoiseInput<'_>,
        retrace: &[GiRetraceSample],
    ) -> Result<GiDenoiseOutput, GiDenoiseError> {
        self.denoise_retraced(input, None, retrace)
    }

    fn last_confidence(&mut self) -> Result<Option<GiConfidence>, GiDenoiseError> {
        self.read_confidence()
    }

    fn last_gpu_time(&self) -> Option<GiDenoiseGpuTime> {
        GiDenoiseGpu::last_gpu_time(self)
    }
}

/// The state one frame leaves for the next.
#[derive(Clone, Debug)]
struct History {
    color: Vec<[f32; 3]>,
    moments: Vec<[f32; 2]>,
    len: Vec<f32>,
    guide: Vec<[f32; 4]>,
    /// The short-average change detector's state: `[short mean, short mean square]` of the input
    /// luminance (a fast exponential average beside the long [`Self::moments`]).
    short: Vec<[f32; 2]>,
}

/// The CPU reference denoiser: holds the history of one view.
///
/// Deterministic: the same settings and inputs give the same output bit for bit.
#[derive(Clone, Debug)]
pub struct GiDenoiser {
    settings: GiDenoiseSettings,
    size: (u32, u32),
    history: Option<History>,
    /// Whether `history` holds a demodulated signal.
    demodulated: bool,
    frames: u64,
    /// The confidence the last frame used.
    confidence: Option<GiConfidence>,
}

impl GiDenoiser {
    /// A denoiser with no history.
    ///
    /// # Errors
    ///
    /// [`GiDenoiseError::InvalidSetting`] when `settings` fails [`GiDenoiseSettings::validate`].
    pub fn new(settings: GiDenoiseSettings) -> Result<Self, GiDenoiseError> {
        settings.validate()?;
        Ok(Self {
            settings,
            size: (0, 0),
            history: None,
            demodulated: false,
            frames: 0,
            confidence: None,
        })
    }

    /// The settings in use.
    #[must_use]
    pub fn settings(&self) -> &GiDenoiseSettings {
        &self.settings
    }

    /// The confidence the last frame used: `None` when it ran without retraced samples, without
    /// history or with [`GiDenoiseSettings::confidence`] off.
    #[must_use]
    pub fn confidence(&self) -> Option<&GiConfidence> {
        self.confidence.as_ref()
    }

    /// Replaces the settings. The history is kept: the next frame blends into it with the new
    /// weights.
    ///
    /// # Errors
    ///
    /// [`GiDenoiseError::InvalidSetting`]; the old settings stay.
    pub fn set_settings(&mut self, settings: GiDenoiseSettings) -> Result<(), GiDenoiseError> {
        settings.validate()?;
        self.settings = settings;
        Ok(())
    }

    /// Drops the history (a camera cut, a teleport, a scene switch). The next frame is filtered
    /// spatially only.
    pub fn reset(&mut self) {
        self.history = None;
    }

    /// Frames denoised since construction.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Whether the next frame has history to reproject.
    #[must_use]
    pub fn has_history(&self) -> bool {
        self.history.is_some()
    }

    /// Filters one frame and keeps its history for the next. A frame of a different size than
    /// the last drops the history first.
    ///
    /// # Errors
    ///
    /// [`GiDenoiseError::EmptyFrame`] or [`GiDenoiseError::SizeMismatch`]; the history is left
    /// as it was.
    pub fn denoise(&mut self, input: &GiDenoiseInput<'_>) -> Result<GiDenoiseOutput, GiDenoiseError> {
        self.run(input, None, None, None)
    }

    /// [`Self::denoise`] (or [`Self::denoise_demodulated`] with a reflectance) with the previous
    /// frame's retraced samples, one per confidence cell in row-major order
    /// ([`confidence::confidence_cells`]): where a sample's retraced radiance differs from the
    /// stored one, the history around it is shortened before this frame is blended in
    /// ([`confidence`]). With [`GiDenoiseSettings::confidence`] off the samples are ignored and the
    /// call is [`Self::denoise`].
    ///
    /// # Errors
    ///
    /// As [`Self::denoise_demodulated`]; [`GiDenoiseError::SizeMismatch`] (`retrace`) when the
    /// switch is on and `retrace` does not have one entry per cell.
    pub fn denoise_retraced(
        &mut self,
        input: &GiDenoiseInput<'_>,
        reflectance: Option<&[[f32; 3]]>,
        retrace: &[GiRetraceSample],
    ) -> Result<GiDenoiseOutput, GiDenoiseError> {
        self.run(input, reflectance, Some(retrace), None)
    }

    /// Filters one frame of a signal that holds the surface color, as [`Self::denoise`] does
    /// for `input / reflectance`, and multiplies the result by `reflectance` ([`demodulate`]). A
    /// history left by [`Self::denoise`] is dropped first.
    ///
    /// # Errors
    ///
    /// As [`Self::denoise`]; [`GiDenoiseError::SizeMismatch`] when `reflectance` does not have
    /// one entry per pixel.
    pub fn denoise_demodulated(
        &mut self,
        input: &GiDenoiseInput<'_>,
        reflectance: &[[f32; 3]],
    ) -> Result<GiDenoiseOutput, GiDenoiseError> {
        self.run(input, Some(reflectance), None, None)
    }

    /// [`Self::denoise`], or [`Self::denoise_demodulated`] with a reflectance, keeping a copy of
    /// every stage for the debug grid ([`GiDenoiseStages::grid`]).
    ///
    /// # Errors
    ///
    /// As [`Self::denoise_demodulated`].
    pub fn denoise_stages(
        &mut self,
        input: &GiDenoiseInput<'_>,
        reflectance: Option<&[[f32; 3]]>,
    ) -> Result<(GiDenoiseOutput, GiDenoiseStages), GiDenoiseError> {
        let mut stages = GiDenoiseStages::default();
        let output = self.run(input, reflectance, None, Some(&mut stages))?;
        Ok((output, stages))
    }

    /// [`Self::denoise_retraced`], keeping a copy of every stage for the debug grid: with
    /// [`GiDenoiseSettings::confidence`] on the grid gains the confidence tile.
    ///
    /// # Errors
    ///
    /// As [`Self::denoise_retraced`].
    pub fn denoise_retraced_stages(
        &mut self,
        input: &GiDenoiseInput<'_>,
        reflectance: Option<&[[f32; 3]]>,
        retrace: &[GiRetraceSample],
    ) -> Result<(GiDenoiseOutput, GiDenoiseStages), GiDenoiseError> {
        let mut stages = GiDenoiseStages::default();
        let output = self.run(input, reflectance, Some(retrace), Some(&mut stages))?;
        Ok((output, stages))
    }

    fn run(
        &mut self,
        input: &GiDenoiseInput<'_>,
        reflectance: Reflectance<'_>,
        retrace: Option<&[GiRetraceSample]>,
        mut stages: Option<&mut GiDenoiseStages>,
    ) -> Result<GiDenoiseOutput, GiDenoiseError> {
        let _span = tracing::trace_span!("gi_denoise_cpu").entered();
        input.check()?;
        input.check_reflectance(reflectance)?;
        let retrace = retrace.filter(|_| self.settings.confidence);
        if let Some(retrace) = retrace {
            confidence::check_samples(&self.settings, input.width, input.height, retrace)?;
        }
        let size = (input.width, input.height);
        if size != self.size || reflectance.is_some() != self.demodulated {
            self.history = None;
            self.size = size;
            self.demodulated = reflectance.is_some();
        }
        let mut frame = Frame::new(input);
        if let Some(stages) = stages.as_deref_mut() {
            stages.width = input.width;
            stages.height = input.height;
            stages.raw.clone_from(&frame.noisy);
        }
        if let Some(reflectance) = reflectance {
            for (c, r) in frame.noisy.iter_mut().zip(reflectance) {
                *c = demodulate::demodulate(*c, *r);
            }
        }
        // The samples belong to the previous frame: without a history there is nothing they could
        // shorten.
        self.confidence = match (retrace, self.history.as_ref()) {
            (Some(retrace), Some(history)) => Some(confidence::evaluate(
                &self.settings,
                input.width,
                input.height,
                retrace,
                &history.guide,
            )),
            _ => None,
        };
        let temporal = temporal_pass(
            &self.settings,
            &frame,
            self.history.as_ref(),
            self.confidence.as_ref(),
        );
        let (mut color, mut variance) = variance_pass(&self.settings, &frame, &temporal);
        if let Some(stages) = stages.as_deref_mut() {
            stages.demodulated.clone_from(&frame.noisy);
            stages.history_len.clone_from(&temporal.len);
            stages.confidence = self.settings.confidence.then(|| {
                self.confidence
                    .as_ref()
                    .map_or_else(|| vec![1.0; frame.noisy.len()], GiConfidence::per_pixel)
            });
            stages.estimate = (color.clone(), variance.clone());
        }
        let mut first_pass = None;
        for iteration in 0..self.settings.atrous_iterations {
            let (c, v) = atrous_pass(
                &self.settings,
                &frame,
                &color,
                &variance,
                1 << iteration,
                &temporal.distrusted,
            );
            color = c;
            variance = v;
            if let Some(stages) = stages.as_deref_mut() {
                stages.passes.push(color.clone());
            }
            if iteration == 0 && self.settings.history_from_first_pass {
                first_pass = Some(color.clone());
            }
        }
        let history_len = temporal.len.clone();
        self.history = Some(History {
            color: first_pass.unwrap_or(temporal.color),
            moments: temporal.moments,
            len: temporal.len,
            guide: input.guide.to_vec(),
            short: temporal.short,
        });
        self.frames += 1;
        if let Some(reflectance) = reflectance {
            for (c, r) in color.iter_mut().zip(reflectance) {
                *c = demodulate::remodulate(*c, *r);
            }
        }
        if let Some(stages) = stages {
            stages.output.clone_from(&color);
        }
        Ok(GiDenoiseOutput {
            color,
            history_len,
            variance,
        })
    }
}

/// The checked input with the per-frame derived data.
struct Frame<'a> {
    w: usize,
    h: usize,
    noisy: Vec<[f32; 3]>,
    guide: &'a [[f32; 4]],
    motion: &'a [[f32; 2]],
    gradient: Vec<[f32; 2]>,
}

impl<'a> Frame<'a> {
    fn new(input: &GiDenoiseInput<'a>) -> Self {
        let w = input.width as usize;
        let h = input.height as usize;
        Self {
            w,
            h,
            noisy: input.noisy.iter().map(|c| c.map(sanitize)).collect(),
            guide: input.guide,
            motion: input.motion,
            gradient: depth_gradients(w, h, input.guide),
        }
    }

    /// The pixel at `(x + dx, y + dy)` when it is on screen.
    fn at(&self, x: usize, y: usize, dx: i64, dy: i64) -> Option<usize> {
        let qx = x as i64 + dx;
        let qy = y as i64 + dy;
        if qx < 0 || qy < 0 || qx >= self.w as i64 || qy >= self.h as i64 {
            None
        } else {
            Some(qy as usize * self.w + qx as usize)
        }
    }

    /// Depth and normal edge-stopping weight between pixel `i` and tap `j` at offset
    /// `(dx, dy)` pixels.
    fn geometry_weight(&self, s: &GiDenoiseSettings, i: usize, j: usize, dx: f32, dy: f32) -> f32 {
        let gp = self.guide[i];
        let gq = self.guide[j];
        let g = self.gradient[i];
        let expected = (g[0] * dx + g[1] * dy).abs();
        let wz = (-(gq[3] - gp[3]).abs() / (s.sigma_depth * expected + s.depth_epsilon * gp[3])).exp();
        let d = gp[0] * gq[0] + gp[1] * gq[1] + gp[2] * gq[2];
        let wn = if d > 0.0 { d.powf(s.sigma_normal) } else { 0.0 };
        wz * wn
    }
}

/// The temporal pass's output.
struct Temporal {
    color: Vec<[f32; 3]>,
    moments: Vec<[f32; 2]>,
    len: Vec<f32>,
    short: Vec<[f32; 2]>,
    /// Whether the history confidence of the pixel is below 1.
    distrusted: Vec<bool>,
}

/// Rec. 709 luminance of linear RGB.
#[must_use]
pub fn luminance(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

fn sanitize(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 {
        v.min(MAX_INPUT)
    } else {
        0.0
    }
}

fn has_surface(depth: f32) -> bool {
    depth.is_finite() && depth > 0.0
}

/// Per-pixel screen-space depth gradient `[dz/dx, dz/dy]`: per axis the smaller in magnitude
/// of the forward and backward differences to a neighbour with a surface, so the gradient
/// next to a depth edge is the surface's own slope, not the edge. A difference above
/// `GRADIENT_EDGE` of the depth is an edge and is ignored even when it is the only one (a
/// pixel at the screen border beside a nearer object would otherwise take the edge as its
/// slope and let the filter cross it).
fn depth_gradients(w: usize, h: usize, guide: &[[f32; 4]]) -> Vec<[f32; 2]> {
    let mut out = vec![[0.0; 2]; w * h];
    for y in 0..h {
        for x in 0..w {
            out[y * w + x] = depth_gradient_at(w, h, guide, x, y);
        }
    }
    out
}

/// [`depth_gradients`] for the one pixel `(x, y)`.
fn depth_gradient_at(w: usize, h: usize, guide: &[[f32; 4]], x: usize, y: usize) -> [f32; 2] {
    let i = y * w + x;
    let z = guide[i][3];
    if !has_surface(z) {
        return [0.0; 2];
    }
    let side = |j: Option<usize>, sign: f32| {
        j.map(|j| guide[j][3])
            .filter(|zq| has_surface(*zq) && (zq - z).abs() <= GRADIENT_EDGE * z)
            .map(|zq| sign * (zq - z))
    };
    let pick = |a: Option<f32>, b: Option<f32>| match (a, b) {
        (Some(a), Some(b)) => {
            if a.abs() <= b.abs() {
                a
            } else {
                b
            }
        }
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => 0.0,
    };
    let right = if x + 1 < w { Some(i + 1) } else { None };
    let left = if x > 0 { Some(i - 1) } else { None };
    let down = if y + 1 < h { Some(i + w) } else { None };
    let up = if y > 0 { Some(i - w) } else { None };
    [
        pick(side(right, 1.0), side(left, -1.0)),
        pick(side(down, 1.0), side(up, -1.0)),
    ]
}

/// One pixel's history after reprojection (normalised by the valid taps' weight).
#[derive(Clone, Copy, Default)]
struct Reprojected {
    color: [f32; 3],
    moments: [f32; 2],
    len: f32,
    short: [f32; 2],
    valid: bool,
}

/// Reads pixel `(x, y)`'s history through its motion vector, tap by tap validated.
fn reproject(s: &GiDenoiseSettings, f: &Frame<'_>, hist: &History, x: usize, y: usize) -> Reprojected {
    let i = y * f.w + x;
    let g = f.guide[i];
    let m = f.motion[i];
    let qx = x as f32 + m[0];
    let qy = y as f32 + m[1];
    // Outside this range (or not finite) every tap is off screen.
    let near = qx > -2.0 && qy > -2.0 && qx < f.w as f32 + 1.0 && qy < f.h as f32 + 1.0;
    if !near {
        return Reprojected::default();
    }
    let x0 = qx.floor();
    let y0 = qy.floor();
    let fx = qx - x0;
    let fy = qy - y0;
    let taps = [
        (0, 0, (1.0 - fx) * (1.0 - fy)),
        (1, 0, fx * (1.0 - fy)),
        (0, 1, (1.0 - fx) * fy),
        (1, 1, fx * fy),
    ];
    let mut hc = [0.0f32; 3];
    let mut hm = [0.0f32; 2];
    let mut hs = [0.0f32; 2];
    let mut hl = 0.0f32;
    let mut ws = 0.0f32;
    for (ox, oy, wt) in taps {
        let tx = x0 as i64 + ox;
        let ty = y0 as i64 + oy;
        if wt <= 0.0 || tx < 0 || ty < 0 || tx >= f.w as i64 || ty >= f.h as i64 {
            continue;
        }
        let j = ty as usize * f.w + tx as usize;
        let pg = hist.guide[j];
        let normal_dot = pg[0] * g[0] + pg[1] * g[1] + pg[2] * g[2];
        if hist.len[j] <= 0.0
            || !has_surface(pg[3])
            || (pg[3] - g[3]).abs() > s.depth_tolerance * g[3]
            || normal_dot < s.normal_tolerance
        {
            continue;
        }
        for (a, b) in hc.iter_mut().zip(hist.color[j]) {
            *a += wt * b;
        }
        hm[0] += wt * hist.moments[j][0];
        hm[1] += wt * hist.moments[j][1];
        hs[0] += wt * hist.short[j][0];
        hs[1] += wt * hist.short[j][1];
        hl += wt * hist.len[j];
        ws += wt;
    }
    if ws < MIN_HISTORY_WEIGHT {
        return Reprojected::default();
    }
    let inv = 1.0 / ws;
    Reprojected {
        color: hc.map(|v| v * inv),
        moments: hm.map(|v| v * inv),
        len: hl * inv,
        short: hs.map(|v| v * inv),
        valid: true,
    }
}

/// Anti-lag weight per square (row-major squares of `antilag_block` pixels): the relative
/// change between this frame's mean input luminance and the reprojected history's, where it
/// exceeds `antilag_sigma` standard errors of the input mean; 0 elsewhere.
fn antilag_weights(s: &GiDenoiseSettings, f: &Frame<'_>, reprojected: &[Reprojected]) -> Vec<f32> {
    let b = s.antilag_block as usize;
    let bw = f.w.div_ceil(b);
    let bh = f.h.div_ceil(b);
    let mut out = vec![0.0f32; bw * bh];
    if s.antilag_sigma <= 0.0 {
        return out;
    }
    for by in 0..bh {
        for bx in 0..bw {
            let mut count = 0u32;
            let mut sum_c = 0.0f32;
            let mut sum_cc = 0.0f32;
            let mut sum_h = 0.0f32;
            for y in by * b..((by + 1) * b).min(f.h) {
                for x in bx * b..((bx + 1) * b).min(f.w) {
                    let i = y * f.w + x;
                    let r = reprojected[i];
                    if !r.valid || !has_surface(f.guide[i][3]) {
                        continue;
                    }
                    let lc = luminance(f.noisy[i]);
                    sum_c += lc;
                    sum_cc += lc * lc;
                    sum_h += luminance(r.color);
                    count += 1;
                }
            }
            if count < MIN_ANTILAG_SAMPLES {
                continue;
            }
            let n = count as f32;
            let mc = sum_c / n;
            let mh = sum_h / n;
            let se = ((sum_cc / n - mc * mc).max(0.0) / n).sqrt();
            let d = (mc - mh).abs();
            let top = mc.max(mh);
            if d > s.antilag_sigma * se && top > 0.0 {
                out[by * bw + bx] = (d / top).min(1.0);
            }
        }
    }
    out
}

fn temporal_pass(
    s: &GiDenoiseSettings,
    f: &Frame<'_>,
    history: Option<&History>,
    confidence: Option<&GiConfidence>,
) -> Temporal {
    let n = f.w * f.h;
    let mut out = Temporal {
        color: vec![[0.0; 3]; n],
        moments: vec![[0.0; 2]; n],
        len: vec![0.0; n],
        short: vec![[0.0; 2]; n],
        distrusted: vec![false; n],
    };
    let mut reprojected = vec![Reprojected::default(); n];
    if let Some(hist) = history {
        for y in 0..f.h {
            for x in 0..f.w {
                let i = y * f.w + x;
                if has_surface(f.guide[i][3]) {
                    reprojected[i] = reproject(s, f, hist, x, y);
                }
            }
        }
    }
    let lambdas = antilag_weights(s, f, &reprojected);
    let b = s.antilag_block as usize;
    let bw = f.w.div_ceil(b);
    let fast_on = s.fast_frames > 0.0;
    let fast_alpha = 1.0 / s.fast_frames.max(1.0);
    for y in 0..f.h {
        for x in 0..f.w {
            let i = y * f.w + x;
            if !has_surface(f.guide[i][3]) {
                continue;
            }
            let c = f.noisy[i];
            let l = luminance(c);
            let r = reprojected[i];
            // The short average: a fast exponential average of the input luminance beside the
            // long history. A pixel with no history starts it at this frame's value.
            let short = if fast_on && r.valid {
                let s0 = r.short[0];
                let s1 = r.short[1];
                [s0 + (l - s0) * fast_alpha, s1 + (l * l - s1) * fast_alpha]
            } else {
                [l, l * l]
            };
            out.short[i] = short;
            if r.valid {
                let lambda = lambdas[(y / b) * bw + x / b];
                let mut len = (r.len + 1.0).min(s.max_history);
                if lambda > 0.0 {
                    len = len.min((1.0 / lambda).max(1.0));
                }
                // Rule (a): the long history's luminance mean against the short mean. Where they
                // are apart by more than `fast_band` standard errors of the short mean — the long
                // history's steady-state standard deviation scaled by the short average's own
                // averaging (`sqrt(alpha / (2 - alpha))`, an EWMA control chart) — plus
                // `fast_floor` of the value, the light changed and the history is cut.
                //
                // A history no longer than the short window is not tested: its long moments are
                // as young as the short mean, so the variance behind the band is too poor to
                // trust (one sample has none, which leaves only the floor), and it cannot hold
                // light older than the short average anyway. A cut also restarts the short
                // average at this frame's value; otherwise the old short mean is compared next
                // frame against a one-sample long mean and the cut repeats in still light.
                if fast_on && r.len >= s.fast_frames {
                    let long_var = (r.moments[1] - r.moments[0] * r.moments[0]).max(0.0);
                    let short_se = long_var.sqrt() * (fast_alpha / (2.0 - fast_alpha)).sqrt();
                    let scale = short[0].abs().max(r.moments[0].abs());
                    let threshold = s.fast_band * short_se + s.fast_floor * scale;
                    if (short[0] - r.moments[0]).abs() > threshold {
                        len = len.min(s.fast_restart);
                        out.short[i] = [l, l * l];
                    }
                }
                // History confidence: the cell the pixel's history came from says how much of the
                // light its retraced sample still found. Both the stored length and the frames the
                // blend weight stands for (the weight's floor already caps those at `1 / alpha`)
                // shrink by `mix(confidence, 1, 1 / (1 + frames))`, never below one frame.
                let m = f.motion[i];
                let trust = confidence.map_or(1.0, |c| c.at(x as f32 + m[0], y as f32 + m[1]));
                let shorten = |frames: f32| confidence::shorten(frames, trust);
                if trust < 1.0 {
                    len = shorten(len);
                    out.distrusted[i] = true;
                }
                let mut a = (1.0 / len).max(s.alpha_color).max(lambda);
                let mut am = (1.0 / len).max(s.alpha_moments).max(lambda);
                if trust < 1.0 {
                    a = 1.0 / shorten(1.0 / a);
                    am = 1.0 / shorten(1.0 / am);
                }
                let hc = r.color;
                let hm = r.moments;
                out.color[i] = [
                    hc[0] + (c[0] - hc[0]) * a,
                    hc[1] + (c[1] - hc[1]) * a,
                    hc[2] + (c[2] - hc[2]) * a,
                ];
                out.moments[i] = [hm[0] + (l - hm[0]) * am, hm[1] + (l * l - hm[1]) * am];
                out.len[i] = len;
            } else {
                out.color[i] = c;
                out.moments[i] = [l, l * l];
                out.len[i] = 1.0;
            }
        }
    }
    out
}

/// Colour and variance after the variance estimate (young histories filtered spatially).
fn variance_pass(s: &GiDenoiseSettings, f: &Frame<'_>, t: &Temporal) -> (Vec<[f32; 3]>, Vec<f32>) {
    let n = f.w * f.h;
    let mut color = t.color.clone();
    let mut variance = vec![0.0f32; n];
    let r = i64::from(s.variance_radius);
    for y in 0..f.h {
        for x in 0..f.w {
            let i = y * f.w + x;
            if !has_surface(f.guide[i][3]) {
                continue;
            }
            let [m1, m2] = t.moments[i];
            let len = t.len[i];
            if len >= s.spatial_variance_frames {
                variance[i] = (m2 - m1 * m1).max(0.0);
                continue;
            }
            let mut sc = [0.0f32; 3];
            let mut s1 = 0.0f32;
            let mut s2 = 0.0f32;
            let mut sw = 0.0f32;
            for dy in -r..=r {
                for dx in -r..=r {
                    let Some(j) = f.at(x, y, dx, dy) else { continue };
                    if !has_surface(f.guide[j][3]) {
                        continue;
                    }
                    let w = f.geometry_weight(s, i, j, dx as f32, dy as f32);
                    for (a, b) in sc.iter_mut().zip(t.color[j]) {
                        *a += w * b;
                    }
                    s1 += w * t.moments[j][0];
                    s2 += w * t.moments[j][1];
                    sw += w;
                }
            }
            // The centre tap weighs 1 for a unit normal; a degenerate normal keeps the temporal
            // estimate.
            if sw <= 0.0 {
                variance[i] = (m2 - m1 * m1).max(0.0);
                continue;
            }
            let inv = 1.0 / sw;
            let mean = s1 * inv;
            variance[i] = (s2 * inv - mean * mean).max(0.0) * (s.spatial_variance_frames / len.max(1.0));
            color[i] = sc.map(|v| v * inv);
        }
    }
    (color, variance)
}

/// One à-trous pass with tap spacing `step`. The pixels in `distrusted` take the shorter variance
/// prefilter.
fn atrous_pass(
    s: &GiDenoiseSettings,
    f: &Frame<'_>,
    color: &[[f32; 3]],
    variance: &[f32],
    step: i64,
    distrusted: &[bool],
) -> (Vec<[f32; 3]>, Vec<f32>) {
    const GAUSS: [f32; 3] = [0.25, 0.125, 0.0625];
    let n = f.w * f.h;
    let mut out_c = vec![[0.0f32; 3]; n];
    let mut out_v = vec![0.0f32; n];
    for y in 0..f.h {
        for x in 0..f.w {
            let i = y * f.w + x;
            if !has_surface(f.guide[i][3]) {
                continue;
            }
            // Mirror the shader's variance prefilter. Geometry weights keep a bright
            // surface's noise from relaxing the luminance threshold on its neighbor.
            let distrusted = distrusted[i];
            let mut blurred = variance[i];
            if !distrusted || step < 8 {
                let mut gv = 0.0f32;
                let mut gw = 0.0f32;
                for dy in -1i64..=1 {
                    for dx in -1i64..=1 {
                        if distrusted && dx != 0 && dy != 0 {
                            continue;
                        }
                        let Some(j) = f.at(x, y, dx, dy) else { continue };
                        if !has_surface(f.guide[j][3]) {
                            continue;
                        }
                        let dist = (dx.unsigned_abs() + dy.unsigned_abs()) as usize;
                        let kernel = if distrusted && dist == 1 {
                            0.1875
                        } else {
                            GAUSS[dist]
                        };
                        let k = kernel * f.geometry_weight(s, i, j, dx as f32, dy as f32);
                        gv += k * variance[j];
                        gw += k;
                    }
                }
                if gw > 0.0 {
                    blurred = gv / gw;
                }
            }
            let lp = luminance(color[i]);
            let dl = s.sigma_luminance * blurred.max(0.0).sqrt() + LUMINANCE_EPSILON;
            let mut sc = [0.0f32; 3];
            let mut sv = 0.0f32;
            let mut sw = 0.0f32;
            for dy in -2i64..=2 {
                for dx in -2i64..=2 {
                    let Some(j) = f.at(x, y, dx * step, dy * step) else {
                        continue;
                    };
                    if !has_surface(f.guide[j][3]) {
                        continue;
                    }
                    let h = B3[dx.unsigned_abs() as usize] * B3[dy.unsigned_abs() as usize];
                    let wg = f.geometry_weight(s, i, j, (dx * step) as f32, (dy * step) as f32);
                    let wl = (-(luminance(color[j]) - lp).abs() / dl).exp();
                    let w = h * wg * wl;
                    for (a, b) in sc.iter_mut().zip(color[j]) {
                        *a += w * b;
                    }
                    sv += w * w * variance[j];
                    sw += w;
                }
            }
            // The centre tap weighs 9/64 for a unit normal; a degenerate normal passes through.
            if sw <= 0.0 {
                out_c[i] = color[i];
                out_v[i] = variance[i];
                continue;
            }
            let inv = 1.0 / sw;
            out_c[i] = sc.map(|v| v * inv);
            out_v[i] = sv * inv * inv;
        }
    }
    (out_c, out_v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Noisy colors, guides and motion vectors of a frame.
    type Frame = (Vec<[f32; 3]>, Vec<[f32; 4]>, Vec<[f32; 2]>);

    fn flat(w: u32, h: u32, value: [f32; 3]) -> Frame {
        let n = (w * h) as usize;
        (vec![value; n], vec![[0.0, 0.0, 1.0, 10.0]; n], vec![[0.0; 2]; n])
    }

    #[test]
    fn defaults_validate() {
        GiDenoiseSettings::default()
            .validate()
            .expect("defaults are valid");
    }

    #[test]
    fn out_of_range_settings_are_rejected_with_their_name() {
        let cases: [(&str, GiDenoiseSettings); 12] = [
            (
                "confidence_divisor",
                GiDenoiseSettings {
                    confidence_divisor: confidence::MIN_CONFIDENCE_DIVISOR - 1,
                    ..GiDenoiseSettings::default()
                },
            ),
            (
                "confidence_divisor",
                GiDenoiseSettings {
                    confidence_divisor: confidence::MAX_CONFIDENCE_DIVISOR + 1,
                    ..GiDenoiseSettings::default()
                },
            ),
            (
                "confidence_passes",
                GiDenoiseSettings {
                    confidence_passes: confidence::MAX_CONFIDENCE_PASSES + 1,
                    ..GiDenoiseSettings::default()
                },
            ),
            (
                "confidence_sensitivity",
                GiDenoiseSettings {
                    confidence_sensitivity: 0.0,
                    ..GiDenoiseSettings::default()
                },
            ),
            (
                "antilag_sigma",
                GiDenoiseSettings {
                    antilag_sigma: -1.0,
                    ..GiDenoiseSettings::default()
                },
            ),
            (
                "antilag_block",
                GiDenoiseSettings {
                    antilag_block: 1,
                    ..GiDenoiseSettings::default()
                },
            ),
            (
                "alpha_color",
                GiDenoiseSettings {
                    alpha_color: 0.0,
                    ..GiDenoiseSettings::default()
                },
            ),
            (
                "alpha_moments",
                GiDenoiseSettings {
                    alpha_moments: f32::NAN,
                    ..GiDenoiseSettings::default()
                },
            ),
            (
                "max_history",
                GiDenoiseSettings {
                    max_history: 0.5,
                    ..GiDenoiseSettings::default()
                },
            ),
            (
                "atrous_iterations",
                GiDenoiseSettings {
                    atrous_iterations: MAX_ATROUS_ITERATIONS + 1,
                    ..GiDenoiseSettings::default()
                },
            ),
            (
                "variance_radius",
                GiDenoiseSettings {
                    variance_radius: MAX_VARIANCE_RADIUS + 1,
                    ..GiDenoiseSettings::default()
                },
            ),
            (
                "depth_epsilon",
                GiDenoiseSettings {
                    depth_epsilon: 0.0,
                    ..GiDenoiseSettings::default()
                },
            ),
        ];
        for (name, settings) in cases {
            let err = GiDenoiser::new(settings).expect_err(name);
            assert_eq!(err.code(), "gi_denoise_invalid_setting");
            assert!(
                matches!(err, GiDenoiseError::InvalidSetting { name: n, .. } if n == name),
                "{err}"
            );
        }
    }

    #[test]
    fn wrong_buffer_sizes_and_empty_frames_are_errors_and_keep_history() {
        let mut d = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
        let (noisy, guide, motion) = flat(4, 4, [1.0; 3]);
        let ok = GiDenoiseInput {
            width: 4,
            height: 4,
            noisy: &noisy,
            guide: &guide,
            motion: &motion,
        };
        d.denoise(&ok).expect("first frame");
        let short = GiDenoiseInput {
            motion: &motion[..3],
            ..ok
        };
        let err = d.denoise(&short).expect_err("short motion");
        assert_eq!(err.code(), "gi_denoise_size_mismatch");
        assert!(matches!(
            err,
            GiDenoiseError::SizeMismatch {
                buffer: "motion",
                got: 3,
                ..
            }
        ));
        let empty = GiDenoiseInput {
            width: 0,
            noisy: &[],
            guide: &[],
            motion: &[],
            ..ok
        };
        assert_eq!(
            d.denoise(&empty).expect_err("empty").code(),
            "gi_denoise_empty_frame"
        );
        assert!(d.has_history(), "a rejected frame leaves the history alone");
        assert_eq!(d.frames(), 1);
    }

    #[test]
    fn clean_constant_input_passes_through_and_history_grows() {
        let mut d = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
        let (noisy, guide, motion) = flat(16, 12, [0.5, 1.0, 2.0]);
        let input = GiDenoiseInput {
            width: 16,
            height: 12,
            noisy: &noisy,
            guide: &guide,
            motion: &motion,
        };
        for frame in 1..=40u32 {
            let out = d.denoise(&input).expect("frame");
            for c in &out.color {
                for (got, want) in c.iter().zip([0.5, 1.0, 2.0]) {
                    assert!((got - want).abs() <= 1e-5 * want, "frame {frame}: {c:?}");
                }
            }
            let want_len = (frame as f32).min(32.0);
            assert!(
                out.history_len.iter().all(|l| (l - want_len).abs() < 1e-4),
                "frame {frame}"
            );
        }
    }

    #[test]
    fn sky_pixels_output_zero_and_hold_no_history() {
        let mut d = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
        let (noisy, mut guide, motion) = flat(8, 8, [1.0; 3]);
        for g in guide.iter_mut().take(8) {
            g[3] = 0.0;
        }
        guide[9][3] = f32::INFINITY;
        let input = GiDenoiseInput {
            width: 8,
            height: 8,
            noisy: &noisy,
            guide: &guide,
            motion: &motion,
        };
        d.denoise(&input).expect("frame 1");
        let out = d.denoise(&input).expect("frame 2");
        for i in (0..8).chain([9]) {
            assert_eq!(out.color[i], [0.0; 3]);
            assert_eq!(out.history_len[i], 0.0);
        }
        assert!((out.color[10][0] - 1.0).abs() < 1e-5, "{:?}", out.color[10]);
    }

    #[test]
    fn nan_inf_and_negative_input_never_reach_the_output() {
        let mut d = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
        let (mut noisy, guide, motion) = flat(8, 8, [1.0; 3]);
        noisy[3] = [f32::NAN, f32::INFINITY, -4.0];
        noisy[20] = [f32::NEG_INFINITY; 3];
        let input = GiDenoiseInput {
            width: 8,
            height: 8,
            noisy: &noisy,
            guide: &guide,
            motion: &motion,
        };
        for _ in 0..4 {
            let out = d.denoise(&input).expect("frame");
            assert!(out.color.iter().flatten().all(|v| v.is_finite() && *v >= 0.0));
            assert!(out.variance.iter().all(|v| v.is_finite() && *v >= 0.0));
        }
    }

    #[test]
    fn reset_and_resize_drop_the_history() {
        let mut d = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
        let (noisy, guide, motion) = flat(8, 8, [1.0; 3]);
        let input = GiDenoiseInput {
            width: 8,
            height: 8,
            noisy: &noisy,
            guide: &guide,
            motion: &motion,
        };
        d.denoise(&input).expect("frame");
        let out = d.denoise(&input).expect("frame");
        assert!(out.history_len.iter().all(|l| *l == 2.0));
        d.reset();
        assert!(!d.has_history());
        let out = d.denoise(&input).expect("after reset");
        assert!(
            out.history_len.iter().all(|l| *l == 1.0),
            "a cut restarts every history"
        );
        let (noisy, guide, motion) = flat(4, 8, [1.0; 3]);
        let resized = GiDenoiseInput {
            width: 4,
            height: 8,
            noisy: &noisy,
            guide: &guide,
            motion: &motion,
        };
        let out = d.denoise(&resized).expect("resized");
        assert!(
            out.history_len.iter().all(|l| *l == 1.0),
            "a resize restarts every history"
        );
    }

    #[test]
    fn a_surface_change_rejects_the_history() {
        let mut d = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
        let (noisy, guide, motion) = flat(8, 8, [1.0; 3]);
        let input = GiDenoiseInput {
            width: 8,
            height: 8,
            noisy: &noisy,
            guide: &guide,
            motion: &motion,
        };
        d.denoise(&input).expect("frame");
        d.denoise(&input).expect("frame");
        // Pixel 0 moves 50 % farther, pixel 1 turns 90°, pixel 2 moves 5 % (inside tolerance).
        let mut moved_guide = guide.clone();
        moved_guide[0][3] = 15.0;
        moved_guide[1] = [1.0, 0.0, 0.0, 10.0];
        moved_guide[2][3] = 10.5;
        let changed = GiDenoiseInput {
            guide: &moved_guide,
            ..input
        };
        let out = d.denoise(&changed).expect("frame");
        assert_eq!(out.history_len[0], 1.0, "depth change rejects the history");
        assert_eq!(out.history_len[1], 1.0, "normal change rejects the history");
        assert_eq!(out.history_len[2], 3.0, "a small depth change keeps it");
        assert_eq!(out.history_len[3], 3.0);
    }

    #[test]
    fn subpixel_motion_reads_the_history_bilinearly() {
        // No spatial pass of any kind and no anti-lag (the zero frame below would read as the
        // light going out): the output is the temporal blend alone.
        let settings = GiDenoiseSettings {
            atrous_iterations: 0,
            spatial_variance_frames: 0.0,
            antilag_sigma: 0.0,
            ..GiDenoiseSettings::default()
        };
        let mut d = GiDenoiser::new(settings).expect("denoiser");
        let (mut noisy, guide, motion) = flat(8, 1, [0.0; 3]);
        // Frame 1: a ramp 0, 1, 2, … along x.
        for (x, c) in noisy.iter_mut().enumerate() {
            *c = [x as f32; 3];
        }
        let input = GiDenoiseInput {
            width: 8,
            height: 1,
            noisy: &noisy,
            guide: &guide,
            motion: &motion,
        };
        d.denoise(&input).expect("frame 1");
        // Frame 2: zero input, history read half a pixel to the right. With a history of one
        // frame the new sample weighs 1/2: out = (ramp(x + 0.5)) / 2.
        let zeros = vec![[0.0f32; 3]; 8];
        let shifted = vec![[0.5f32, 0.0]; motion.len()];
        let moved = GiDenoiseInput {
            noisy: &zeros,
            motion: &shifted,
            ..input
        };
        let out = d.denoise(&moved).expect("frame 2");
        for x in 0..7 {
            let want = (x as f32 + 0.5) * 0.5;
            assert!((out.color[x][0] - want).abs() < 1e-5, "x {x}: {:?}", out.color[x]);
            assert!((out.history_len[x] - 2.0).abs() < 1e-6);
        }
        // The last pixel's right tap is off screen: only the left tap (weight 1/2) counts.
        assert!((out.color[7][0] - 3.5).abs() < 1e-5, "{:?}", out.color[7]);
    }

    #[test]
    fn denoising_is_deterministic() {
        let run = || {
            let mut d = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
            let sc = scenario::GiScenario::new(scenario::GiScenarioKind::Disocclusion);
            let mut last = GiDenoiseOutput::default();
            for t in 0..6 {
                let f = sc.frame(t);
                last = d.denoise(&f.input()).expect("frame");
            }
            last
        };
        let a = run();
        let b = run();
        assert!(
            a.color
                .iter()
                .flatten()
                .zip(b.color.iter().flatten())
                .all(|(x, y)| x.to_bits() == y.to_bits())
        );
    }

    #[test]
    fn anti_lag_lets_a_lighting_change_through() {
        let run = |antilag_sigma: f32| {
            let settings = GiDenoiseSettings {
                antilag_sigma,
                ..GiDenoiseSettings::default()
            };
            let mut d = GiDenoiser::new(settings).expect("denoiser");
            let (dim, guide, motion) = flat(16, 12, [1.0; 3]);
            let bright = vec![[4.0f32; 3]; dim.len()];
            let dim_input = GiDenoiseInput {
                width: 16,
                height: 12,
                noisy: &dim,
                guide: &guide,
                motion: &motion,
            };
            let bright_input = GiDenoiseInput {
                noisy: &bright,
                ..dim_input
            };
            for _ in 0..10 {
                d.denoise(&dim_input).expect("dim frame");
            }
            d.denoise(&bright_input).expect("bright frame")
        };
        // A clean input has no noise to explain any change: the squares see 1 -> 4 and blend
        // the new frame in at 3/4, cutting the history to 4/3 frames.
        let on = run(5.0);
        assert!(
            on.color.iter().all(|c| (c[0] - 3.25).abs() < 1e-3),
            "{:?}",
            on.color[0]
        );
        assert!(on.history_len.iter().all(|l| (l - 4.0 / 3.0).abs() < 1e-4));
        // Off, the settled history takes the new frame at alpha 0.2: 1 + 0.2 * 3.
        let off = run(0.0);
        assert!(
            off.color.iter().all(|c| (c[0] - 1.6).abs() < 1e-3),
            "{:?}",
            off.color[0]
        );
        assert!(off.history_len.iter().all(|l| (l - 11.0).abs() < 1e-4));
    }

    #[test]
    fn a_clean_shadow_edge_is_not_blurred() {
        // Zero temporal variance (the spatial estimate off): the luminance weight stops the
        // à-trous filter at any step in brightness, however wide its step.
        let settings = GiDenoiseSettings {
            spatial_variance_frames: 0.0,
            ..GiDenoiseSettings::default()
        };
        let mut d = GiDenoiser::new(settings).expect("denoiser");
        let (mut noisy, guide, motion) = flat(16, 8, [1.0; 3]);
        for (i, c) in noisy.iter_mut().enumerate() {
            if i % 16 < 8 {
                *c = [0.25; 3];
            }
        }
        let input = GiDenoiseInput {
            width: 16,
            height: 8,
            noisy: &noisy,
            guide: &guide,
            motion: &motion,
        };
        for _ in 0..8 {
            let out = d.denoise(&input).expect("frame");
            for (o, n) in out.color.iter().zip(&noisy) {
                assert!((o[0] - n[0]).abs() <= 1e-4 * n[0], "{o:?} vs {n:?}");
            }
        }
    }
}
