// SPDX-License-Identifier: MPL-2.0
//! Cooks a scatter node's trees into [`CanopyCrowns`] (ADR-16649, spec 78 § 11.6): one simplified
//! hull per source mesh, placed by one 24-byte instance per tree.
//!
//! A hull is fitted to what a far camera sees, not to the source's triangles. The source surface is
//! sampled evenly by area through the scatter's alpha test, so a crown of leaf cards counts by its
//! leaves. The narrow lowest part of the mesh becomes a four-sided trunk and the rest a latitude and
//! longitude hull whose rings take their radii from the samples. The hull is then scaled so that its
//! mean silhouette area over horizontal view directions is the source's: a coarse hull neither thins
//! the forest nor swells it, and a porous crown keeps the light it lets through on average.
//!
//! Limits: the fit is for views near the horizon, which is where a far canopy is seen; a mesh with
//! several separate crowns becomes one hull.

use regia_core::glam::{DVec3, Vec3};
use regia_render::canopy_crowns::{
    CANOPY_CROWNS_TYPE_PATH, CanopyCrowns, CrownKind, CrownPlacement, CrownVertex,
};

use super::scatter::{ScatterCoverage, ScatterTree};
use crate::hlod_cook::MeshSoup;

/// Surface samples per source mesh.
const SAMPLES: usize = 1 << 18;
/// Cells along the longest axis of a silhouette raster.
const RASTER: usize = 96;
/// Horizontal view directions over half a turn; each is seen from both ends.
const VIEWS: usize = 6;
/// Height bins the trunk is looked for in.
const PROFILE_BINS: usize = 64;
/// A height bin narrower than this share of the widest one is trunk.
const TRUNK_WIDTH: f32 = 0.3;
/// A trunk shorter than this share of the mesh is left in the hull.
const TRUNK_MIN_HEIGHT: f32 = 0.05;
/// The lower share of the trunk that gives its width and color.
const TRUNK_BARE: f32 = 0.75;
/// How far the trunk runs up into the hull, as a share of the hull's height, so no gap opens where
/// the hull's lower pole narrows.
const TRUNK_OVERLAP: f32 = 0.25;

/// How finely a hull is cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CrownTier {
    /// Corners around the hull.
    pub sides: usize,
    /// Bands from pole to pole.
    pub stacks: usize,
}

/// The tiers a node tries, finest first.
pub(crate) const CROWN_TIERS: [CrownTier; 6] = [
    CrownTier { sides: 8, stacks: 5 },
    CrownTier { sides: 8, stacks: 4 },
    CrownTier { sides: 6, stacks: 4 },
    CrownTier { sides: 6, stacks: 3 },
    CrownTier { sides: 5, stacks: 3 },
    CrownTier { sides: 4, stacks: 3 },
];

/// One point of a surface, with its color.
type Sample = (Vec3, Vec3);

/// `SAMPLES` points spread evenly over a triangle list by area: equal steps along the running area
/// pick the triangle, the R2 sequence the point in it. `keep` drops a point by its texture
/// coordinate. Empty for a surface with no finite area.
fn sample_surface(
    triangles: &[[Vec3; 3]],
    color: &dyn Fn(usize, [f32; 3]) -> Vec3,
    keep: &dyn Fn(usize, [f32; 3]) -> bool,
) -> Vec<Sample> {
    let area = |t: &[Vec3; 3]| {
        let a = f64::from((t[1] - t[0]).cross(t[2] - t[0]).length()) * 0.5;
        if a.is_finite() { a } else { 0.0 }
    };
    let total: f64 = triangles.iter().map(area).sum();
    if !(total > 0.0 && total.is_finite()) {
        return Vec::new();
    }
    let step = total / SAMPLES as f64;
    let mut out = Vec::with_capacity(SAMPLES);
    let (mut passed, mut next) = (0.0f64, 0usize);
    for (index, triangle) in triangles.iter().enumerate() {
        passed += area(triangle);
        while next < SAMPLES && (next as f64 + 0.5) * step < passed {
            let n = next as f64;
            next += 1;
            let (mut u, mut v) = (
                (n * 0.754_877_666_246_692_8).fract() as f32,
                (n * 0.569_840_290_998_053_3).fract() as f32,
            );
            if u + v > 1.0 {
                (u, v) = (1.0 - u, 1.0 - v);
            }
            let weights = [1.0 - u - v, u, v];
            if keep(index, weights) {
                let point = triangle[0] * weights[0] + triangle[1] * weights[1] + triangle[2] * weights[2];
                out.push((point, color(index, weights)));
            }
        }
    }
    out
}

/// What a far camera sees of a point set, over [`VIEWS`] horizontal directions and both ends of each.
#[derive(Clone, Copy, Debug, Default)]
struct Silhouette {
    /// Mean covered area, square meters.
    area: f32,
    /// Mean color of the nearest points.
    color: Vec3,
}

/// The angle of step `k` of `n` around a full turn, as (cosine, sine).
fn turn(k: usize, n: usize) -> (f32, f32) {
    let (sin, cos) = (std::f64::consts::TAU * k as f64 / n as f64).sin_cos();
    (cos as f32, sin as f32)
}

/// Splats `samples` into a raster of `cell` meters per direction. The same cell size must be used for
/// two silhouettes that are compared: each covered area is high by about half a cell of outline.
fn silhouette(samples: &[Sample], cell: f32) -> Silhouette {
    let (mut lo, mut hi) = (Vec3::INFINITY, Vec3::NEG_INFINITY);
    for (p, _) in samples {
        lo = lo.min(*p);
        hi = hi.max(*p);
    }
    if samples.is_empty() || cell.is_nan() || cell <= 0.0 {
        return Silhouette::default();
    }
    let center = (lo + hi) * 0.5;
    let reach = samples
        .iter()
        .map(|(p, _)| (p.x - center.x).hypot(p.z - center.z))
        .fold(0.0f32, f32::max);
    let width = (2.0 * reach / cell).ceil() as usize + 1;
    let height = ((hi.y - lo.y) / cell).ceil() as usize + 1;
    let (mut covered, mut color, mut seen) = (0usize, DVec3::ZERO, 0usize);
    for view in 0..VIEWS {
        let (cos, sin) = turn(view, 2 * VIEWS);
        // The nearest point from either end of the direction.
        let mut near: Vec<[(f32, u32); 2]> = vec![[(f32::INFINITY, u32::MAX); 2]; width * height];
        for (index, (p, _)) in samples.iter().enumerate() {
            let (x, z) = (p.x - center.x, p.z - center.z);
            let across = ((x * cos + z * sin + reach) / cell) as usize;
            let up = ((p.y - lo.y) / cell) as usize;
            let depth = z * cos - x * sin;
            let slot = &mut near[up.min(height - 1) * width + across.min(width - 1)];
            for (end, d) in [depth, -depth].into_iter().enumerate() {
                if d < slot[end].0 {
                    slot[end] = (d, index as u32);
                }
            }
        }
        for slot in near.iter().filter(|s| s[0].1 != u32::MAX) {
            covered += 1;
            for (_, index) in slot {
                color += samples[*index as usize].1.as_dvec3();
                seen += 1;
            }
        }
    }
    Silhouette {
        area: covered as f32 * cell * cell / VIEWS as f32,
        color: (color / seen.max(1) as f64).as_vec3(),
    }
}

/// A source mesh measured for its hulls: the crown's points, its silhouette, and the trunk.
pub(crate) struct CrownSource {
    crown: Vec<Sample>,
    seen: Silhouette,
    cell: f32,
    trunk: Option<Trunk>,
}

/// A straight four-sided trunk.
#[derive(Clone, Copy, Debug)]
struct Trunk {
    bottom: Vec3,
    top: Vec3,
    /// Center to corner, meters.
    radius: f32,
    color: Vec3,
}

impl CrownSource {
    /// Measures `mesh`, through the scatter's alpha test when it has one. `None` for a mesh with no
    /// surface left.
    pub(crate) fn measure(mesh: &MeshSoup, coverage: Option<&ScatterCoverage>) -> Option<Self> {
        let _span = tracing::info_span!("canopy_crown_measure", triangles = mesh.indices.len() / 3).entered();
        let corners: Vec<[u32; 3]> = mesh
            .indices
            .as_chunks::<3>()
            .0
            .iter()
            .filter(|t| t.iter().all(|i| (*i as usize) < mesh.positions.len()))
            .copied()
            .collect();
        let triangles: Vec<[Vec3; 3]> = corners
            .iter()
            .map(|t| t.map(|i| Vec3::from_array(mesh.positions[i as usize])))
            .collect();
        let color = |triangle: usize, weights: [f32; 3]| {
            corners[triangle]
                .iter()
                .zip(weights)
                .map(|(i, w)| {
                    let c = mesh.colors.get(*i as usize).copied().unwrap_or([1.0; 4]);
                    Vec3::new(c[0], c[1], c[2]) * w
                })
                .sum()
        };
        let mask = coverage.map(ScatterCoverage::view);
        let keep = |triangle: usize, weights: [f32; 3]| {
            let Some(mask) = &mask else { return true };
            let mut uv = [0.0f32; 2];
            for (i, w) in corners[triangle].iter().zip(weights) {
                let at = mesh.uvs.get(*i as usize).copied().unwrap_or([0.0; 2]);
                uv = [uv[0] + at[0] * w, uv[1] + at[1] * w];
            }
            mask.passes(uv, 1.0)
        };
        let samples = sample_surface(&triangles, &color, &keep);
        let (mut lo, mut hi) = (Vec3::INFINITY, Vec3::NEG_INFINITY);
        for (p, _) in &samples {
            lo = lo.min(*p);
            hi = hi.max(*p);
        }
        let size = (hi - lo).max_element();
        if samples.is_empty() || !(size > 0.0 && size.is_finite()) {
            return None;
        }
        let cell = size / RASTER as f32;
        let split = trunk_height(&samples, lo, hi);
        let (below, crown): (Vec<Sample>, Vec<Sample>) = samples.into_iter().partition(|(p, _)| p.y < split);
        if crown.is_empty() {
            return None;
        }
        let trunk = trunk_of(&below, split - lo.y, hi.y - split, cell);
        Some(Self {
            seen: silhouette(&crown, cell),
            crown,
            cell,
            trunk,
        })
    }

    /// The hull and trunk of this source at `tier`.
    pub(crate) fn kind(&self, tier: CrownTier) -> CrownKind {
        let mut hull = self.hull(tier);
        let area = silhouette(&sample_hull(&hull), self.cell).area;
        if area > 0.0 {
            let center = hull.center;
            let scale = (self.seen.area / area).sqrt();
            for p in &mut hull.points {
                *p = center + (*p - center) * scale;
            }
        }
        let mut kind = CrownKind::default();
        push_smooth(&mut kind, &hull.points, &hull.triangles, self.seen.color);
        if let Some(trunk) = &self.trunk {
            let (points, triangles) = trunk.prism();
            push_smooth(&mut kind, &points, &triangles, trunk.color);
        }
        kind
    }

    /// Rings at even latitudes between the crown's lowest and highest point. A ring corner stands as
    /// far out as the crown reaches near its height, within its share of the turn.
    fn hull(&self, tier: CrownTier) -> Hull {
        let CrownTier { sides, stacks } = tier;
        let (mut lo, mut hi) = (Vec3::INFINITY, Vec3::NEG_INFINITY);
        for (p, _) in &self.crown {
            lo = lo.min(*p);
            hi = hi.max(*p);
        }
        let center = (lo + hi) * 0.5;
        let half = ((hi.y - lo.y) * 0.5).max(self.cell * 0.5);
        let mut points = Vec::with_capacity((stacks - 1) * sides + 2);
        points.push(center - Vec3::Y * half);
        for ring in 1..stacks {
            let y = center.y - half * turn(ring, 2 * stacks).0;
            let radii = self.ring_radii(center, y, half, sides);
            points.extend((0..sides).map(|side| {
                let (cos, sin) = turn(side, sides);
                Vec3::new(center.x + radii[side] * cos, y, center.z + radii[side] * sin)
            }));
        }
        points.push(center + Vec3::Y * half);
        let at = |ring: usize, side: usize| (1 + (ring - 1) * sides + side % sides) as u16;
        let top = (points.len() - 1) as u16;
        let mut triangles = Vec::with_capacity(2 * sides * (stacks - 1));
        for side in 0..sides {
            triangles.push([0, at(1, side), at(1, side + 1)]);
            for ring in 1..stacks - 1 {
                let (a, b) = (at(ring, side), at(ring, side + 1));
                let (c, d) = (at(ring + 1, side), at(ring + 1, side + 1));
                triangles.push([a, c, b]);
                triangles.push([b, c, d]);
            }
            triangles.push([top, at(stacks - 1, side + 1), at(stacks - 1, side)]);
        }
        Hull {
            center,
            points,
            triangles,
        }
    }

    /// The crown's reach from `center`'s axis per side at height `y`: the ninth decile of the points
    /// in a thin band there, or the ring's own mean where a side has none.
    fn ring_radii(&self, center: Vec3, y: f32, half: f32, sides: usize) -> Vec<f32> {
        let axes: Vec<(f32, f32)> = (0..sides).map(|side| turn(side, sides)).collect();
        // A sparse crown can miss a thin band: widen it until some side is hit.
        for band in [0.04f32, 0.1, 0.25, 1.0, 2.0] {
            let mut found: Vec<Vec<f32>> = vec![Vec::new(); sides];
            for (p, _) in &self.crown {
                if (p.y - y).abs() > band * half {
                    continue;
                }
                let (x, z) = (p.x - center.x, p.z - center.z);
                let side = (0..sides)
                    .max_by(|a, b| {
                        let along = |s: &usize| x * axes[*s].0 + z * axes[*s].1;
                        along(a).total_cmp(&along(b))
                    })
                    .unwrap_or(0);
                found[side].push(x.hypot(z));
            }
            let reach: Vec<Option<f32>> = found
                .iter_mut()
                .map(|radii| {
                    let last = radii.len().checked_sub(1)?;
                    let (_, at, _) = radii.select_nth_unstable_by(last * 9 / 10, f32::total_cmp);
                    Some(*at)
                })
                .collect();
            let hit: Vec<f32> = reach.iter().flatten().copied().collect();
            if !hit.is_empty() {
                let mean = hit.iter().sum::<f32>() / hit.len() as f32;
                return reach.into_iter().map(|r| r.unwrap_or(mean).max(1e-3)).collect();
            }
        }
        vec![1e-3; sides]
    }
}

/// Where the crown starts: the top of the lowest run of height bins narrower than [`TRUNK_WIDTH`] of
/// the widest, or the mesh's own bottom when that run is too short to be a trunk, or is all of it.
fn trunk_height(samples: &[Sample], lo: Vec3, hi: Vec3) -> f32 {
    let height = hi.y - lo.y;
    if height <= 0.0 {
        return lo.y;
    }
    // Width about each bin's own middle, so a leaning trunk still reads as narrow.
    let mut bins = vec![(Vec3::INFINITY, Vec3::NEG_INFINITY); PROFILE_BINS];
    for (p, _) in samples {
        let bin = ((p.y - lo.y) / height * PROFILE_BINS as f32) as usize;
        let slot = &mut bins[bin.min(PROFILE_BINS - 1)];
        *slot = (slot.0.min(*p), slot.1.max(*p));
    }
    let width = |(lo, hi): &(Vec3, Vec3)| {
        if lo.x <= hi.x {
            (hi.x - lo.x).max(hi.z - lo.z)
        } else {
            0.0
        }
    };
    let widest = bins.iter().map(width).fold(0.0f32, f32::max);
    let run = bins
        .iter()
        .take_while(|bin| width(bin) < TRUNK_WIDTH * widest)
        .count();
    if run == PROFILE_BINS || (run as f32) < TRUNK_MIN_HEIGHT * PROFILE_BINS as f32 {
        lo.y
    } else {
        lo.y + height * run as f32 / PROFILE_BINS as f32
    }
}

/// The trunk through `samples`, `height` meters tall under a crown of `crown` meters.
fn trunk_of(samples: &[Sample], height: f32, crown: f32, cell: f32) -> Option<Trunk> {
    let low = samples.iter().map(|(p, _)| p.y).fold(f32::INFINITY, f32::min);
    // Width and color come from below the crown's underside, which reaches into the top of the run.
    let bare_height = TRUNK_BARE * height;
    let bare: Vec<Sample> = samples
        .iter()
        .filter(|(p, _)| p.y - low < bare_height)
        .copied()
        .collect();
    let seen = silhouette(&bare, cell.min(height * 0.125));
    if !(height > 0.0 && seen.area > 0.0) {
        return None;
    }
    let middle = |from: f32, to: f32| {
        let (mut sum, mut count) = (Vec3::ZERO, 0.0f32);
        for (p, _) in samples {
            if (from..=to).contains(&((p.y - low) / height)) {
                sum += *p;
                count += 1.0;
            }
        }
        (count > 0.0).then(|| sum / count)
    };
    let (foot, head) = (middle(0.0, 0.25)?, middle(0.75, 1.0)?);
    let lean = (head - foot) / (head.y - foot.y).max(1e-3);
    let at = |y: f32| foot + lean * (y - foot.y);
    Some(Trunk {
        bottom: at(low),
        top: at(low + height + TRUNK_OVERLAP * crown),
        // The mean width of a square prism over every direction is 4·√2/π times its radius.
        radius: seen.area / bare_height * std::f32::consts::PI / (4.0 * std::f32::consts::SQRT_2),
        color: seen.color,
    })
}

impl Trunk {
    /// Four sides, no caps: the foot is in the ground and the head in the crown.
    fn prism(&self) -> (Vec<Vec3>, Vec<[u16; 3]>) {
        let ring = |center: Vec3| {
            [(1.0, 0.0), (0.0, 1.0), (-1.0, 0.0), (0.0, -1.0)]
                .map(|(x, z)| center + Vec3::new(x, 0.0, z) * self.radius)
        };
        let points = [ring(self.bottom), ring(self.top)].concat();
        let triangles = (0..4u16)
            .flat_map(|side| {
                let next = (side + 1) % 4;
                [[side, side + 4, next], [next, side + 4, next + 4]]
            })
            .collect();
        (points, triangles)
    }
}

/// A closed hull before it is given normals.
struct Hull {
    center: Vec3,
    points: Vec<Vec3>,
    triangles: Vec<[u16; 3]>,
}

fn sample_hull(hull: &Hull) -> Vec<Sample> {
    let triangles: Vec<[Vec3; 3]> = hull
        .triangles
        .iter()
        .map(|t| t.map(|i| hull.points[usize::from(i)]))
        .collect();
    sample_surface(&triangles, &|_, _| Vec3::ZERO, &|_, _| true)
}

/// Appends one part to `kind` with area-weighted smooth normals.
fn push_smooth(kind: &mut CrownKind, points: &[Vec3], triangles: &[[u16; 3]], color: Vec3) {
    let mut normals = vec![Vec3::ZERO; points.len()];
    for t in triangles {
        let [a, b, c] = t.map(|i| points[usize::from(i)]);
        for i in t {
            normals[usize::from(*i)] += (b - a).cross(c - a);
        }
    }
    let base = kind.vertices.len() as u16;
    kind.vertices.extend(
        points
            .iter()
            .zip(normals)
            .map(|(p, n)| CrownVertex::new(p.to_array(), n.to_array(), color.to_array())),
    );
    kind.indices
        .extend(triangles.iter().flatten().map(|index| base + index));
}

/// What a node's crowns must stay within: what its boxes draw and weigh.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CrownBudget {
    /// Most triangles.
    pub triangles: u64,
    /// Most bytes of the cooked file.
    pub bytes: usize,
}

/// Every source mesh of a level's scatter with its measurements and hulls, each made on first use.
pub(crate) struct CrownKinds<'a> {
    meshes: &'a [std::sync::Arc<MeshSoup>],
    coverage: Option<&'a ScatterCoverage>,
    sources: Vec<Option<Option<CrownSource>>>,
    kinds: std::collections::BTreeMap<(usize, usize), CrownKind>,
}

impl<'a> CrownKinds<'a> {
    pub(crate) fn new(meshes: &'a [std::sync::Arc<MeshSoup>], coverage: Option<&'a ScatterCoverage>) -> Self {
        Self {
            meshes,
            coverage,
            sources: meshes.iter().map(|_| None).collect(),
            kinds: std::collections::BTreeMap::new(),
        }
    }

    /// The hull of mesh `mesh` at `CROWN_TIERS[tier]`; empty for a mesh with no surface.
    fn kind(&mut self, mesh: usize, tier: usize) -> CrownKind {
        if let Some(kind) = self.kinds.get(&(mesh, tier)) {
            return kind.clone();
        }
        let source =
            self.sources[mesh].get_or_insert_with(|| CrownSource::measure(&self.meshes[mesh], self.coverage));
        let kind = source
            .as_ref()
            .map(|s| s.kind(CROWN_TIERS[tier]))
            .unwrap_or_default();
        self.kinds.insert((mesh, tier), kind.clone());
        kind
    }

    /// `trees` moved by `-offset`, at the finest tier within `budget`.
    ///
    /// # Errors
    ///
    /// A sentence saying why the node has no crowns: no tier fits, nothing is drawn, or a value the
    /// file cannot hold.
    pub(crate) fn cook(
        &mut self,
        trees: &[ScatterTree],
        offset: [f64; 3],
        budget: CrownBudget,
    ) -> Result<CanopyCrowns, String> {
        let _span = tracing::info_span!("canopy_crowns_cook", trees = trees.len()).entered();
        // The node's own kinds, numbered by first use.
        let mut used: Vec<usize> = Vec::new();
        let mut placements = Vec::with_capacity(trees.len());
        for tree in trees {
            let kind = used.iter().position(|m| *m == tree.mesh).unwrap_or_else(|| {
                used.push(tree.mesh);
                used.len() - 1
            });
            placements.push(CrownPlacement {
                kind: u16::try_from(kind).map_err(|_| "more source meshes than a file holds".to_owned())?,
                position: std::array::from_fn(|a| (tree.position[a] - offset[a]) as f32),
                rotation: tree.rotation.to_array(),
                scale: tree.scale,
                tint: tree.tint,
            });
        }
        let mut least = None;
        for tier in 0..CROWN_TIERS.len() {
            let kinds: Vec<CrownKind> = used.iter().map(|mesh| self.kind(*mesh, tier)).collect();
            let crowns = CanopyCrowns::quantize(kinds, &placements).map_err(|e| e.to_string())?;
            let (_, triangles) = crowns.expanded();
            if triangles == 0 {
                return Err("no tree has a surface".to_owned());
            }
            if triangles <= budget.triangles && crowns.byte_size() + HEADER_ROOM <= budget.bytes {
                return Ok(crowns);
            }
            least = Some((triangles, crowns.byte_size() + HEADER_ROOM));
        }
        let (triangles, bytes) = least.unwrap_or_default();
        Err(format!(
            "{triangles} triangles in {bytes} bytes at the coarsest, over the boxes' {} in {}",
            budget.triangles, budget.bytes
        ))
    }
}

/// Room left for the cooked file's own header when a payload is held to a file size.
const HEADER_ROOM: usize = 256;

/// The cooked file of a node's crowns.
pub(crate) fn cooked_crowns_file(id: regia_asset::AssetId, crowns: &CanopyCrowns) -> Result<Vec<u8>, String> {
    super::scatter::cooked_proxy_file(id, CANOPY_CROWNS_TYPE_PATH, &crowns.to_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::glam::Quat;

    /// Vertices, indices, how far up the part stands, and its color.
    type Part = (Vec<regia_render::LabVertex>, Vec<u32>, f32, [f32; 3]);

    fn soup(parts: &[Part]) -> MeshSoup {
        let mut out = MeshSoup::default();
        for (vertices, indices, lift, color) in parts {
            let base = out.positions.len() as u32;
            for v in vertices {
                out.positions
                    .push([v.position[0], v.position[1] + lift, v.position[2]]);
                out.normals.push(v.normal);
                out.uvs.push(v.uv);
                out.colors.push([color[0], color[1], color[2], 1.0]);
            }
            out.indices.extend(indices.iter().map(|i| i + base));
        }
        out
    }

    const BARK: [f32; 3] = [0.25, 0.16, 0.08];
    const LEAF: [f32; 3] = [0.12, 0.3, 0.08];

    /// A 2.5 m ball crown centered 5.5 m up on a 0.6 m square trunk.
    fn tree() -> MeshSoup {
        let (trunk, trunk_indices) = regia_render::primitives::box_mesh([0.3, 2.0, 0.3]);
        let (crown, crown_indices) = regia_render::primitives::uv_sphere(2.5, 24, 16);
        soup(&[
            (trunk, trunk_indices, 2.0, BARK),
            (crown, crown_indices, 5.5, LEAF),
        ])
    }

    fn points(kind: &CrownKind) -> Vec<Vec3> {
        kind.vertices
            .iter()
            .map(|v| Vec3::from_array(v.position))
            .collect()
    }

    fn seen_area(kind: &CrownKind) -> f32 {
        let points = points(kind);
        let triangles: Vec<[Vec3; 3]> = kind
            .indices
            .as_chunks::<3>()
            .0
            .iter()
            .map(|t| t.map(|i| points[usize::from(i)]))
            .collect();
        silhouette(
            &sample_surface(&triangles, &|_, _| Vec3::ZERO, &|_, _| true),
            0.05,
        )
        .area
    }

    /// Every tier keeps the source's mean silhouette, so a coarser one is a rougher tree, not a
    /// thinner one. The ball alone shows a disk of 19.6 m², and the trunk's 3.1 m of 0.76 m mean width
    /// adds 2.4.
    #[test]
    fn every_tier_shows_the_silhouette_area_of_its_source() {
        let source = CrownSource::measure(&tree(), None).expect("a surface");
        for tier in CROWN_TIERS {
            let kind = source.kind(tier);
            let area = seen_area(&kind);
            assert!((21.0..23.2).contains(&area), "{tier:?} shows {area} m²");
            assert_eq!(
                kind.indices.len() / 3,
                2 * tier.sides * (tier.stacks - 1) + 8,
                "{tier:?}"
            );
        }
    }

    #[test]
    fn a_hull_faces_outward_and_stands_where_its_source_does() {
        let kind = CrownSource::measure(&tree(), None)
            .expect("a surface")
            .kind(CROWN_TIERS[0]);
        let points = points(&kind);
        let hull = 2 * 8 * 4;
        for (index, t) in kind.indices.as_chunks::<3>().0.iter().enumerate() {
            let [a, b, c] = t.map(|i| points[usize::from(i)]);
            let axis = if index < hull {
                Vec3::Y * 5.5
            } else {
                Vec3::Y * (a.y + b.y + c.y) / 3.0
            };
            let out = (a + b + c) / 3.0 - axis;
            assert!(
                (b - a).cross(c - a).dot(out) > 0.0,
                "triangle {index} faces inward"
            );
        }
        let low = points.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
        let high = points.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max);
        assert!(low.abs() < 0.1 && (high - 8.0).abs() < 0.4, "{low} to {high}");
        let near = |got: [f32; 3], want: [f32; 3]| got.iter().zip(want).all(|(g, w)| (g - w).abs() < 0.01);
        assert!(near(kind.vertices[0].color, LEAF), "{:?}", kind.vertices[0].color);
        let last = kind.vertices.last().expect("a trunk").color;
        assert!(near(last, BARK), "{last:?}");
    }

    /// A mesh with no narrow foot is all hull, and one the alpha test empties has no kind.
    #[test]
    fn a_bush_has_no_trunk_and_a_transparent_mesh_no_hull() {
        let (ball, indices) = regia_render::primitives::uv_sphere(1.0, 24, 16);
        let bush = soup(&[(ball, indices, 1.0, LEAF)]);
        let source = CrownSource::measure(&bush, None).expect("a surface");
        assert!(source.trunk.is_none());
        let clear = ScatterCoverage {
            width: 1,
            height: 1,
            alpha: vec![0],
            factor: 1.0,
            cutoff: 0.5,
        };
        assert!(CrownSource::measure(&bush, Some(&clear)).is_none());
        assert!(CrownSource::measure(&MeshSoup::default(), None).is_none());
    }

    #[test]
    fn a_node_takes_the_finest_tier_its_budget_allows() {
        let meshes = [std::sync::Arc::new(tree())];
        let mut kinds = CrownKinds::new(&meshes, None);
        let trees: Vec<ScatterTree> = (0..10)
            .map(|i| ScatterTree {
                mesh: 0,
                position: [f64::from(i) * 7.0 + 1.0e6, 2.0, -3.0],
                rotation: Quat::from_rotation_y(i as f32),
                scale: 1.0,
                tint: [1.0; 3],
            })
            .collect();
        let offset = [1.0e6, 0.0, 0.0];
        let mut cook = |triangles, bytes| kinds.cook(&trees, offset, CrownBudget { triangles, bytes });
        let fine = cook(1000, 1 << 20).expect("fits");
        assert_eq!(fine.expanded().1, 10 * 72);
        assert_eq!(cook(500, 1 << 20).expect("fits").expanded().1, 10 * 44);
        assert!(cook(100, 1 << 20).is_err());
        assert!(cook(1000, 100).is_err());
        let mesh = fine.mesh().expect("mesh");
        let far = mesh
            .vertices
            .iter()
            .map(|v| v.position[0])
            .fold(f32::MIN, f32::max);
        assert!((far - 65.5).abs() < 0.3, "the last tree reaches {far}");
    }
}
