// SPDX-License-Identifier: MPL-2.0
//! Which paint layer a mesh draws, and its colors on that mesh's vertices.
//!
//! A layer stores one sample per painted vertex (position in the layer's bounds, normal). A mesh
//! whose samples equal the layer's in order takes the colors by index. Any other mesh is matched
//! by position: a cook reorders vertices, splits a merged part into its primitives and turns the
//! model by 180° about Y (`Forward::Convert`), and a re-exported source may do any of these or
//! add and remove vertices. Vertices without a sample at their position take an inverse-distance
//! blend of the nearest samples.

use regia_core::math::Vec3;

use super::{MeshPaint, MeshPaintPart, PaintFrame, pack_rgba8, sample_normal, unpack_rgba8};
use crate::runtime::CpuMesh;

/// Smallest share of the mesh's vertices found among the layer's samples, or of the samples found
/// among the mesh's vertices, that makes the layer this mesh's paint.
const MIN_MATCH: f32 = 0.5;
/// Points tried from each side when several layers could fit.
const PROBES: usize = 64;
/// Samples blended for a vertex that has none at its own position.
const BLEND: usize = 8;

/// The paint of one mesh part.
#[derive(Clone, Debug, PartialEq)]
pub struct AppliedLayer {
    /// Index of the layer in [`MeshPaint::parts`].
    pub layer: usize,
    /// One packed color per vertex of the part's mesh.
    pub colors: Vec<u32>,
    /// Whether the colors were matched by position: the mesh is not the one that was painted.
    pub moved: bool,
}

/// The paint of every part of one placed mesh ([`resolve_paint`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedPaint {
    /// Per mesh passed in: its layer, or `None` when it draws its own colors.
    pub parts: Vec<Option<AppliedLayer>>,
    /// Painted layers no part draws. They stay in the component and apply again when a matching
    /// mesh comes back.
    pub stale: Vec<usize>,
}

/// Three-dimensional k-d tree over a point list, stored as a permutation of its indices.
struct Tree<'a> {
    points: &'a [Vec3],
    order: Vec<u32>,
}

impl<'a> Tree<'a> {
    fn new(points: &'a [Vec3]) -> Self {
        let mut order: Vec<u32> = (0..points.len() as u32).collect();
        Self::split(points, &mut order, 0);
        Self { points, order }
    }

    fn split(points: &[Vec3], order: &mut [u32], axis: usize) {
        if order.len() < 2 {
            return;
        }
        let middle = order.len() / 2;
        order.select_nth_unstable_by(middle, |&a, &b| {
            points[a as usize][axis]
                .total_cmp(&points[b as usize][axis])
                .then(a.cmp(&b))
        });
        let (low, high) = order.split_at_mut(middle);
        Self::split(points, low, (axis + 1) % 3);
        Self::split(points, &mut high[1..], (axis + 1) % 3);
    }

    /// Calls `visit(index, squared distance)` for points around `at`. `visit` answers the squared
    /// radius still of interest, so a search can shrink as it fills up.
    fn visit(&self, at: Vec3, radius_squared: f32, visit: &mut impl FnMut(u32, f32) -> f32) {
        Self::walk(self.points, &self.order, 0, at, &mut { radius_squared }, visit);
    }

    fn walk(
        points: &[Vec3],
        order: &[u32],
        axis: usize,
        at: Vec3,
        radius_squared: &mut f32,
        visit: &mut impl FnMut(u32, f32) -> f32,
    ) {
        if order.is_empty() {
            return;
        }
        let middle = order.len() / 2;
        let index = order[middle];
        let point = points[index as usize];
        let side = at[axis] - point[axis];
        let (near, far) = if side < 0.0 {
            (&order[..middle], &order[middle + 1..])
        } else {
            (&order[middle + 1..], &order[..middle])
        };
        Self::walk(points, near, (axis + 1) % 3, at, radius_squared, visit);
        let distance = at.distance_squared(point);
        if distance <= *radius_squared {
            *radius_squared = visit(index, distance);
        }
        if side * side <= *radius_squared {
            Self::walk(points, far, (axis + 1) % 3, at, radius_squared, visit);
        }
    }

    /// Whether a point lies within `radius` of `at`.
    fn any(&self, at: Vec3, radius: f32) -> bool {
        let mut found = false;
        self.visit(at, radius * radius, &mut |_, _| {
            found = true;
            -1.0
        });
        found
    }
}

/// A half turn about Y: what `Forward::Convert` bakes into a cooked model, and its own inverse.
fn turned(v: Vec3) -> Vec3 {
    Vec3::new(-v.x, v.y, -v.z)
}

/// A mesh's vertices for matching; a non-finite position is moved to the origin.
struct Target {
    positions: Vec<Vec3>,
    normals: Vec<Vec3>,
}

impl Target {
    fn new(mesh: &CpuMesh) -> Self {
        let finite = |v: Vec3| if v.is_finite() { v } else { Vec3::ZERO };
        Self {
            positions: mesh
                .vertices
                .iter()
                .map(|v| finite(Vec3::from_array(v.position)))
                .collect(),
            normals: mesh
                .vertices
                .iter()
                .map(|v| finite(Vec3::from_array(v.normal)))
                .collect(),
        }
    }
}

/// A keyed layer's samples, decoded.
struct Source<'a> {
    index: usize,
    layer: &'a MeshPaintPart,
    positions: Vec<Vec3>,
    /// How far a mesh vertex may lie from its own sample: the position grid's step.
    tolerance: f32,
}

impl<'a> Source<'a> {
    fn new(index: usize, layer: &'a MeshPaintPart) -> Self {
        let largest = Vec3::from_array(layer.bounds_min)
            .abs()
            .max(Vec3::from_array(layer.bounds_max).abs())
            .max_element();
        let extent = (Vec3::from_array(layer.bounds_max) - Vec3::from_array(layer.bounds_min)).max_element();
        Self {
            index,
            layer,
            positions: (0..layer.samples.len())
                .map(|sample| layer.sample_position(sample))
                .collect(),
            tolerance: extent * (1.5 / 65535.0) + largest * 4.0 * f32::EPSILON + 1e-7,
        }
    }
}

/// `count` indices spread over `0..len`.
fn spread(len: usize, count: usize) -> impl Iterator<Item = usize> {
    let count = count.min(len);
    (0..count).map(move |i| i * len / count)
}

/// Shares of probe points of each side found on the other, added up.
fn probe(source: &Source<'_>, samples: &Tree<'_>, vertices: &Tree<'_>, turn: bool) -> f32 {
    let place = |v: Vec3| if turn { turned(v) } else { v };
    let share = |from: &[Vec3], tree: &Tree<'_>| {
        let total = from.len().min(PROBES);
        if total == 0 {
            return 0.0;
        }
        let found = spread(from.len(), PROBES)
            .filter(|&i| tree.any(place(from[i]), source.tolerance))
            .count();
        found as f32 / total as f32
    };
    share(vertices.points, samples) + share(&source.positions, vertices)
}

/// The layer's colors on `target`'s vertices, or `None` when too few points coincide.
fn transfer(source: &Source<'_>, samples: &Tree<'_>, target: &Target, turn: bool) -> Option<Vec<u32>> {
    let place = |v: Vec3| if turn { turned(v) } else { v };
    let radius_squared = source.tolerance * source.tolerance;
    let mut used = vec![false; source.positions.len()];
    let mut matched = 0usize;
    let mut colors: Vec<Option<u32>> = Vec::with_capacity(target.positions.len());
    for (position, normal) in target.positions.iter().zip(&target.normals) {
        let (at, normal) = (place(*position), place(*normal));
        // Hard edges put several samples at one position: the closest normal decides, then the
        // lower index.
        let mut best: Option<(f32, u32)> = None;
        samples.visit(at, radius_squared, &mut |index, _| {
            used[index as usize] = true;
            let agreement = normal.dot(sample_normal(source.layer.samples[index as usize]));
            // Normals are stored with 8 bits per axis: closer ones than that are equal.
            let agreement = (agreement * 64.0).round();
            if best.is_none_or(|(other, at)| agreement > other || (agreement == other && index < at)) {
                best = Some((agreement, index));
            }
            radius_squared
        });
        matched += usize::from(best.is_some());
        colors.push(best.map(|(_, index)| source.layer.colors[index as usize]));
    }
    let reached = used.iter().filter(|&&used| used).count();
    let share = |found: usize, of: usize| found as f32 / of.max(1) as f32;
    if share(matched, colors.len()).max(share(reached, used.len())) < MIN_MATCH {
        return None;
    }
    Some(
        colors
            .into_iter()
            .enumerate()
            .map(|(vertex, color)| {
                color.unwrap_or_else(|| {
                    blend(
                        source.layer,
                        samples,
                        place(target.positions[vertex]),
                        place(target.normals[vertex]),
                    )
                })
            })
            .collect(),
    )
}

/// Inverse-distance blend of the nearest samples, favoring those that face the same way (so the
/// far side of a thin wall does not bleed through).
fn blend(layer: &MeshPaintPart, samples: &Tree<'_>, at: Vec3, normal: Vec3) -> u32 {
    let mut nearest: Vec<(f32, u32)> = Vec::with_capacity(BLEND + 1);
    samples.visit(at, f32::INFINITY, &mut |index, distance| {
        let place = nearest.partition_point(|&(other, at)| (other, at) < (distance, index));
        nearest.insert(place, (distance, index));
        nearest.truncate(BLEND);
        if nearest.len() < BLEND {
            f32::INFINITY
        } else {
            nearest[BLEND - 1].0
        }
    });
    let mut sum = [0.0f32; 4];
    let mut total = 0.0f32;
    for (distance, index) in nearest {
        let facing = normal.dot(sample_normal(layer.samples[index as usize])).max(0.0);
        let weight = (0.05 + facing) / (distance + 1e-9);
        total += weight;
        for (sum, channel) in sum.iter_mut().zip(unpack_rgba8(layer.colors[index as usize])) {
            *sum += channel * weight;
        }
    }
    if total > 0.0 {
        pack_rgba8(sum.map(|channel| channel / total))
    } else {
        u32::MAX
    }
}

/// Finds the layer of every part of a placed mesh. `meshes` are the parts' indices and unpainted
/// meshes, in part order; `frame` decides between the two orientations when a symmetric mesh fits both.
///
/// Part `i` takes layer `i` by index when it is the mesh that was painted. The remaining parts
/// take the layer whose samples coincide best with their vertices, when at least half of either
/// side coincides. Layers without samples (format version 0) fit by vertex count alone.
#[must_use]
pub fn resolve_paint(paint: &MeshPaint, meshes: &[(usize, &CpuMesh)], frame: PaintFrame) -> ResolvedPaint {
    let mut parts: Vec<Option<AppliedLayer>> = vec![None; meshes.len()];
    if !paint.is_supported() {
        return ResolvedPaint {
            parts,
            stale: paint.painted_layers().collect(),
        };
    }
    let mut taken = vec![false; paint.parts.len()];
    for (applied, &(part, mesh)) in parts.iter_mut().zip(meshes) {
        if let Some(layer) = paint.parts.get(part)
            && layer.fits(mesh)
        {
            taken[part] = true;
            *applied = Some(AppliedLayer {
                layer: part,
                colors: layer.colors.clone(),
                moved: false,
            });
        }
    }
    let sources: Vec<Source<'_>> = paint
        .parts
        .iter()
        .enumerate()
        .filter(|(index, layer)| !taken[*index] && layer.is_keyed() && layer.is_consistent())
        .map(|(index, layer)| Source::new(index, layer))
        .collect();
    if !sources.is_empty() && parts.iter().any(Option::is_none) {
        let _span = tracing::info_span!("transfer_mesh_paint", parts = meshes.len()).entered();
        let samples: Vec<Tree<'_>> = sources
            .iter()
            .map(|source| Tree::new(&source.positions))
            .collect();
        for (applied, &(part, mesh)) in parts.iter_mut().zip(meshes) {
            if applied.is_some() || mesh.vertices.is_empty() {
                continue;
            }
            let target = Target::new(mesh);
            let vertices = Tree::new(&target.positions);
            // The preferred orientation and the part's own index come first and win ties.
            let mut best: Option<(f32, usize, bool)> = None;
            for turn in [frame == PaintFrame::Cooked, frame != PaintFrame::Cooked] {
                for own in [true, false] {
                    for (at, source) in sources.iter().enumerate() {
                        if (source.index == part) != own {
                            continue;
                        }
                        let score = probe(source, &samples[at], &vertices, turn);
                        if score > best.map_or(0.0, |(score, ..)| score) {
                            best = Some((score, at, turn));
                        }
                    }
                }
            }
            if let Some((_, at, turn)) = best
                && let Some(colors) = transfer(&sources[at], &samples[at], &target, turn)
            {
                taken[sources[at].index] = true;
                *applied = Some(AppliedLayer {
                    layer: sources[at].index,
                    colors,
                    moved: true,
                });
            }
        }
    }
    ResolvedPaint {
        parts,
        stale: paint.painted_layers().filter(|&layer| !taken[layer]).collect(),
    }
}
