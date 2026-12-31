// SPDX-License-Identifier: MPL-2.0
//! The grass canopy over the ground (ADR-16718): one R8 map over the whole terrain holding the
//! optical thickness of the grass that stands on each texel, built from the grass mask's density
//! and height channels.
//!
//! A tier without grass shadows ([`GrassQuality::Low`]) leaves the ground between the blades as
//! bright as open ground, so the clumps look pasted on. The terrain colour pass reads this map
//! there and dims the sun and the sky by the canopy above the point
//! (`terrain.wgsl` `grass_ground_sun`, `grass_ground_sky`): one filtered fetch per ground pixel
//! instead of the cascades' extra draws.
//!
//! The thickness follows the blades' own attenuation (`grass.wgsl` `grass_shade`), so the ground
//! and the blade roots that touch it darken by the same law.

use super::GrassSet;
use super::mask::GrassMask;
use super::quality::GrassQuality;

/// Lowest sine of the sun's elevation the slant path is divided by, as in the blades' shading: a
/// sun on the horizon does not make the path infinite.
pub const CANOPY_MIN_SUN_Y: f32 = 0.08;
/// Slant factor of a uniform sky through a thin absorbing layer (the diffusivity factor of
/// radiative transfer, W. M. Elsasser 1942): the sky behaves like one beam of `1.66 ×` the
/// vertical thickness.
pub const CANOPY_SKY_SLANT: f32 = 1.66;
/// Share of the grass range at which the grounding starts to fade out; it is gone at the range.
pub const CANOPY_FADE_START: f32 = 0.7;

/// Whether `quality` grounds its grass with the canopy map when the look is switched on: only the
/// tier that draws a real field and no grass shadows. Higher tiers draw the blades into the sun
/// cascades; [`GrassQuality::Minimal`] skips the fetch.
#[must_use]
pub fn grounds_by_canopy(quality: GrassQuality) -> bool {
    quality == GrassQuality::Low
}

/// Optical thickness per metre of full-density canopy of a class with `translucency`: the blades'
/// extinction in `grass.wgsl` `grass_shade`.
#[must_use]
pub fn canopy_extinction(translucency: f32) -> f32 {
    (1.2 - translucency).max(0.0) * 0.8
}

/// The canopy map: `side × side` R8 texels in the mask's layout (row 0 at −Z).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GrassCanopy {
    side: u32,
    texels: Vec<u8>,
    scale: f32,
}

impl GrassCanopy {
    /// Sums every class's `density × height × extinction` per mask texel. The map is normalised
    /// by its own peak ([`Self::scale`]), so short grass keeps the full 8-bit precision.
    #[must_use]
    pub fn build(set: &GrassSet, mask: &GrassMask) -> Self {
        let _span = tracing::info_span!("grass_canopy_build").entered();
        let texels = mask.side() as usize * mask.side() as usize;
        let mut thickness = vec![0.0f32; texels];
        for (index, class) in set.classes.iter().enumerate() {
            let Some(image) = mask.image(index) else {
                continue;
            };
            let mean_height = 0.5 * (class.blade_height[0] + class.blade_height[1]);
            // Mask bytes: R = density, B = half the height multiplier.
            let per_unit = mean_height * canopy_extinction(class.translucency) * 2.0 / (255.0 * 255.0);
            for (sum, texel) in thickness.iter_mut().zip(image.as_chunks::<4>().0) {
                *sum += f32::from(texel[0]) * f32::from(texel[2]) * per_unit;
            }
        }
        let scale = thickness.iter().copied().fold(0.0f32, f32::max);
        let to_byte = if scale > 0.0 { 255.0 / scale } else { 0.0 };
        Self {
            side: mask.side(),
            texels: thickness.iter().map(|t| (t * to_byte).round() as u8).collect(),
            scale,
        }
    }

    /// Texels per side.
    #[must_use]
    pub fn side(&self) -> u32 {
        self.side
    }

    /// The R8 texels, row 0 at −Z.
    #[must_use]
    pub fn texels(&self) -> &[u8] {
        &self.texels
    }

    /// Optical thickness of a texel of 255 (0 when no grass stands on the map).
    #[must_use]
    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// Optical thickness along the vertical at mask texel `(column, row)`; 0 outside the map.
    #[must_use]
    pub fn thickness_at(&self, column: u32, row: u32) -> f32 {
        if column >= self.side || row >= self.side {
            return 0.0;
        }
        let index = row as usize * self.side as usize + column as usize;
        self.texels
            .get(index)
            .map_or(0.0, |t| f32::from(*t) / 255.0 * self.scale)
    }
}

/// Share of the sun that reaches the ground through a canopy of vertical `thickness`, the sun's
/// direction having the vertical component `sun_y` (Beer–Lambert along the slant path). CPU twin
/// of `grass_ground_sun` in `terrain.wgsl`.
#[must_use]
pub fn canopy_sun(thickness: f32, sun_y: f32) -> f32 {
    (-thickness / sun_y.max(CANOPY_MIN_SUN_Y)).exp()
}

/// Share of a uniform sky that reaches the ground through a canopy of vertical `thickness`. CPU
/// twin of `grass_ground_sky` in `terrain.wgsl`.
#[must_use]
pub fn canopy_sky(thickness: f32) -> f32 {
    (-CANOPY_SKY_SLANT * thickness).exp()
}

#[cfg(test)]
mod tests {
    use super::super::mask::GrassMaskInputs;
    use super::*;
    use crate::TerrainMap;

    fn mask(set: &GrassSet) -> GrassMask {
        let map = TerrainMap::from_heights(17, 17, vec![0.0; 17 * 17], 64.0, 1.0, 0.0).expect("map");
        GrassMask::build(
            set,
            &GrassMaskInputs {
                texel_m: 1.0,
                ..GrassMaskInputs::new(&map)
            },
        )
        .expect("mask")
    }

    #[test]
    fn only_the_low_tier_grounds_by_canopy() {
        let grounded: Vec<_> = GrassQuality::ALL
            .into_iter()
            .filter(|q| grounds_by_canopy(*q))
            .collect();
        assert_eq!(grounded, [GrassQuality::Low]);
        assert_eq!(GrassQuality::Low.budget().shadow_cascades, 0);
    }

    #[test]
    fn thickness_is_density_times_height_times_extinction() {
        let set = GrassSet::summer();
        let mask = mask(&set);
        let canopy = GrassCanopy::build(&set, &mask);
        assert_eq!(canopy.side(), mask.side());
        assert!(canopy.scale() > 0.0, "the summer set grows on flat ground");
        for (column, row) in [(0, 0), (7, 21), (31, 31), (63, 40)] {
            let at = (row * mask.side() + column) as usize * 4;
            let want: f32 = set
                .classes
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let image = mask.image(i).expect("class image");
                    let density = f32::from(image[at]) / 255.0;
                    let height = 0.5 * (c.blade_height[0] + c.blade_height[1]) * f32::from(image[at + 2])
                        / 255.0
                        * 2.0;
                    density * height * canopy_extinction(c.translucency)
                })
                .sum();
            let got = canopy.thickness_at(column, row);
            assert!(
                (got - want).abs() <= canopy.scale() / 255.0,
                "({column}, {row}): {got} against {want}"
            );
        }
        assert_eq!(canopy.thickness_at(mask.side(), 0), 0.0);
    }

    #[test]
    fn cleared_ground_has_no_canopy() {
        let set = GrassSet::summer();
        let mut mask = mask(&set);
        mask.scale_density(0.0, 0.0, 200.0, 0.0, 64.0);
        let canopy = GrassCanopy::build(&set, &mask);
        assert_eq!(canopy.scale(), 0.0);
        assert!(canopy.texels().iter().all(|t| *t == 0));
        assert_eq!(canopy_sun(canopy.thickness_at(3, 3), 0.5), 1.0);
        assert_eq!(canopy_sky(0.0), 1.0);
    }

    #[test]
    fn a_lower_sun_and_a_thicker_canopy_darken_more() {
        assert!(canopy_sun(0.3, 0.2) < canopy_sun(0.3, 0.9));
        assert!(canopy_sun(0.6, 0.5) < canopy_sun(0.3, 0.5));
        assert!(canopy_sky(0.6) < canopy_sky(0.3));
        assert_eq!(canopy_sun(0.3, -1.0), canopy_sun(0.3, CANOPY_MIN_SUN_Y));
    }
}
