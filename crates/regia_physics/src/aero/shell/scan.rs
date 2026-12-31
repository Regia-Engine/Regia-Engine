// SPDX-License-Identifier: MPL-2.0
//! The shell scan: fixed-direction depth layers on one lattice (ADR-16960).
//!
//! A lattice of points covers the body's box. Along each of the three axes a line runs through
//! every row of points; its crossings with the surface, with the winding number between them, give
//! the solid parts and the gaps of that line. A flood through the gaps, from the outside in,
//! marks the gaps that the outside air reaches. A surface point counts when it lies between such
//! a gap and the solid. Because only the winding matters, the way a body is split into parts
//! drops out.
//!
//! The body is sampled twice. The first lattice follows the box alone, so it is the same for a
//! body, for its parts cut into pieces and for the body with sealed cavities. The faces square to
//! an axis that its samples find in outside air give the planes that the second lattice is fitted
//! to, ranked by the area found; a body without such planes keeps its first samples. Faces between
//! touching parts and around sealed cavities never move the lattice this way (ADR-17001).
//!
//! Every triangle is sampled along the axis it faces most. The samples of a flat face are scaled
//! to the face's exact area. A flat face that no lattice line hits is sampled from lines of its
//! own, and a triangle that those miss too gets one sample of its own. The thickness behind a
//! sample is measured along its normal, not along the line that found it.

use glam::DVec3;
use regia_core::math::Vec3;
use std::collections::BTreeMap;

use super::geometry::{
    Crossing, Group, Tree, Triangle, cross_triangle, dominant_axis, group_crossings, shift_from,
};
use super::sections::{self, Region, SectionSet, Sets};
use super::{AeroPatch, AeroSection, CONTACT_FRACTION, MAX_PATCHES, ShellError, SplitBox};

/// Lattice cells along the longest side of the body.
const CELLS: f64 = 48.0;
/// The most planes per axis that the lattice is fitted to.
const MAX_PLANES: usize = 24;
/// Lines per lattice cell, each way, over a flat face that no lattice line hits.
const FACE_LINES_PER_CELL: f64 = 4.0;
/// The most lines over one such face; a larger face gets wider cells.
const MAX_FACE_LINES: f64 = 4096.0;
/// Crossings closer than this fraction of the diagonal are one surface.
const SURFACE_FRACTION: f64 = 2e-5;
/// Marks a lattice point that is not in a gap.
const NO_GAP: u32 = u32::MAX;

/// A symmetric 3×3 matrix: xx, yy, zz, xy, xz, yz.
#[derive(Clone, Copy, Default)]
pub(super) struct Spread(pub [f64; 6]);

impl Spread {
    /// Adds `weight · v vᵀ`.
    pub fn add_outer(&mut self, v: DVec3, weight: f64) {
        let products = [v.x * v.x, v.y * v.y, v.z * v.z, v.x * v.y, v.x * v.z, v.y * v.z];
        for (sum, product) in self.0.iter_mut().zip(products) {
            *sum += product * weight;
        }
    }

    /// Adds `weight · other`.
    pub fn add(&mut self, other: &Self, weight: f64) {
        for (sum, value) in self.0.iter_mut().zip(other.0) {
            *sum += value * weight;
        }
    }

    /// `aᵀ M b`.
    pub fn product(&self, a: DVec3, b: DVec3) -> f64 {
        let [xx, yy, zz, xy, xz, yz] = self.0;
        (xx * a.x * b.x + yy * a.y * b.y + zz * a.z * b.z)
            + (xy * (a.x * b.y + a.y * b.x) + xz * (a.x * b.z + a.z * b.x) + yz * (a.y * b.z + a.z * b.y))
    }
}

/// A piece of exposed surface.
pub(super) struct Sample {
    pub position: DVec3,
    /// Out of the body.
    pub normal: DVec3,
    pub area: f64,
    /// Second moment of the piece about its center over its area.
    pub spread: Spread,
    triangle: u32,
    /// Thickness behind it, to keep thin and thick places in separate patches. Along the sampling
    /// line at first and, once measured, along the normal.
    depth: f64,
    /// Thickness behind it along its normal and the outward normal on the far side, once measured;
    /// none where the line through it cannot be trusted.
    pub through: Option<(f64, DVec3)>,
}

/// One axis of the lattice.
struct Axis {
    points: Vec<f64>,
    widths: Vec<f64>,
}

impl Axis {
    /// Cells between consecutive planes (sorted, the box's two sides included), none wider than
    /// `spacing`.
    fn new(planes: &[f64], spacing: f64) -> Self {
        let (mut points, mut widths) = (Vec::new(), Vec::new());
        for pair in planes.windows(2) {
            let length = pair[1] - pair[0];
            let cells = (length / spacing - 1e-6).ceil().max(1.0);
            let width = length / cells;
            for i in 0..cells as usize {
                points.push(pair[0] + (i as f64 + 0.5) * width);
                widths.push(width);
            }
        }
        Self { points, widths }
    }

    /// Index of the first point at or above `x`.
    fn lower(&self, x: f64) -> usize {
        self.points.partition_point(|&p| p < x)
    }
}

/// The crossings of all lines along one axis.
struct Layer {
    crossings: Vec<Crossing>,
    groups: Vec<Group>,
    /// Per line: its first group and its first gap. One more entry closes the list.
    lines: Vec<(u32, u32)>,
    /// Per line: whether the winding came back to zero.
    sound: Vec<bool>,
    /// Per gap: whether outside air reaches it.
    open: Vec<bool>,
    /// Per gap: line and range of lattice points along the axis.
    gaps: Vec<(u32, u32, u32)>,
    /// Per lattice point: the gap it is in, or [`NO_GAP`].
    gap_of: Vec<u32>,
}

impl Layer {
    fn groups_of(&self, line: usize) -> &[Group] {
        &self.groups[self.lines[line].0 as usize..self.lines[line + 1].0 as usize]
    }
}

/// The lattice and its three layers.
pub(super) struct Lattice {
    axes: [Axis; 3],
    /// The widest a cell may be.
    spacing: f64,
    layers: Vec<Layer>,
    /// Per lattice point: whether outside air reaches it.
    outside: Vec<bool>,
}

/// The two axes across `axis`, right-handed.
const fn across(axis: usize) -> (usize, usize) {
    ((axis + 1) % 3, (axis + 2) % 3)
}

fn unit(axis: usize) -> DVec3 {
    DVec3::AXES[axis]
}

impl Lattice {
    /// `planes` holds, per axis, the coordinates to fit the cells to, from [`fitted_planes`].
    fn new(triangles: &[Triangle], planes: &[Vec<f64>; 3], min: DVec3, max: DVec3) -> Self {
        let diagonal = (max - min).length();
        let spacing = (max - min).max_element() / CELLS;
        let axes = std::array::from_fn(|axis| Axis::new(&planes[axis], spacing));
        let mut lattice = Self {
            axes,
            spacing,
            layers: Vec::with_capacity(3),
            outside: Vec::new(),
        };
        for axis in 0..3 {
            let layer = lattice.build_layer(triangles, axis, diagonal * SURFACE_FRACTION);
            lattice.layers.push(layer);
        }
        lattice.flood();
        lattice
    }

    fn count(&self, axis: usize) -> usize {
        self.axes[axis].points.len()
    }

    /// Index of a lattice point from its three axis indices.
    fn point_index(&self, at: [usize; 3]) -> usize {
        (at[2] * self.count(1) + at[1]) * self.count(0) + at[0]
    }

    /// Axis indices of point `along` on line `line` of `axis`.
    fn on_line(&self, axis: usize, line: usize, along: usize) -> [usize; 3] {
        let (u, v) = across(axis);
        let mut at = [0; 3];
        at[axis] = along;
        at[u] = line % self.count(u);
        at[v] = line / self.count(u);
        at
    }

    fn build_layer(&self, triangles: &[Triangle], axis: usize, tolerance: f64) -> Layer {
        let (u, v) = across(axis);
        let (count_u, count_v) = (self.count(u), self.count(v));
        // The middle of the box: the first cell starts and the last one ends on its sides.
        let middle = [u, v].map(|a| {
            let (points, widths) = (&self.axes[a].points, &self.axes[a].widths);
            let last = points.len() - 1;
            (points[0] - widths[0] * 0.5 + points[last] + widths[last] * 0.5) * 0.5
        });
        let mut hits: Vec<(u32, Crossing)> = Vec::new();
        for (index, triangle) in triangles.iter().enumerate() {
            let corners = &triangle.vertices;
            let range = |a: usize| {
                let low = corners[0][a].min(corners[1][a]).min(corners[2][a]);
                let high = corners[0][a].max(corners[1][a]).max(corners[2][a]);
                let axis = &self.axes[a];
                axis.lower(low)..axis.points.partition_point(|&p| p <= high)
            };
            let flat = corners.map(|p| [p[u], p[v]]);
            let along = corners.map(|p| p[axis]);
            let columns = range(u);
            for row in range(v) {
                for column in columns.clone() {
                    let point = [self.axes[u].points[column], self.axes[v].points[row]];
                    let shift = shift_from(middle, point);
                    if let Some((t, turn)) = cross_triangle(flat, along, point, shift) {
                        let crossing = Crossing {
                            t,
                            triangle: index as u32,
                            turn,
                        };
                        hits.push(((row * count_u + column) as u32, crossing));
                    }
                }
            }
        }
        hits.sort_unstable_by_key(|(line, crossing)| (*line, crossing.triangle));
        let mut crossings: Vec<Crossing> = hits.iter().map(|(_, crossing)| *crossing).collect();
        let points = &self.axes[axis].points;
        let line_count = count_u * count_v;
        let mut layer = Layer {
            crossings: Vec::new(),
            groups: Vec::new(),
            lines: Vec::with_capacity(line_count + 1),
            sound: Vec::with_capacity(line_count),
            open: Vec::new(),
            gaps: Vec::new(),
            gap_of: vec![NO_GAP; line_count * points.len()],
        };
        let mut start = 0;
        for line in 0..line_count {
            let end = start
                + hits[start..]
                    .iter()
                    .take_while(|(l, _)| *l as usize == line)
                    .count();
            let first_group = layer.groups.len();
            layer.lines.push((first_group as u32, layer.gaps.len() as u32));
            let sound = group_crossings(&mut crossings[start..end], start, tolerance, &mut layer.groups);
            layer.sound.push(sound);
            start = end;
            if !sound {
                continue;
            }
            let groups = &layer.groups[first_group..];
            for gap in 0..=groups.len() {
                let low = gap.checked_sub(1).map(|g| &groups[g]);
                let high = groups.get(gap);
                let from = low.map_or(0, |g| points.partition_point(|&p| p <= g.last));
                let to = high.map_or(points.len(), |g| points.partition_point(|&p| p < g.first));
                let empty = low.is_none_or(|g| g.after == 0);
                let id = layer.gaps.len() as u32;
                layer.gaps.push((line as u32, from as u32, to as u32));
                layer.open.push(empty && (low.is_none() || high.is_none()));
                if empty {
                    for along in from..to {
                        layer.gap_of[self.point_index(self.on_line(axis, line, along))] = id;
                    }
                }
            }
        }
        layer
            .lines
            .push((layer.groups.len() as u32, layer.gaps.len() as u32));
        layer.crossings = crossings;
        layer
    }

    /// Opens every gap that outside air reaches: from the gaps at the ends of the lines through
    /// the lattice points they share with gaps along the other axes.
    fn flood(&mut self) {
        let mut pending: Vec<(usize, u32)> = Vec::new();
        for (axis, layer) in self.layers.iter().enumerate() {
            let open = layer.open.iter().enumerate().filter(|(_, open)| **open);
            pending.extend(open.map(|(gap, _)| (axis, gap as u32)));
        }
        self.outside = vec![false; self.count(0) * self.count(1) * self.count(2)];
        while let Some((axis, gap)) = pending.pop() {
            let (line, from, to) = self.layers[axis].gaps[gap as usize];
            for along in from..to {
                let point = self.point_index(self.on_line(axis, line as usize, along as usize));
                let gaps = [0, 1, 2].map(|a| self.layers[a].gap_of[point]);
                // The axes disagree only on rounding at a surface; such a point carries no air.
                if self.outside[point] || gaps.contains(&NO_GAP) {
                    continue;
                }
                self.outside[point] = true;
                for (other, gap) in gaps.into_iter().enumerate() {
                    let open = &mut self.layers[other].open[gap as usize];
                    if !*open {
                        *open = true;
                        pending.push((other, gap));
                    }
                }
            }
        }
    }
}

/// Coordinates the lattice is fitted to, per axis: the box's sides and the faces square to the axis
/// with the most surface that outside air reaches. Faces closer than the contact distance are one plane.
///
/// `samples` come from the lattice that is fitted to the box alone. That lattice, and with it the
/// surface each plane shows, is the same for a body, for its parts cut into pieces and for the body
/// with sealed cavities, and mirrored for the mirrored body. Nothing here follows the order of the
/// faces along the axis either, so all of these get the same planes.
fn fitted_planes(triangles: &[Triangle], samples: &[Sample], min: DVec3, max: DVec3) -> [Vec<f64>; 3] {
    /// Faces in one plane: their lowest and highest coordinate and the area that samples found.
    struct Plane {
        low: f64,
        high: f64,
        area: f64,
    }
    let diagonal = (max - min).length();
    let merge = diagonal * f64::from(CONTACT_FRACTION);
    // Coarser than the rounding of cut or mirrored corners, so that equal faces compare as equal.
    let coarse = |share: f64| (share * 1e6).round() as i64;
    std::array::from_fn(|axis| {
        let (min, max) = (min[axis], max[axis]);
        let middle = (min + max) * 0.5;
        // Per sample of a face square to the axis: where it is along the axis and its area.
        let mut faces: Vec<(f64, f64)> = samples
            .iter()
            .filter(|sample| sample.normal[axis].abs() > 0.9999)
            .map(|sample| {
                // A face exactly square to the axis gives its exact coordinate.
                let [a, b, c] = triangles[sample.triangle as usize].vertices.map(|p| p[axis]);
                let at = if a == b && b == c {
                    a
                } else {
                    sample.position[axis]
                };
                (at, sample.area)
            })
            .filter(|(at, _)| at - min > merge && max - at > merge)
            .collect();
        faces.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        // A new plane starts where two neighbors are further apart than the contact distance, which
        // reads the same from either end.
        let mut found: Vec<Plane> = Vec::new();
        for (at, area) in faces {
            match found.last_mut() {
                Some(plane) if at - plane.high <= merge => {
                    plane.high = at;
                    plane.area += area;
                }
                _ => found.push(Plane {
                    low: at,
                    high: at,
                    area,
                }),
            }
        }
        // Halfway between its outermost faces, which is exact for faces in one plane.
        let position = |plane: &Plane| (plane.low + plane.high) * 0.5;
        let size = |plane: &Plane| coarse(plane.area / (diagonal * diagonal));
        let place = |plane: &Plane| coarse((position(plane) - middle).abs() / diagonal);
        found.sort_by(|a, b| {
            size(b)
                .cmp(&size(a))
                .then(place(a).cmp(&place(b)))
                .then(position(a).total_cmp(&position(b)))
        });
        // Two planes of one size at one distance from the middle are each other's mirror image. Where
        // the limit falls between such a pair, neither stays.
        let mut kept = found.len().min(MAX_PLANES);
        if let Some(next) = found.get(kept) {
            let rank = (size(next), place(next));
            while kept > 0 && (size(&found[kept - 1]), place(&found[kept - 1])) == rank {
                kept -= 1;
            }
        }
        let mut planes: Vec<f64> = found[..kept].iter().map(position).collect();
        planes.extend([min, max]);
        planes.sort_unstable_by(f64::total_cmp);
        planes
    })
}

/// Marks which crossings of one group are the body's surface there and returns how many. `turn` is
/// the way the group turns as a whole and `inward` the direction along the line that leads into the
/// body. The surface is the crossings turning that way, less one for each crossing turning the
/// other way: such a crossing is a part ending inside the group, and it takes out the face it is
/// in contact with, which is the one facing most nearly against it (of equals, the one farthest
/// in). Without this a line that enters a part within the tolerance of its contact with the next
/// part takes the contact face for surface.
fn mark_surface(
    triangles: &[Triangle],
    crossings: &[Crossing],
    turn: i32,
    inward: f64,
    marks: &mut Vec<bool>,
) -> usize {
    marks.clear();
    marks.extend(crossings.iter().map(|c| c.turn.signum() == turn));
    for other in crossings.iter().filter(|c| c.turn.signum() == -turn) {
        let against = triangles[other.triangle as usize].normal;
        let mut best: Option<(usize, f64, f64)> = None;
        for (index, crossing) in crossings.iter().enumerate() {
            if !marks[index] {
                continue;
            }
            let facing = triangles[crossing.triangle as usize].normal.dot(against);
            let depth = crossing.t * inward;
            if best.is_none_or(|(_, f, d)| facing < f || (facing == f && depth > d)) {
                best = Some((index, facing, depth));
            }
        }
        if let Some((index, _, _)) = best {
            marks[index] = false;
        }
    }
    marks.iter().filter(|mark| **mark).count()
}

/// The triangles, the lattice and buffers for lines in any direction.
pub(super) struct Body {
    triangles: Vec<Triangle>,
    tree: Tree,
    lattice: Lattice,
    tolerance: f64,
    stack: Vec<u32>,
    crossings: Vec<Crossing>,
    groups: Vec<Group>,
    probe: Vec<Crossing>,
}

impl Body {
    /// Loads the crossings of the line through `origin` along the unit vector `direction`. False
    /// when its winding does not close.
    fn cast(&mut self, origin: DVec3, direction: DVec3) -> bool {
        self.tree
            .crossings(origin, direction, &mut self.stack, &mut self.crossings);
        self.groups.clear();
        group_crossings(&mut self.crossings, 0, self.tolerance, &mut self.groups)
    }

    /// Whether outside air reaches gap `gap` (the one before group `gap`) of the loaded line.
    fn gap_is_open(&mut self, origin: DVec3, direction: DVec3, gap: usize) -> bool {
        if gap == 0 || gap >= self.groups.len() {
            return true;
        }
        if self.groups[gap].before != 0 {
            return false;
        }
        let (from, to) = (self.groups[gap - 1].last, self.groups[gap].first);
        [0.5, 0.25, 0.75]
            .into_iter()
            .any(|part| self.is_outside(origin + direction * (from + (to - from) * part)))
    }

    /// Whether outside air reaches a point in a gap: a lattice point next to it has air and
    /// nothing lies between the two.
    ///
    /// Next to it are, per axis, the nearest lattice coordinate on either side. A point on a lattice
    /// coordinate, as every sample of a lattice line is on two axes, has that coordinate and both of
    /// its neighbors: one side alone would be the other side in the mirrored body.
    fn is_outside(&mut self, point: DVec3) -> bool {
        let near: [(usize, usize); 3] = std::array::from_fn(|axis| {
            let points = &self.lattice.axes[axis].points;
            let below = points.partition_point(|&p| p < point[axis] - self.tolerance);
            let above = points.partition_point(|&p| p <= point[axis] + self.tolerance);
            (below.saturating_sub(1), above.min(points.len() - 1))
        });
        for x in near[0].0..=near[0].1 {
            for y in near[1].0..=near[1].1 {
                for z in near[2].0..=near[2].1 {
                    let at = [x, y, z];
                    if !self.lattice.outside[self.lattice.point_index(at)] {
                        continue;
                    }
                    let target =
                        DVec3::from_array([0, 1, 2].map(|axis| self.lattice.axes[axis].points[at[axis]]));
                    let length = (target - point).length();
                    if length <= self.tolerance {
                        return true;
                    }
                    let direction = (target - point) / length;
                    self.tree
                        .crossings(point, direction, &mut self.stack, &mut self.probe);
                    if !self.probe.iter().any(|c| c.t > 0.0 && c.t < length) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Goes from surface point `position` straight into the body along `inward`, past sealed
    /// cavities, to the outer surface on the other side. Returns the distance and the outward
    /// normal there.
    fn measure_thickness(&mut self, position: DVec3, inward: DVec3) -> Option<(f64, DVec3)> {
        if !self.cast(position, inward) {
            return None;
        }
        let distance = |g: &Group| {
            if g.first > 0.0 {
                g.first
            } else {
                (-g.last).max(0.0)
            }
        };
        let start = (0..self.groups.len())
            .min_by(|&a, &b| distance(&self.groups[a]).total_cmp(&distance(&self.groups[b])))?;
        let mut end = start + 1;
        while end < self.groups.len() {
            if self.groups[end].after == 0 && self.gap_is_open(position, inward, end + 1) {
                break;
            }
            end += 1;
        }
        let (near, far) = (*self.groups.get(start)?, *self.groups.get(end)?);
        let mut normal = DVec3::ZERO;
        for crossing in &self.crossings[far.start..far.end] {
            if crossing.turn.signum() == -far.before.signum() {
                let out = self.triangles[crossing.triangle as usize].normal;
                normal += if out.dot(inward) < 0.0 { -out } else { out };
            }
        }
        let normal = normal.try_normalize()?;
        Some(((far.first - near.last).max(0.0), normal))
    }

    /// Whether the straight line between two points stays inside the body or its sealed cavities.
    pub fn is_solid_between(&mut self, from: DVec3, to: DVec3) -> bool {
        let length = (to - from).length();
        if length <= self.tolerance {
            return true;
        }
        let direction = (to - from) / length;
        if !self.cast(from, direction) {
            return false;
        }
        for gap in 0..=self.groups.len() {
            let low = gap
                .checked_sub(1)
                .map_or(f64::NEG_INFINITY, |g| self.groups[g].last);
            let high = self.groups.get(gap).map_or(f64::INFINITY, |g| g.first);
            let empty = self.groups.get(gap).is_none_or(|g| g.before == 0);
            let shared = high.min(length) - low.max(0.0);
            if empty && shared > self.tolerance && self.gap_is_open(from, direction, gap) {
                return false;
            }
        }
        true
    }

    /// Samples from the lattice lines, with each flat face scaled to its exact area.
    fn sample_lines(&self, face_of: &[u32], samples: &mut Vec<Sample>, hit_area: &mut [f64]) {
        let mut marks = Vec::new();
        for (axis, layer) in self.lattice.layers.iter().enumerate() {
            let (u, v) = across(axis);
            for (line, _) in layer.sound.iter().enumerate().filter(|(_, sound)| **sound) {
                let at = self.lattice.on_line(axis, line, 0);
                let (width_u, width_v) = (
                    self.lattice.axes[u].widths[at[u]],
                    self.lattice.axes[v].widths[at[v]],
                );
                let groups = layer.groups_of(line);
                let first_gap = layer.lines[line].1 as usize;
                for (index, group) in groups.iter().enumerate() {
                    let crossings = &layer.crossings[group.start..group.end];
                    for crossing in crossings {
                        let triangle = &self.triangles[crossing.triangle as usize];
                        if triangle.axis == axis {
                            hit_area[face_of[crossing.triangle as usize] as usize] +=
                                width_u * width_v / triangle.normal[axis].abs();
                        }
                    }
                    let open = |gap: usize| layer.open[first_gap + gap];
                    let (side, turn) = if group.before == 0 && group.after != 0 && open(index) {
                        (-1.0, group.after.signum())
                    } else if group.after == 0 && group.before != 0 && open(index + 1) {
                        (1.0, -group.before.signum())
                    } else {
                        continue;
                    };
                    // Straight on to the next surface that outside air reaches.
                    let depth = if side < 0.0 {
                        let far = (index + 1..groups.len()).find(|&g| groups[g].after == 0 && open(g + 1));
                        far.map_or(0.0, |g| groups[g].first - group.last)
                    } else {
                        let far = (0..index).rev().find(|&g| groups[g].before == 0 && open(g));
                        far.map_or(0.0, |g| group.first - groups[g].last)
                    };
                    let sharing = mark_surface(&self.triangles, crossings, turn, -side, &mut marks);
                    for (crossing, _) in crossings.iter().zip(&marks).filter(|(_, mark)| **mark) {
                        let triangle = &self.triangles[crossing.triangle as usize];
                        if triangle.axis != axis {
                            continue;
                        }
                        let slope = triangle.normal[axis];
                        let normal = if slope * side < 0.0 {
                            -triangle.normal
                        } else {
                            triangle.normal
                        };
                        let mut position = unit(axis) * crossing.t;
                        position[u] = self.lattice.axes[u].points[at[u]];
                        position[v] = self.lattice.axes[v].points[at[v]];
                        // The lattice cell seen along the axis, laid onto the triangle's plane.
                        let mut spread = Spread::default();
                        for (other, width) in [(u, width_u), (v, width_v)] {
                            let side = unit(other) - unit(axis) * (triangle.normal[other] / slope);
                            spread.add_outer(side, width * width / 12.0);
                        }
                        samples.push(Sample {
                            position,
                            normal,
                            area: width_u * width_v / (slope.abs() * sharing as f64),
                            spread,
                            triangle: crossing.triangle,
                            depth: depth * slope.abs(),
                            through: None,
                        });
                    }
                }
            }
        }
    }

    /// Samples a flat face that no lattice line hits from lines of its own: along the axis the face
    /// looks most, through the middles of the cells of a grid over the face's bounding rectangle.
    /// The rectangle and the lines belong to the face, not to its triangles, so the samples are the
    /// same however the face is cut. False when these lines miss the face too.
    fn sample_face(
        &mut self,
        face_of: &[u32],
        members: &[u32],
        area: f64,
        samples: &mut Vec<Sample>,
    ) -> bool {
        let face = face_of[members[0] as usize];
        let mut normal = DVec3::ZERO;
        let (mut min, mut max) = (DVec3::INFINITY, DVec3::NEG_INFINITY);
        for &index in members {
            let triangle = &self.triangles[index as usize];
            normal += triangle.normal * triangle.area;
            for vertex in triangle.vertices {
                min = min.min(vertex);
                max = max.max(vertex);
            }
        }
        let axis = dominant_axis(normal.normalize_or_zero());
        let (u, v) = across(axis);
        let size = max - min;
        let cell =
            (self.lattice.spacing / FACE_LINES_PER_CELL).max((size[u] * size[v] / MAX_FACE_LINES).sqrt());
        let count = |a: usize| (size[a] / cell - 1e-6).ceil().max(1.0);
        let (count_u, count_v) = (count(u), count(v));
        let (width_u, width_v) = (size[u] / count_u, size[v] / count_v);
        let direction = unit(axis);
        let first = samples.len();
        let mut hit = 0.0;
        let mut marks = Vec::new();
        for row in 0..count_v as usize {
            for column in 0..count_u as usize {
                let mut origin = DVec3::ZERO;
                origin[u] = min[u] + (column as f64 + 0.5) * width_u;
                origin[v] = min[v] + (row as f64 + 0.5) * width_v;
                if !self.cast(origin, direction) {
                    continue;
                }
                for index in 0..self.groups.len() {
                    let group = self.groups[index];
                    let of_face = |c: &Crossing| face_of[c.triangle as usize] == face;
                    let mut found = false;
                    for crossing in self.crossings[group.start..group.end]
                        .iter()
                        .filter(|c| of_face(c))
                    {
                        let slope = self.triangles[crossing.triangle as usize].normal[axis].abs();
                        if slope > 0.0 {
                            hit += width_u * width_v / slope;
                            found = true;
                        }
                    }
                    if !found {
                        continue;
                    }
                    let (side, turn) = if group.before == 0
                        && group.after != 0
                        && self.gap_is_open(origin, direction, index)
                    {
                        (-1.0, group.after.signum())
                    } else if group.after == 0
                        && group.before != 0
                        && self.gap_is_open(origin, direction, index + 1)
                    {
                        (1.0, -group.before.signum())
                    } else {
                        continue;
                    };
                    // Straight on to the next surface that outside air reaches.
                    let mut depth = 0.0;
                    if side < 0.0 {
                        for g in index + 1..self.groups.len() {
                            if self.groups[g].after == 0 && self.gap_is_open(origin, direction, g + 1) {
                                depth = self.groups[g].first - group.last;
                                break;
                            }
                        }
                    } else {
                        for g in (0..index).rev() {
                            if self.groups[g].before == 0 && self.gap_is_open(origin, direction, g) {
                                depth = group.first - self.groups[g].last;
                                break;
                            }
                        }
                    }
                    let crossings = &self.crossings[group.start..group.end];
                    let sharing = mark_surface(&self.triangles, crossings, turn, -side, &mut marks);
                    for (crossing, _) in crossings
                        .iter()
                        .zip(&marks)
                        .filter(|(c, mark)| **mark && of_face(c))
                    {
                        let triangle = &self.triangles[crossing.triangle as usize];
                        let slope = triangle.normal[axis];
                        if slope == 0.0 {
                            continue;
                        }
                        let normal = if slope * side < 0.0 {
                            -triangle.normal
                        } else {
                            triangle.normal
                        };
                        let mut position = origin;
                        position[axis] = crossing.t;
                        // The cell seen along the axis, laid onto the triangle's plane.
                        let mut spread = Spread::default();
                        for (other, width) in [(u, width_u), (v, width_v)] {
                            let side = unit(other) - unit(axis) * (triangle.normal[other] / slope);
                            spread.add_outer(side, width * width / 12.0);
                        }
                        samples.push(Sample {
                            position,
                            normal,
                            area: width_u * width_v / (slope.abs() * sharing as f64),
                            spread,
                            triangle: crossing.triangle,
                            depth: depth * slope.abs(),
                            through: None,
                        });
                    }
                }
            }
        }
        if hit <= 0.0 {
            return false;
        }
        for sample in &mut samples[first..] {
            sample.area *= area / hit;
        }
        true
    }

    /// One sample at the middle of a triangle that neither a lattice line nor a line of its face
    /// hits.
    fn sample_middle(&mut self, index: u32) -> Option<Sample> {
        let triangle = &self.triangles[index as usize];
        let (position, normal, area) = (triangle.centroid(), triangle.normal, triangle.area);
        let mut spread = Spread::default();
        for vertex in triangle.vertices {
            spread.add_outer(vertex - position, 1.0 / 12.0);
        }
        if !self.cast(position, normal) {
            return None;
        }
        let own = self.crossings.iter().position(|c| c.triangle == index)?;
        let at = self.groups.iter().position(|g| g.start <= own && own < g.end)?;
        let group = self.groups[at];
        let (out, turn, inward) =
            if group.after == 0 && group.before != 0 && self.gap_is_open(position, normal, at + 1) {
                (normal, -group.before.signum(), -1.0)
            } else if group.before == 0 && group.after != 0 && self.gap_is_open(position, normal, at) {
                (-normal, group.after.signum(), 1.0)
            } else {
                return None;
            };
        let mut marks = Vec::new();
        let sharing = mark_surface(
            &self.triangles,
            &self.crossings[group.start..group.end],
            turn,
            inward,
            &mut marks,
        );
        if !marks[own - group.start] {
            return None;
        }
        let depth = self
            .measure_thickness(position, -out)
            .map_or(0.0, |(depth, _)| depth);
        Some(Sample {
            position,
            normal: out,
            area: area / sharing as f64,
            spread,
            triangle: index,
            depth,
            through: None,
        })
    }

    fn samples(&mut self, face_of: &[u32], face_area: &[f64]) -> Vec<Sample> {
        let mut hit_area = vec![0.0; face_area.len()];
        let mut samples = Vec::new();
        self.sample_lines(face_of, &mut samples, &mut hit_area);
        for sample in &mut samples {
            let face = face_of[sample.triangle as usize] as usize;
            sample.area *= face_area[face] / hit_area[face];
        }
        let mut missed: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (index, &face) in face_of.iter().enumerate() {
            if hit_area[face as usize] == 0.0 {
                missed.entry(face).or_default().push(index as u32);
            }
        }
        for (face, members) in &missed {
            if !self.sample_face(face_of, members, face_area[*face as usize], &mut samples) {
                for &index in members {
                    samples.extend(self.sample_middle(index));
                }
            }
        }
        samples
    }

    /// Measures the thickness behind every sample along its normal. That distance belongs to the
    /// body, while the one along the sampling line also follows how the lattice lies to the surface:
    /// a line slanting through a plate comes out beside the place it went in, where what lies behind
    /// the plate may differ.
    fn measure(&mut self, samples: &mut [Sample]) {
        for sample in samples {
            sample.through = self.measure_thickness(sample.position, -sample.normal);
            if let Some((depth, _)) = sample.through {
                sample.depth = depth;
            }
        }
    }

    fn patch(samples: &[Sample], section_set: &SectionSet, members: &[(u64, u32)]) -> AeroPatch {
        let of = |member: &(u64, u32)| (member.1 as usize, &samples[member.1 as usize]);
        let (mut area, mut center, mut vector_area) = (0.0, DVec3::ZERO, DVec3::ZERO);
        for (_, sample) in members.iter().map(of) {
            area += sample.area;
            center += sample.position * sample.area;
            vector_area += sample.normal * sample.area;
        }
        center /= area;
        let normal = vector_area.normalize_or(samples[members[0].1 as usize].normal);
        // Area-weighted second central moment of the patch surface (parallel-axis theorem) and
        // linear normal-moment tensor H = sum(A_k n_k (x_k - c)^T) for exact curved-surface
        // hydrostatics (ADR-17126).
        let mut spread = Spread::default();
        let mut normal_moment = [DVec3::ZERO; 3];
        for (_, sample) in members.iter().map(of) {
            let offset = sample.position - center;
            spread.add(&sample.spread, sample.area);
            spread.add_outer(offset, sample.area);
            let n_a = sample.normal * sample.area;
            normal_moment[0] += n_a * offset.x;
            normal_moment[1] += n_a * offset.y;
            normal_moment[2] += n_a * offset.z;
        }
        for value in &mut spread.0 {
            *value /= area;
        }
        // Every sample counts, weighted by its area: a choice among them would follow their order,
        // which a mirror, a cut or a cavity changes.
        let (mut thickness, mut measured, mut total_w_area) = (0.0, 0.0, 0.0);
        let mut section_areas: Vec<(u16, f64)> = Vec::new();
        for (idx, sample) in members.iter().map(of) {
            if let Some((depth, _)) = sample.through {
                thickness += depth * sample.area;
                measured += sample.area;
            }
            if let Some(sec) = section_set.sample_section[idx] {
                let w_area = sample.area * section_set.sample_weight[idx];
                if w_area > 0.0 {
                    total_w_area += w_area;
                    if let Some((_, sum)) = section_areas.iter_mut().find(|(s, _)| *s == sec) {
                        *sum += w_area;
                    } else {
                        section_areas.push((sec, w_area));
                    }
                }
            }
        }
        if measured > 0.0 {
            thickness /= measured;
        }
        let dominant = section_areas
            .iter()
            .copied()
            .max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(&a.0)));
        let (section, thin_weight, plane_normal) = if let Some((sec, _)) = dominant {
            let mut pn = DVec3::ZERO;
            for (idx, sample) in members.iter().map(of) {
                if section_set.sample_section[idx].is_some() {
                    let s_pn = section_set.sample_plane_normal[idx];
                    let side = if s_pn.dot(normal) < 0.0 { -1.0 } else { 1.0 };
                    pn += s_pn * (side * sample.area * section_set.sample_weight[idx]);
                }
            }
            (
                Some(sec),
                (total_w_area / area).clamp(0.0, 1.0) as f32,
                pn.normalize_or(normal),
            )
        } else {
            (None, 0.0, normal)
        };
        AeroPatch {
            center: center.as_vec3(),
            normal: normal.as_vec3(),
            area: area as f32,
            thickness: thickness as f32,
            condition: 1.0,
            section,
            plane_normal: plane_normal.as_vec3(),
            thin_weight,
            vector_area: vector_area.as_vec3(),
            spread: spread.0.map(|v| v as f32),
            normal_moment: normal_moment.map(DVec3::as_vec3),
        }
    }
}

/// Squared Euclidean distance from `p` to the closed segment `a..=b`.
fn point_to_segment_sq(p: DVec3, a: DVec3, b: DVec3) -> f64 {
    let ab = b - a;
    let len_sq = ab.length_squared();
    if len_sq <= 0.0 {
        return (p - a).length_squared();
    }
    let t = ((p - a).dot(ab) / len_sq).clamp(0.0, 1.0);
    (p - (a + ab * t)).length_squared()
}

/// Whether `p` (coplanar with `tri`) lies inside `tri` or within `eps` of its edges.
fn point_near_coplanar_triangle(p: DVec3, tri: &Triangle, eps_sq: f64) -> bool {
    let [v0, v1, v2] = tri.vertices;
    let n = tri.normal;
    if (v1 - v0).cross(p - v0).dot(n) >= 0.0
        && (v2 - v1).cross(p - v1).dot(n) >= 0.0
        && (v0 - v2).cross(p - v2).dot(n) >= 0.0
    {
        return true;
    }
    point_to_segment_sq(p, v0, v1) <= eps_sq
        || point_to_segment_sq(p, v1, v2) <= eps_sq
        || point_to_segment_sq(p, v2, v0) <= eps_sq
}

/// Whether two coplanar triangles touch or overlap within `eps` (ADR-17001 cavity island split).
fn coplanar_triangles_touch(a: &Triangle, b: &Triangle, eps_sq: f64) -> bool {
    for p in a.vertices {
        if point_near_coplanar_triangle(p, b, eps_sq) {
            return true;
        }
    }
    for p in b.vertices {
        if point_near_coplanar_triangle(p, a, eps_sq) {
            return true;
        }
    }
    let n = a.normal;
    for i in 0..3 {
        let (a0, a1) = (a.vertices[i], a.vertices[(i + 1) % 3]);
        let da = a1 - a0;
        for j in 0..3 {
            let (b0, b1) = (b.vertices[j], b.vertices[(j + 1) % 3]);
            let d1 = da.cross(b0 - a0).dot(n);
            let d2 = da.cross(b1 - a0).dot(n);
            if d1 * d2 < 0.0 {
                let db = b1 - b0;
                let d3 = db.cross(a0 - b0).dot(n);
                let d4 = db.cross(a1 - b0).dot(n);
                if d3 * d4 < 0.0 {
                    return true;
                }
            }
        }
    }
    false
}

/// Numbers the flat faces: coplanar triangles facing the same way that form one connected island
/// share a number. Disjoint islands in the same plane (such as an outer face and another part's
/// sealed cavity floor) receive distinct numbers so hits on a buried cavity floor cannot mask or
/// distort the outer face.
fn flat_faces(triangles: &[Triangle], middle: DVec3, diagonal: f64) -> (Vec<u32>, usize) {
    let mut cells: BTreeMap<[i64; 4], usize> = BTreeMap::new();
    let mut cell_of = Vec::with_capacity(triangles.len());
    for triangle in triangles {
        let n = triangle.normal;
        let distance = (triangle.vertices[0] - middle).dot(n) / diagonal;
        let key = [n.x * 1e4, n.y * 1e4, n.z * 1e4, distance * 1e5].map(|v| v.round() as i64);
        let next = cells.len();
        cell_of.push(*cells.entry(key).or_insert(next));
    }
    let mut joined = Sets((0..cells.len()).collect());
    for (key, &cell) in &cells {
        // Each pair of touching cells is met once, from its lower key.
        for step in 41..81_i64 {
            let near: [i64; 4] = std::array::from_fn(|i| key[i] + step / 3_i64.pow(i as u32) % 3 - 1);
            if let Some(&other) = cells.get(&near) {
                joined.join(cell, other);
            }
        }
    }
    // Group triangle indices by coplanar plane, then split each plane into 2D-connected islands.
    let mut plane_id = vec![usize::MAX; cells.len()];
    let mut planes: Vec<Vec<usize>> = Vec::new();
    for (tri_idx, cell) in cell_of.into_iter().enumerate() {
        let root = joined.root(cell);
        let pid = if plane_id[root] == usize::MAX {
            let id = planes.len();
            plane_id[root] = id;
            planes.push(Vec::new());
            id
        } else {
            plane_id[root]
        };
        planes[pid].push(tri_idx);
    }
    let eps = diagonal * SURFACE_FRACTION;
    let eps_sq = eps * eps;
    let mut tri_island = Sets((0..triangles.len()).collect());
    for members in &planes {
        if members.len() <= 1 {
            continue;
        }
        let mut boxes: Vec<(usize, DVec3, DVec3)> = members
            .iter()
            .map(|&idx| {
                let [v0, v1, v2] = triangles[idx].vertices;
                (idx, v0.min(v1).min(v2), v0.max(v1).max(v2))
            })
            .collect();
        boxes.sort_unstable_by(|a, b| a.1.x.total_cmp(&b.1.x).then(a.0.cmp(&b.0)));
        for p in 0..boxes.len() {
            let (ia, min_a, max_a) = boxes[p];
            let limit_x = max_a.x + eps;
            for &(ib, min_b, max_b) in &boxes[p + 1..] {
                if min_b.x > limit_x {
                    break;
                }
                if max_a.y + eps < min_b.y
                    || max_b.y + eps < min_a.y
                    || max_a.z + eps < min_b.z
                    || max_b.z + eps < min_a.z
                {
                    continue;
                }
                if tri_island.root(ia) != tri_island.root(ib)
                    && coplanar_triangles_touch(&triangles[ia], &triangles[ib], eps_sq)
                {
                    tri_island.join(ia, ib);
                }
            }
        }
    }
    let mut number = vec![u32::MAX; triangles.len()];
    let mut faces = 0;
    let face_of = (0..triangles.len())
        .map(|tri_idx| {
            let root = tri_island.root(tri_idx);
            if number[root] == u32::MAX {
                number[root] = faces;
                faces += 1;
            }
            number[root]
        })
        .collect();
    (face_of, faces as usize)
}

/// Which of 54 directions a unit normal falls in: 3×3 cells on each side of a cube.
fn direction_cell(n: DVec3) -> u64 {
    let axis = super::geometry::dominant_axis(n);
    let (u, v) = across(axis);
    let size = n[axis].abs();
    let third = |x: f64| {
        let ratio = x / size;
        u64::from(ratio > -1.0 / 3.0) + u64::from(ratio > 1.0 / 3.0)
    };
    let side = axis as u64 * 2 + u64::from(n[axis] > 0.0);
    (side * 3 + third(n[u])) * 3 + third(n[v])
}

/// Sorts samples into patches by facing, place, rough thickness, section and the first of `splits`
/// that holds them. Cells grow until the patches fit under [`MAX_PATCHES`]. Returns (patch key,
/// sample index), sorted.
fn assign_patches(
    samples: &[Sample],
    sample_section: &[Option<u16>],
    splits: &[SplitBox],
    min: DVec3,
    max: DVec3,
) -> Vec<(u64, u32)> {
    let extent = (max - min).max_element();
    // Samples of a box's own faces lie on the split's boundary, so rounding needs some room.
    let slack = (extent * 1.0e-5) as f32;
    // Zero outside every split, which leaves the keys of a source without splits as they are.
    let split_of: Vec<u64> = samples
        .iter()
        .map(|sample| {
            let point = sample.position.as_vec3();
            splits
                .iter()
                .position(|split| split.contains(point, slack))
                .map_or(0, |index| index as u64 + 1)
        })
        .collect();
    let middle = (min + max) * 0.5;
    let mut size = extent / 8.0;
    // Depth classes are joined in groups of two to this power.
    let mut joined = 0;
    let mut keyed = Vec::with_capacity(samples.len());
    loop {
        // Past `extent * 4` every cell holds the whole body; then section, then split drop so the
        // 54 facing cells always fit under MAX_PATCHES.
        let whole = size > extent * 4.0;
        let section_counts = size <= extent * 6.0;
        let split_counts = size <= extent * 8.0;
        keyed.clear();
        keyed.extend(samples.iter().enumerate().map(|(index, sample)| {
            let mut key = direction_cell(sample.normal);
            let place = (sample.position - middle) / size + DVec3::splat(0.5);
            for axis in 0..3 {
                key = (key << 8) | (place[axis].floor() + 128.0) as u64;
            }
            // The binary exponent; the factor keeps round proportions away from a class limit.
            let exponent = ((sample.depth / extent * 1.37).to_bits() >> 52) & 0x7ff;
            let class = exponent.max(1003);
            let key = (key << 8) | if whole { 0 } else { (class - 1003) >> joined };
            // The other fields take 38 bits; split uses 40..48 (up to 16 hinges), section uses 48..64.
            let split = if split_counts { split_of[index] & 0xff } else { 0 };
            let sec = if section_counts {
                sample_section[index].map_or(0, |s| u64::from(s) + 1)
            } else {
                0
            };
            (key | (split << 40) | (sec << 48), index as u32)
        }));
        keyed.sort_unstable();
        let patches = keyed.chunk_by(|a, b| a.0 == b.0).count();
        if patches <= MAX_PATCHES {
            return keyed;
        }
        // One cell holds the whole body from here on, so larger cells change nothing: rougher depth
        // classes come first, 22 of them down to 3, which leaves a body without splits 162 patches.
        if size > extent && joined < 3 {
            joined += 1;
        } else {
            size *= 1.25;
        }
    }
}

/// Scans sorted triangles into patches and thin sections. No patch crosses the border of a split.
pub(super) fn scan(
    triangles: &[[Vec3; 3]],
    splits: &[SplitBox],
) -> Result<(Vec<AeroPatch>, Vec<AeroSection>), ShellError> {
    let triangles: Vec<Triangle> = triangles.iter().map(|t| Triangle::new(*t)).collect();
    let (mut min, mut max) = (DVec3::INFINITY, DVec3::NEG_INFINITY);
    for vertex in triangles.iter().flat_map(|t| t.vertices) {
        min = min.min(vertex);
        max = max.max(vertex);
    }
    let diagonal = (max - min).length();
    let middle = (min + max) * 0.5;
    // The first lattice follows the box alone; what its samples find decides the planes of the second.
    let planes: [Vec<f64>; 3] = std::array::from_fn(|axis| vec![min[axis], max[axis]]);
    let mut body = Body {
        tree: Tree::new(&triangles, diagonal),
        lattice: Lattice::new(&triangles, &planes, min, max),
        triangles,
        tolerance: diagonal * SURFACE_FRACTION,
        stack: Vec::new(),
        crossings: Vec::new(),
        groups: Vec::new(),
        probe: Vec::new(),
    };
    let (face_of, faces) = flat_faces(&body.triangles, middle, diagonal);
    let mut face_area = vec![0.0; faces];
    for (triangle, &face) in body.triangles.iter().zip(&face_of) {
        face_area[face as usize] += triangle.area;
    }
    let mut samples = body.samples(&face_of, &face_area);
    let outer_planes = fitted_planes(&body.triangles, &samples, min, max);
    if outer_planes != planes {
        body.lattice = Lattice::new(&body.triangles, &outer_planes, min, max);
        samples = body.samples(&face_of, &face_area);
    }
    body.measure(&mut samples);
    if samples.is_empty() {
        return Err(ShellError::Degenerate);
    }
    let spacing = (max - min).max_element() / CELLS;
    let section_set = sections::find(&mut body, &samples, min, spacing);
    let keyed = assign_patches(&samples, &section_set.sample_section, splits, min, max);
    let patches: Vec<AeroPatch> = keyed
        .chunk_by(|a, b| a.0 == b.0)
        .map(|members| Body::patch(&samples, &section_set, members))
        .collect();
    if patches.is_empty() {
        return Err(ShellError::Degenerate);
    }
    let sections: Vec<AeroSection> = section_set.regions.iter().map(section).collect();
    Ok((patches, sections))
}

fn section(region: &Region) -> AeroSection {
    AeroSection {
        center: region.center.as_vec3(),
        normal: region.normal.as_vec3(),
        area: region.area as f32,
        extents: region.extents.map(|e| e as f32),
        thickness: region.thickness as f32,
        spread: region.spread.0.map(|s| s as f32),
    }
}
