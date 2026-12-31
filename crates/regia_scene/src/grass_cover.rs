// SPDX-License-Identifier: MPL-2.0
//! The grass as gameplay reads it (ADR-16717): how dense and how tall it stands at a point, and how
//! much of it lies along a line of sight.
//!
//! [`GrassCoverMap`] is plain CPU data, so a headless server reads what a client reads. Nothing here
//! comes back from the GPU. `regia_terrain::GrassMask::cover_map` builds one from the mask the grass
//! draws from; a host without a terrain crate fills a [`GrassCoverDesc`] itself. Insert the map as a
//! resource and `regia_ai` can hide a target behind the grass (`GrassSight`), and the agent method
//! `terrain.grass_at` reads it.
//!
//! Every query is a pure function of the map and its arguments. It uses only operations that IEEE
//! 754 rounds exactly (add, subtract, multiply, divide, square root, floor and ceil), so equal maps
//! give equal bits on every platform.
//!
//! A map costs `4 + 2 × classes` bytes per texel: 1024 × 1024 texels with two classes are 8 MiB.

use regia_core::math::Vec3;
use regia_ecs::prelude::*;

/// Largest side of a cover map, texels.
pub const MAX_GRASS_COVER_SIDE: u32 = 4096;

/// Most classes one cover map holds.
pub const MAX_GRASS_COVER_CLASSES: usize = 8;

/// Most samples [`GrassCoverMap::grass_between`] takes along one line.
const MAX_STEPS: u32 = 256;

/// Why a [`GrassCoverMap`] was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("grass cover map: {0}")]
pub struct GrassCoverError(pub String);

/// One grass class of a [`GrassCoverDesc`].
#[derive(Debug, Clone, PartialEq)]
pub struct GrassCoverClass {
    /// The class name (`GrassClass::name`).
    pub name: String,
    /// Shortest and tallest blade, meters, before the texel's height multiplier.
    pub blade_height: [f32; 2],
    /// `[density, height multiplier / 2]` per texel, each `0..=255` for `0..=1`: the red and blue
    /// channels of the grass mask.
    pub texels: Vec<[u8; 2]>,
}

/// What a [`GrassCoverMap`] is made from. Texels are row-major and row 0 is at −Z.
#[derive(Debug, Clone, PartialEq)]
pub struct GrassCoverDesc {
    /// Texels per side.
    pub side: u32,
    /// World X and Z of the map's center.
    pub origin: [f32; 2],
    /// Width (X) and depth (Z), meters.
    pub extent: [f32; 2],
    /// World height of the ground at each texel center.
    pub ground: Vec<f32>,
    /// The classes, in the order that breaks a tie in [`GrassCoverMap::at`].
    pub classes: Vec<GrassCoverClass>,
}

/// The grass at one point ([`GrassCoverMap::at`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GrassCoverSample {
    /// Density of [`Self::class`], `0..=1` of the class's full density. `0` is bare ground.
    pub density: f32,
    /// Mean blade height of [`Self::class`] here, meters. `0` on bare ground.
    pub height: f32,
    /// Index of the densest class; the lower index wins a tie. `None` on bare ground.
    pub class: Option<usize>,
}

/// The grass as gameplay reads it (see the module docs). As a resource it is the grass perception
/// and the agent protocol see. An app that never inserts one has no grass cover.
///
/// The simulation owns the map: it changes only when the host edits it ([`Self::scale_density`]) or
/// replaces it. An edit queued on the drawn grass reaches the GPU on a render frame, so it is not
/// copied here; a deterministic host edits both from the same fixed step.
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct GrassCoverMap {
    desc: GrassCoverDesc,
    /// The tallest blade any texel can hold, meters: a sample higher than this skips the classes.
    tallest_m: f32,
}

fn unit(v: u8) -> f32 {
    f32::from(v) / 255.0
}

/// The fraction of a class's blades that reach `above` meters over the ground.
fn reach(blade: [f32; 2], above: f32) -> f32 {
    if above <= blade[0] {
        1.0
    } else if above >= blade[1] {
        0.0
    } else {
        (blade[1] - above) / (blade[1] - blade[0])
    }
}

impl GrassCoverMap {
    /// A map from its parts.
    ///
    /// # Errors
    ///
    /// [`GrassCoverError`] when the side is not in `1..=`[`MAX_GRASS_COVER_SIDE`], there are more
    /// than [`MAX_GRASS_COVER_CLASSES`] classes, a texel list is not `side × side` long, the
    /// extent is not positive, a blade height range is reversed or negative, or a number is not
    /// finite.
    pub fn new(desc: GrassCoverDesc) -> Result<Self, GrassCoverError> {
        let fail = |why: String| Err(GrassCoverError(why));
        if desc.side == 0 || desc.side > MAX_GRASS_COVER_SIDE {
            return fail(format!("side {} is not in 1..={MAX_GRASS_COVER_SIDE}", desc.side));
        }
        if desc.classes.len() > MAX_GRASS_COVER_CLASSES {
            return fail(format!(
                "{} classes, the most is {MAX_GRASS_COVER_CLASSES}",
                desc.classes.len()
            ));
        }
        if !desc.origin.iter().all(|v| v.is_finite()) {
            return fail(format!("origin {:?} is not finite", desc.origin));
        }
        if !desc.extent.iter().all(|v| v.is_finite() && *v > 0.0) {
            return fail(format!("extent {:?} is not positive", desc.extent));
        }
        let texels = desc.side as usize * desc.side as usize;
        if desc.ground.len() != texels {
            return fail(format!(
                "{} ground heights for {texels} texels",
                desc.ground.len()
            ));
        }
        if !desc.ground.iter().all(|h| h.is_finite()) {
            return fail("a ground height is not finite".into());
        }
        let mut tallest_m = 0.0f32;
        for class in &desc.classes {
            let [low, high] = class.blade_height;
            if !(low.is_finite() && high.is_finite() && low >= 0.0 && low <= high) {
                return fail(format!("class `{}`: blade height {low}..{high}", class.name));
            }
            if class.texels.len() != texels {
                return fail(format!(
                    "class `{}`: {} texels, the map has {texels}",
                    class.name,
                    class.texels.len()
                ));
            }
            if high * 2.0 > tallest_m {
                tallest_m = high * 2.0;
            }
        }
        Ok(Self { desc, tallest_m })
    }

    /// Texels per side.
    #[must_use]
    pub fn side(&self) -> u32 {
        self.desc.side
    }

    /// World X and Z of the map's center.
    #[must_use]
    pub fn origin(&self) -> [f32; 2] {
        self.desc.origin
    }

    /// Width (X) and depth (Z), meters.
    #[must_use]
    pub fn extent(&self) -> [f32; 2] {
        self.desc.extent
    }

    /// The name of class `class`.
    #[must_use]
    pub fn class_name(&self, class: usize) -> Option<&str> {
        self.desc.classes.get(class).map(|c| c.name.as_str())
    }

    /// World `(x, z)` in texels from the map's −X −Z corner.
    fn to_texels(&self, x: f32, z: f32) -> (f32, f32) {
        let side = self.desc.side as f32;
        let [w, d] = self.desc.extent;
        (
            (x - self.desc.origin[0] + w * 0.5) / w * side,
            (z - self.desc.origin[1] + d * 0.5) / d * side,
        )
    }

    /// The index of the texel at `(u, v)` texels, `None` off the map or for a non-finite point.
    fn texel(&self, u: f32, v: f32) -> Option<usize> {
        let side = self.desc.side as f32;
        if u >= 0.0 && v >= 0.0 && u < side && v < side {
            Some(v as usize * self.desc.side as usize + u as usize)
        } else {
            None
        }
    }

    /// The ground height at `(u, v)` texels, interpolated between texel centers and held level past
    /// the outermost ones.
    fn ground(&self, u: f32, v: f32) -> f32 {
        let last = self.desc.side as usize - 1;
        let axis = |t: f32| {
            let t = t - 0.5;
            if t <= 0.0 {
                return (0, 0, 0.0);
            }
            let low = t as usize;
            if low >= last {
                (last, last, 0.0)
            } else {
                (low, low + 1, t - low as f32)
            }
        };
        let (c0, c1, fx) = axis(u);
        let (r0, r1, fz) = axis(v);
        let side = self.desc.side as usize;
        let at = |r: usize, c: usize| self.desc.ground[r * side + c];
        let north = at(r0, c0) + (at(r0, c1) - at(r0, c0)) * fx;
        let south = at(r1, c0) + (at(r1, c1) - at(r1, c0)) * fx;
        north + (south - north) * fz
    }

    /// The grass at world `(x, z)`: the texel that holds the point, not a blend, so it equals the
    /// mask there. `None` off the map or for a non-finite point.
    #[must_use]
    pub fn at(&self, x: f32, z: f32) -> Option<GrassCoverSample> {
        let (u, v) = self.to_texels(x, z);
        let index = self.texel(u, v)?;
        let mut densest: Option<(usize, [u8; 2])> = None;
        for (class, data) in self.desc.classes.iter().enumerate() {
            let texel = data.texels[index];
            if texel[0] > densest.map_or(0, |(_, best)| best[0]) {
                densest = Some((class, texel));
            }
        }
        Some(densest.map_or(
            GrassCoverSample {
                density: 0.0,
                height: 0.0,
                class: None,
            },
            |(class, texel)| {
                let [low, high] = self.desc.classes[class].blade_height;
                GrassCoverSample {
                    density: unit(texel[0]),
                    height: (low + high) * 0.5 * (unit(texel[1]) * 2.0),
                    class: Some(class),
                }
            },
        ))
    }

    /// How much grass lies on the straight line from `from` to `to`: the meters of it that run
    /// through grass, each weighted by the density there and by the fraction of blades that reach
    /// the line. The count stops once it reaches `enough` meters, and the result is never more.
    ///
    /// The line is sampled at the middle of equal steps of at most half a texel, up to 256 steps;
    /// a line longer than 128 texels takes longer steps. The part of the line below the ground
    /// counts as grass at full height: solid ground is the physics ray's business. `0` for a
    /// non-finite point.
    #[must_use]
    pub fn grass_between(&self, from: Vec3, to: Vec3, enough: f32) -> f32 {
        let line = to - from;
        let length = line.length();
        if !from.is_finite() || !length.is_finite() || length <= 0.0 || enough.is_nan() || enough <= 0.0 {
            return 0.0;
        }
        let side = self.desc.side as f32;
        let [w, d] = self.desc.extent;
        let texel = if w < d { w / side } else { d / side };
        let wanted = (length / (texel * 0.5)).ceil();
        let steps = if wanted >= MAX_STEPS as f32 {
            MAX_STEPS
        } else if wanted < 1.0 {
            1
        } else {
            wanted as u32
        };
        let step_m = length / steps as f32;
        let mut grass = 0.0f32;
        for i in 0..steps {
            let point = from + line * ((i as f32 + 0.5) / steps as f32);
            let (u, v) = self.to_texels(point.x, point.z);
            let Some(index) = self.texel(u, v) else {
                continue;
            };
            let above = point.y - self.ground(u, v);
            if above >= self.tallest_m {
                continue;
            }
            let mut cover = 0.0f32;
            for class in &self.desc.classes {
                let [density, height] = class.texels[index];
                if density == 0 {
                    continue;
                }
                let scale = unit(height) * 2.0;
                let blade = [class.blade_height[0] * scale, class.blade_height[1] * scale];
                cover += unit(density) * reach(blade, above);
            }
            // Classes that share a texel cannot cover more than all of it.
            grass += step_m * if cover > 1.0 { 1.0 } else { cover };
            if grass >= enough {
                return enough;
            }
        }
        grass
    }

    /// Scales the density of every class within `radius` meters of world `(x, z)` by `factor`
    /// (`0..=1`; 0 clears: a crater, a burnt patch) and returns the texels touched. The disc and the
    /// rounding are those of `GrassMask::scale_density`, so a mask and its map given the same edits
    /// stay equal. A non-finite argument or a radius of 0 or less touches nothing.
    pub fn scale_density(&mut self, x: f32, z: f32, radius: f32, factor: f32) -> u32 {
        if ![x, z, radius, factor].iter().all(|v| v.is_finite()) || radius <= 0.0 {
            return 0;
        }
        let factor = factor.clamp(0.0, 1.0);
        let side = i64::from(self.desc.side);
        let [w, d] = self.desc.extent;
        let (texel_x, texel_z) = (w / side as f32, d / side as f32);
        let (half_x, half_z) = (w * 0.5, d * 0.5);
        // The map's own frame, where the mask does the same arithmetic.
        let (x, z) = (x - self.desc.origin[0], z - self.desc.origin[1]);
        let texel_of = |v: f32, half: f32, extent: f32| ((v + half) / extent * side as f32).floor() as i64;
        let columns = texel_of(x - radius, half_x, w).max(0)..=texel_of(x + radius, half_x, w).min(side - 1);
        let rows = texel_of(z - radius, half_z, d).max(0)..=texel_of(z + radius, half_z, d).min(side - 1);
        let mut touched = 0;
        for r in rows {
            for c in columns.clone() {
                let cx = (c as f32 + 0.5) * texel_x - half_x;
                let cz = (r as f32 + 0.5) * texel_z - half_z;
                if (cx - x) * (cx - x) + (cz - z) * (cz - z) > radius * radius {
                    continue;
                }
                touched += 1;
                let index = (r * side + c) as usize;
                for class in &mut self.desc.classes {
                    let density = &mut class.texels[index][0];
                    *density = (unit(*density) * factor * 255.0 + 0.5) as u8;
                }
            }
        }
        touched
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 16 × 16 one-meter texels centered on `origin`: full-density grass on +X of the center, half
    /// density in the row nearest −Z there, bare ground on −X.
    fn desc(origin: [f32; 2], ground: impl Fn(usize) -> f32) -> GrassCoverDesc {
        let texels = (0..256)
            .map(|i| match (i / 16, i % 16) {
                (_, 0..8) => [0, 128],
                (0, _) => [128, 128],
                _ => [255, 128],
            })
            .collect();
        GrassCoverDesc {
            side: 16,
            origin,
            extent: [16.0, 16.0],
            ground: (0..256).map(|i| ground(i % 16)).collect(),
            classes: vec![GrassCoverClass {
                name: "tall".into(),
                blade_height: [1.0, 2.0],
                texels,
            }],
        }
    }

    fn map() -> GrassCoverMap {
        GrassCoverMap::new(desc([0.0, 0.0], |_| 0.0)).expect("map")
    }

    #[test]
    fn a_point_reads_its_texel() {
        let map = map();
        let bare = map.at(-3.0, 2.0).expect("on the map");
        assert_eq!((bare.density, bare.height, bare.class), (0.0, 0.0, None));
        let full = map.at(3.0, 2.0).expect("on the map");
        assert_eq!((full.density, full.class), (1.0, Some(0)));
        assert!((full.height - 1.5).abs() < 0.01, "{full:?}");
        assert_eq!(map.at(3.0, -7.5).expect("on the map").density, 128.0 / 255.0);
        for (x, z) in [(8.0, 0.0), (0.0, -8.1), (f32::NAN, 0.0), (f32::INFINITY, 0.0)] {
            assert_eq!(map.at(x, z), None, "{x} {z}");
        }
    }

    #[test]
    fn the_densest_class_wins_and_a_tie_goes_to_the_first() {
        let mut desc = desc([0.0, 0.0], |_| 0.0);
        let mut second = desc.classes[0].clone();
        second.name = "reeds".into();
        second.texels.fill([200, 128]);
        desc.classes.push(second);
        let mut map = GrassCoverMap::new(desc).expect("map");
        assert_eq!(map.at(3.0, 2.0).and_then(|s| s.class), Some(0));
        assert_eq!(map.at(-3.0, 2.0).and_then(|s| s.class), Some(1));
        assert_eq!(map.class_name(1), Some("reeds"));
        assert!(map.scale_density(3.0, 2.0, 2.0, 0.0) > 0);
        assert_eq!(map.at(3.0, 2.0).and_then(|s| s.class), None);
        map.desc.classes[0].texels.fill([200, 128]);
        assert_eq!(map.at(-3.0, 2.0).and_then(|s| s.class), Some(0), "a tie");
    }

    #[test]
    fn grass_between_measures_meters_of_grass_below_the_blade_tips() {
        let map = map();
        let line = |y: f32| map.grass_between(Vec3::new(-6.0, y, 2.0), Vec3::new(6.0, y, 2.0), 100.0);
        assert!((line(0.5) - 6.0).abs() < 0.01, "{}", line(0.5));
        let half_way = line(1.5);
        assert!(
            (2.9..3.2).contains(&half_way),
            "half the blades reach 1.5 m: {half_way}"
        );
        assert_eq!(line(2.1), 0.0);
        // It stops at `enough`, and a line over bare ground meets none.
        let (from, to) = (Vec3::new(-6.0, 0.5, 2.0), Vec3::new(6.0, 0.5, 2.0));
        assert_eq!(map.grass_between(from, to, 2.0), 2.0);
        assert_eq!(map.grass_between(from, Vec3::new(-1.0, 0.5, 2.0), 100.0), 0.0);
        assert_eq!(map.grass_between(from, from, 100.0), 0.0);
        assert_eq!(map.grass_between(Vec3::NAN, to, 100.0), 0.0);
        assert_eq!(map.grass_between(from, Vec3::INFINITY, 100.0), 0.0);
        assert_eq!(map.grass_between(from, to, 0.0), 0.0);
    }

    /// Height is measured from the ground under the line, so a line over a valley floor clears the
    /// grass that grows down there.
    #[test]
    fn grass_height_is_measured_from_the_ground_below_the_line() {
        let (from, to) = (Vec3::new(1.0, 0.5, 2.0), Vec3::new(7.0, 0.5, 2.0));
        assert!(map().grass_between(from, to, 100.0) > 5.9);
        let valley = GrassCoverMap::new(desc([0.0, 0.0], |_| -5.0)).expect("map");
        assert_eq!(valley.grass_between(from, to, 100.0), 0.0);
        // A slope of 1 m per texel along X: the ground at x is x + 7.5 texels up from the first.
        let slope = GrassCoverMap::new(desc([0.0, 0.0], |c| c as f32)).expect("map");
        let above = |x: f32| x + 7.5 + 0.5;
        let along = slope.grass_between(
            Vec3::new(1.0, above(1.0), 2.0),
            Vec3::new(7.0, above(7.0), 2.0),
            100.0,
        );
        let length = Vec3::new(6.0, 6.0, 0.0).length();
        assert!((along - length).abs() < 0.01, "{along} of {length}");
    }

    #[test]
    fn a_moved_map_gives_the_same_answers_in_its_own_frame() {
        let (here, there) = (
            map(),
            GrassCoverMap::new(desc([1024.0, -512.0], |_| 0.0)).expect("map"),
        );
        let offset = Vec3::new(1024.0, 0.0, -512.0);
        assert_eq!(there.at(1027.0, -510.0), here.at(3.0, 2.0));
        let (from, to) = (Vec3::new(-6.0, 0.5, 2.0), Vec3::new(6.0, 1.25, 2.0));
        assert_eq!(
            there.grass_between(from + offset, to + offset, 100.0),
            here.grass_between(from, to, 100.0)
        );
    }

    #[test]
    fn density_edits_change_only_the_disc() {
        let mut map = map();
        assert_eq!(map.scale_density(4.0, 4.0, 1.0, 0.5), 4);
        assert_eq!(map.at(4.5, 4.5).expect("on the map").density, 128.0 / 255.0);
        assert_eq!(map.at(6.5, 4.5).expect("on the map").density, 1.0);
        let before = map.clone();
        for (x, z, radius, factor) in [
            (f32::NAN, 4.0, 1.0, 0.0),
            (4.0, 4.0, -1.0, 0.0),
            (4.0, 4.0, 1.0, f32::NAN),
            (400.0, 4.0, 1.0, 0.0),
        ] {
            assert_eq!(map.scale_density(x, z, radius, factor), 0);
        }
        assert_eq!(map, before);
    }

    /// The bits of the queries over a rough map, folded into one number: a change of the
    /// arithmetic, or a platform that rounds differently, changes it.
    #[test]
    fn query_bits_are_pinned() {
        let mut desc = desc([3.25, -1.75], |c| (c * c) as f32 * 0.013);
        for (i, texel) in desc.classes[0].texels.iter_mut().enumerate() {
            *texel = [(i * 37 % 256) as u8, (64 + i * 11 % 128) as u8];
        }
        let map = GrassCoverMap::new(desc).expect("map");
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let mut fold = |bits: u32| hash = (hash ^ u64::from(bits)).wrapping_mul(0x0000_0100_0000_01b3);
        for i in 0..64u8 {
            let t = f32::from(i) * 0.21;
            let sample = map.at(t - 4.0, 5.0 - t).expect("on the map");
            fold(sample.density.to_bits());
            fold(sample.height.to_bits());
            let grass = map.grass_between(
                Vec3::new(-4.0, 1.7, t - 9.0),
                Vec3::new(t - 2.0, 0.6 + t * 0.1, 5.5),
                50.0,
            );
            fold(grass.to_bits());
        }
        assert_eq!(hash, 0x44dd_70e6_b4cb_135a, "{hash:#018x}");
    }

    #[test]
    fn a_malformed_map_is_refused() {
        type Break = fn(&mut GrassCoverDesc);
        let breaks: [(&str, Break); 9] = [
            ("side", |d| d.side = 0),
            ("side", |d| d.side = MAX_GRASS_COVER_SIDE + 1),
            ("origin", |d| d.origin[0] = f32::NAN),
            ("extent", |d| d.extent[1] = 0.0),
            ("ground heights", |d| d.ground.truncate(9)),
            ("ground height", |d| d.ground[7] = f32::INFINITY),
            ("blade height", |d| d.classes[0].blade_height = [2.0, 1.0]),
            ("texels", |d| d.classes[0].texels.truncate(9)),
            ("classes", |d| {
                let class = d.classes[0].clone();
                d.classes = vec![class; MAX_GRASS_COVER_CLASSES + 1];
            }),
        ];
        for (word, spoil) in breaks {
            let mut desc = desc([0.0, 0.0], |_| 0.0);
            spoil(&mut desc);
            let error = GrassCoverMap::new(desc).expect_err(word).to_string();
            assert!(error.contains(word), "{error}");
        }
    }
}
