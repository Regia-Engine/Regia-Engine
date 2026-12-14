// SPDX-License-Identifier: MPL-2.0
//! The auto-rig of a static plant mesh (spec 141 § 9.1, ADR-10995): a skeleton and a vertex
//! assignment ([`RigBranches`]) from geometry alone, so any imported plant can be cooked.
//!
//! Steps, all deterministic (index order, `f64`, ties broken by index):
//!
//! 1. **Weld and split.** Vertices at the same position (to 10 µm) are one graph node (an export
//!    splits vertices at UV seams); triangles connect nodes into components.
//! 2. **Classify.** Leaf vertices come from the mesh's flags or the `_WIND.w` hint. An unflagged
//!    component is a **leaf cluster** when it is flat (the area-weighted tensor of its triangle
//!    normals has a second eigenvalue under 0.1 of its trace: a card or a flat leaf) or open (more
//!    than half its edges are boundary edges: crossed cards), and a **woody candidate** otherwise
//!    (a tube's normals turn around its axis and only its end rings are open).
//! 3. **Woody body.** The component with the root (the given ground point's nearest node, else the
//!    lowest node) is the woody body; other woody candidates whose lowest point is on the ground
//!    near it are further stems. A woody candidate that has a node inside an existing branch
//!    capsule (1.25 × radius + 2 mm) is a branch of that branch (a lateral tube whose base sits
//!    inside its parent, as plant exports and most hand-built plants are made); this repeats until
//!    nothing more attaches. A candidate that never attaches is a floating part and binds like a
//!    leaf cluster.
//! 4. **Level sets.** In each woody component, geodesic distance over the mesh graph from its seeds
//!    (the lowest ring at the ground, or the nodes inside the parent capsule) is cut into bands of
//!    a fixed step; each connected set of nodes in one band is a ring node at its centroid, linked
//!    to the ring below it (a Reeb-graph style skeleton, Lazarus and Verroust 1999).
//! 5. **Branches.** From the root ring the branch follows the child with the longest subtree; every
//!    other child starts a lateral (a lateral shorter than two section radii or 2.5 steps is
//!    absorbed into its parent). A lateral's base is the point of the parent's axis nearest its own
//!    initial axis (the joint lies on the parent's axis, not at the centroid of the ring inside it).
//!    Radii come from the nodes' distances to the local axis.
//! 6. **Budget.** Joints are thinned to the bone budget: collinear joints first (below 20°), then
//!    any, never leaving a bone longer than a quarter of a branch longer than 1 m (four segments per
//!    long branch); then short branches down to one bone; then the smallest terminal branches are
//!    pruned (their vertices go to the parent branch). Budgets 1–3 on a plant whose root branch is
//!    longer than 1 m are refused with [`PlantDynCookError::Input`] rather than dropping below four
//!    segments (spec 141 § 9.1, ADR-11749). The result keeps its joints
//!    (`RigBranches::fixed_joints`).
//! 7. **Hints.** With plant-export `_WIND` (layout 1) attributes, leaves come from `_WIND.w`, a
//!    branch's base snaps to its vertices' `_WIND_PIVOT` when it differs from its parent's, and at a
//!    split the child with the lower `_WIND.x` level continues the branch.
//!
//! Original code; the level-set skeleton follows the public descriptions cited in spec 141 § 17
//! (Lazarus and Verroust, "Level Set Diagrams of Polyhedral Objects", 1999).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use super::eigen::symmetric_eigen;
use super::skeleton::{RigBranch, RigBranches, VertexBranch, project, segment_dist2};
use super::{PlantDynCookError, PlantMeshInput, v3};

/// Plant-export wind attributes used as hints (`docs/formats/plant-wind.md`, layout 1).
#[derive(Clone, Copy, Debug)]
pub struct WindHints<'a> {
    /// `_WIND` per vertex.
    pub wind: &'a [[f32; 4]],
    /// `_WIND_PIVOT` per vertex.
    pub wind_pivot: &'a [[f32; 3]],
}

/// Auto-rig options.
#[derive(Clone, Copy, Debug)]
pub struct AutoRigOptions<'a> {
    /// The ground point (the lowest vertex cluster when `None`).
    pub root: Option<[f32; 3]>,
    /// The bone budget (1..=256).
    pub bone_budget: u32,
    /// Plant-export wind attributes, when the mesh carries layout 1.
    pub hints: Option<WindHints<'a>>,
}

impl Default for AutoRigOptions<'_> {
    fn default() -> Self {
        Self {
            root: None,
            bone_budget: regia_render::foliage_dynamics::DEFAULT_BONE_BUDGET,
            hints: None,
        }
    }
}

/// What the auto-rig found (spec 141 § 9.1 report).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AutoRigReport {
    /// Bones of the rig (one per segment between joints).
    pub bones: usize,
    /// Branches of the rig.
    pub branches: usize,
    /// Branches longer than 1 m.
    pub long_branches: usize,
    /// Segments before the budget thinning.
    pub segments_before_budget: usize,
    /// Branches pruned to meet the budget.
    pub pruned_branches: usize,
    /// Leaf clusters found (flat, open or flagged components), floating parts included.
    pub leaf_clusters: usize,
    /// Vertices in leaf clusters.
    pub leaf_vertices: usize,
    /// Woody components joined into the skeleton.
    pub woody_components: usize,
    /// Woody-looking components that touch no branch (bound like leaf clusters).
    pub floating_components: usize,
    /// The lowest point of each floating component (to find them in the mesh).
    pub floating_points: Vec<[f32; 3]>,
    /// Vertices no triangle uses (bound to the nearest bone).
    pub unbound_vertices: usize,
    /// The root point used.
    pub root: [f32; 3],
    /// The level-set step, meters.
    pub level_step_m: f64,
    /// The plant's height, meters.
    pub height_m: f64,
    /// The section radius at the root, meters.
    pub base_radius_m: f64,
    /// Whether plant-export `_WIND` hints were used.
    pub hints: bool,
}

/// The auto-rig's output: branches for [`super::build_rig`] and the report.
#[derive(Clone, Debug, PartialEq)]
pub struct AutoRig {
    /// The skeleton and vertex assignment (fixed joints).
    pub branches: RigBranches,
    /// The report.
    pub report: AutoRigReport,
}

/// Position quantum of the weld, meters.
const WELD_M: f64 = 1e-5;

/// Below this second eigenvalue of the normalized normal tensor a component is flat.
const FLAT_TENSOR: f64 = 0.1;

/// Above this boundary-edge fraction a component is an open card set.
const OPEN_BOUNDARY: f64 = 0.5;

/// A branch longer than this keeps four segments (spec 141 § 9.1 step 4).
const LONG_BRANCH_M: f64 = 1.0;

/// The welded mesh graph.
struct Graph {
    /// Node positions.
    pos: Vec<[f64; 3]>,
    /// Node of every vertex.
    node_of: Vec<usize>,
    /// Neighbours with edge lengths, sorted by node.
    adj: Vec<Vec<(usize, f64)>>,
    /// Leaf flag per node.
    leaf: Vec<bool>,
    /// Whether any triangle uses the node.
    used: Vec<bool>,
    /// Hint level per node (rounded `_WIND.x`), when hinted.
    level: Vec<Option<i64>>,
    /// Hint pivot per node, when hinted.
    pivot: Vec<Option<[f64; 3]>>,
}

fn find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

fn union(parent: &mut [usize], a: usize, b: usize) {
    let (ra, rb) = (find(parent, a), find(parent, b));
    if ra != rb {
        parent[ra.max(rb)] = ra.min(rb);
    }
}

/// Welds the mesh and builds the node graph. Returns the graph and the triangles as node triples.
fn build_graph(mesh: &PlantMeshInput, hints: Option<WindHints<'_>>) -> (Graph, Vec<[usize; 3]>) {
    let nv = mesh.positions.len();
    let mut key_node: BTreeMap<[i64; 3], usize> = BTreeMap::new();
    let mut pos = Vec::new();
    let mut node_of = Vec::with_capacity(nv);
    for p in &mesh.positions {
        let key = p.map(|x| (f64::from(x) / WELD_M).round() as i64);
        let n = *key_node.entry(key).or_insert_with(|| {
            pos.push(p.map(f64::from));
            pos.len() - 1
        });
        node_of.push(n);
    }
    let nn = pos.len();
    let mut leaf = vec![false; nn];
    let mut level = vec![None; nn];
    let mut pivot = vec![None; nn];
    for (v, &n) in node_of.iter().enumerate() {
        let hinted_leaf = hints.is_some_and(|h| h.wind.get(v).is_some_and(|w| w[3] > 0.5));
        if mesh.leaf.get(v).copied().unwrap_or(false) || hinted_leaf {
            leaf[n] = true;
        }
        if let Some(h) = hints {
            if level[n].is_none()
                && let Some(w) = h.wind.get(v)
            {
                level[n] = Some(f64::from(w[0]).round() as i64);
            }
            if pivot[n].is_none()
                && let Some(p) = h.wind_pivot.get(v)
            {
                pivot[n] = Some(p.map(f64::from));
            }
        }
    }
    let mut tris = Vec::with_capacity(mesh.indices.len() / 3);
    let mut edges: Vec<(usize, usize)> = Vec::new();
    let mut used = vec![false; nn];
    for t in mesh.indices.as_chunks::<3>().0 {
        let [a, b, c] = t.map(|i| i as usize);
        if a >= nv || b >= nv || c >= nv {
            continue;
        }
        let [a, b, c] = [node_of[a], node_of[b], node_of[c]];
        if a == b || b == c || a == c {
            continue;
        }
        tris.push([a, b, c]);
        for n in [a, b, c] {
            used[n] = true;
        }
        for (x, y) in [(a, b), (b, c), (c, a)] {
            edges.push((x.min(y), x.max(y)));
        }
    }
    edges.sort_unstable();
    edges.dedup();
    let mut adj = vec![Vec::new(); nn];
    for &(x, y) in &edges {
        // Edges between leaf and bark nodes do not carry the geodesic.
        if leaf[x] != leaf[y] {
            continue;
        }
        let l = v3::len(v3::sub(pos[x], pos[y]));
        adj[x].push((y, l));
        adj[y].push((x, l));
    }
    for list in &mut adj {
        list.sort_by_key(|e| e.0);
    }
    (
        Graph {
            pos,
            node_of,
            adj,
            leaf,
            used,
            level,
            pivot,
        },
        tris,
    )
}

/// One connected component of the welded mesh.
struct Component {
    /// Nodes, ascending.
    nodes: Vec<usize>,
    /// Leaf, flat or open: a leaf cluster.
    leaf: bool,
    /// Lowest node (min y, then index).
    lowest: usize,
    /// Bounding box.
    min: [f64; 3],
    max: [f64; 3],
    /// Open boundary loops (node lists), for a tube its end rings.
    loops: Vec<Vec<usize>>,
}

/// Components over same-class triangles, with their classification.
fn components(g: &Graph, tris: &[[usize; 3]]) -> (Vec<Component>, Vec<usize>) {
    let nn = g.pos.len();
    let mut parent: Vec<usize> = (0..nn).collect();
    for t in tris {
        let [a, b, c] = *t;
        if g.leaf[a] == g.leaf[b] && g.leaf[b] == g.leaf[c] {
            union(&mut parent, a, b);
            union(&mut parent, b, c);
        }
    }
    let mut by_root: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (n, &used) in g.used.iter().enumerate() {
        if used {
            let r = find(&mut parent, n);
            by_root.entry(r).or_default().push(n);
        }
    }
    let mut comp_of = vec![usize::MAX; nn];
    let mut comps: Vec<Component> = Vec::with_capacity(by_root.len());
    for nodes in by_root.into_values() {
        let c = comps.len();
        let mut min = [f64::INFINITY; 3];
        let mut max = [f64::NEG_INFINITY; 3];
        let mut lowest = nodes[0];
        for &n in &nodes {
            comp_of[n] = c;
            for (k, x) in g.pos[n].iter().enumerate() {
                min[k] = min[k].min(*x);
                max[k] = max[k].max(*x);
            }
            if g.pos[n][1] < g.pos[lowest][1] {
                lowest = n;
            }
        }
        let flagged = nodes.iter().filter(|&&n| g.leaf[n]).count() * 2 > nodes.len();
        comps.push(Component {
            nodes,
            leaf: flagged,
            lowest,
            min,
            max,
            loops: Vec::new(),
        });
    }
    // Shape: the normal tensor and the boundary-edge fraction of each unflagged component.
    let nc = comps.len();
    let mut tensor = vec![[0.0f64; 9]; nc];
    let mut edge_use: BTreeMap<(usize, usize), u32> = BTreeMap::new();
    for t in tris {
        let [a, b, c] = *t;
        let ci = comp_of[a];
        if ci == usize::MAX || comp_of[b] != ci || comp_of[c] != ci || comps[ci].leaf {
            continue;
        }
        let n = v3::cross(v3::sub(g.pos[b], g.pos[a]), v3::sub(g.pos[c], g.pos[a]));
        let twice = v3::len(n);
        if twice > 0.0 {
            let u = v3::scale(n, 1.0 / twice);
            let w = 0.5 * twice;
            for (r, ur) in u.iter().enumerate() {
                for (s, us) in u.iter().enumerate() {
                    tensor[ci][r * 3 + s] += w * ur * us;
                }
            }
        }
        for (x, y) in [(a, b), (b, c), (c, a)] {
            *edge_use.entry((x.min(y), x.max(y))).or_insert(0) += 1;
        }
    }
    let mut boundary = vec![(0usize, 0usize); nc];
    let mut open_uf: BTreeMap<usize, usize> = BTreeMap::new();
    let mut open_edges: Vec<(usize, usize)> = Vec::new();
    for (&(x, y), &count) in &edge_use {
        let ci = comp_of[x];
        boundary[ci].1 += 1;
        if count == 1 {
            boundary[ci].0 += 1;
            open_edges.push((x, y));
            open_uf.entry(x).or_insert(x);
            open_uf.entry(y).or_insert(y);
        }
    }
    // Open loops: boundary nodes joined by boundary edges.
    fn root_of(m: &mut BTreeMap<usize, usize>, mut x: usize) -> usize {
        while let Some(&p) = m.get(&x) {
            if p == x {
                break;
            }
            let gp = m.get(&p).copied().unwrap_or(p);
            m.insert(x, gp);
            x = p;
        }
        x
    }
    for &(x, y) in &open_edges {
        let (rx, ry) = (root_of(&mut open_uf, x), root_of(&mut open_uf, y));
        if rx != ry {
            open_uf.insert(rx.max(ry), rx.min(ry));
        }
    }
    let keys: Vec<usize> = open_uf.keys().copied().collect();
    let mut loops: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for n in keys {
        let r = root_of(&mut open_uf, n);
        loops.entry(r).or_default().push(n);
    }
    for nodes in loops.into_values() {
        let ci = comp_of[nodes[0]];
        comps[ci].loops.push(nodes);
    }
    for (ci, comp) in comps.iter_mut().enumerate() {
        if comp.leaf {
            continue;
        }
        let t = &tensor[ci];
        let trace = t[0] + t[4] + t[8];
        let flat = if trace > 0.0 {
            let norm: Vec<f64> = t.iter().map(|x| x / trace).collect();
            match symmetric_eigen(&norm, 3) {
                Ok(e) => e.values[1] < FLAT_TENSOR,
                Err(_) => true,
            }
        } else {
            true
        };
        let (open, total) = boundary[ci];
        let open = total == 0 || open as f64 > OPEN_BOUNDARY * total as f64;
        comp.leaf = flat || open;
    }
    (comps, comp_of)
}

/// Geodesic distance from `seeds` over the nodes of one component (Dijkstra, ties by node).
fn geodesic(g: &Graph, comp_of: &[usize], comp: usize, seeds: &[usize]) -> BTreeMap<usize, f64> {
    let mut dist: BTreeMap<usize, f64> = BTreeMap::new();
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::new();
    for &s in seeds {
        dist.insert(s, 0.0);
        heap.push(Reverse((0.0f64.to_bits(), s)));
    }
    while let Some(Reverse((bits, n))) = heap.pop() {
        let d = f64::from_bits(bits);
        if dist.get(&n).is_some_and(|&best| d > best) {
            continue;
        }
        for &(m, l) in &g.adj[n] {
            if comp_of[m] != comp {
                continue;
            }
            let nd = d + l;
            if dist.get(&m).is_none_or(|&best| nd < best) {
                dist.insert(m, nd);
                heap.push(Reverse((nd.to_bits(), m)));
            }
        }
    }
    dist
}

/// A branch under construction.
#[derive(Clone, Debug)]
struct Branch {
    points: Vec<[f64; 3]>,
    radii: Vec<f64>,
    parent: Option<usize>,
    level: Option<u32>,
    /// The dominant hint pivot of its nodes.
    pivot: Option<[f64; 3]>,
}

/// A skeleton segment for the attach and leaf tests.
#[derive(Clone, Copy)]
struct Segment {
    a: [f64; 3],
    b: [f64; 3],
    radius: f64,
    branch: usize,
}

impl Segment {
    fn dist(&self, p: [f64; 3]) -> f64 {
        segment_dist2(self.a, self.b, p).sqrt()
    }
    fn near_box(&self, min: [f64; 3], max: [f64; 3], pad: f64) -> bool {
        let r = 1.25 * self.radius + pad;
        (0..3).all(|k| self.a[k].min(self.b[k]) - r <= max[k] && self.a[k].max(self.b[k]) + r >= min[k])
    }
}

/// The most common value of a node attribute over `nodes` (ties: the smallest).
fn dominant<T: Copy + Ord>(nodes: &[usize], value: impl Fn(usize) -> Option<T>) -> Option<T> {
    let mut counts: BTreeMap<T, usize> = BTreeMap::new();
    for &n in nodes {
        if let Some(v) = value(n) {
            *counts.entry(v).or_insert(0) += 1;
        }
    }
    let best = counts.values().copied().max()?;
    counts.into_iter().find(|(_, c)| *c == best).map(|(v, _)| v)
}

fn pivot_key(p: [f64; 3]) -> [i64; 3] {
    p.map(|x| (x / WELD_M).round() as i64)
}

/// The point of polyline `pts` nearest the line through `o` along `d` (unit), searched only on
/// segments whose nearest point lies within `reach` of `near`: `(point, line distance)`.
fn nearest_on_polyline_to_line(
    pts: &[[f64; 3]],
    o: [f64; 3],
    d: [f64; 3],
    near: [f64; 3],
    reach: f64,
) -> Option<([f64; 3], f64)> {
    let mut best: Option<([f64; 3], f64)> = None;
    for w in pts.windows(2) {
        let e = v3::sub(w[1], w[0]);
        let ee = v3::dot(e, e);
        if ee <= 0.0 {
            continue;
        }
        // Minimize |w0 + s e − (o + t d)| over s ∈ [0, 1], t free.
        let r = v3::sub(w[0], o);
        let ed = v3::dot(e, d);
        let denom = ee - ed * ed;
        let s = if denom > 1e-12 {
            ((v3::dot(r, d) * ed - v3::dot(r, e)) / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let q = v3::add(w[0], v3::scale(e, s));
        let t = v3::dot(v3::sub(q, o), d);
        let on_line = v3::add(o, v3::scale(d, t));
        let dist = v3::len(v3::sub(q, on_line));
        if v3::len(v3::sub(q, near)) > reach {
            continue;
        }
        if best.is_none_or(|(_, bd)| dist < bd) {
            best = Some((q, dist));
        }
    }
    best
}

/// The working state of one auto-rig run.
struct Rig<'g> {
    g: &'g Graph,
    comp_of: &'g [usize],
    step: f64,
    branches: Vec<Branch>,
    /// Branch of every node (woody nodes only).
    node_branch: BTreeMap<usize, usize>,
    segments: Vec<Segment>,
    hinted: bool,
}

impl Rig<'_> {
    /// Skeletonizes one woody component from `seeds`. `parent` is the branch it grows from
    /// (`None` for the woody body's root). Returns the component's first branch.
    fn skeletonize(
        &mut self,
        comp: usize,
        seeds: &[usize],
        parent: Option<usize>,
        base: Option<[f64; 3]>,
    ) -> usize {
        let g = self.g;
        let dist = geodesic(g, self.comp_of, comp, seeds);
        // Band groups: nodes of one band joined by an edge inside the band.
        let nodes: Vec<usize> = dist.keys().copied().collect();
        let index: BTreeMap<usize, usize> = nodes.iter().enumerate().map(|(i, &n)| (n, i)).collect();
        let band: Vec<i64> = nodes
            .iter()
            .map(|n| (dist[n] / self.step).floor() as i64)
            .collect();
        let mut uf: Vec<usize> = (0..nodes.len()).collect();
        for (i, &n) in nodes.iter().enumerate() {
            for &(m, _) in &g.adj[n] {
                if let Some(&j) = index.get(&m)
                    && band[i] == band[j]
                {
                    union(&mut uf, i, j);
                }
            }
        }
        let mut group_of_root: BTreeMap<usize, usize> = BTreeMap::new();
        let mut group_nodes: Vec<Vec<usize>> = Vec::new();
        let mut group_band: Vec<i64> = Vec::new();
        let mut group_of = vec![0usize; nodes.len()];
        for (i, (&node, slot)) in nodes.iter().zip(group_of.iter_mut()).enumerate() {
            let r = find(&mut uf, i);
            let gi = *group_of_root.entry(r).or_insert_with(|| {
                group_nodes.push(Vec::new());
                group_band.push(band[i]);
                group_nodes.len() - 1
            });
            group_nodes[gi].push(node);
            *slot = gi;
        }
        let ng = group_nodes.len();
        // Parent of each group: the linked group in the highest lower band (most links, then id).
        let mut links: Vec<BTreeMap<usize, usize>> = vec![BTreeMap::new(); ng];
        for (i, &n) in nodes.iter().enumerate() {
            for &(m, _) in &g.adj[n] {
                if let Some(&j) = index.get(&m)
                    && band[j] < band[i]
                {
                    *links[group_of[i]].entry(group_of[j]).or_insert(0) += 1;
                }
            }
        }
        let mut gparent: Vec<Option<usize>> = vec![None; ng];
        for (gi, l) in links.iter().enumerate() {
            gparent[gi] = l
                .iter()
                .max_by(|a, b| {
                    group_band[*a.0]
                        .cmp(&group_band[*b.0])
                        .then(a.1.cmp(b.1))
                        .then(b.0.cmp(a.0))
                })
                .map(|(&p, _)| p);
        }
        let centroid = |gi: usize| -> [f64; 3] {
            let mut c = [0.0; 3];
            for &n in &group_nodes[gi] {
                c = v3::add(c, g.pos[n]);
            }
            v3::scale(c, 1.0 / group_nodes[gi].len() as f64)
        };
        let cpos: Vec<[f64; 3]> = (0..ng).map(centroid).collect();
        // Groups without a parent: the first (lowest band, then id) is the root, the others hang
        // from it (separate seed patches of one component).
        let mut orphans: Vec<usize> = (0..ng).filter(|&gi| gparent[gi].is_none()).collect();
        orphans.sort_by(|&a, &b| group_band[a].cmp(&group_band[b]).then(a.cmp(&b)));
        let root_group = orphans[0];
        for &o in &orphans[1..] {
            gparent[o] = Some(root_group);
        }
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); ng];
        for (gi, p) in gparent.iter().enumerate() {
            if let Some(p) = *p {
                children[p].push(gi);
            }
        }
        // Subtree length, children before parents (bands descending).
        let mut order: Vec<usize> = (0..ng).collect();
        order.sort_by(|&a, &b| group_band[b].cmp(&group_band[a]).then(b.cmp(&a)));
        let mut sub_len = vec![0.0f64; ng];
        for &gi in &order {
            let best = children[gi]
                .iter()
                .map(|&c| sub_len[c] + v3::len(v3::sub(cpos[c], cpos[gi])))
                .fold(0.0f64, f64::max);
            sub_len[gi] = best;
        }
        let ring_radius = |gi: usize, dir: [f64; 3]| -> f64 {
            let c = cpos[gi];
            let sum: f64 = group_nodes[gi]
                .iter()
                .map(|&n| {
                    let r = v3::sub(g.pos[n], c);
                    v3::len(v3::sub(r, v3::scale(dir, v3::dot(r, dir))))
                })
                .sum();
            sum / group_nodes[gi].len() as f64
        };
        let level_of = |gi: usize| dominant(&group_nodes[gi], |n| g.level[n]);
        let pivot_of = |nodes: &[usize]| dominant(nodes, |n| g.pivot[n].map(pivot_key));
        // Walk the group tree into branches (depth first, children in id order).
        let first_branch = self.branches.len();
        let mut stack: Vec<(usize, Option<usize>, Option<usize>)> = vec![(root_group, parent, None)];
        while let Some((start, parent_branch, junction)) = stack.pop() {
            let b = self.branches.len();
            let mut chain = vec![start];
            let mut cur = start;
            loop {
                let mut kids: Vec<usize> = children[cur].clone();
                kids.sort_unstable();
                if kids.is_empty() {
                    break;
                }
                let main = *kids
                    .iter()
                    .max_by(|&&a, &&b2| {
                        let hint = |c: usize| -> (u8, std::cmp::Reverse<i64>) {
                            if self.hinted {
                                match level_of(c) {
                                    Some(l) => (1, std::cmp::Reverse(l)),
                                    None => (0, std::cmp::Reverse(0)),
                                }
                            } else {
                                (0, std::cmp::Reverse(0))
                            }
                        };
                        hint(a)
                            .cmp(&hint(b2))
                            .then(sub_len[a].total_cmp(&sub_len[b2]))
                            .then(b2.cmp(&a))
                    })
                    .unwrap_or(&kids[0]);
                for &k in kids.iter().rev() {
                    if k == main {
                        continue;
                    }
                    let reach = sub_len[k] + v3::len(v3::sub(cpos[k], cpos[cur]));
                    let r_here = ring_radius(cur, [0.0, 1.0, 0.0]);
                    if reach < (2.0 * r_here).max(2.5 * self.step) {
                        // Absorbed: the whole subtree joins this branch.
                        let mut sub = vec![k];
                        while let Some(s) = sub.pop() {
                            group_nodes_into(&mut self.node_branch, &group_nodes[s], b);
                            sub.extend(children[s].iter().copied());
                        }
                        continue;
                    }
                    stack.push((k, Some(b), Some(cur)));
                }
                chain.push(main);
                cur = main;
            }
            // Points: the junction (laterals), then the chain's ring centroids.
            let mut pts: Vec<[f64; 3]> = Vec::with_capacity(chain.len() + 1);
            let mut grp: Vec<usize> = Vec::with_capacity(chain.len() + 1);
            if let Some(j) = junction {
                pts.push(cpos[j]);
                grp.push(j);
            }
            for &c in &chain {
                pts.push(cpos[c]);
                grp.push(c);
                group_nodes_into(&mut self.node_branch, &group_nodes[c], b);
            }
            smooth(&mut pts);
            let n = pts.len();
            let mut radii: Vec<f64> = (0..n)
                .map(|i| {
                    let a = pts[i.saturating_sub(1)];
                    let c = pts[(i + 1).min(n - 1)];
                    let dir = v3::normalize(v3::sub(c, a));
                    let dir = if v3::len(dir) > 0.0 { dir } else { [0.0, 1.0, 0.0] };
                    ring_radius(grp[i], dir)
                })
                .collect();
            if junction.is_some() && n > 1 {
                radii[0] = radii[1];
            }
            if pts.len() < 2
                && let Some(p) = parent_branch
            {
                // A part shorter than one step: it joins its parent branch.
                for v in self.node_branch.values_mut() {
                    if *v == b {
                        *v = p;
                    }
                }
                continue;
            }
            let branch_nodes: Vec<usize> = chain
                .iter()
                .flat_map(|&c| group_nodes[c].iter().copied())
                .collect();
            let pivot = pivot_of(&branch_nodes).map(|k| k.map(|x| x as f64 * WELD_M));
            let level = dominant(&branch_nodes, |n| g.level[n]).map(|l| l.clamp(0, 3) as u32);
            self.branches.push(Branch {
                points: pts,
                radii,
                parent: parent_branch,
                level,
                pivot,
            });
            // The component's own base (a ground stem), else a branch's base on its parent's axis.
            self.place_base(b, if b == first_branch { base } else { None });
        }
        let added: Vec<usize> = (first_branch..self.branches.len()).collect();
        for b in added {
            let br = &self.branches[b];
            for (w, r) in br.points.windows(2).zip(br.radii.windows(2)) {
                self.segments.push(Segment {
                    a: w[0],
                    b: w[1],
                    radius: r[0].max(r[1]),
                    branch: b,
                });
            }
        }
        first_branch
    }

    /// Puts branch `b`'s first point on its parent's axis (the point of the parent polyline nearest
    /// `b`'s initial axis), or at `fixed`; with hints, at its pivot when that differs from its
    /// parent's.
    fn place_base(&mut self, b: usize, fixed: Option<[f64; 3]>) {
        let Some(p) = self.branches[b].parent else {
            return;
        };
        let pts = self.branches[b].points.clone();
        let parent_pts = self.branches[p].points.clone();
        let r_c = self.branches[b].radii.first().copied().unwrap_or(0.0);
        let r_p = self.branches[p].radii.iter().copied().fold(0.0f64, f64::max);
        let mut base = fixed.unwrap_or(pts[0]);
        if fixed.is_none() && pts.len() >= 2 {
            let a = pts[1.min(pts.len() - 1)];
            let far = pts[(pts.len() - 1).min(4)];
            let (o, d) = if v3::len(v3::sub(far, a)) > 1e-9 {
                (a, v3::normalize(v3::sub(far, a)))
            } else {
                (pts[0], v3::normalize(v3::sub(pts[1], pts[0])))
            };
            let reach = 2.0 * (r_p + r_c) + 2.0 * self.step;
            if let Some((q, _)) = nearest_on_polyline_to_line(&parent_pts, o, d, pts[0], reach) {
                base = q;
            }
        }
        if self.hinted
            && let Some(pv) = self.branches[b].pivot
            && self.branches[p]
                .pivot
                .is_none_or(|pp| pivot_key(pp) != pivot_key(pv))
            && v3::len(v3::sub(pv, base)) <= 4.0 * (r_p + r_c) + 2.0 * self.step
        {
            base = pv;
        }
        let br = &mut self.branches[b];
        br.points[0] = base;
        // Drop points that fell behind the new base (inside the parent, before the axis).
        if br.points.len() > 2 {
            let last = br.points.len() - 1;
            let dir = v3::sub(br.points[last], base);
            let mut keep_p = vec![base];
            let mut keep_r = vec![br.radii[0]];
            for (i, (p, r)) in br.points.iter().zip(&br.radii).enumerate().skip(1) {
                let ahead = v3::dot(v3::sub(*p, base), dir) > 0.0;
                let far = v3::len(v3::sub(*p, base)) > 1e-6;
                if (ahead && far) || i == last {
                    keep_p.push(*p);
                    keep_r.push(*r);
                }
            }
            br.points = keep_p;
            br.radii = keep_r;
        }
    }
}

fn group_nodes_into(map: &mut BTreeMap<usize, usize>, nodes: &[usize], b: usize) {
    for &n in nodes {
        map.insert(n, b);
    }
}

/// Two passes of `¼ ½ ¼` smoothing of the interior points.
fn smooth(pts: &mut [[f64; 3]]) {
    let n = pts.len();
    if n < 3 {
        return;
    }
    for _ in 0..2 {
        let old = pts.to_vec();
        for i in 1..n - 1 {
            pts[i] = v3::add(
                v3::add(v3::scale(old[i - 1], 0.25), v3::scale(old[i], 0.5)),
                v3::scale(old[i + 1], 0.25),
            );
        }
    }
}

/// Runs the auto-rig (spec 141 § 9.1).
///
/// # Errors
///
/// [`PlantDynCookError::NoRig`] for a mesh without triangles; [`PlantDynCookError::NotAPlant`]
/// when no woody body is found (only flat or open parts); [`PlantDynCookError::Input`] for a bone
/// budget outside 1..=256, a budget too small to keep four segments on a branch longer than 1 m,
/// a non-finite root position, or hint arrays that do not match the vertex count.
pub fn auto_rig_mesh(
    mesh: &PlantMeshInput,
    options: &AutoRigOptions<'_>,
) -> Result<AutoRig, PlantDynCookError> {
    let _span = tracing::info_span!("plant_dynamics::auto_rig", vertices = mesh.positions.len()).entered();
    let budget = options.bone_budget as usize;
    if !(1..=regia_render::foliage_dynamics::MAX_PLANT_BONES).contains(&budget) {
        return Err(PlantDynCookError::Input(format!(
            "bone budget {budget} is outside 1..=256"
        )));
    }
    if let Some(root) = options.root
        && root.iter().any(|x| !x.is_finite())
    {
        return Err(PlantDynCookError::Input("root position must be finite".into()));
    }
    let nv = mesh.positions.len();
    if let Some(h) = options.hints
        && (h.wind.len() != nv || h.wind_pivot.len() != nv)
    {
        return Err(PlantDynCookError::Input(format!(
            "{nv} vertices but {} _WIND and {} _WIND_PIVOT values",
            h.wind.len(),
            h.wind_pivot.len()
        )));
    }
    if mesh.positions.iter().flatten().any(|x| !x.is_finite()) {
        return Err(PlantDynCookError::Input("a vertex position is not finite".into()));
    }
    let (g, tris) = build_graph(mesh, options.hints);
    if tris.is_empty() {
        return Err(PlantDynCookError::NoRig(
            "the mesh has no triangles to rig".into(),
        ));
    }
    let (comps, comp_of) = components(&g, &tris);
    // Plant extent.
    let (mut y_min, mut y_max) = (f64::INFINITY, f64::NEG_INFINITY);
    for (n, p) in g.pos.iter().enumerate() {
        if g.used[n] {
            y_min = y_min.min(p[1]);
            y_max = y_max.max(p[1]);
        }
    }
    let height = (y_max - y_min).max(1e-4);
    let step = (height / 96.0).clamp(0.002, 0.25);
    // The root component.
    let woody_nodes = (0..g.pos.len()).filter(|&n| g.used[n] && !comps[comp_of[n]].leaf);
    let root_node = match options.root {
        Some(r) => {
            let r = r.map(f64::from);
            woody_nodes.min_by(|&a, &b| {
                v3::len(v3::sub(g.pos[a], r))
                    .total_cmp(&v3::len(v3::sub(g.pos[b], r)))
                    .then(a.cmp(&b))
            })
        }
        None => woody_nodes.min_by(|&a, &b| g.pos[a][1].total_cmp(&g.pos[b][1]).then(a.cmp(&b))),
    };
    let Some(root_node) = root_node else {
        return Err(PlantDynCookError::NotAPlant(
            "no woody body: every part of the mesh is flat or open (leaf cards); a plant needs a stem".into(),
        ));
    };
    let ground_tol = (0.01 * height).max(0.005);
    // The woody body: the given root's part, else the largest woody part standing on the ground
    // (a thin stem may dip lower than the trunk beside it).
    let root_comp = if options.root.is_some() {
        comp_of[root_node]
    } else {
        let floor = g.pos[root_node][1] + 2.0 * ground_tol;
        comps
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.leaf && g.pos[c.lowest][1] <= floor)
            .max_by(|(a, ca), (b, cb)| ca.nodes.len().cmp(&cb.nodes.len()).then(b.cmp(a)))
            .map_or(comp_of[root_node], |(c, _)| c)
    };
    let lowest_cluster = |c: usize| -> Vec<usize> {
        let y0 = g.pos[comps[c].lowest][1];
        comps[c]
            .nodes
            .iter()
            .copied()
            .filter(|&n| g.pos[n][1] <= y0 + ground_tol)
            .collect()
    };
    let root_seeds = lowest_cluster(root_comp);
    let mut root_point = [0.0; 3];
    for &n in &root_seeds {
        root_point = v3::add(root_point, g.pos[n]);
    }
    root_point = v3::scale(root_point, 1.0 / root_seeds.len() as f64);
    root_point[1] = g.pos[comps[root_comp].lowest][1];
    if let Some(r) = options.root {
        root_point = r.map(f64::from);
    }
    let mut rig = Rig {
        g: &g,
        comp_of: &comp_of,
        step,
        branches: Vec::new(),
        node_branch: BTreeMap::new(),
        segments: Vec::new(),
        hinted: options.hints.is_some(),
    };
    let mut attached = vec![false; comps.len()];
    attached[root_comp] = true;
    rig.skeletonize(root_comp, &root_seeds, None, None);
    if rig.branches.is_empty() {
        return Err(PlantDynCookError::NotAPlant(
            "the woody body gives no branch".into(),
        ));
    }
    let mut woody = 1usize;
    // Further stems on the ground near the root.
    for (c, comp) in comps.iter().enumerate() {
        if attached[c] || comp.leaf {
            continue;
        }
        let low = g.pos[comp.lowest];
        let horiz = (low[0] - root_point[0]).hypot(low[2] - root_point[2]);
        if low[1] <= y_min + 2.0 * ground_tol && horiz <= 0.5 * height {
            attached[c] = true;
            woody += 1;
            let seeds = lowest_cluster(c);
            let mut base = [0.0; 3];
            for &n in &seeds {
                base = v3::add(base, g.pos[n]);
            }
            base = v3::scale(base, 1.0 / seeds.len() as f64);
            rig.skeletonize(c, &seeds, Some(0), Some(base));
        }
    }
    // Tubes inside existing branches, until nothing more attaches.
    let mut tested_upto = vec![0usize; comps.len()];
    loop {
        let seg_count = rig.segments.len();
        let mut found: Vec<(usize, usize, Vec<usize>)> = Vec::new();
        for (c, comp) in comps.iter().enumerate() {
            if attached[c] || comp.leaf {
                continue;
            }
            let mut best: Option<(f64, usize)> = None;
            for (si, seg) in rig.segments[tested_upto[c]..seg_count].iter().enumerate() {
                if !seg.near_box(comp.min, comp.max, 0.002) {
                    continue;
                }
                for &n in &comp.nodes {
                    let gap = seg.dist(g.pos[n]) - 1.25 * seg.radius;
                    if gap <= 0.002 && best.is_none_or(|(bg, _)| gap < bg) {
                        best = Some((gap, tested_upto[c] + si));
                    }
                }
            }
            tested_upto[c] = seg_count;
            if let Some((_, si)) = best {
                let seg = rig.segments[si];
                let parent_segs: Vec<Segment> = rig
                    .segments
                    .iter()
                    .copied()
                    .filter(|s| s.branch == seg.branch)
                    .collect();
                let seeds: Vec<usize> = comp
                    .nodes
                    .iter()
                    .copied()
                    .filter(|&n| {
                        parent_segs
                            .iter()
                            .any(|s| s.dist(g.pos[n]) - 1.25 * s.radius <= 0.002)
                    })
                    .collect();
                found.push((c, seg.branch, seeds));
            }
        }
        if found.is_empty() {
            // A woody part that touches no branch is a branch whose parent the mesh left out (an
            // export cuts a tube where it gets thinner than its mesh limit, and a lateral further
            // along it then floats): the nearest one within a quarter of the plant's height joins
            // the nearest branch, its joint at its own base (the open ring nearest the skeleton).
            let reach = 0.25 * height;
            let mut best: Option<(f64, usize, usize, usize)> = None;
            for (c, comp) in comps.iter().enumerate() {
                if attached[c] || comp.leaf {
                    continue;
                }
                for seg in &rig.segments {
                    if !seg.near_box(comp.min, comp.max, reach) {
                        continue;
                    }
                    for &n in &comp.nodes {
                        let gap = seg.dist(g.pos[n]) - seg.radius;
                        if gap <= reach && best.is_none_or(|(bg, bc, _, _)| (gap, c) < (bg, bc)) {
                            best = Some((gap, c, seg.branch, n));
                        }
                    }
                }
            }
            let Some((_, c, parent, near)) = best else {
                break;
            };
            let skeleton_dist = |p: [f64; 3]| {
                rig.segments
                    .iter()
                    .map(|s| s.dist(p))
                    .fold(f64::INFINITY, f64::min)
            };
            let base_loop = comps[c]
                .loops
                .iter()
                .map(|lp| {
                    let mut cen = [0.0; 3];
                    for &n in lp {
                        cen = v3::add(cen, g.pos[n]);
                    }
                    (skeleton_dist(v3::scale(cen, 1.0 / lp.len() as f64)), lp)
                })
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, lp)| lp.clone());
            let seeds = base_loop.unwrap_or_else(|| vec![near]);
            let mut base = [0.0; 3];
            for &n in &seeds {
                base = v3::add(base, g.pos[n]);
            }
            let base = v3::scale(base, 1.0 / seeds.len() as f64);
            attached[c] = true;
            woody += 1;
            rig.skeletonize(c, &seeds, Some(parent), Some(base));
            continue;
        }
        for (c, parent, seeds) in found {
            attached[c] = true;
            woody += 1;
            // A tube's open base ring inside the parent: its center is the joint (a branch tube
            // starts on its parent's axis). Capped tubes take the parent axis point nearest their axis.
            let parent_pts = rig.branches[parent].points.clone();
            let r_p = rig.branches[parent].radii.iter().copied().fold(0.0f64, f64::max);
            let base = comps[c]
                .loops
                .iter()
                .map(|lp| {
                    let mut cen = [0.0; 3];
                    for &n in lp {
                        cen = v3::add(cen, g.pos[n]);
                    }
                    let cen = v3::scale(cen, 1.0 / lp.len() as f64);
                    (project(&parent_pts, cen).1.sqrt(), cen)
                })
                .filter(|(d, _)| *d <= 1.25 * r_p + 0.002)
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, cen)| cen);
            rig.skeletonize(c, &seeds, Some(parent), base);
        }
    }
    // Leaf clusters and floating parts: each to the branch nearest its nearest node.
    let mut leaf_clusters = 0usize;
    let mut floating = 0usize;
    let mut floating_points = Vec::new();
    let mut leaf_vertices = 0usize;
    let mut node_leaf_branch: BTreeMap<usize, usize> = BTreeMap::new();
    for (c, comp) in comps.iter().enumerate() {
        if attached[c] {
            continue;
        }
        leaf_clusters += 1;
        if !comp.leaf {
            floating += 1;
            floating_points.push(g.pos[comp.lowest].map(|x| x as f32));
        }
        let mut best: Option<(f64, usize)> = None;
        let mut pad = 0.05 * height;
        // Widen the search until a segment is near (cheap boxes first).
        for _ in 0..8 {
            for seg in &rig.segments {
                if !seg.near_box(comp.min, comp.max, pad) {
                    continue;
                }
                for &n in &comp.nodes {
                    let d = seg.dist(g.pos[n]);
                    if best.is_none_or(|(bd, bb)| (d, seg.branch) < (bd, bb)) {
                        best = Some((d, seg.branch));
                    }
                }
            }
            if best.is_some() {
                break;
            }
            pad *= 4.0;
        }
        let branch = best.map_or(0, |(_, b)| b);
        for &n in &comp.nodes {
            node_leaf_branch.insert(n, branch);
        }
    }
    let base_radius = rig.branches[0].radii.first().copied().unwrap_or(0.0);
    let segments_before = rig
        .branches
        .iter()
        .map(|b| b.points.len().saturating_sub(1))
        .sum::<usize>();
    // The budget.
    let fitted = fit_budget(&rig.branches, budget)?;
    // Vertex assignment.
    let mut unbound = 0usize;
    let vertices: Vec<VertexBranch> = (0..nv)
        .map(|v| {
            let n = g.node_of[v];
            if let Some(&b) = node_leaf_branch.get(&n) {
                leaf_vertices += 1;
                return VertexBranch {
                    branch: fitted.remap[b],
                    leaf: true,
                };
            }
            match rig.node_branch.get(&n) {
                Some(&b) => VertexBranch {
                    branch: fitted.remap[b],
                    leaf: false,
                },
                None => {
                    unbound += 1;
                    VertexBranch {
                        branch: None,
                        leaf: false,
                    }
                }
            }
        })
        .collect();
    let branches = RigBranches {
        branches: fitted.branches,
        vertices,
        fixed_joints: true,
    };
    let bones = branches.branches.iter().map(|b| b.points.len() - 1).sum();
    let long_branches = branches
        .branches
        .iter()
        .filter(|b| polyline_len(&b.points) > LONG_BRANCH_M)
        .count();
    let report = AutoRigReport {
        bones,
        branches: branches.branches.len(),
        long_branches,
        segments_before_budget: segments_before,
        pruned_branches: fitted.pruned,
        leaf_clusters,
        leaf_vertices,
        woody_components: woody,
        floating_components: floating,
        floating_points,
        unbound_vertices: unbound,
        root: root_point.map(|x| x as f32),
        level_step_m: step,
        height_m: height,
        base_radius_m: base_radius,
        hints: options.hints.is_some(),
    };
    Ok(AutoRig { branches, report })
}

fn polyline_len(pts: &[[f64; 3]]) -> f64 {
    pts.windows(2).map(|w| v3::len(v3::sub(w[1], w[0]))).sum()
}

/// The budget fit's result: branches with their final joints, and the old → new branch map.
struct Fitted {
    branches: Vec<RigBranch>,
    /// New index of every old branch (a pruned branch maps to its nearest kept ancestor).
    remap: Vec<Option<usize>>,
    pruned: usize,
}

/// Arc lengths of a polyline's points.
fn arcs(pts: &[[f64; 3]]) -> Vec<f64> {
    let mut u = vec![0.0];
    let mut acc = 0.0;
    for w in pts.windows(2) {
        acc += v3::len(v3::sub(w[1], w[0]));
        u.push(acc);
    }
    u
}

/// The point and radius at arc length `u`.
fn at(pts: &[[f64; 3]], radii: &[f64], us: &[f64], u: f64) -> ([f64; 3], f64) {
    let last = pts.len() - 1;
    let i = us.partition_point(|x| *x <= u).clamp(1, last);
    let (u0, u1) = (us[i - 1], us[i]);
    let t = if u1 > u0 {
        ((u - u0) / (u1 - u0)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (
        v3::add(pts[i - 1], v3::scale(v3::sub(pts[i], pts[i - 1]), t)),
        radii[i - 1] + (radii[i] - radii[i - 1]) * t,
    )
}

/// Thins the joints to the budget (spec 141 § 9.1 step 4, ADR-11749): see the module docs.
fn fit_budget(branches: &[Branch], budget: usize) -> Result<Fitted, PlantDynCookError> {
    let nb = branches.len();
    // Clean polylines: drop repeated points; keep branches with two distinct points.
    let mut pts: Vec<Vec<[f64; 3]>> = Vec::with_capacity(nb);
    let mut rad: Vec<Vec<f64>> = Vec::with_capacity(nb);
    for b in branches {
        let mut p: Vec<[f64; 3]> = Vec::new();
        let mut r: Vec<f64> = Vec::new();
        for (i, q) in b.points.iter().enumerate() {
            if p.last().is_some_and(|l| v3::len(v3::sub(*l, *q)) < 1e-6) {
                continue;
            }
            p.push(*q);
            r.push(b.radii.get(i).copied().unwrap_or(0.0).max(1e-4));
        }
        if p.len() == 1 {
            let q = p[0];
            p.push(v3::add(q, [0.0, 1e-3, 0.0]));
            r.push(r[0]);
        }
        pts.push(p);
        rad.push(r);
    }
    let us: Vec<Vec<f64>> = pts.iter().map(|p| arcs(p)).collect();
    let total: Vec<f64> = us.iter().map(|u| u.last().copied().unwrap_or(0.0)).collect();
    // Breakpoints: points thinned to at least L/32 apart, then the quarter split.
    let mut breaks: Vec<Vec<f64>> = Vec::with_capacity(nb);
    for (b, u) in us.iter().enumerate() {
        let min_gap = total[b] / 32.0;
        let mut kept = vec![0.0];
        for &x in &u[1..u.len() - 1] {
            if x - kept[kept.len() - 1] >= min_gap && total[b] - x >= min_gap {
                kept.push(x);
            }
        }
        kept.push(total[b]);
        let quarter = 0.25 * total[b];
        let mut out = vec![0.0];
        for w in kept.windows(2) {
            let len = w[1] - w[0];
            let pieces = (len / quarter - 1e-9).ceil().max(1.0) as usize;
            for k in 1..=pieces {
                out.push(w[0] + len * k as f64 / pieces as f64);
            }
        }
        breaks.push(out);
    }
    let before: usize = breaks.iter().map(|b| b.len() - 1).sum();
    let mut alive = vec![true; nb];
    let mut count = before;
    let point = |b: usize, x: f64| at(&pts[b], &rad[b], &us[b], x).0;
    // Stage 1 (collinear) and 2 (any angle): the quarter rule holds; stage 3: short branches only,
    // down to one bone; stage 5: short branches only, refusing budgets that would violate the
    // four-segment floor on a branch longer than 1 m (spec 141 § 9.1, ADR-11749).
    for stage in [1u8, 2, 3] {
        while count > budget {
            let mut best: Option<(f64, usize, usize)> = None;
            for (b, br) in breaks.iter().enumerate() {
                if !alive[b] {
                    continue;
                }
                let limit = match stage {
                    1 | 2 => 0.25 * total[b] + 1e-9,
                    _ if total[b] <= LONG_BRANCH_M => f64::INFINITY,
                    _ => 0.25 * total[b] + 1e-9,
                };
                for i in 1..br.len().saturating_sub(1) {
                    let combined = br[i + 1] - br[i - 1];
                    if combined > limit {
                        continue;
                    }
                    if stage == 1 {
                        let (p0, p1, p2) = (point(b, br[i - 1]), point(b, br[i]), point(b, br[i + 1]));
                        let d1 = v3::normalize(v3::sub(p1, p0));
                        let d2 = v3::normalize(v3::sub(p2, p1));
                        if v3::dot(d1, d2) < 20f64.to_radians().cos() {
                            continue;
                        }
                    }
                    if best.is_none_or(|(c, _, _)| combined < c) {
                        best = Some((combined, b, i));
                    }
                }
            }
            let Some((_, b, i)) = best else {
                break;
            };
            breaks[b].remove(i);
            count -= 1;
        }
    }
    // Stage 3b: a long branch still above four segments (its joints too far apart to merge under
    // the quarter rule) becomes four equal quarters, shortest branch first.
    let mut long: Vec<usize> = (0..nb).filter(|&b| total[b] > LONG_BRANCH_M).collect();
    long.sort_by(|&a, &b| total[a].total_cmp(&total[b]).then(a.cmp(&b)));
    for b in long {
        if count <= budget {
            break;
        }
        if breaks[b].len() - 1 > 4 {
            count -= breaks[b].len() - 1 - 4;
            breaks[b] = (0..=4).map(|k| total[b] * k as f64 / 4.0).collect();
        }
    }
    // Stage 4: prune the smallest terminal branches (never the first).
    let mut pruned = 0usize;
    while count > budget {
        let has_child = |b: usize| (0..nb).any(|c| alive[c] && branches[c].parent == Some(b));
        let victim = (1..nb).filter(|&b| alive[b] && !has_child(b)).min_by(|&a, &b| {
            total[a]
                .total_cmp(&total[b])
                .then(rad[a][0].total_cmp(&rad[b][0]))
                .then(b.cmp(&a))
        });
        let Some(v) = victim else {
            break;
        };
        alive[v] = false;
        count -= breaks[v].len() - 1;
        pruned += 1;
    }
    // Stage 5: merge any remaining short branch (<= 1 m) down to one bone, never dropping a
    // branch longer than 1 m below four segments (spec 141 § 9.1, ADR-11749).
    while count > budget {
        let mut best: Option<(f64, usize, usize)> = None;
        for (b, br) in breaks.iter().enumerate() {
            if !alive[b] || total[b] > LONG_BRANCH_M {
                continue;
            }
            for i in 1..br.len().saturating_sub(1) {
                let combined = br[i + 1] - br[i - 1];
                if best.is_none_or(|(c, _, _)| combined < c) {
                    best = Some((combined, b, i));
                }
            }
        }
        let Some((_, b, i)) = best else {
            break;
        };
        breaks[b].remove(i);
        count -= 1;
    }
    if count > budget {
        return Err(PlantDynCookError::Input(format!(
            "bone budget {budget} is too small for a branch longer than {LONG_BRANCH_M:.0} m \
             (needs at least {count} bones to keep four segments)"
        )));
    }
    // Renumber the kept branches; a pruned branch maps to its nearest kept ancestor.
    let mut new_index = vec![None; nb];
    let mut out = Vec::new();
    for (b, slot) in new_index.iter_mut().enumerate() {
        if alive[b] {
            *slot = Some(out.len());
            let (points, radii): (Vec<_>, Vec<_>) =
                breaks[b].iter().map(|&x| at(&pts[b], &rad[b], &us[b], x)).unzip();
            out.push(RigBranch {
                points,
                radii,
                parent: None,
                level: branches[b].level,
            });
        }
    }
    let mut remap = vec![None; nb];
    for (b, slot) in remap.iter_mut().enumerate() {
        let mut cur = Some(b);
        while let Some(c) = cur {
            if alive[c] {
                *slot = new_index[c];
                break;
            }
            cur = branches[c].parent;
        }
    }
    for (b, branch) in branches.iter().enumerate() {
        if let Some(i) = new_index[b] {
            out[i].parent = branch.parent.and_then(|p| remap[p]);
        }
    }
    Ok(Fitted {
        branches: out,
        remap,
        pruned,
    })
}

/// The vertex assignment of an explicit (edited) skeleton over an auto-rigged mesh: leaf clusters
/// and floating parts as the auto-rig finds them (rigid, to the branch nearest them), every other
/// vertex to its nearest branch.
pub fn assign_vertices(
    mesh: &PlantMeshInput,
    branches: &RigBranches,
    hints: Option<WindHints<'_>>,
) -> Vec<VertexBranch> {
    let nv = mesh.positions.len();
    let (g, tris) = build_graph(mesh, hints);
    let (comps, comp_of) = components(&g, &tris);
    let mut out = vec![
        VertexBranch {
            branch: None,
            leaf: false
        };
        nv
    ];
    let mut comp_branch: BTreeMap<usize, usize> = BTreeMap::new();
    for (c, comp) in comps.iter().enumerate() {
        if !comp.leaf {
            continue;
        }
        let best = (0..branches.branches.len())
            .flat_map(|b| comp.nodes.iter().map(move |&n| (b, n)))
            .map(|(b, n)| (project(&branches.branches[b].points, g.pos[n]).1, b))
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        if let Some((_, b)) = best {
            comp_branch.insert(c, b);
        }
    }
    for (v, slot) in out.iter_mut().enumerate() {
        let n = g.node_of[v];
        let c = comp_of[n];
        if c != usize::MAX
            && let Some(&b) = comp_branch.get(&c)
        {
            *slot = VertexBranch {
                branch: Some(b),
                leaf: true,
            };
        }
    }
    out
}
