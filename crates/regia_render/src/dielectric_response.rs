// SPDX-License-Identifier: MPL-2.0
//! Authored dielectric specular and sheen (`KHR_materials_specular`, `KHR_materials_sheen`).
//!
//! A glTF material states how strongly and in what tint its dielectric reflects
//! ([`SpecularFactors`]) and may add a fabric sheen layer ([`SheenFactors`]). Both ride on a
//! [`crate::LabMaterial`]; the defaults draw exactly as a material without either extension.
//!
//! **Specular.** The Khronos extension text defines, for the dielectric part of the material,
//! `F0 = min(((ior - 1) / (ior + 1))² · specularColor, 1) · specular` and `F90 = specular`;
//! metals keep their base-colour F0 and an F90 of 1. Because `F0` and `F90` both carry the
//! `specular` weight, `F(θ) = specular · Schlick(min(F0_ior · specularColor, 1), F90 = 1)`. The
//! forward shader and the path tracer therefore keep their existing Schlick terms on the tinted
//! F0 and scale the whole specular response (direct lobe, the diffuse energy it takes away, and
//! the image-light split-sum) by [`dielectric_weight`] — `specular` for a dielectric, 1 for a
//! metal. [`dielectric_f0`] and [`dielectric_f90`] are the CPU form of the Khronos formula the
//! tests hold the shader to.
//!
//! **Sheen.** The sheen colour and roughness feed the Charlie sheen lobe the fabric shading
//! model already draws ([`crate::shading_model::FabricSheen`]); a material's authored sheen is
//! installed in the same uniform lanes, unless the application's shading table already set a
//! sheen for that material (the table is the more specific statement and wins).
//!
//! **Maps.** The cooked material carries the specular, specular-colour, sheen-colour and
//! sheen-roughness maps; the renderer samples only the scalar factors today, and
//! [`SpecularFactors::map_unsampled`] / [`SheenFactors::map_unsampled`] say when a map is present
//! but not sampled so tooling can report it.

use crate::shading_model::{FabricSheen, SHADING_VEC4S, SHEEN_MIN_ROUGHNESS};

/// Authored dielectric specular strength and tint. [`Self::DEFAULT`] is the extension's defaults
/// (`specularFactor` 1, `specularColorFactor` white): the plain IOR-derived dielectric.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpecularFactors {
    /// `specularFactor`, `>= 0`. 1 is the IOR-derived reflectance, 0 removes the dielectric
    /// reflection, and a value above 1 strengthens it (F0 stays at most 1).
    pub factor: f32,
    /// `specularColorFactor`, linear, each channel `>= 0`. Tints the dielectric F0.
    pub color: [f32; 3],
    /// A specular or specular-colour map was authored. The renderer does not sample maps yet.
    pub map_unsampled: bool,
}

impl SpecularFactors {
    /// The extension's defaults: a plain IOR-derived dielectric.
    pub const DEFAULT: Self = Self {
        factor: 1.0,
        color: [1.0; 3],
        map_unsampled: false,
    };

    /// Whether this changes the dielectric response at all.
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.factor == 1.0 && self.color == [1.0; 3]
    }

    /// The material's shading-block lanes: `[color.r, color.g, color.b, factor]`, each clamped to
    /// a finite non-negative value.
    #[must_use]
    pub fn lanes(&self) -> [f32; 4] {
        let c = |v: f32, fallback: f32| if v.is_finite() { v.max(0.0) } else { fallback };
        [
            c(self.color[0], 1.0),
            c(self.color[1], 1.0),
            c(self.color[2], 1.0),
            c(self.factor, 1.0),
        ]
    }
}

impl Default for SpecularFactors {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Authored fabric sheen. [`Self::OFF`] (a black colour) is no sheen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SheenFactors {
    /// `sheenColorFactor`, linear `0..=1`. Black is no sheen.
    pub color: [f32; 3],
    /// `sheenRoughnessFactor`, `0..=1` (floored at [`SHEEN_MIN_ROUGHNESS`] when drawn).
    pub roughness: f32,
    /// A sheen-colour or sheen-roughness map was authored. The renderer does not sample maps yet.
    pub map_unsampled: bool,
}

impl SheenFactors {
    /// No sheen.
    pub const OFF: Self = Self {
        color: [0.0; 3],
        roughness: 0.0,
        map_unsampled: false,
    };

    /// Whether the sheen lobe is drawn.
    #[must_use]
    pub fn is_on(&self) -> bool {
        self.color.iter().any(|c| c.is_finite() && *c > 0.0)
    }

    /// The fabric lobe this sheen installs, when it is on.
    #[must_use]
    pub fn fabric(&self) -> Option<FabricSheen> {
        self.is_on().then_some(FabricSheen {
            color: self.color,
            roughness: self.roughness.max(SHEEN_MIN_ROUGHNESS),
        })
    }
}

impl Default for SheenFactors {
    fn default() -> Self {
        Self::OFF
    }
}

/// Adds a material's authored specular and sheen to its shading block. A block that is already a
/// skin or eye model keeps the model's own lanes (those models derive their specular themselves);
/// a sheen the shading table set is kept.
pub(crate) fn overlay_authored(
    block: &mut [[f32; 4]; SHADING_VEC4S],
    specular: &SpecularFactors,
    sheen: &SheenFactors,
) {
    let standard = block[0][0] == crate::shading_model::MODEL_STANDARD;
    if standard && !specular.is_default() {
        block[0][3] = 1.0;
        block[1] = specular.lanes();
    }
    if block[0][1] == 0.0
        && block[0][0] != crate::shading_model::MODEL_EYE
        && let Some(fabric) = sheen.fabric()
    {
        let color = fabric.color.map(|c| c.clamp(0.0, 1.0));
        block[0][1] = 1.0;
        block[4] = [
            color[0],
            color[1],
            color[2],
            fabric.roughness.clamp(SHEEN_MIN_ROUGHNESS, 1.0),
        ];
    }
}

/// Normal-incidence reflectance of a dielectric of index `ior` against air,
/// `((ior - 1) / (ior + 1))²` (Fresnel). A missing or unphysical IOR falls back to 1.5
/// (0.04, the glTF default).
#[must_use]
pub fn ior_f0(ior: f32) -> f32 {
    let ior = if ior.is_finite() && ior >= 1.0 { ior } else { 1.5 };
    let r = (ior - 1.0) / (ior + 1.0);
    r * r
}

/// The Khronos dielectric F0: `min(((ior - 1) / (ior + 1))² · color, 1) · factor`.
#[must_use]
pub fn dielectric_f0(ior: f32, specular: &SpecularFactors) -> [f32; 3] {
    let base = ior_f0(ior);
    let s = specular.lanes();
    [0, 1, 2].map(|i| (base * s[i]).min(1.0) * s[3])
}

/// The Khronos dielectric F90: the specular factor itself.
#[must_use]
pub fn dielectric_f90(specular: &SpecularFactors) -> f32 {
    specular.lanes()[3]
}

/// The weight on the whole specular response that turns `Schlick(min(F0_ior · color, 1), 1)`
/// into the Khronos `F0`/`F90` pair: the specular factor for a dielectric, 1 for a metal, mixed
/// by the metallic factor.
#[must_use]
pub fn dielectric_weight(specular: &SpecularFactors, metallic: f32) -> f32 {
    let m = metallic.clamp(0.0, 1.0);
    dielectric_f90(specular) * (1.0 - m) + m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) {
        assert!((a - b).abs() < 1e-6, "{a} vs {b}");
    }

    #[test]
    fn the_defaults_are_the_plain_ior_dielectric() {
        let f0 = dielectric_f0(1.5, &SpecularFactors::DEFAULT);
        for c in f0 {
            close(c, 0.04);
        }
        close(dielectric_f90(&SpecularFactors::DEFAULT), 1.0);
        assert!(SpecularFactors::DEFAULT.is_default());
        assert!(!SheenFactors::OFF.is_on());
    }

    #[test]
    fn a_factor_of_four_tenths_gives_the_sixteen_thousandths_f0() {
        let s = SpecularFactors {
            factor: 0.4,
            ..SpecularFactors::DEFAULT
        };
        for c in dielectric_f0(1.5, &s) {
            close(c, 0.016);
        }
        close(dielectric_f90(&s), 0.4);
    }

    #[test]
    fn a_zero_factor_removes_the_dielectric_reflection_and_one_keeps_it() {
        let zero = SpecularFactors {
            factor: 0.0,
            ..SpecularFactors::DEFAULT
        };
        assert_eq!(dielectric_f0(1.5, &zero), [0.0; 3]);
        close(dielectric_weight(&zero, 0.0), 0.0);
        close(dielectric_weight(&zero, 1.0), 1.0);
        close(dielectric_weight(&SpecularFactors::DEFAULT, 0.0), 1.0);
    }

    #[test]
    fn the_colour_factor_tints_and_f0_is_capped_at_one() {
        let s = SpecularFactors {
            factor: 1.0,
            color: [1.0, 0.5, 30.0],
            map_unsampled: false,
        };
        let f0 = dielectric_f0(1.5, &s);
        close(f0[0], 0.04);
        close(f0[1], 0.02);
        close(f0[2], 1.0);
    }

    #[test]
    fn sheen_overlay_keeps_a_table_sheen_and_skips_an_eye() {
        let sheen = SheenFactors {
            color: [0.9, 0.2, 0.3],
            roughness: 0.4,
            map_unsampled: false,
        };
        let mut block = [[0.0; 4]; SHADING_VEC4S];
        overlay_authored(&mut block, &SpecularFactors::DEFAULT, &sheen);
        assert_eq!(block[0][1], 1.0);
        assert_eq!(block[4], [0.9, 0.2, 0.3, 0.4]);
        assert_eq!(block[0][3], 0.0, "a default specular leaves the block untouched");

        let mut kept = [[0.0; 4]; SHADING_VEC4S];
        kept[0][1] = 1.0;
        kept[4] = [0.1, 0.1, 0.1, 0.9];
        overlay_authored(&mut kept, &SpecularFactors::DEFAULT, &sheen);
        assert_eq!(kept[4], [0.1, 0.1, 0.1, 0.9]);

        let mut eye = [[0.0; 4]; SHADING_VEC4S];
        eye[0][0] = crate::shading_model::MODEL_EYE;
        let before = eye;
        overlay_authored(
            &mut eye,
            &SpecularFactors {
                factor: 0.2,
                ..SpecularFactors::DEFAULT
            },
            &sheen,
        );
        assert_eq!(eye, before);
    }

    #[test]
    fn a_standard_block_takes_the_specular_lanes() {
        let s = SpecularFactors {
            factor: 0.4,
            color: [1.0, 0.8, 0.6],
            map_unsampled: false,
        };
        let mut block = [[0.0; 4]; SHADING_VEC4S];
        overlay_authored(&mut block, &s, &SheenFactors::OFF);
        assert_eq!(block[0][3], 1.0);
        assert_eq!(block[1], [1.0, 0.8, 0.6, 0.4]);
        assert_eq!(block[4], [0.0; 4]);
    }
}
