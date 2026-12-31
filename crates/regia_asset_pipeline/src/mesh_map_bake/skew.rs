// SPDX-License-Identifier: MIT OR Apache-2.0
//! Averaged projection rays and their skew correction.
//!
//! Rays along averaged normals leave no gap at the low mesh's hard edges, but across a flat face
//! they lean towards the corners, so high-mesh detail bakes sheared. The correction turns the ray
//! back to the low mesh's own normal. Edge protection keeps the averaged ray next to a hard edge,
//! where a straight ray would open a gap, and fades to the straight ray over a set distance. A
//! grayscale skew map scales the correction per texel.
//
// Ported from SubCraft (https://github.com/Aalzard/subcraft, commit
// 17e35fb8d1bbf043559c87b79996dbf630245a36, MIT OR Apache-2.0),
// crates/bake/src/skew.rs and `averaged_normals` in crates/bake/src/lib.rs. Changed: array
// vectors, a full sort order for the edges, a bilinear skew map.

use std::collections::HashMap;

use super::{
    BakeError, ERR_BAD_PARAMS, add, cross, dot, finite3, length, normalize, normalize_or, scale, sub,
};

/// Most texels of a skew map.
const MAX_MAP_TEXELS: u64 = 8192 * 8192;
/// Grid cells allowed before the cells grow (long edges with a small edge distance).
const MAX_CELLS: u64 = 1 << 22;
/// Normals closer than about one degree count as one smooth edge.
const SAME_NORMAL: f32 = 0.9998;

/// Direction of the auto-cage rays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RayDirection {
    /// The low mesh's shading normal. A hard edge leaves a gap between its two faces.
    #[default]
    Shading,
    /// The shading normals averaged over every face at a position. No gap at a hard edge, and
    /// detail near it leans unless [`SkewCorrection`] straightens it.
    Averaged,
}

impl RayDirection {
    /// Name used in requests and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shading => "shading",
            Self::Averaged => "averaged",
        }
    }

    /// Parse a request name.
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Shading, Self::Averaged]
            .into_iter()
            .find(|d| d.as_str() == name)
    }
}

/// Normal that a skew-corrected ray follows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SkewBase {
    /// The low mesh's interpolated shading normal.
    #[default]
    Mesh,
    /// The flat normal of the low triangle.
    Triangle,
}

impl SkewBase {
    /// Name used in requests and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mesh => "mesh",
            Self::Triangle => "triangle",
        }
    }

    /// Parse a request name.
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Mesh, Self::Triangle]
            .into_iter()
            .find(|b| b.as_str() == name)
    }
}

/// Grayscale correction strength in UV space, `0` averaged ray and `1` full correction.
#[derive(Clone, Debug, PartialEq)]
pub struct SkewMap {
    /// Width in texels.
    pub width: u32,
    /// Height in texels.
    pub height: u32,
    /// Row-major values, `y` from the top, clamped to `0..=1` when read.
    pub values: Vec<f32>,
}

impl SkewMap {
    /// Read a grayscale map from an image file. A color image uses its luma.
    pub fn read(path: &std::path::Path) -> Result<Self, BakeError> {
        let image = image::open(path)
            .map_err(|e| BakeError::new(super::ERR_IO, format!("read {}: {e}", path.display())))?
            .into_luma16();
        let (width, height) = image.dimensions();
        let values = image
            .into_raw()
            .into_iter()
            .map(|v| f32::from(v) / 65535.0)
            .collect();
        Ok(Self {
            width,
            height,
            values,
        })
    }

    /// Bilinear value at `uv`, clamped at the borders.
    pub(crate) fn sample(&self, uv: [f32; 2]) -> f32 {
        let axis = |c: f32, size: u32| {
            let last = size.saturating_sub(1) as f32;
            let p = (c * size as f32 - 0.5).clamp(0.0, last);
            let low = p.floor();
            (low as usize, (low + 1.0).min(last) as usize, p - low)
        };
        let (x0, x1, fx) = axis(uv[0], self.width);
        let (y0, y1, fy) = axis(uv[1], self.height);
        let at = |x: usize, y: usize| {
            let v = self
                .values
                .get(y * self.width as usize + x)
                .copied()
                .unwrap_or(1.0);
            v.clamp(0.0, 1.0)
        };
        let top = at(x0, y0) * (1.0 - fx) + at(x1, y0) * fx;
        let bottom = at(x0, y1) * (1.0 - fx) + at(x1, y1) * fx;
        top * (1.0 - fy) + bottom * fy
    }
}

/// Skew correction for [`RayDirection::Averaged`].
#[derive(Clone, Debug, PartialEq)]
pub struct SkewCorrection {
    /// Normal of a fully corrected ray.
    pub base: SkewBase,
    /// Keep the averaged ray next to the low mesh's hard edges.
    pub edge_protection: bool,
    /// Distance from a hard edge over which the ray turns straight, as a fraction of the low
    /// mesh's bounding-box diagonal.
    pub edge_distance: f32,
    /// `0` turns the ray over the whole distance, `1` switches at half of it.
    pub edge_contrast: f32,
    /// Correction strength per texel. `None` corrects fully.
    pub map: Option<SkewMap>,
}

impl Default for SkewCorrection {
    fn default() -> Self {
        Self {
            base: SkewBase::Mesh,
            edge_protection: true,
            edge_distance: 0.03,
            edge_contrast: 0.5,
            map: None,
        }
    }
}

impl SkewCorrection {
    /// Reject numbers and maps outside their range.
    pub(crate) fn check(&self) -> Result<(), BakeError> {
        if !(0.0..=1.0).contains(&self.edge_distance) || !(0.0..=1.0).contains(&self.edge_contrast) {
            return Err(BakeError::new(
                ERR_BAD_PARAMS,
                "skew edge_distance and edge_contrast must be in 0..=1",
            ));
        }
        if let Some(map) = &self.map {
            let texels = u64::from(map.width) * u64::from(map.height);
            if texels == 0 || texels > MAX_MAP_TEXELS || texels != map.values.len() as u64 {
                return Err(BakeError::new(
                    ERR_BAD_PARAMS,
                    format!(
                        "skew map {}x{} does not fit its {} values or the {MAX_MAP_TEXELS} texel cap",
                        map.width,
                        map.height,
                        map.values.len()
                    ),
                ));
            }
            if map.values.iter().any(|v| !v.is_finite()) {
                return Err(BakeError::new(ERR_BAD_PARAMS, "skew map value is not finite"));
            }
        }
        Ok(())
    }

    /// Correction at `distance` from the nearest hard edge, for an edge distance of `reach`.
    fn ramp(&self, distance: f32, reach: f32) -> f32 {
        if !self.edge_protection || reach <= 0.0 {
            return 1.0;
        }
        let t = (distance / reach).clamp(0.0, 1.0);
        let c = self.edge_contrast.clamp(0.0, 1.0);
        let (lo, hi) = (0.5 * c, 1.0 - 0.5 * c);
        if hi - lo < 1.0e-4 {
            return if t >= 0.5 { 1.0 } else { 0.0 };
        }
        let x = ((t - lo) / (hi - lo)).clamp(0.0, 1.0);
        x * x * (3.0 - 2.0 * x)
    }
}

/// Correction amount over the low mesh: its hard edges in a uniform grid.
pub(crate) struct SkewField {
    settings: SkewCorrection,
    reach: f32,
    cell: f32,
    origin: [f32; 3],
    segments: Vec<[[f32; 3]; 2]>,
    grid: HashMap<[i32; 3], Vec<u32>>,
}

impl SkewField {
    pub(crate) fn new(
        positions: &[[f32; 3]],
        normals: &[[f32; 3]],
        indices: &[u32],
        bounds: &super::Aabb,
        settings: &SkewCorrection,
    ) -> Self {
        let diagonal = length(sub(bounds.max, bounds.min));
        let reach = settings.edge_distance.max(0.0) * diagonal;
        let segments = if settings.edge_protection && reach > 0.0 {
            hard_edges(positions, normals, indices)
        } else {
            Vec::new()
        };
        let mut field = Self {
            settings: settings.clone(),
            reach,
            cell: reach.max(diagonal * 1.0e-4),
            origin: bounds.min,
            segments,
            grid: HashMap::new(),
        };
        if field.segments.is_empty() {
            return field;
        }
        // A segment goes into every cell its box, grown by the reach, touches. One cell lookup
        // then finds every edge within the reach of a point.
        let cells = |field: &Self| -> u64 {
            let count = |s| {
                let (lo, hi) = field.span(s);
                (0..3)
                    .map(|a| u64::from(hi[a].abs_diff(lo[a])) + 1)
                    .fold(1u64, u64::saturating_mul)
            };
            field.segments.iter().map(count).fold(0u64, u64::saturating_add)
        };
        while cells(&field) > MAX_CELLS.max(field.segments.len() as u64 * 8) {
            field.cell *= 2.0;
        }
        for i in 0..field.segments.len() {
            let (lo, hi) = field.span(&field.segments[i]);
            for x in lo[0]..=hi[0] {
                for y in lo[1]..=hi[1] {
                    for z in lo[2]..=hi[2] {
                        field.grid.entry([x, y, z]).or_default().push(i as u32);
                    }
                }
            }
        }
        field
    }

    fn cell_of(&self, p: [f32; 3]) -> [i32; 3] {
        std::array::from_fn(|a| ((p[a] - self.origin[a]) / self.cell).floor() as i32)
    }

    fn span(&self, s: &[[f32; 3]; 2]) -> ([i32; 3], [i32; 3]) {
        let lo = std::array::from_fn(|a| s[0][a].min(s[1][a]) - self.reach);
        let hi = std::array::from_fn(|a| s[0][a].max(s[1][a]) + self.reach);
        (self.cell_of(lo), self.cell_of(hi))
    }

    /// Distance from `p` to the nearest hard edge, capped at the reach.
    fn edge_distance(&self, p: [f32; 3]) -> f32 {
        let Some(list) = self.grid.get(&self.cell_of(p)) else {
            return self.reach;
        };
        list.iter()
            .map(|&i| segment_distance(p, self.segments[i as usize]))
            .fold(self.reach, f32::min)
    }

    /// Outward ray direction at `p`: the averaged normal turned towards the base normal.
    pub(crate) fn direction(
        &self,
        p: [f32; 3],
        uv: [f32; 2],
        averaged: [f32; 3],
        shading: [f32; 3],
        triangle: [f32; 3],
    ) -> [f32; 3] {
        let base = match self.settings.base {
            SkewBase::Mesh => normalize_or(shading, averaged),
            // The winding may face inwards, the averaged normal does not.
            SkewBase::Triangle if dot(triangle, averaged) < 0.0 => scale(triangle, -1.0),
            SkewBase::Triangle => triangle,
        };
        let edge = if self.segments.is_empty() {
            1.0
        } else {
            self.settings.ramp(self.edge_distance(p), self.reach)
        };
        let amount = edge * self.settings.map.as_ref().map_or(1.0, |m| m.sample(uv));
        let mixed = add(scale(averaged, 1.0 - amount), scale(base, amount));
        normalize_or(mixed, averaged)
    }
}

fn segment_distance(p: [f32; 3], [a, b]: [[f32; 3]; 2]) -> f32 {
    let ab = sub(b, a);
    let len2 = dot(ab, ab);
    let t = if len2 > 0.0 {
        (dot(sub(p, a), ab) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    length(sub(p, add(a, scale(ab, t))))
}

/// Position key that merges vertices split by UV or smoothing. `+ 0.0` folds `-0.0` into `0.0`.
fn weld_key(p: [f32; 3]) -> [u32; 3] {
    p.map(|c| (c + 0.0).to_bits())
}

/// One normal per vertex, averaged over every triangle at its position. A triangle counts by its
/// corner angle, so the result does not depend on how a face is triangulated.
pub(crate) fn averaged_normals(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    indices: &[u32],
) -> Vec<[f32; 3]> {
    let mut sums: HashMap<[u32; 3], [f32; 3]> = HashMap::new();
    let (tris, _) = indices.as_chunks::<3>();
    for tri in tris {
        let p = tri.map(|i| positions[i as usize]);
        let mut n = normalize(cross(sub(p[1], p[0]), sub(p[2], p[0])));
        if !finite3(n) || length(n) < 0.5 {
            continue;
        }
        // Follow the shading normals where the winding disagrees with them.
        let shading = tri.map(|i| normals[i as usize]);
        if dot(n, add(add(shading[0], shading[1]), shading[2])) < 0.0 {
            n = scale(n, -1.0);
        }
        for i in 0..3 {
            let a = normalize(sub(p[(i + 1) % 3], p[i]));
            let b = normalize(sub(p[(i + 2) % 3], p[i]));
            let angle = dot(a, b).clamp(-1.0, 1.0).acos();
            let sum = sums.entry(weld_key(p[i])).or_default();
            *sum = add(*sum, scale(n, angle));
        }
    }
    positions
        .iter()
        .zip(normals)
        .map(|(p, n)| normalize_or(sums.get(&weld_key(*p)).copied().unwrap_or(*n), *n))
        .collect()
}

/// Edges, welded by position, whose sides have different shading normals at either end. Open
/// boundaries do not count.
fn hard_edges(positions: &[[f32; 3]], normals: &[[f32; 3]], indices: &[u32]) -> Vec<[[f32; 3]; 2]> {
    struct Edge {
        ends: [[f32; 3]; 2],
        first: [[f32; 3]; 2],
        hard: bool,
    }
    let mut edges: HashMap<([u32; 3], [u32; 3]), Edge> = HashMap::new();
    let (tris, _) = indices.as_chunks::<3>();
    for tri in tris {
        for k in 0..3 {
            let (mut i, mut j) = (tri[k] as usize, tri[(k + 1) % 3] as usize);
            // One end order for both sides, so their normals line up.
            if weld_key(positions[j]) < weld_key(positions[i]) {
                (i, j) = (j, i);
            }
            let key = (weld_key(positions[i]), weld_key(positions[j]));
            if key.0 == key.1 {
                continue;
            }
            let side = [normalize(normals[i]), normalize(normals[j])];
            edges
                .entry(key)
                .and_modify(|e| {
                    e.hard |= (0..2).any(|end| dot(e.first[end], side[end]) < SAME_NORMAL);
                })
                .or_insert(Edge {
                    ends: [positions[i], positions[j]],
                    first: side,
                    hard: false,
                });
        }
    }
    let mut hard: Vec<_> = edges.into_iter().filter(|(_, e)| e.hard).collect();
    hard.sort_unstable_by_key(|(key, _)| *key);
    hard.into_iter().map(|(_, e)| e.ends).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_protection_ramps_from_the_edge() {
        let linear = SkewCorrection {
            edge_contrast: 0.0,
            ..Default::default()
        };
        assert_eq!(linear.ramp(0.0, 1.0), 0.0);
        assert_eq!(linear.ramp(1.0, 1.0), 1.0);
        assert!((linear.ramp(0.5, 1.0) - 0.5).abs() < 1.0e-6);
        let sharp = SkewCorrection {
            edge_contrast: 1.0,
            ..Default::default()
        };
        assert_eq!(sharp.ramp(0.49, 1.0), 0.0);
        assert_eq!(sharp.ramp(0.51, 1.0), 1.0);
        let off = SkewCorrection {
            edge_protection: false,
            ..linear
        };
        assert_eq!(off.ramp(0.0, 1.0), 1.0);
    }

    #[test]
    fn a_split_ridge_is_hard_and_a_smooth_one_is_not() {
        // Two faces of a right-angled ridge along z, each with its own vertices.
        let positions = [
            [0.0, 0.0, 0.0],
            [0.0, 0.0, 1.0],
            [1.0, 0.0, 0.0],
            [0.0, 0.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, -1.0, 0.0],
        ];
        let indices = [0, 1, 2, 3, 5, 4];
        let (up, side) = ([0.0, 1.0, 0.0], [-1.0, 0.0, 0.0]);
        let split = [up, up, up, side, side, side];
        let edges = hard_edges(&positions, &split, &indices);
        assert_eq!(edges, vec![[[0.0, 0.0, 0.0], [0.0, 0.0, 1.0]]]);
        assert!(hard_edges(&positions, &[up; 6], &indices).is_empty());
        let averaged = averaged_normals(&positions, &split, &indices);
        let half = std::f32::consts::FRAC_1_SQRT_2;
        assert!(
            length(sub(averaged[0], [-half, half, 0.0])) < 1.0e-5,
            "{:?}",
            averaged[0]
        );
        assert_eq!(averaged[0], averaged[3]);
        assert!(length(sub(averaged[2], up)) < 1.0e-5);
    }

    #[test]
    fn the_correction_is_full_away_from_the_edges() {
        let cube = super::super::feature_tests::cube(2.0);
        assert_eq!(
            hard_edges(&cube.positions, &cube.normals, &cube.indices).len(),
            12
        );
        let bounds = super::super::Aabb {
            min: [-1.0; 3],
            max: [1.0; 3],
        };
        let field = SkewField::new(
            &cube.positions,
            &cube.normals,
            &cube.indices,
            &bounds,
            &SkewCorrection::default(),
        );
        for (p, want) in [
            ([0.0, 0.0, 1.0], 1.0),
            ([0.75, 0.75, 1.0], 1.0),
            ([0.99, 0.0, 1.0], 0.0),
        ] {
            let got = field.settings.ramp(field.edge_distance(p), field.reach);
            assert!((got - want).abs() < 0.05, "{p:?}: {got}");
        }
    }

    #[test]
    fn a_skew_map_samples_between_texels_and_clamps() {
        let map = SkewMap {
            width: 2,
            height: 1,
            values: vec![0.0, 1.0],
        };
        assert_eq!(map.sample([0.0, 0.5]), 0.0);
        assert!((map.sample([0.5, 0.5]) - 0.5).abs() < 1.0e-6);
        assert_eq!(map.sample([1.0, 0.5]), 1.0);
        let short = SkewCorrection {
            map: Some(SkewMap {
                width: 2,
                height: 2,
                values: vec![0.0; 3],
            }),
            ..Default::default()
        };
        assert_eq!(short.check().err().map(|e| e.code), Some(ERR_BAD_PARAMS));
    }
}
