// SPDX-License-Identifier: MIT
// Portions ported from foil (https://github.com/codepawl/foil, commit 3a525785a230),
// crates/foil-core/src/segment.rs (crease and normal-cone groups, spanning-tree cuts, disk assembly).
// Copyright (c) 2026 CodePawl.
// MIT licence (see docs/ported-sources.toml):
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! Charts with disk topology: faces are grouped between hard creases, then every group is cut open
//! along its cheapest edges until it has one boundary loop.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, VecDeque};

use regia_core::glam::DVec3;

use super::mesh::{EdgeKey, Surface, edge_key};

/// Smoothed bend in degrees from which an edge separates two groups.
const CREASE_DEG: f64 = 42.0;
/// Share of creased half-edges from which a group counts as hard-surface.
const HARD_SURFACE_SHARE: f64 = 0.06;
/// Hard-surface groups up to this many faces are not split by normal cone.
const MAX_CONE_FREE_FACES: usize = 24;
/// Half angle in degrees of the normal cone of a hard-surface group.
const CONE_DEG: f64 = 92.0;
/// Rounds of extra cuts before a group is halved instead.
const MAX_CUT_ROUNDS: usize = 24;

/// A set of faces cut open to a topological disk. Cuts inside the set duplicate vertices, so one
/// surface vertex can have several local ones.
#[derive(Clone, Debug)]
pub(super) struct Disk {
    /// Faces of the [`Surface`].
    pub faces: Vec<usize>,
    /// Position of each local vertex.
    pub positions: Vec<DVec3>,
    /// Local corners of each face.
    pub corners: Vec<[usize; 3]>,
    /// The boundary, counter-clockwise.
    pub boundary: Vec<usize>,
}

/// An entry of a shortest-path queue; the greatest entry is the cheapest one.
#[derive(Clone, Copy, Debug)]
pub(super) struct QueueItem {
    /// Path cost so far.
    pub cost: f64,
    /// Face or vertex reached.
    pub node: usize,
}

impl PartialEq for QueueItem {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for QueueItem {}
impl Ord for QueueItem {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .cost
            .total_cmp(&self.cost)
            .then_with(|| other.node.cmp(&self.node))
    }
}
impl PartialOrd for QueueItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct DisjointSet(Vec<usize>);

impl DisjointSet {
    fn new(size: usize) -> Self {
        Self((0..size).collect())
    }

    fn find(&mut self, mut node: usize) -> usize {
        while self.0[node] != node {
            self.0[node] = self.0[self.0[node]];
            node = self.0[node];
        }
        node
    }

    /// Joins two sets; `false` when they were one already.
    fn union(&mut self, a: usize, b: usize) -> bool {
        let (a, b) = (self.find(a), self.find(b));
        self.0[b] = a;
        a != b
    }
}

/// Bend of edges measured on smoothed normals, so that noise on a curved surface is no crease.
struct Creases<'a> {
    surface: &'a Surface,
    normals: Vec<DVec3>,
    /// Faces with three neighbors, whose normals are smoothed.
    inner: Vec<bool>,
}

impl<'a> Creases<'a> {
    fn new(surface: &'a Surface) -> Self {
        let inner: Vec<bool> = surface
            .neighbors
            .iter()
            .zip(&surface.areas)
            .map(|(around, &area)| area > 1e-12 && around.iter().all(Option::is_some))
            .collect();
        let sigma = 32.0f64.to_radians();
        let min_cosine = 62.0f64.to_radians().cos();
        let mut normals = surface.normals.clone();
        for _pass in 0..2 {
            let smoothed = (0..normals.len())
                .map(|f| {
                    if !inner[f] {
                        return normals[f];
                    }
                    let mut sum = normals[f] * surface.areas[f];
                    for next in surface.neighbors[f]
                        .iter()
                        .flatten()
                        .copied()
                        .filter(|&n| inner[n])
                    {
                        let cosine = normals[f].dot(normals[next]).clamp(-1.0, 1.0);
                        if cosine >= min_cosine {
                            let ratio = cosine.acos() / sigma;
                            sum += normals[next] * (surface.areas[next] * (-0.5 * ratio * ratio).exp());
                        }
                    }
                    let length = sum.length();
                    if length > 1e-8 {
                        sum * (1.0 / length)
                    } else {
                        normals[f]
                    }
                })
                .collect();
            normals = smoothed;
        }
        Self {
            surface,
            normals,
            inner,
        }
    }

    /// Whether the edge from `face` over `corner` to `next` is a crease.
    fn is_crease(&self, face: usize, corner: usize, next: usize) -> bool {
        let bend = if self.inner[face] && self.inner[next] {
            self.normals[face]
                .dot(self.normals[next])
                .clamp(-1.0, 1.0)
                .acos()
                .to_degrees()
        } else {
            self.surface.edges[self.surface.face_edges[face][corner]]
                .dihedral_deg
                .abs()
        };
        bend >= CREASE_DEG
    }

    /// Groups of faces connected without crossing a crease.
    fn groups(&self) -> Vec<Vec<usize>> {
        let mut visited = vec![false; self.surface.faces.len()];
        let mut groups = Vec::new();
        for seed in 0..visited.len() {
            if visited[seed] {
                continue;
            }
            visited[seed] = true;
            let mut group = vec![seed];
            let (mut creased, mut total) = (0usize, 0usize);
            let mut head = 0;
            while let Some(&face) = group.get(head) {
                head += 1;
                for corner in 0..3 {
                    let Some(next) = self.surface.neighbors[face][corner] else {
                        continue;
                    };
                    total += 1;
                    if self.is_crease(face, corner, next) {
                        creased += 1;
                    } else if !visited[next] {
                        visited[next] = true;
                        group.push(next);
                    }
                }
            }
            let hard_surface = total > 0 && creased as f64 / total as f64 >= HARD_SURFACE_SHARE;
            if hard_surface && group.len() > MAX_CONE_FREE_FACES {
                groups.extend(self.split_by_cone(group));
            } else {
                groups.push(group);
            }
        }
        groups
    }

    /// Splits `group` so that no face of a part turns away further than the cone from its largest.
    fn split_by_cone(&self, mut group: Vec<usize>) -> Vec<Vec<usize>> {
        let min_cosine = CONE_DEG.to_radians().cos();
        group.sort_by(|&a, &b| self.surface.areas[b].total_cmp(&self.surface.areas[a]));
        let mut open: BTreeSet<usize> = group.iter().copied().collect();
        let mut parts = Vec::new();
        for seed in group {
            if !open.remove(&seed) {
                continue;
            }
            let mut part = vec![seed];
            let mut head = 0;
            while let Some(&face) = part.get(head) {
                head += 1;
                for corner in 0..3 {
                    if let Some(next) = self.surface.neighbors[face][corner]
                        && !self.is_crease(face, corner, next)
                        && self.normals[next].dot(self.normals[seed]) >= min_cosine
                        && open.remove(&next)
                    {
                        part.push(next);
                    }
                }
            }
            parts.push(part);
        }
        parts
    }
}

/// Splits the whole surface into disks.
pub(super) fn disks(surface: &Surface, cut_costs: &[f64]) -> Vec<Disk> {
    let _span = tracing::debug_span!("atlas.foil.segment", faces = surface.faces.len()).entered();
    Creases::new(surface)
        .groups()
        .iter()
        .flat_map(|group| cut_to_disks(surface, group, cut_costs))
        .collect()
}

/// Splits `faces` into connected parts and cuts each open to one or more disks. Every face ends up
/// in exactly one disk.
pub(super) fn cut_to_disks(surface: &Surface, faces: &[usize], cut_costs: &[f64]) -> Vec<Disk> {
    let none = BTreeSet::new();
    let mut out = Vec::new();
    for part in Group::new(surface, faces).parts(&none) {
        cut_part(surface, &part, cut_costs, &mut out);
    }
    out
}

/// The disk of `faces` when they form one without any cut between them.
pub(super) fn uncut_disk(surface: &Surface, faces: &[usize], cut_costs: &[f64]) -> Option<Disk> {
    match Group::new(surface, faces).open(&BTreeSet::new(), cut_costs) {
        Opened::Disk(disk) => Some(disk),
        _ => None,
    }
}

/// Outcome of cutting a group open.
enum Opened {
    Disk(Disk),
    /// The cuts separate the group.
    Disconnected,
    /// Not a disk yet; cutting these edges brings it closer.
    CutMore(Vec<usize>),
}

/// A set of faces with their positions in the set.
struct Group<'a> {
    surface: &'a Surface,
    faces: &'a [usize],
    /// Looked up only, never iterated: hash order reaches no result.
    local: HashMap<usize, usize>,
}

impl<'a> Group<'a> {
    fn new(surface: &'a Surface, faces: &'a [usize]) -> Self {
        let local = faces.iter().enumerate().map(|(l, &f)| (f, l)).collect();
        Self {
            surface,
            faces,
            local,
        }
    }

    /// Edge and local face across `corner` of local face `l`, when that face is in the group.
    fn across(&self, l: usize, corner: usize) -> Option<(usize, usize)> {
        let face = self.faces[l];
        let next = self.surface.neighbors[face][corner]?;
        Some((self.surface.face_edges[face][corner], *self.local.get(&next)?))
    }

    /// Local faces reached from `seed` without crossing `cuts`, breadth first, up to `limit`.
    fn reach(&self, seed: usize, cuts: &BTreeSet<usize>, visited: &mut [bool], limit: usize) -> Vec<usize> {
        visited[seed] = true;
        let mut reached = vec![seed];
        let mut head = 0;
        while let Some(&l) = reached.get(head) {
            head += 1;
            for corner in 0..3 {
                if reached.len() < limit
                    && let Some((edge, next)) = self.across(l, corner)
                    && !visited[next]
                    && !cuts.contains(&edge)
                {
                    visited[next] = true;
                    reached.push(next);
                }
            }
        }
        reached
    }

    /// Connected parts of the group when `cuts` separate faces.
    fn parts(&self, cuts: &BTreeSet<usize>) -> Vec<Vec<usize>> {
        let mut visited = vec![false; self.faces.len()];
        let mut parts = Vec::new();
        for seed in 0..self.faces.len() {
            if !visited[seed] {
                let part = self.reach(seed, cuts, &mut visited, usize::MAX);
                parts.push(part.into_iter().map(|l| self.faces[l]).collect());
            }
        }
        parts
    }

    /// Two non-empty halves of a group of at least two faces, the first one connected.
    fn halves(&self) -> [Vec<usize>; 2] {
        let mut taken = vec![false; self.faces.len()];
        let first = self.reach(0, &BTreeSet::new(), &mut taken, self.faces.len() / 2);
        let rest = (0..self.faces.len()).filter(|&l| !taken[l]);
        [
            first.into_iter().map(|l| self.faces[l]).collect(),
            rest.map(|l| self.faces[l]).collect(),
        ]
    }

    /// Local vertices of the group with `cuts` open: corners stay joined over uncut edges only.
    fn local_vertices(&self, cuts: &BTreeSet<usize>) -> (Vec<DVec3>, Vec<[usize; 3]>) {
        let mut joined = DisjointSet::new(self.faces.len() * 3);
        for l in 0..self.faces.len() {
            for corner in 0..3 {
                let Some((edge, next)) = self.across(l, corner) else {
                    continue;
                };
                if l >= next || cuts.contains(&edge) {
                    continue;
                }
                let over = &self.surface.face_edges[self.faces[next]];
                if let Some(back) = over.iter().position(|&e| e == edge) {
                    // Paired half-edges run in opposite directions.
                    joined.union(l * 3 + corner, next * 3 + (back + 1) % 3);
                    joined.union(l * 3 + (corner + 1) % 3, next * 3 + back);
                }
            }
        }
        let mut vertex_of = vec![usize::MAX; self.faces.len() * 3];
        let mut positions = Vec::new();
        let corners = self
            .faces
            .iter()
            .enumerate()
            .map(|(l, &face)| {
                std::array::from_fn(|corner| {
                    let root = joined.find(l * 3 + corner);
                    if vertex_of[root] == usize::MAX {
                        vertex_of[root] = positions.len();
                        positions.push(self.surface.positions[self.surface.faces[face][corner]]);
                    }
                    vertex_of[root]
                })
            })
            .collect();
        (positions, corners)
    }

    /// Opens the group along `cuts` and checks whether it is a disk.
    fn open(&self, cuts: &BTreeSet<usize>, cut_costs: &[f64]) -> Opened {
        let mut visited = vec![false; self.faces.len()];
        if self.reach(0, cuts, &mut visited, usize::MAX).len() != self.faces.len() {
            return Opened::Disconnected;
        }
        let (positions, corners) = self.local_vertices(cuts);

        let mut edges: BTreeMap<EdgeKey, LocalEdge> = BTreeMap::new();
        for (&face, tri) in self.faces.iter().zip(&corners) {
            for corner in 0..3 {
                let edge = self.surface.face_edges[face][corner];
                let entry = edges
                    .entry(edge_key(tri[corner], tri[(corner + 1) % 3]))
                    .or_insert(LocalEdge { edge, uses: 0 });
                entry.uses += 1;
                entry.edge = edge;
            }
        }
        // Cheapest edge between two faces that passes `keep`; ties go to the lowest vertices.
        let cheapest = |keep: &dyn Fn(&EdgeKey) -> bool| {
            edges
                .iter()
                .filter(|(key, e)| e.uses == 2 && keep(key))
                .min_by(|a, b| cut_costs[a.1.edge].total_cmp(&cut_costs[b.1.edge]))
                .map(|(_, e)| vec![e.edge])
        };

        let mut boundary_next: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for tri in &corners {
            for corner in 0..3 {
                let (a, b) = (tri[corner], tri[(corner + 1) % 3]);
                if edges[&edge_key(a, b)].uses == 1 {
                    boundary_next.entry(a).or_default().push(b);
                }
            }
        }
        // A vertex where the boundary passes twice: open the surface there first.
        for (&v, _) in boundary_next.iter().filter(|(_, next)| next.len() > 1) {
            if let Some(cut) = cheapest(&|key| key.0 == v || key.1 == v) {
                return Opened::CutMore(cut);
            }
        }

        let loops = boundary_loops(&boundary_next);
        let euler = positions.len() as i64 - edges.len() as i64 + corners.len() as i64;
        if euler == 1
            && let [boundary] = &loops[..]
        {
            return Opened::Disk(Disk {
                faces: self.faces.to_vec(),
                positions,
                corners,
                boundary: boundary.clone(),
            });
        }
        // Several loops are joined by a cut; a closed surface or a handle is opened at its cheapest
        // edge.
        join_loops(&loops, positions.len(), &edges, cut_costs)
            .or_else(|| cheapest(&|_| true))
            .map_or(Opened::CutMore(Vec::new()), Opened::CutMore)
    }

    /// Cuts that open the group to a disk in the common case: everything a maximum spanning tree of
    /// the face graph leaves out, without the dead ends.
    fn initial_cuts(&self, cut_costs: &[f64]) -> BTreeSet<usize> {
        let mut inner: Vec<(usize, usize, usize)> = Vec::new();
        let mut pinned: BTreeSet<usize> = BTreeSet::new();
        for l in 0..self.faces.len() {
            for corner in 0..3 {
                match self.across(l, corner) {
                    Some((edge, next)) if l < next => inner.push((edge, l, next)),
                    Some(_) => {}
                    None => {
                        let edge = self.surface.face_edges[self.faces[l]][corner];
                        pinned.extend(self.surface.edges[edge].vertices);
                    }
                }
            }
        }
        inner.sort_by(|a, b| cut_costs[b.0].total_cmp(&cut_costs[a.0]));
        let mut cuts = BTreeSet::new();
        if pinned.is_empty()
            && let Some(&(seed, ..)) = inner.last()
        {
            // Pruning would remove every cut of a closed surface. A slit from its cheapest edge
            // with pinned ends leaves an opening. The tree below must not cross it, or the slit
            // would cut the tree and with it the group; a simple path separates no closed surface.
            let slit = self.cheap_slit(seed, &inner, cut_costs);
            pinned.extend(slit.ends);
            cuts.extend(slit.edges);
        }
        let mut tree = DisjointSet::new(self.faces.len());
        for &(edge, a, b) in &inner {
            if !cuts.contains(&edge) && !tree.union(a, b) {
                cuts.insert(edge);
            }
        }
        prune_dead_ends(self.surface, &mut cuts, &pinned);
        cuts
    }

    /// Extends `seed` at both ends in turn along the cheapest edges per length.
    fn cheap_slit(&self, seed: usize, inner: &[(usize, usize, usize)], cut_costs: &[f64]) -> Slit {
        let mut around: BTreeMap<usize, Vec<(usize, usize)>> = BTreeMap::new();
        for &(edge, ..) in inner {
            let [a, b] = self.surface.edges[edge].vertices;
            around.entry(a).or_default().push((b, edge));
            around.entry(b).or_default().push((a, edge));
        }
        let cost_per_length = |edge: usize| cut_costs[edge] / self.surface.edges[edge].length.max(1e-6);
        let mut ends = self.surface.edges[seed].vertices;
        let mut used = BTreeSet::from(ends);
        let mut edges = vec![seed];
        let target = (self.faces.len() as f64).sqrt().round().clamp(4.0, 22.0) as usize;
        for step in 1..target {
            let tip = (step + 1) % 2;
            let next = around
                .get(&ends[tip])
                .into_iter()
                .flatten()
                .filter(|(v, _)| !used.contains(v))
                .min_by(|a, b| cost_per_length(a.1).total_cmp(&cost_per_length(b.1)));
            let Some(&(vertex, edge)) = next else {
                break;
            };
            used.insert(vertex);
            edges.push(edge);
            ends[tip] = vertex;
        }
        Slit { ends, edges }
    }
}

struct Slit {
    ends: [usize; 2],
    edges: Vec<usize>,
}

/// An edge between two local vertices of a group.
struct LocalEdge {
    /// Edge of the surface.
    edge: usize,
    /// Faces of the group on it.
    uses: usize,
}

/// Removes cuts that end at a vertex outside `pinned`, until none is left.
fn prune_dead_ends(surface: &Surface, cuts: &mut BTreeSet<usize>, pinned: &BTreeSet<usize>) {
    let mut around: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &edge in cuts.iter() {
        for v in surface.edges[edge].vertices {
            around.entry(v).or_default().push(edge);
        }
    }
    let mut open: Vec<usize> = around.keys().copied().collect();
    while let Some(v) = open.pop() {
        if pinned.contains(&v) {
            continue;
        }
        let mut left = around[&v].iter().filter(|&e| cuts.contains(e));
        if let (Some(&edge), None) = (left.next(), left.next()) {
            cuts.remove(&edge);
            open.extend(surface.edges[edge].vertices);
        }
    }
}

/// Closed loops of the directed boundary edges, by lowest start vertex.
fn boundary_loops(next: &BTreeMap<usize, Vec<usize>>) -> Vec<Vec<usize>> {
    let mut visited = BTreeSet::new();
    let mut loops = Vec::new();
    for &start in next.keys() {
        let mut current = start;
        let mut vertices = Vec::new();
        while visited.insert(current) {
            vertices.push(current);
            match next.get(&current) {
                Some(after) => current = after[0],
                None => break,
            }
        }
        if vertices.len() >= 3 {
            loops.push(vertices);
        }
    }
    loops
}

/// Cheapest path of inner edges from the first loop to any other one.
fn join_loops(
    loops: &[Vec<usize>],
    vertex_count: usize,
    edges: &BTreeMap<EdgeKey, LocalEdge>,
    cut_costs: &[f64],
) -> Option<Vec<usize>> {
    let (first, others) = loops.split_first()?;
    let targets: BTreeSet<usize> = others.iter().flatten().copied().collect();
    if targets.is_empty() {
        return None;
    }
    let mut around: Vec<Vec<(usize, usize)>> = vec![Vec::new(); vertex_count];
    for (&(a, b), local) in edges.iter().filter(|(_, e)| e.uses == 2) {
        around[a].push((b, local.edge));
        around[b].push((a, local.edge));
    }
    let mut distance = vec![f64::INFINITY; vertex_count];
    let mut previous: Vec<Option<(usize, usize)>> = vec![None; vertex_count];
    let mut queue = BinaryHeap::new();
    for &v in first {
        distance[v] = 0.0;
        queue.push(QueueItem { cost: 0.0, node: v });
    }
    while let Some(QueueItem { cost, node }) = queue.pop() {
        if cost > distance[node] {
            continue;
        }
        if targets.contains(&node) {
            let mut path = Vec::new();
            let mut at = node;
            while let Some((from, edge)) = previous[at] {
                path.push(edge);
                at = from;
            }
            return Some(path);
        }
        for &(next, edge) in &around[node] {
            let next_cost = cost + cut_costs[edge].max(1e-8);
            if next_cost < distance[next] {
                distance[next] = next_cost;
                previous[next] = Some((node, edge));
                queue.push(QueueItem {
                    cost: next_cost,
                    node: next,
                });
            }
        }
    }
    None
}

/// Cuts connected `faces` open and adds the resulting disks to `out`.
///
/// Every step that gives up on one disk goes on with smaller parts, down to single faces, so the
/// work always ends and no face is lost.
fn cut_part(surface: &Surface, faces: &[usize], cut_costs: &[f64], out: &mut Vec<Disk>) {
    let mut work: VecDeque<Vec<usize>> = VecDeque::from([faces.to_vec()]);
    while let Some(faces) = work.pop_front() {
        let group = Group::new(surface, &faces);
        let mut cuts = if faces.len() > 1 {
            group.initial_cuts(cut_costs)
        } else {
            BTreeSet::new()
        };
        let mut smaller = None;
        for _round in 0..MAX_CUT_ROUNDS {
            match group.open(&cuts, cut_costs) {
                Opened::Disk(disk) => {
                    out.push(disk);
                    smaller = Some(Vec::new());
                    break;
                }
                Opened::Disconnected => {
                    smaller = Some(group.parts(&cuts));
                    break;
                }
                Opened::CutMore(more) => {
                    let before = cuts.len();
                    cuts.extend(more);
                    if cuts.len() == before {
                        break;
                    }
                }
            }
        }
        let parts = smaller.unwrap_or_else(|| {
            group
                .halves()
                .iter()
                .flat_map(|half| Group::new(surface, half).parts(&BTreeSet::new()))
                .collect()
        });
        for part in parts.into_iter().rev() {
            work.push_front(part);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_disks(surface: &Surface, disks: &[Disk]) {
        let mut seen = vec![0usize; surface.faces.len()];
        for disk in disks {
            for &f in &disk.faces {
                seen[f] += 1;
            }
            let edges: BTreeSet<EdgeKey> = disk
                .corners
                .iter()
                .flat_map(|t| (0..3).map(|c| edge_key(t[c], t[(c + 1) % 3])))
                .collect();
            let euler = disk.positions.len() as i64 - edges.len() as i64 + disk.corners.len() as i64;
            assert_eq!(euler, 1, "{} faces", disk.faces.len());
        }
        assert!(seen.iter().all(|&n| n == 1), "every face is in one disk");
    }

    /// A grid wrapped around in `u`, and in `v` as well for a torus.
    fn wrapped(across: usize, along: usize, torus: bool) -> Surface {
        let rows = if torus { along } else { along + 1 };
        let mut positions = Vec::new();
        for j in 0..rows {
            for i in 0..across {
                let u = i as f64 / across as f64 * std::f64::consts::TAU;
                let v = j as f64 / along as f64 * std::f64::consts::TAU;
                positions.push(if torus {
                    let r = 0.7 + 0.25 * v.cos();
                    DVec3::new(r * u.cos(), 0.25 * v.sin(), r * u.sin())
                } else {
                    DVec3::new(0.4 * u.cos(), v * 0.2 - 0.6, 0.4 * u.sin())
                });
            }
        }
        let at = |i: usize, j: usize| (j % rows) * across + i % across;
        let mut faces = Vec::new();
        for j in 0..along {
            for i in 0..across {
                faces.push([at(i, j), at(i, j + 1), at(i + 1, j + 1)]);
                faces.push([at(i, j), at(i + 1, j + 1), at(i + 1, j)]);
            }
        }
        Surface::from_faces(&positions, &faces)
    }

    #[test]
    fn a_tube_and_a_torus_open_to_disks() {
        for surface in [wrapped(16, 6, false), wrapped(24, 16, true)] {
            let costs: Vec<f64> = surface.edges.iter().map(|e| e.length).collect();
            let disks = disks(&surface, &costs);
            assert_disks(&surface, &disks);
            assert!(disks.len() <= 4, "{} disks", disks.len());
        }
    }

    #[test]
    fn a_tetrahedron_keeps_all_faces() {
        let positions = [
            DVec3::new(1.0, 1.0, 1.0),
            DVec3::new(1.0, -1.0, -1.0),
            DVec3::new(-1.0, 1.0, -1.0),
            DVec3::new(-1.0, -1.0, 1.0),
        ];
        let surface = Surface::from_faces(&positions, &[[0, 1, 2], [0, 3, 1], [0, 2, 3], [1, 3, 2]]);
        let costs = vec![1.0; surface.edges.len()];
        // As one closed group and as groups between creases.
        assert_disks(&surface, &cut_to_disks(&surface, &[0, 1, 2, 3], &costs));
        assert_disks(&surface, &disks(&surface, &costs));
    }
}
