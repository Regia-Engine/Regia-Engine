// SPDX-License-Identifier: MPL-2.0
//! Rank-one season color map that keeps Rec. 709 luminance (ADR-16411).
//!
//! From a reference color `s` and a target hue `c`, the key stores `c' = c · Y(s) / Y(c)` and
//! `u = s / |s|²`. A color `x` maps to `b · max(x + (c' − s) · (u · x), 0)`. `Y(c' − s) = 0`, so
//! before the clamp and the brightness `b` the luminance `Y` is unchanged, `M s = c'`, texels
//! parallel to `s` take the whole step and texels orthogonal to `s` do not move.
//!
//! `Y` is ITU-R BT.709: `0.2126 R + 0.7152 G + 0.0722 B`. The per-texel work is six multiply-adds
//! (the dot, then the scaled add). `b` is a separate scale. The map is original code; the weights
//! are the recommendation's.

use crate::LabMaterial;
use crate::hair::HairUniform;

/// Absolute luminance error allowed where no channel clamps (Addendum C).
pub const LUMINANCE_ABS_ERROR: f32 = 1.0e-5;

/// Multiply-adds the shader spends per foliage pixel, apart from the brightness scale and the clamp.
pub const MADS_PER_PIXEL: u32 = 6;

/// Rec. 709 coefficients, R, G, B.
const REC709: [f32; 3] = [0.2126, 0.7152, 0.0722];

/// Summer leaf used for the broadleaf anchors (linear RGB).
pub const BROADLEAF_REFERENCE: [f32; 3] = [0.10, 0.25, 0.05];

/// Broadleaf autumn hue before the luminance match (linear RGB).
pub const BROADLEAF_AUTUMN: [f32; 3] = [0.374, 0.170, 0.034];

/// Reference `s`, target hue `c`, and the rank-one terms the shader stores.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SeasonRemap {
    /// `c' − s`. Its Rec. 709 luminance is 0.
    pub delta: [f32; 3],
    /// `u = s / |s|²`.
    pub axis: [f32; 3],
    /// Separate brightness. `1` leaves luminance unchanged before the clamp.
    pub brightness: f32,
    /// Authored reference `s`.
    pub reference: [f32; 3],
    /// Authored target hue `c` (not yet scaled to `Y(s)`).
    pub target: [f32; 3],
}

/// Rec. 709 luminance of a linear RGB color.
#[must_use]
pub fn rec709_luminance(rgb: [f32; 3]) -> f32 {
    REC709[0] * rgb[0] + REC709[1] * rgb[1] + REC709[2] * rgb[2]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

impl SeasonRemap {
    /// Builds the map. `None` when a color or `brightness` is non-finite, when either luminance
    /// is not positive, or when `reference` is the zero vector (no axis).
    #[must_use]
    pub fn prepare(reference: [f32; 3], target: [f32; 3], brightness: f32) -> Option<Self> {
        if !reference.iter().chain(target.iter()).all(|c| c.is_finite()) || !brightness.is_finite() {
            return None;
        }
        let y_ref = rec709_luminance(reference);
        let y_tgt = rec709_luminance(target);
        let len2 = dot(reference, reference);
        if y_ref <= 0.0 || y_tgt <= 0.0 || len2 <= 0.0 {
            return None;
        }
        let scale = y_ref / y_tgt;
        let matched = [target[0] * scale, target[1] * scale, target[2] * scale];
        Some(Self {
            delta: [
                matched[0] - reference[0],
                matched[1] - reference[1],
                matched[2] - reference[2],
            ],
            axis: [reference[0] / len2, reference[1] / len2, reference[2] / len2],
            brightness,
            reference,
            target,
        })
    }

    /// `c'`, the target scaled so `Y(c') = Y(s)`.
    #[must_use]
    pub fn matched_target(self) -> [f32; 3] {
        [
            self.reference[0] + self.delta[0],
            self.reference[1] + self.delta[1],
            self.reference[2] + self.delta[2],
        ]
    }

    /// Whether the map leaves a color where it is (`delta` zero and brightness 1) before the clamp.
    #[must_use]
    pub fn is_identity(self) -> bool {
        self.brightness == 1.0 && self.delta == [0.0, 0.0, 0.0]
    }

    /// Whether the shader should run the map. An identity key stays on the untouched path.
    #[must_use]
    pub fn is_active(self) -> bool {
        !self.is_identity()
    }

    /// `b · max(x + delta · (u · x), 0)`.
    #[must_use]
    pub fn map_color(self, x: [f32; 3]) -> [f32; 3] {
        let w = dot(self.axis, x);
        let y = [
            x[0] + self.delta[0] * w,
            x[1] + self.delta[1] * w,
            x[2] + self.delta[2] * w,
        ];
        [
            self.brightness * y[0].max(0.0),
            self.brightness * y[1].max(0.0),
            self.brightness * y[2].max(0.0),
        ]
    }

    /// Linear blend of `delta` and `brightness`. `axis` and `reference` stay `self`'s, because
    /// both keys of one foliage kind share `s`. `target` blends for reporting only.
    #[must_use]
    pub fn lerp(self, other: Self, t: f32) -> Self {
        let mix = |a: f32, b: f32| a + (b - a) * t;
        let mix3 = |a: [f32; 3], b: [f32; 3]| [mix(a[0], b[0]), mix(a[1], b[1]), mix(a[2], b[2])];
        Self {
            delta: mix3(self.delta, other.delta),
            axis: self.axis,
            brightness: mix(self.brightness, other.brightness),
            reference: self.reference,
            target: mix3(self.target, other.target),
        }
    }

    /// GPU tail: `(delta.xyz, brightness)` and `(axis.xyz, mode)`. Mode `1` selects the map.
    #[must_use]
    pub fn gpu_words(self) -> ([f32; 4], [f32; 4]) {
        (
            [self.delta[0], self.delta[1], self.delta[2], self.brightness],
            [self.axis[0], self.axis[1], self.axis[2], 1.0],
        )
    }
}

/// Writes an active map into the hair lanes of a material that is not hair.
///
/// `hair_c.w` is the mode, `hair_d` is delta and brightness, `hair_e.xyz` is the axis.
/// `hair_a.x` (transmission roughness) and `hair_b` are left alone. Hair stays untouched,
/// and an absent or identity map leaves the block as it arrived.
pub(crate) fn pack_into_hair(material: &LabMaterial, mut hair: HairUniform) -> HairUniform {
    if material.hair.enabled {
        return hair;
    }
    let Some(remap) = material.season_remap.filter(|remap| remap.is_active()) else {
        return hair;
    };
    hair[2][3] = 1.0;
    hair[3] = [remap.delta[0], remap.delta[1], remap.delta[2], remap.brightness];
    hair[4][0] = remap.axis[0];
    hair[4][1] = remap.axis[1];
    hair[4][2] = remap.axis[2];
    // Sentinel disambiguating an active season map from terrain detail overlay parameters
    // (ADR-16444) that share `hair_c.w`, `hair_d`, and `hair_e.xy` when hair is off.
    hair[4][3] = -16411.0;
    hair
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xorshift(state: &mut u32) -> f32 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *state = x;
        (x >> 8) as f32 / 16_777_216.0
    }

    #[test]
    fn the_reference_lands_on_the_matched_target_and_keeps_luminance() {
        let remap = SeasonRemap::prepare(BROADLEAF_REFERENCE, BROADLEAF_AUTUMN, 1.0).expect("orange");
        let mapped = remap.map_color(BROADLEAF_REFERENCE);
        let matched = remap.matched_target();
        for i in 0..3 {
            assert!(
                (mapped[i] - matched[i]).abs() < LUMINANCE_ABS_ERROR,
                "M s[{i}] = {} c' = {}",
                mapped[i],
                matched[i]
            );
        }
        let y_in = rec709_luminance(BROADLEAF_REFERENCE);
        let y_out = rec709_luminance(mapped);
        assert!((y_out - y_in).abs() < LUMINANCE_ABS_ERROR, "{y_out} vs {y_in}");
        assert!(
            mapped[0] / mapped[1] > 2.0,
            "autumn is orange, R/G {}",
            mapped[0] / mapped[1]
        );
        assert!((mapped[0] - BROADLEAF_AUTUMN[0]).abs() < 0.01);
        assert!((mapped[1] - BROADLEAF_AUTUMN[1]).abs() < 0.01);
        assert!((mapped[2] - BROADLEAF_AUTUMN[2]).abs() < 0.01);
        assert_eq!(MADS_PER_PIXEL, 6);
    }

    #[test]
    fn luminance_holds_for_unclamped_texels_and_orthogonal_texels_stay() {
        let keys = [
            (BROADLEAF_REFERENCE, BROADLEAF_AUTUMN),
            ([0.14, 0.24, 0.07], [0.55, 0.36, 0.08]),
            ([0.07, 0.14, 0.06], [0.06, 0.13, 0.08]),
            ([0.2, 0.4, 0.1], [0.4, 0.2, 0.05]),
        ];
        let mut state = 0xA5A5_1234u32;
        let mut checked = 0u32;
        for (reference, target) in keys {
            let remap = SeasonRemap::prepare(reference, target, 1.0).expect("key");
            assert!(rec709_luminance(remap.delta).abs() < LUMINANCE_ABS_ERROR);
            for _ in 0..48 {
                let x = [xorshift(&mut state), xorshift(&mut state), xorshift(&mut state)];
                let w = dot(remap.axis, x);
                let unclamped = [
                    x[0] + remap.delta[0] * w,
                    x[1] + remap.delta[1] * w,
                    x[2] + remap.delta[2] * w,
                ];
                if unclamped.iter().any(|c| *c < 0.0) {
                    continue;
                }
                let mapped = remap.map_color(x);
                let err = (rec709_luminance(mapped) - rec709_luminance(x)).abs();
                assert!(err < LUMINANCE_ABS_ERROR, "{err} on {x:?}");
                checked += 1;
            }
        }
        assert!(checked > 100, "only {checked} texels avoided the clamp");

        let remap = SeasonRemap::prepare(BROADLEAF_REFERENCE, BROADLEAF_AUTUMN, 1.0).expect("orange");
        let s = BROADLEAF_REFERENCE;
        let ortho = [s[1], -s[0], 0.0];
        assert!(dot(remap.axis, ortho).abs() < 1.0e-5);
        let mapped = remap.map_color(ortho);
        assert!((mapped[0] - ortho[0].max(0.0)).abs() < 1.0e-6);
        assert_eq!(mapped[1], 0.0);
        assert_eq!(mapped[2], 0.0);
    }

    #[test]
    fn an_identity_key_is_inactive_and_brightness_scales_luminance() {
        let same = SeasonRemap::prepare(BROADLEAF_REFERENCE, BROADLEAF_REFERENCE, 1.0).expect("summer");
        assert!(same.is_identity());
        assert!(!same.is_active());
        let dim = SeasonRemap::prepare(BROADLEAF_REFERENCE, BROADLEAF_REFERENCE, 0.5).expect("dim");
        let x = [0.2, 0.3, 0.1];
        let err = (rec709_luminance(dim.map_color(x)) - 0.5 * rec709_luminance(x)).abs();
        assert!(err < LUMINANCE_ABS_ERROR, "{err}");
        assert!(SeasonRemap::prepare([0.0; 3], BROADLEAF_AUTUMN, 1.0).is_none());
        assert!(SeasonRemap::prepare(BROADLEAF_REFERENCE, [f32::NAN; 3], 1.0).is_none());
    }

    #[test]
    fn packing_uses_the_free_hair_lanes_and_leaves_a_plain_material_alone() {
        let mut hair = [[0.0; 4]; 5];
        hair[0][0] = 0.37;
        let plain = LabMaterial::default();
        let packed = pack_into_hair(&plain, hair);
        assert_eq!(packed[0][0], 0.37);
        assert_eq!(packed[2][3], 0.0);
        assert_eq!(packed[3], [0.0; 4]);

        let remap = SeasonRemap::prepare(BROADLEAF_REFERENCE, BROADLEAF_AUTUMN, 1.0).expect("orange");
        let material = LabMaterial {
            season_remap: Some(remap),
            ..LabMaterial::default()
        };
        let packed = pack_into_hair(&material, hair);
        assert_eq!(packed[0][0], 0.37, "transmission roughness stays in hair_a.x");
        assert_eq!(packed[1][3], 0.0, "hair stays off");
        assert_eq!(packed[2][3], 1.0);
        assert_eq!(packed[3][3], 1.0);
        assert!((packed[4][0] - remap.axis[0]).abs() < 1.0e-6);

        // Hair owns these lanes, so an enabled strand block is left unchanged.
        let hairy = LabMaterial {
            hair: crate::hair::HairFactors::strands(),
            ..material
        };
        let packed = pack_into_hair(&hairy, hair);
        assert_eq!(packed[2][3], 0.0, "hair keeps its own lanes");
    }
}
