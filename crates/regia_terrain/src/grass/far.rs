// SPDX-License-Identifier: MPL-2.0
//! The grass field past its blades (ADR-16655): what the terrain shading needs to carry a
//! field's colour and cover where the blades thin out and stop.
//!
//! A field is a thin layer of vertical area. Seen along a ray it covers `1 − exp(−τ)` of the
//! ground, `τ` its frontal area per ground area over the ray's slope to the ground
//! ([`FarClass::optical_depth`]). At distance `d` the drawn blades keep the share
//! [`drawn_share`] of that area (the density law times the blades' widening), so the ground
//! between them takes the field's mean colour with the weight `1 − exp(−(1 − share)·τ)`: the
//! two multiply to the same cover at every distance. Inside the full-density radius the weight
//! is 0, past the range it is the whole field's, and nothing jumps in between.
//!
//! The colour comes from the class colours and the mask the blades are placed with; the
//! `.grass.ron` format holds nothing new. [`FarMask`] is a mipped copy of the mask, because one
//! far pixel spans many texels.

use super::mask::GrassMask;
use super::select::density_fraction;
use super::{GrassClass, MAX_GRASS_CLASSES};

/// `vec4` rows of the far field in the terrain's material uniform: the law, then three per class.
pub const GRASS_FAR_ROWS: usize = 1 + 3 * MAX_GRASS_CLASSES;

/// Most bytes the finest level of a [`FarMask`] takes over every class.
const FAR_MASK_BYTES: usize = 32 << 20;

/// Steps of the averages over a blade's length.
const BLADE_STEPS: u32 = 32;

/// A far blade is one triangle (`grass.wgsl`'s single-segment LOD): half of its width times its length.
const TRIANGLE_AREA: f32 = 0.5;

/// Mean share of its area a clump keeps from the shrink over the last fifth of its rank band
/// (`grass_cull.wgsl`): `0.8 + 0.2 ∫₀¹ t^1.5 dt`, height by `t` and width by `√t`.
const RANK_SHRINK: f32 = 0.88;

/// The blade area a clump of `near` blades keeps in the far LOD region, where it draws a quarter
/// of them (`grass_region_blades`), each `sqrt(near / far)` wider.
fn far_region_share(near: u32) -> f32 {
    let near = near.max(1);
    (near.div_ceil(4) as f32 / near as f32).sqrt()
}

/// The share of a class's blade area drawn at distance `d`: [`density_fraction`] times the
/// widening `1 / sqrt(f)` (at most `max_widen`) the thinned blades get.
#[must_use]
pub fn drawn_share(d: f32, full_m: f32, range_m: f32, max_widen: f32) -> f32 {
    let f = density_fraction(d, full_m, range_m);
    if f <= 0.0 {
        return 0.0;
    }
    (f * (1.0 / f.sqrt()).clamp(1.0, max_widen.max(1.0))).min(1.0)
}

/// One class of the far field.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FarClass {
    /// Mean linear albedo of a stem as the layer shows it, its root occlusion included.
    pub stem: [f32; 3],
    /// The same for a green shoot.
    pub shoot: [f32; 3],
    /// Farthest distance the class's blades draw, metres.
    pub range_m: f32,
    /// One-sided blade area per square metre of ground where the mask is full, for stems at the
    /// authored height.
    pub area: f32,
    /// Area of a green shoot over a stem's.
    pub shoot_gain: f32,
    /// Mean upright part of a blade's length.
    pub upright: f32,
    /// Mean horizontal part of a blade's length.
    pub run: f32,
    /// Perceptual roughness of the blades.
    pub roughness: f32,
}

/// A blade's half width at `s` (0 root, 1 tip) relative to its root.
fn taper(s: f32) -> f32 {
    (1.0 - s).max(0.0).powf(0.6)
}

fn smoothstep01(v: f32) -> f32 {
    let t = v.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Mean over a blade of `colour(s) · occlusion(s)`, each point weighted by the blade's width
/// there and by how much of the layer above it lets it show (`exp(−area above)`, a layer of
/// optical depth 1).
fn blade_mean(base_occlusion: f32, colour: impl Fn(f32) -> [f32; 3]) -> [f32; 3] {
    let ds = 1.0 / BLADE_STEPS as f32;
    let (mut sum, mut weight) = ([0.0f32; 3], 0.0f32);
    for i in 0..BLADE_STEPS {
        let s = (i as f32 + 0.5) * ds;
        // The area above `s` over the whole blade's: ∫ₛ¹(1−t)^0.6 dt over ∫₀¹.
        let above = (1.0 - s).powf(1.6);
        let w = taper(s) * (-above).exp();
        let ao = base_occlusion + (1.0 - base_occlusion) * smoothstep01(s / 0.7);
        for (out, c) in sum.iter_mut().zip(colour(s)) {
            *out += w * ao * c;
        }
        weight += w;
    }
    sum.map(|v| v / weight)
}

fn mix3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

impl FarClass {
    /// The far field of `class` in a tier that draws at most `max_blades` blades per clump to
    /// `range_m`, at `density_scale` times the class's density. The area is that of the clumps as
    /// the far LOD region draws them, so the ground continues the blades it replaces.
    #[must_use]
    pub fn new(class: &GrassClass, density_scale: f32, max_blades: u32, range_m: f32) -> Self {
        let lean = class.lean * 0.8;
        let tip = (lean + class.bend * 1.2).min(0.7);
        let height = 0.5 * (class.blade_height[0] + class.blade_height[1]);
        let blades = class.blades.min(max_blades);
        let blade_area = class.blade_width * height * TRIANGLE_AREA * RANK_SHRINK;
        Self {
            stem: blade_mean(class.base_occlusion, |s| {
                mix3(class.base_color, class.tip_color, s.powf(0.8))
            }),
            shoot: blade_mean(class.base_occlusion, |s| {
                mix3(class.green_color, class.green_tip_color, s)
            }),
            range_m: class.range.min(range_m),
            area: class.density * density_scale * blades as f32 * blade_area * far_region_share(blades),
            shoot_gain: 1.3 * class.green_height,
            upright: 0.5 * (lean.cos() + tip.cos()),
            run: 0.5 * (lean.sin() + tip.sin()),
            roughness: class.roughness,
        }
    }

    /// The optical depth of the whole class along a ray with downward part `down` (0 level, 1
    /// straight down) that meets the ground at the cosine `facing`, where the mask reads
    /// `[density, greenness, height / 2]`. Blades face every way round: a level ray sees `2/π`
    /// of an upright blade's area.
    #[must_use]
    pub fn optical_depth(&self, mask: [f32; 3], down: f32, facing: f32) -> f32 {
        let [density, green, half_height] = mask;
        let area = self.area * density * 2.0 * half_height * (1.0 + green * (self.shoot_gain - 1.0));
        let level = (1.0 - down * down).max(0.0).sqrt();
        area * (std::f32::consts::FRAC_2_PI * self.upright * level + self.run * down) / facing.max(0.02)
    }
}

/// The far field's state for one frame, as the terrain's material uniform holds it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GrassFarRows(pub [[f32; 4]; GRASS_FAR_ROWS]);

impl Default for GrassFarRows {
    fn default() -> Self {
        Self([[0.0; 4]; GRASS_FAR_ROWS])
    }
}

impl GrassFarRows {
    /// The rows of `classes` under a density law of `full_m` and `max_widen`.
    #[must_use]
    pub fn new(classes: &[FarClass], full_m: f32, max_widen: f32) -> Self {
        let mut rows = Self::default();
        let count = classes.len().min(MAX_GRASS_CLASSES);
        rows.0[0] = [full_m, max_widen, count as f32, 1.0];
        for (row, c) in rows.0[1..].as_chunks_mut::<3>().0.iter_mut().zip(classes) {
            row[0] = [c.stem[0], c.stem[1], c.stem[2], c.range_m];
            row[1] = [c.shoot[0], c.shoot[1], c.shoot[2], c.area];
            row[2] = [c.roughness, c.shoot_gain, c.upright, c.run];
        }
        rows
    }

    /// The same field for a camera that draws no blades: the ground carries all of it.
    #[must_use]
    pub fn without_blades(mut self) -> Self {
        self.0[0][3] = 0.0;
        self
    }
}

/// Texels `[x0, x1) × [z0, z1)` of one level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TexelRect {
    pub x: [u32; 2],
    pub z: [u32; 2],
}

impl TexelRect {
    fn full(side: u32) -> Self {
        Self {
            x: [0, side],
            z: [0, side],
        }
    }

    fn halved(self) -> Self {
        let half = |[lo, hi]: [u32; 2]| [lo / 2, hi.div_ceil(2)];
        Self {
            x: half(self.x),
            z: half(self.z),
        }
    }
}

/// A mipped copy of a [`GrassMask`]: a power-of-two side, the texel's density the mean of the
/// texels it covers, and its greenness, height and tint their means weighted by density (a bare
/// texel says nothing about the colour of its neighbours' grass).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FarMask {
    side: u32,
    /// Class → level → RGBA8 texels.
    levels: Vec<Vec<Vec<u8>>>,
}

/// The density-weighted mean of `(texel, weight)` pairs.
fn weighted_texel(texels: impl Iterator<Item = ([u8; 4], f32)>) -> [u8; 4] {
    let (mut density, mut weight) = (0.0f32, 0.0f32);
    let (mut by_density, mut plain) = ([0.0f32; 3], [0.0f32; 3]);
    for (texel, w) in texels {
        let r = f32::from(texel[0]) * w;
        density += r;
        weight += w;
        for k in 0..3 {
            let v = f32::from(texel[k + 1]);
            by_density[k] += v * r;
            plain[k] += v * w;
        }
    }
    let weight = weight.max(1.0e-6);
    let byte = |v: f32| (v + 0.5).clamp(0.0, 255.0) as u8;
    let rest: [u8; 3] = std::array::from_fn(|k| {
        byte(if density > 0.0 {
            by_density[k] / density
        } else {
            plain[k] / weight
        })
    });
    [byte(density / weight), rest[0], rest[1], rest[2]]
}

fn texel(image: &[u8], side: u32, x: u32, z: u32) -> [u8; 4] {
    let i = (z as usize * side as usize + x as usize) * 4;
    image
        .get(i..i + 4)
        .and_then(|t| t.try_into().ok())
        .unwrap_or_default()
}

/// The source texels `[lo, hi)` overlaps and how much of each.
fn overlaps(lo: f32, hi: f32, side: u32) -> impl Iterator<Item = (u32, f32)> + Clone {
    let first = lo.floor().max(0.0) as u32;
    let last = (hi.ceil() as u32).min(side);
    (first..last).filter_map(move |t| {
        let w = hi.min(t as f32 + 1.0) - lo.max(t as f32);
        (w > 1.0e-4).then_some((t, w))
    })
}

impl FarMask {
    /// The side of the finest level for a mask of `side` texels and `classes` classes.
    #[must_use]
    pub fn side_for(side: u32, classes: usize) -> u32 {
        let mut far = side.max(1).next_power_of_two();
        while far > 1 && far as usize * far as usize * 4 * classes.max(1) > FAR_MASK_BYTES {
            far /= 2;
        }
        far
    }

    /// The far copy of `mask`.
    #[must_use]
    pub fn build(mask: &GrassMask) -> Self {
        let side = Self::side_for(mask.side(), mask.classes());
        let empty: Vec<Vec<u8>> = (0..=side.ilog2())
            .map(|level| vec![0; ((side >> level) as usize).pow(2) * 4])
            .collect();
        let mut far = Self {
            side,
            levels: vec![empty; mask.classes()],
        };
        far.refresh(mask, TexelRect::full(side));
        far
    }

    /// Recomputes the finest level's `rect` from `mask` and every texel above it.
    pub(crate) fn refresh(&mut self, mask: &GrassMask, rect: TexelRect) {
        let source_side = mask.side();
        let ratio = source_side as f32 / self.side as f32;
        for (class, levels) in self.levels.iter_mut().enumerate() {
            let Some(image) = mask.image(class) else {
                continue;
            };
            let mut rect = rect;
            for level in 0..levels.len() {
                let side = self.side >> level;
                let (finer, rest) = levels.split_at_mut(level);
                let Some(out) = rest.first_mut() else {
                    break;
                };
                for z in rect.z[0]..rect.z[1] {
                    for x in rect.x[0]..rect.x[1] {
                        let value = match finer.last() {
                            None => {
                                let xs = overlaps(x as f32 * ratio, (x + 1) as f32 * ratio, source_side);
                                let zs = overlaps(z as f32 * ratio, (z + 1) as f32 * ratio, source_side);
                                weighted_texel(zs.flat_map(|(sz, wz)| {
                                    xs.clone()
                                        .map(move |(sx, wx)| (texel(image, source_side, sx, sz), wx * wz))
                                }))
                            }
                            Some(finer) => weighted_texel((0..4).map(|k| {
                                let t = texel(finer, side * 2, x * 2 + (k & 1), z * 2 + (k >> 1));
                                (t, 1.0)
                            })),
                        };
                        let i = (z as usize * side as usize + x as usize) * 4;
                        if let Some(slot) = out.get_mut(i..i + 4) {
                            slot.copy_from_slice(&value);
                        }
                    }
                }
                rect = rect.halved();
            }
        }
    }

    /// The finest level's texels that a change within `radius` of map-local `(x, z)` touches on
    /// a map of `extent` `[width, depth]` metres, `None` when it lies outside the map.
    pub(crate) fn rect_of_disc(&self, [x, z]: [f32; 2], radius: f32, extent: [f32; 2]) -> Option<TexelRect> {
        let axis = |v: f32, extent: f32| {
            let at = |m: f32| (m + extent * 0.5) / extent * self.side as f32;
            // A source texel may straddle a far texel's edge: one more on each side.
            let lo = (at(v - radius).floor() - 1.0).clamp(0.0, self.side as f32) as u32;
            let hi = (at(v + radius).ceil() + 1.0).clamp(0.0, self.side as f32) as u32;
            (lo < hi).then_some([lo, hi])
        };
        Some(TexelRect {
            x: axis(x, extent[0])?,
            z: axis(z, extent[1])?,
        })
    }

    /// Texels per side of the finest level.
    #[must_use]
    pub fn side(&self) -> u32 {
        self.side
    }

    /// Mip levels.
    #[must_use]
    pub fn mips(&self) -> u32 {
        self.side.ilog2() + 1
    }

    /// Classes held.
    #[must_use]
    pub fn classes(&self) -> usize {
        self.levels.len()
    }

    /// One level of one class, row-major RGBA8.
    #[must_use]
    pub fn level(&self, class: usize, level: u32) -> Option<&[u8]> {
        self.levels.get(class)?.get(level as usize).map(Vec::as_slice)
    }

    /// Bytes of every level and class.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.levels.iter().flatten().map(|l| l.len() as u64).sum()
    }

    /// `rect` of the finest level as level `level` sees it.
    pub(crate) fn rect_at(rect: TexelRect, level: u32) -> TexelRect {
        (0..level).fold(rect, |r, _| r.halved())
    }

    pub(crate) fn full_rect(&self) -> TexelRect {
        TexelRect::full(self.side)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grass::{GrassMaskInputs, GrassQuality, GrassSet};

    fn mask(texel_m: f32) -> GrassMask {
        let map =
            crate::TerrainMap::from_heights(65, 65, vec![0.0f32; 65 * 65], 64.0, 1.0, 0.0).expect("map");
        let set = GrassSet {
            classes: vec![GrassClass::default()],
            ..GrassSet::default()
        };
        GrassMask::build(
            &set,
            &GrassMaskInputs {
                texel_m,
                ..GrassMaskInputs::new(&map)
            },
        )
        .expect("mask")
    }

    /// The blades' cover and the ground's behind them always make the whole field's cover.
    #[test]
    fn blades_and_ground_make_one_cover() {
        for quality in [
            GrassQuality::Minimal,
            GrassQuality::Low,
            GrassQuality::High,
            GrassQuality::Ultra,
        ] {
            let b = quality.budget();
            let tau = 1.7f32;
            let mut last = 0.0;
            for i in 0..400 {
                let d = b.range_m * 1.2 * i as f32 / 400.0;
                let share = drawn_share(d, b.full_density_m, b.range_m, b.max_widen);
                let ground = 1.0 - (-(1.0 - share) * tau).exp();
                let bare = (-share * tau).exp() * (1.0 - ground);
                assert!((bare - (-tau).exp()).abs() < 1.0e-5, "{quality:?} at {d}");
                assert!(
                    ground + 1.0e-6 >= last,
                    "{quality:?}: the ground's share falls at {d}"
                );
                last = ground;
                if d <= b.full_density_m && d < 0.85 * b.range_m {
                    assert!(
                        ground.abs() < 1.0e-6,
                        "{quality:?}: tinted under full grass at {d}"
                    );
                }
                if d >= b.range_m {
                    assert!((ground - (1.0 - (-tau).exp())).abs() < 1.0e-6);
                }
            }
        }
    }

    /// A blade of one colour with no root occlusion keeps it, and a mean lies between root and tip.
    #[test]
    fn mean_colour_is_a_mean() {
        let class = GrassClass {
            base_color: [0.2, 0.1, 0.05],
            tip_color: [0.2, 0.1, 0.05],
            green_color: [0.0, 0.2, 0.0],
            green_tip_color: [0.0, 0.6, 0.0],
            base_occlusion: 1.0,
            ..GrassClass::default()
        };
        let far = FarClass::new(&class, 1.0, 16, 100.0);
        for (got, want) in far.stem.iter().zip([0.2, 0.1, 0.05]) {
            assert!((got - want).abs() < 1.0e-5);
        }
        assert!(far.shoot[1] > 0.2 && far.shoot[1] < 0.6);
        let dark = FarClass::new(
            &GrassClass {
                base_occlusion: 0.0,
                ..class
            },
            1.0,
            16,
            100.0,
        );
        assert!(dark.stem[0] < far.stem[0]);
    }

    #[test]
    fn a_lower_ray_and_a_denser_mask_see_more_grass() {
        let far = FarClass::new(&GrassClass::default(), 1.0, 16, 100.0);
        let at = |density: f32, down: f32| far.optical_depth([density, 0.0, 0.5], down, down);
        assert!(at(1.0, 0.05) > at(1.0, 0.3));
        assert!(at(1.0, 0.1) > at(0.5, 0.1));
        assert_eq!(at(0.0, 0.1), 0.0);
        assert!(at(1.0, 0.0).is_finite());
    }

    /// The area is the far region's: `grass_region_blades` draws 2 of 5 blades, `sqrt(5 / 2)` wider.
    #[test]
    fn the_area_is_the_far_blades_area() {
        let class = GrassClass {
            density: 10.0,
            blades: 5,
            blade_width: 0.01,
            blade_height: [0.4, 0.4],
            ..GrassClass::default()
        };
        let drawn = 2.0 * (5.0f32 / 2.0).sqrt() * 0.01 * 0.4 * 0.5 * 0.88;
        let far = FarClass::new(&class, 0.5, 16, 100.0);
        assert!((far.area - 5.0 * drawn).abs() < 1.0e-6, "{}", far.area);
        assert_eq!(far_region_share(1), 1.0);
        assert_eq!(far_region_share(16), 0.5);
    }

    #[test]
    fn a_bare_texel_leaves_its_neighbours_colour_alone() {
        let green = ([200, 255, 100, 128], 1.0);
        let bare = ([0, 0, 0, 0], 1.0);
        assert_eq!(weighted_texel([green, bare].into_iter()), [100, 255, 100, 128]);
        assert_eq!(weighted_texel([bare, bare].into_iter()), [0; 4]);
    }

    #[test]
    fn mips_hold_the_mean_density_and_a_region_refresh_matches_a_rebuild() {
        for texel_m in [1.0, 0.7] {
            let mut mask = mask(texel_m);
            let mut far = FarMask::build(&mask);
            assert!(far.side().is_power_of_two());
            assert_eq!(far.level(0, far.mips() - 1).map(<[u8]>::len), Some(4));
            let mean = mask.density_total(0) as f64 / f64::from(mask.side()).powi(2);
            let top = f64::from(far.level(0, far.mips() - 1).expect("top")[0]);
            assert!((mean - top).abs() < 3.0, "texel {texel_m}: {mean} against {top}");

            mask.clear_disc(9.0, -13.0, 6.0, 64.0);
            let rect = far
                .rect_of_disc([9.0, -13.0], 6.0, [64.0, 64.0])
                .expect("on the map");
            assert!(rect.x[1] - rect.x[0] < far.side());
            far.refresh(&mask, rect);
            assert_eq!(far, FarMask::build(&mask));
        }
    }

    #[test]
    fn the_far_mask_stays_inside_its_memory() {
        assert_eq!(FarMask::side_for(4096, 1), 2048);
        assert_eq!(FarMask::side_for(4096, 8), 1024);
        assert_eq!(FarMask::side_for(1000, 1), 1024);
        assert_eq!(FarMask::side_for(1, 1), 1);
    }

    #[test]
    fn rows_hold_every_class_and_the_switch_for_blades() {
        let far = FarClass::new(&GrassClass::default(), 1.0, 16, 100.0);
        let rows = GrassFarRows::new(&[far; 2], 25.0, 6.0);
        assert_eq!(rows.0[0], [25.0, 6.0, 2.0, 1.0]);
        assert_eq!(rows.0[4][3], far.range_m);
        assert_eq!(rows.0[7], [0.0; 4]);
        assert_eq!(rows.without_blades().0[0][3], 0.0);
    }
}
