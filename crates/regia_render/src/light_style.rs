// SPDX-License-Identifier: MPL-2.0
//! Optional runtime light looks (ADR-11038).
use regia_app::prelude::*;

/// Independent spotlight lobe colors and cone exponent. Insert beside a `SpotLight`.
/// Without it the light's existing color and linear cone ramp are unchanged.
/// This runtime component is not part of saved scene formats.
#[derive(Component, Debug, Clone, Copy, PartialEq)]
pub struct SpotLightLobes {
    /// Absolute linear diffuse RGB, replacing the spotlight's color.
    pub diffuse_color: [f32; 3],
    /// Absolute linear specular RGB, replacing the spotlight's color.
    pub specular_color: [f32; 3],
    /// Exponent of the clamped inner/outer cosine ramp. One keeps the linear ramp.
    /// Zero gives full strength inside the outer cone and zero on/outside its boundary.
    pub cone_falloff: f32,
}
impl Default for SpotLightLobes {
    fn default() -> Self {
        Self {
            diffuse_color: [1.0; 3],
            specular_color: [1.0; 3],
            cone_falloff: 1.0,
        }
    }
}
impl SpotLightLobes {
    /// Whether colors are finite and nonnegative and the exponent is in 0..=128.
    #[must_use]
    pub fn is_valid(self) -> bool {
        self.diffuse_color
            .into_iter()
            .chain(self.specular_color)
            .all(|v| v.is_finite() && (0.0..=1.0e6).contains(&v))
            && self.cone_falloff.is_finite()
            && (0.0..=128.0).contains(&self.cone_falloff)
    }
    /// The cone ramp's CPU mirror. Outside remains zero for every supported exponent.
    #[must_use]
    pub fn cone_weight(self, ramp: f32) -> f32 {
        let ramp = ramp.clamp(0.0, 1.0);
        if ramp <= 0.0 {
            return 0.0;
        }
        ramp.powf(if self.is_valid() { self.cone_falloff } else { 1.0 })
    }
}

/// Optional point-light distance law. Insert beside a `PointLight`.
/// This runtime component is not part of saved scene formats.
#[derive(Component, Debug, Clone, Copy, PartialEq, Default)]
pub enum PointLightFalloff {
    /// Existing windowed inverse-square falloff (including the source-size knee).
    #[default]
    Physical,
    /// Reciprocal polynomial, normalized at `reference_distance`, before the cutoff window.
    /// Invalid data falls back to physical; a zero denominator saturates at 1e6.
    Polynomial {
        /// Constant, linear and quadratic coefficients (nonnegative, finite, at least one positive).
        coefficients: [f32; 3],
        /// Normalization distance in meters, 0.0001..=1e6.
        reference_distance: f32,
    },
}
impl PointLightFalloff {
    /// GPU coefficients of the polynomial in `distance / reference_distance`.
    /// The first three sum to one; a zero fourth lane selects physical attenuation.
    #[must_use]
    pub fn packed(self) -> [f32; 4] {
        let Self::Polynomial {
            coefficients: [c, l, q],
            reference_distance: r,
        } = self
        else {
            return [0.0; 4];
        };
        if ![c, l, q].iter().all(|v| v.is_finite() && *v >= 0.0)
            || !r.is_finite()
            || !(0.0001..=1.0e6).contains(&r)
        {
            return [0.0; 4];
        }
        let r64 = f64::from(r);
        let terms = [f64::from(c), f64::from(l) * r64, f64::from(q) * r64 * r64];
        let sum: f64 = terms.iter().sum();
        if sum <= 0.0 {
            return [0.0; 4];
        }
        [
            (terms[0] / sum) as f32,
            (terms[1] / sum) as f32,
            (terms[2] / sum) as f32,
            r,
        ]
    }
    /// Evaluate the chosen distance law with the existing smooth radius cutoff.
    #[must_use]
    pub fn attenuation(self, distance: f32, radius: f32, source_radius: f32) -> f32 {
        attenuation_packed(self.packed(), distance, radius, source_radius)
    }
}

pub(crate) fn attenuation_packed(p: [f32; 4], distance: f32, radius: f32, source_radius: f32) -> f32 {
    let d = distance.max(0.0);
    let window = (1.0 - (d / radius.max(1e-4)).powi(4)).clamp(0.0, 1.0).powi(2);
    if p[3] <= 0.0 {
        return window / (d * d + (source_radius * source_radius).max(1.0));
    }
    if window <= 0.0 {
        return 0.0;
    }
    // Keep zero coefficients times a large finite distance from producing 0 * infinity.
    let x = (d / p[3]).min(1.0e19);
    window / (p[0] + p[1] * x + p[2] * x * x).max(1e-6)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn polynomial_normalization_survives_large_finite_coefficients() {
        let constant = PointLightFalloff::Polynomial {
            coefficients: [1.0, 0.0, 0.0],
            reference_distance: 0.0001,
        };
        assert!(constant.attenuation(1.0e30, 1.0e31, 0.0).is_finite());
        let law = PointLightFalloff::Polynomial {
            coefficients: [f32::MAX; 3],
            reference_distance: 1.0e6,
        };
        let packed = law.packed();
        assert!(packed.iter().all(|v| v.is_finite()));
        assert!((packed[..3].iter().sum::<f32>() - 1.0).abs() < 1e-6);
        let window = (1.0 - 0.1_f32.powi(4)).powi(2);
        assert!((law.attenuation(1.0e6, 1.0e7, 0.0) / window - 1.0).abs() < 1e-6);
    }

    #[test]
    fn normalized_polynomial_ratios_and_safe_zero_denominator() {
        let linear = PointLightFalloff::Polynomial {
            coefficients: [0.0, 1.0, 0.0],
            reference_distance: 1.0,
        };
        let quadratic = PointLightFalloff::Polynomial {
            coefficients: [0.0, 0.0, 1.0],
            reference_distance: 1.0,
        };
        let without_window = |law: PointLightFalloff, d: f32| {
            law.attenuation(d, 100.0, 0.0) / (1.0 - (d / 100.0).powi(4)).powi(2)
        };
        assert!((without_window(linear, 2.0) / without_window(linear, 4.0) - 2.0).abs() < 1e-5);
        assert!((without_window(quadratic, 2.0) / without_window(quadratic, 4.0) - 4.0).abs() < 1e-5);
        assert_eq!(linear.attenuation(0.0, 10.0, 0.0), 1e6);
        assert_eq!(linear.attenuation(10.0, 10.0, 0.0), 0.0);
        for coefficients in [[0.0; 3], [-1.0, 1.0, 0.0], [f32::NAN, 0.0, 1.0]] {
            assert_eq!(
                PointLightFalloff::Polynomial {
                    coefficients,
                    reference_distance: 1.0
                }
                .packed(),
                [0.0; 4]
            );
        }
    }
    #[test]
    fn spot_cone_exponent_keeps_endpoints_and_changes_shoulder() {
        let linear = SpotLightLobes::default();
        let sharp = SpotLightLobes {
            cone_falloff: 2.0,
            ..linear
        };
        assert_eq!(sharp.cone_weight(0.0), 0.0);
        assert_eq!(sharp.cone_weight(1.0), 1.0);
        assert_eq!(sharp.cone_weight(0.5), 0.25);
        assert_eq!(linear.cone_weight(0.5), 0.5);
        let hard = SpotLightLobes {
            cone_falloff: 0.0,
            ..linear
        };
        assert!(hard.is_valid());
        assert_eq!(hard.cone_weight(0.0), 0.0);
        assert_eq!(hard.cone_weight(0.5), 1.0);
        assert_eq!(hard.cone_weight(1.0), 1.0);
    }
}
