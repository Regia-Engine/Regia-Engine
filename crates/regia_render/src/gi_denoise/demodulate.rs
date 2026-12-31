// SPDX-License-Identifier: MPL-2.0
//! Dividing the surface color out of a signal before it is filtered (ADR-16883).
//!
//! A filter that averages reflected light over neighbors also averages the texture that light
//! is multiplied by. Schied et al. (HPG 2017) divide the signal by the surface's reflectance first,
//! filter the light alone and multiply the sharp reflectance back in. The divisor is the
//! diffuse albedo for diffuse light and the pre-integrated specular term
//! ([`specular_reflectance`]) for reflections.
//!
//! Both directions use the reflectance raised to [`REFLECTANCE_FLOOR`], so the pair cancels to
//! rounding for every surface, black ones included. The limit of the method: a channel the
//! surface does not reflect carries no light to divide out. It reads as unlit, and neighbors on
//! the same plane average that darkness in as they would without the division.
//!
//! Only a signal that holds the surface color may use this. An irradiance signal would gain the
//! texture instead of losing it, so [`SIGNALS`] records what each signal of the renderer holds.

use std::sync::LazyLock;

use super::{GiDenoiseError, GiDenoiser};

/// Smallest reflectance the signal is divided and multiplied by, per channel. A white surface is
/// 1; the darkest natural surfaces reflect about 0.02.
pub const REFLECTANCE_FLOOR: f32 = 1e-3;

/// The reflectance as the filter uses it: at least [`REFLECTANCE_FLOOR`] per channel, a value that
/// is not finite counts as black.
#[must_use]
pub fn floored(reflectance: [f32; 3]) -> [f32; 3] {
    reflectance.map(|r| {
        if r.is_finite() {
            r.max(REFLECTANCE_FLOOR)
        } else {
            REFLECTANCE_FLOOR
        }
    })
}

/// `signal / reflectance` per channel, with the floor: the light that reached the surface.
#[must_use]
pub fn demodulate(signal: [f32; 3], reflectance: [f32; 3]) -> [f32; 3] {
    let r = floored(reflectance);
    [signal[0] / r[0], signal[1] / r[1], signal[2] / r[2]]
}

/// `light × reflectance` per channel, with the same floor: undoes [`demodulate`].
#[must_use]
pub fn remodulate(light: [f32; 3], reflectance: [f32; 3]) -> [f32; 3] {
    let r = floored(reflectance);
    [light[0] * r[0], light[1] * r[1], light[2] * r[2]]
}

/// The pre-integrated specular reflectance of a GGX surface with normal-incidence reflectance `f0`
/// and `perceptual_roughness`, seen at `n_dot_v`: `f0 × scale + bias` from the split-sum table the
/// forward pass samples ([`crate::ibl::build_brdf_lut`], Karis 2013), read bilinearly and
/// clamped at its border texels. The divisor for a reflection signal that already holds the
/// specular weight.
#[must_use]
pub fn specular_reflectance(f0: [f32; 3], perceptual_roughness: f32, n_dot_v: f32) -> [f32; 3] {
    static TABLE: LazyLock<crate::ibl::BrdfLut> = LazyLock::new(crate::ibl::build_brdf_lut);
    let last = TABLE.size - 1;
    let coordinate = |v: f32| {
        let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        let t = (v * TABLE.size as f32 - 0.5).clamp(0.0, last as f32);
        let low = (t as u32).min(last);
        (low, (low + 1).min(last), t - low as f32)
    };
    let (x0, x1, fx) = coordinate(n_dot_v);
    let (y0, y1, fy) = coordinate(perceptual_roughness);
    let read = |k: usize| {
        let row = |y: u32| TABLE.texel(x0, y)[k] * (1.0 - fx) + TABLE.texel(x1, y)[k] * fx;
        row(y0) * (1.0 - fy) + row(y1) * fy
    };
    let (scale, bias) = (read(0), read(1));
    f0.map(|f| f * scale + bias)
}

/// What a filtered or accumulated GI signal holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GiSignal {
    /// Stable name (`restir_gi`, …).
    pub name: &'static str,
    /// What one pixel of the signal is.
    pub holds: &'static str,
    /// Whether the color of the surface the pixel shows is already multiplied in.
    pub surface_color: bool,
    /// Whether the signal is divided by the reflectance before its filter.
    pub demodulation: bool,
    /// The filter the signal goes through.
    pub filter: &'static str,
    /// Whether history confidence from retraced samples ([`super::confidence`]) applies: the
    /// signal goes through the shared denoiser and its source can trace a previous sample again.
    /// A signal without it keeps the color-based history check.
    pub confidence: bool,
    /// Why [`Self::confidence`] is what it is.
    pub confidence_note: &'static str,
}

impl GiSignal {
    /// The signal named `name` in [`SIGNALS`].
    #[must_use]
    pub fn named(name: &str) -> Option<&'static GiSignal> {
        SIGNALS.iter().find(|s| s.name == name)
    }

    /// Whether history confidence may be turned on for the signal.
    ///
    /// # Errors
    /// [`GiDenoiseError::ConfidenceUnsupported`] with [`Self::confidence_note`] when the signal
    /// cannot trace a previous sample again.
    pub fn require_confidence(&self) -> Result<(), GiDenoiseError> {
        if self.confidence {
            Ok(())
        } else {
            Err(GiDenoiseError::ConfidenceUnsupported(format!(
                "{}: {}",
                self.name, self.confidence_note
            )))
        }
    }
}

/// Every GI and reflection signal of the renderer, and whether it needs the division. A signal
/// without surface color is filtered as it is: its output does not change.
pub const SIGNALS: [GiSignal; 6] = [
    GiSignal {
        name: "restir_gi",
        holds: "light arriving at the surface, cosine-weighted; the forward pass applies the albedo",
        surface_color: false,
        demodulation: false,
        filter: "gi_denoise",
        confidence: true,
        confidence_note: "the reservoir stores the sample path, so the previous sample is traced again as it was",
    },
    GiSignal {
        name: "probe_gi",
        holds: "irradiance stored in world probes; the forward pass applies the albedo",
        surface_color: false,
        demodulation: false,
        filter: "blend over time in the probes",
        confidence: false,
        confidence_note: "the probes hold no per-pixel sample to trace again; their own blend over time stays",
    },
    GiSignal {
        name: "screen_space_gi",
        holds: "light gathered from the screen for a constant nominal albedo",
        surface_color: false,
        demodulation: false,
        filter: "its own temporal and spatial passes",
        confidence: false,
        confidence_note: "gathered from the screen without ray tracing; its own temporal pass stays",
    },
    GiSignal {
        name: "ray_traced_reflections",
        holds: "reflected light with the roughness fade, before the specular term",
        surface_color: false,
        demodulation: false,
        filter: "its own temporal and spatial passes",
        confidence: false,
        confidence_note: "filtered by its own temporal passes, not the shared denoiser",
    },
    GiSignal {
        name: "screen_space_reflections",
        holds: "reflected light and coverage; the composite applies the specular term",
        surface_color: false,
        demodulation: false,
        filter: "its own reprojection, prefilter and temporal passes",
        confidence: false,
        confidence_note: "gathered from the screen without ray tracing; its own temporal pass stays",
    },
    GiSignal {
        name: "path_traced_indirect",
        holds: "light leaving the surface, with the albedo of the first hit",
        surface_color: true,
        demodulation: true,
        filter: "gi_denoise with a reflectance, or the path tracer's own filter",
        confidence: true,
        confidence_note: "a frame traced again with the previous seed repeats every sample",
    },
];

/// The reflectance of every pixel, or none for a signal without surface color.
pub(super) type Reflectance<'a> = Option<&'a [[f32; 3]]>;

impl GiDenoiser {
    /// Whether the history holds a demodulated signal.
    #[must_use]
    pub fn demodulated(&self) -> bool {
        self.demodulated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_specular_term_reads_the_table_and_stays_a_reflectance() {
        // A texel center returns the texel.
        let table = crate::ibl::build_brdf_lut();
        let center = |i: u32| (i as f32 + 0.5) / table.size as f32;
        let texel = table.texel(20, 9);
        let got = specular_reflectance([0.5; 3], center(9), center(20));
        assert!((got[0] - (0.5 * texel[0] + texel[1])).abs() < 1e-5, "{got:?}");
        for f0 in [0.0, 0.04, 1.0] {
            for i in 0..=20 {
                for j in 0..=20 {
                    let r = specular_reflectance([f0; 3], i as f32 / 20.0, j as f32 / 20.0)[0];
                    assert!((0.0..=1.01).contains(&r), "f0 {f0}: {r}");
                }
            }
        }
        // Out of range and not a number read the border.
        assert_eq!(
            specular_reflectance([0.04; 3], f32::NAN, 7.0),
            specular_reflectance([0.04; 3], 0.0, 1.0)
        );
    }

    #[test]
    fn only_a_signal_that_can_retrace_takes_history_confidence() {
        for signal in SIGNALS {
            assert!(!signal.confidence_note.is_empty(), "{}", signal.name);
            match signal.require_confidence() {
                Ok(()) => assert!(signal.confidence, "{}", signal.name),
                Err(error) => {
                    assert!(!signal.confidence, "{}", signal.name);
                    assert_eq!(error.code(), "gi_confidence_unsupported");
                    assert!(error.to_string().contains(signal.name), "{error}");
                }
            }
        }
        let on: Vec<&str> = SIGNALS.iter().filter(|s| s.confidence).map(|s| s.name).collect();
        assert_eq!(on, ["restir_gi", "path_traced_indirect"]);
        assert!(GiSignal::named("probe_gi").is_some_and(|s| !s.confidence));
        assert!(GiSignal::named("no such signal").is_none());
    }

    #[test]
    fn only_a_signal_with_surface_color_is_divided() {
        for signal in SIGNALS {
            assert_eq!(signal.surface_color, signal.demodulation, "{}", signal.name);
        }
    }
}
