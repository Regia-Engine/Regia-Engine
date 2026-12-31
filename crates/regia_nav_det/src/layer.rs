// SPDX-License-Identifier: MPL-2.0

//! The tunnel nav layer: a graph on the sampled tunnel centerlines, joined to the surface grid at
//! the openings (portals).
//!
//! Node ids in a search: surface cells are `0..N` (N = grid width times height), tunnel nodes are
//! `N..N + M`. Edge costs use the same octile metric as the grid (tenths of a cell), so the grid's
//! octile heuristic stays admissible on the mixed graph.
//!
//! A host builds the layer once per map from its tunnel description ([`TunnelLayer::build`]) or
//! directly from walkable floor triangles ([`TunnelLayer::build_from_triangles`]), closes the
//! surface cells the layer's open cuts return (`NavGrid::with_closed_cells`), and passes the layer
//! to [`crate::search::plan_layered`] for the profiles that fit underground ([`layer_for`]).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use regia_detsim::float::{canonical, det_clamp, det_max, det_min};
use regia_detsim::math;
use regia_world_geom::compat::layout::PassageKind;
use regia_world_geom::compat::state::MapTunnels;
use serde::{Deserialize, Serialize};

use super::grid::{NavGrid, NavStatic, Profile, SHAPE_LIMIT_CM, meters_to_cm};

/// A body this close to a tunnel node (XZ, meters) can be on it.
pub const ATTACH_XZ_M: f32 = 14.0;
/// A body this close to a tunnel node's floor (Y, meters) can be on it.
pub const ATTACH_Y_M: f32 = 6.0;
/// Below the outdoor ground by this much is underground (not on the surface layer).
pub const UNDER_M: f32 = 3.0;
/// Extra cost (tenths of a cell) to pass a portal, so a route does not dip in and out.
pub const PORTAL_COST: u32 = 20;
/// Rock cover: a meter of tunnel costs this share (percent) of a meter of open, flat ground
/// ("shorter or safer"). The search heuristic is scaled by the same share where a tunnel layer
/// exists, so it stays admissible.
pub const TUNNEL_COST_PCT: u32 = 75;
/// A flanking route: tunnel meters cost this share (percent), so the route goes underground even
/// when the way through the tunnel is up to about half as long again as the open route.
pub const FLANK_COST_PCT: u32 = 20;
/// Surface cells this close to a ramp's open cut are closed on the surface layer (a drifting
/// hover hull needs the margin: one that strays into the trench drops in).
pub const CUT_MARGIN_M: f32 = 6.0;
/// Over a drawn mouth funnel (a baked ground patch, walkable) the cut keeps only this much beside
/// the ramp: the funnel slope is ground a body on foot or a hull can stand on and path across.
pub const FUNNEL_MARGIN_M: f32 = 1.0;
/// The ramp's footprint is closed on the surface up to this far short of the top edge; past
/// the top edge the ground is open. (A surface hull crossing the last meters of a ramp sideways
/// drops into the trench between its walls.)
pub const MOUTH_M: f32 = 1.0;
/// The closed shoulders beside the mouth reach this far past the top edge.
pub const SHOULDER_M: f32 = 7.0;
/// The closed shoulders beside the mouth are this wide.
pub const SHOULDER_WIDTH_M: f32 = 5.0;

/// The largest size class (index into `GridSettings::size_classes`) that fits a tunnel in the
/// `hover_ground_jet` preset: medium hulls and everything smaller go underground, the large class
/// goes round.
pub const PRESET_TUNNEL_SIZE_LIMIT: u8 = 1;

/// One tunnel node: a centerline sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TNode {
    /// World X (m).
    pub x: f32,
    /// Floor height (m).
    pub y: f32,
    /// World Z (m).
    pub z: f32,
    /// Index of the passage in the sampled layout.
    pub passage: u16,
    /// True on a ramp passage.
    pub ramp: bool,
    /// Half the passage width (m).
    pub half: f32,
    /// Mesh-layer level (0 surface, negative below). Single-system bakes leave every tunnel node at
    /// -1; a multi-level bake assigns per-node levels through [`TunnelLayer::set_levels`].
    pub level: i8,
}

/// The tunnel nav layer, with a dynamic closed set: a host closes nodes mid-match (for example
/// collapse rubble) and the search routes round them. The closed list is replaced whole, in sorted
/// order, so every peer in lockstep holds the same set.
///
/// The closed set sits behind a `Mutex` (interior mutability) so a host can close nodes on a layer
/// shared by grid clones (`Arc<TunnelLayer>`) without rebuilding the routing topology.
#[derive(Debug)]
pub struct TunnelLayer {
    /// The tunnel nodes, passage by passage in description order.
    pub nodes: Vec<TNode>,
    /// Neighbors with costs (tenths of a cell), ascending node id.
    pub adj: Vec<Vec<(u32, u32)>>,
    /// (tunnel node, surface cell) at each opening, ascending node id.
    pub portals: Vec<(u32, u32)>,
    /// Junction nodes (where passages join), for reports and tests.
    pub junctions: Vec<u32>,
    /// The grid's cell size (m) the costs were measured in.
    pub cell_m: f32,
    /// Sorted, deduplicated closed node ids, shared with the searches that read them.
    closed: Mutex<Arc<Vec<u32>>>,
}

impl Clone for TunnelLayer {
    fn clone(&self) -> Self {
        Self {
            nodes: self.nodes.clone(),
            adj: self.adj.clone(),
            portals: self.portals.clone(),
            junctions: self.junctions.clone(),
            cell_m: self.cell_m,
            closed: Mutex::new(self.closed_nodes()),
        }
    }
}

impl PartialEq for TunnelLayer {
    fn eq(&self, other: &Self) -> bool {
        self.nodes == other.nodes
            && self.adj == other.adj
            && self.portals == other.portals
            && self.junctions == other.junctions
            && self.cell_m == other.cell_m
            && self.closed() == other.closed()
    }
}

/// Octile distance between two world points in tenths of a cell (floored).
#[inline]
pub fn octile_m(cell_m: f32, ax: f32, az: f32, bx: f32, b_z: f32) -> u32 {
    let dx = (ax - bx).abs() / cell_m;
    let dz = (az - b_z).abs() / cell_m;
    let (lo, hi) = if dx < dz { (dx, dz) } else { (dz, dx) };
    (14.0 * lo + 10.0 * (hi - lo)) as u32
}

/// The tunnel layer `profile` may use: `layer` when the profile's size class is at most
/// `size_limit` (the source's rule: hulls up to the medium class and bodies on foot fit, the large
/// class does not; [`PRESET_TUNNEL_SIZE_LIMIT`] for the preset), else `None`.
pub fn layer_for<'a>(
    grid: &NavGrid,
    layer: Option<&'a TunnelLayer>,
    profile: Profile,
    size_limit: u8,
) -> Option<&'a TunnelLayer> {
    if grid.settings().profile(profile).size_class > size_limit {
        return None;
    }
    layer
}

impl TunnelLayer {
    /// The layer and the surface cells its open cuts close (1 = closed, one byte per grid cell).
    pub fn build(map: &MapTunnels, stat: &NavStatic) -> (TunnelLayer, Vec<u8>) {
        let cell_m = stat.cell_m;
        let stride = stat.width;
        let (w, h) = (stat.width as i64, stat.height as i64);
        let mut nodes: Vec<TNode> = Vec::new();
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for (pi, p) in map.sampled.passages.iter().enumerate() {
            let start = nodes.len();
            for s in &p.samples {
                nodes.push(TNode {
                    x: s.p[0],
                    y: s.p[1],
                    z: s.p[2],
                    passage: pi as u16,
                    ramp: p.kind == PassageKind::Ramp,
                    half: p.width_m * 0.5,
                    level: -1,
                });
            }
            ranges.push((start, nodes.len()));
        }
        let mut adj: Vec<Vec<(u32, u32)>> = vec![Vec::new(); nodes.len()];
        // Raw length cost; the search applies the tunnel share (TUNNEL_COST_PCT, or a flank's).
        let cost = |a: &TNode, b: &TNode| octile_m(cell_m, a.x, a.z, b.x, b.z).max(1);
        let link = |adj: &mut Vec<Vec<(u32, u32)>>, a: usize, b: usize, c: u32| {
            if a == b || adj[a].iter().any(|(n, _)| *n == b as u32) {
                return;
            }
            adj[a].push((b as u32, c));
            adj[b].push((a as u32, c));
        };
        for &(start, end) in &ranges {
            for i in start..end.saturating_sub(1) {
                let c = cost(&nodes[i], &nodes[i + 1]);
                link(&mut adj, i, i + 1, c);
            }
        }
        // Junctions: a passage end that opens into another passage joins its nearest node.
        let mut junctions = Vec::new();
        for (pi, p) in map.sampled.passages.iter().enumerate() {
            let (start, end) = ranges[pi];
            if end <= start {
                continue;
            }
            let is_top = map.layout.openings.iter().any(|o| o.ramp == p.id);
            let ends = [(start, p.cap_start), (end - 1, p.cap_end || is_top)];
            for (i, closed) in ends {
                if closed {
                    continue;
                }
                let me = nodes[i];
                let mut best: Option<(f32, usize)> = None;
                for (j, other) in nodes.iter().enumerate() {
                    if other.passage as usize == pi || (other.y - me.y).abs() > 4.0 {
                        continue;
                    }
                    let dx = other.x - me.x;
                    let dz = other.z - me.z;
                    let d = dx * dx + dz * dz;
                    if d <= 15.0 * 15.0 && best.is_none_or(|(bd, bj)| d < bd || (d == bd && j < bj)) {
                        best = Some((d, j));
                    }
                }
                if let Some((_, j)) = best {
                    let c = cost(&nodes[i], &nodes[j]);
                    link(&mut adj, i, j, c);
                    junctions.push(j as u32);
                }
            }
        }
        for row in &mut adj {
            row.sort_unstable();
        }
        junctions.sort_unstable();
        junctions.dedup();
        let cell_of = |x: f32, z: f32| -> u32 {
            let fx = ((x - stat.origin_x) / cell_m + 0.5).floor() as i64;
            let fz = ((z - stat.origin_z) / cell_m + 0.5).floor() as i64;
            let cx = fx.clamp(0, w - 1) as usize;
            let cz = fz.clamp(0, h - 1) as usize;
            (cz * stride + cx) as u32
        };
        let mut portals = Vec::new();
        for o in &map.layout.openings {
            let Some(pi) = map.sampled.passages.iter().position(|p| p.id == o.ramp) else {
                continue;
            };
            let (start, end) = ranges[pi];
            if end <= start {
                continue;
            }
            // The surface cell just past the top, along the ramp.
            let top = nodes[end - 1];
            let below = nodes[end.saturating_sub(2).max(start)];
            let (dx, dz) = (top.x - below.x, top.z - below.z);
            let len = det_max(math::sqrt(dx * dx + dz * dz), 1e-3);
            let cell = cell_of(top.x + dx / len * cell_m, top.z + dz / len * cell_m);
            portals.push(((end - 1) as u32, cell));
        }
        portals.sort_unstable();
        // Open cuts: surface cells over an uncovered ramp section, except at the mouth.
        let mut cut = vec![0u8; stat.width * stat.height];
        for (pi, p) in map.sampled.passages.iter().enumerate() {
            if p.kind != PassageKind::Ramp {
                continue;
            }
            let top = p.samples.last().map(|s| s.p).unwrap_or([0.0; 3]);
            let below = p
                .samples
                .get(p.samples.len().saturating_sub(2))
                .map(|s| s.p)
                .unwrap_or(top);
            let (ux, uz) = {
                let (dx, dz) = (top[0] - below[0], top[2] - below[2]);
                let l = det_max(math::sqrt(dx * dx + dz * dz), 1e-3);
                (dx / l, dz / l)
            };
            let half = p.width_m * 0.5 + CUT_MARGIN_M;
            for k in 0..p.samples.len().saturating_sub(1) {
                if p.covered.get(k).copied().unwrap_or(true) {
                    continue;
                }
                let a = p.samples[k].p;
                let b = p.samples[k + 1].p;
                let (x0, x1) = (det_min(a[0], b[0]) - half, det_max(a[0], b[0]) + half);
                let (z0, z1) = (det_min(a[2], b[2]) - half, det_max(a[2], b[2]) + half);
                let c0 = cell_of(x0, z0) as usize;
                let c1 = cell_of(x1, z1) as usize;
                let (cx0, cz0, cx1, cz1) = (c0 % stride, c0 / stride, c1 % stride, c1 / stride);
                for cz in cz0..=cz1 {
                    for cx in cx0..=cx1 {
                        let wx = stat.origin_x + cx as f32 * cell_m;
                        let wz = stat.origin_z + cz as f32 * cell_m;
                        let abx = b[0] - a[0];
                        let abz = b[2] - a[2];
                        let l2 = abx * abx + abz * abz;
                        let t = if l2 < 1e-6 {
                            0.0
                        } else {
                            det_clamp(((wx - a[0]) * abx + (wz - a[2]) * abz) / l2, 0.0, 1.0)
                        };
                        let qx = a[0] + abx * t - wx;
                        let qz = a[2] + abz * t - wz;
                        if qx * qx + qz * qz > half * half {
                            continue;
                        }
                        let near = p.width_m * 0.5 + FUNNEL_MARGIN_M;
                        if stat.lowered.get(cz * stride + cx).copied().unwrap_or(0) != 0
                            && qx * qx + qz * qz > near * near
                        {
                            continue;
                        }
                        // Past the top edge (less MOUTH_M) the ground stays open.
                        if (wx - top[0]) * ux + (wz - top[2]) * uz > -MOUTH_M {
                            continue;
                        }
                        cut[cz * stride + cx] = 1;
                    }
                }
            }
            // Shoulders: beside the mouth lane, out to SHOULDER_M past the top edge, so a route
            // that crosses the mouth sideways passes well clear of the trench's last meters.
            let lane = p.width_m * 0.5;
            let reach = lane + SHOULDER_WIDTH_M;
            let r = reach + SHOULDER_M + cell_m;
            let c0 = cell_of(top[0] - r, top[2] - r) as usize;
            let c1 = cell_of(top[0] + r, top[2] + r) as usize;
            let (cx0, cz0, cx1, cz1) = (c0 % stride, c0 / stride, c1 % stride, c1 / stride);
            for cz in cz0..=cz1 {
                for cx in cx0..=cx1 {
                    let wx = stat.origin_x + cx as f32 * cell_m - top[0];
                    let wz = stat.origin_z + cz as f32 * cell_m - top[2];
                    let along = wx * ux + wz * uz;
                    let lateral = (wx * -uz + wz * ux).abs();
                    if (-MOUTH_M..=SHOULDER_M).contains(&along)
                        && lateral > lane - 1.0
                        && lateral <= reach
                        && stat.lowered.get(cz * stride + cx).copied().unwrap_or(0) == 0
                    {
                        cut[cz * stride + cx] = 1;
                    }
                }
            }
            let _ = pi;
        }
        // The portal cells themselves stay open.
        for (_, cell) in &portals {
            cut[*cell as usize] = 0;
        }
        (
            TunnelLayer {
                nodes,
                adj,
                portals,
                junctions,
                cell_m,
                closed: Mutex::new(Arc::new(Vec::new())),
            },
            cut,
        )
    }

    /// Sorted closed node ids, cloned out.
    pub fn closed(&self) -> Vec<u32> {
        self.closed_nodes().to_vec()
    }

    /// The closed set as one immutable snapshot, so a cache key and the searches it covers read
    /// the same closures while a host replaces the set.
    pub(crate) fn closed_nodes(&self) -> Arc<Vec<u32>> {
        Arc::clone(&self.closed.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// True when `node` is closed: the search never enters, leaves or passes through it.
    pub fn is_closed(&self, node: u32) -> bool {
        self.closed_nodes().binary_search(&node).is_ok()
    }

    /// Replace the closed set (sorted, deduped). A host passes its whole current list here after
    /// every change (a collapse, a clearing).
    pub fn set_closed(&self, mut ids: Vec<u32>) {
        ids.sort_unstable();
        ids.dedup();
        *self.closed.lock().unwrap_or_else(|p| p.into_inner()) = Arc::new(ids);
    }

    /// Assign per-node mesh-layer levels (a multi-level bake). Unknown ids are ignored; the vec
    /// stays ascending for determinism.
    pub fn set_levels(&mut self, levels: &[(u32, i8)]) {
        for &(id, level) in levels {
            if let Some(n) = self.nodes.get_mut(id as usize) {
                n.level = level;
            }
        }
    }

    /// Tunnel node count.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// True without tunnel nodes.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The tunnel node a body at `pos` stands on, if it is underground (or on a ramp below the
    /// surface). `surface_y` is the outdoor ground under it.
    pub fn locate(&self, pos: [f32; 3], surface_y: f32) -> Option<u32> {
        let deep = pos[1] <= surface_y - UNDER_M;
        let mut best: Option<(f32, u32)> = None;
        for (i, n) in self.nodes.iter().enumerate() {
            let dx = n.x - pos[0];
            let dz = n.z - pos[2];
            let d = dx * dx + dz * dz;
            // On a ramp (open cut included) a body is on the tunnel layer when it is on the ramp's
            // floor; elsewhere only when it is below the outdoor ground.
            let fits = if n.ramp {
                d <= (n.half + 1.0) * (n.half + 1.0) && (pos[1] - n.y).abs() <= 3.0
            } else {
                deep && d <= ATTACH_XZ_M * ATTACH_XZ_M && (pos[1] - n.y).abs() <= ATTACH_Y_M
            };
            if !fits {
                continue;
            }
            if best.is_none_or(|(bd, bi)| d < bd || (d == bd && (i as u32) < bi)) {
                best = Some((d, i as u32));
            }
        }
        best.map(|(_, i)| i)
    }

    /// Portal nodes whose surface cell is `cell`.
    pub fn portals_at(&self, cell: u32) -> impl Iterator<Item = u32> + '_ {
        self.portals
            .iter()
            .filter(move |(_, c)| *c == cell)
            .map(|(n, _)| *n)
    }

    /// The surface cell of a portal node.
    pub fn portal_cell(&self, node: u32) -> Option<u32> {
        self.portals.iter().find(|(n, _)| *n == node).map(|(_, c)| *c)
    }

    /// Build a tunnel layer and its surface open-cut mask from host floor triangles using integer
    /// centimeter geometry only (ADR-16508).
    ///
    /// Each non-degenerate triangle (non-zero XZ area) becomes one [`TNode`] at its rounded
    /// centimeter centroid. Triangles that share a welded edge become adjacent with integer octile
    /// cost [`octile_cm`]. Boundary edges whose endpoints sit within `portal_max_y_gap_cm` of the
    /// outdoor surface link to the adjacent walkable surface cell, and open-cut triangles below the
    /// surface (within `open_cut_depth_cm`) mark the returned mask (`1` = closed on the surface;
    /// portal cells stay `0`).
    ///
    /// Every geometric decision, tie-break, and map iteration is pure integer arithmetic over
    /// `BTreeMap`s and sorted `Vec`s, so the same inputs produce bit-identical outputs across runs
    /// and architectures.
    pub fn build_from_triangles(
        triangles: &[FloorTriCm],
        stat: &NavStatic,
        config: &TriangleLayerConfig,
    ) -> Result<(TunnelLayer, Vec<u8>), TriangleLayerError> {
        config.validate()?;
        if triangles.len() > u32::MAX as usize {
            return Err(TriangleLayerError::TooManyTriangles(triangles.len()));
        }
        let cell_cm = i64::from(meters_to_cm(stat.cell_m));
        if cell_cm <= 0 || !stat.cell_m.is_finite() || stat.cell_m <= 0.0 {
            return Err(TriangleLayerError::BadCellSize);
        }
        let frame = GridCmFrame {
            origin_x_cm: i64::from(meters_to_cm(stat.origin_x)),
            origin_z_cm: i64::from(meters_to_cm(stat.origin_z)),
            cell_cm,
            width: stat.width,
            height: stat.height,
        };
        let mut kept: Vec<TriNodeCm> = Vec::with_capacity(triangles.len());
        let mut nodes: Vec<TNode> = Vec::with_capacity(triangles.len());
        for tri in triangles {
            let verts = tri.clamped_verts();
            let area2 = tri_twice_area_xz(verts);
            if area2 == 0 {
                continue;
            }
            let cx = div_round_i128(
                i128::from(verts[0][0]) + i128::from(verts[1][0]) + i128::from(verts[2][0]),
                3,
            ) as i64;
            let cy = div_round_i128(
                i128::from(verts[0][1]) + i128::from(verts[1][1]) + i128::from(verts[2][1]),
                3,
            ) as i64;
            let cz = div_round_i128(
                i128::from(verts[0][2]) + i128::from(verts[1][2]) + i128::from(verts[2][2]),
                3,
            ) as i64;
            let mut max_r2 = 0u128;
            for v in &verts {
                let dx = i128::from(v[0] - cx);
                let dz = i128::from(v[2] - cz);
                let d2 = (dx * dx + dz * dz) as u128;
                if d2 > max_r2 {
                    max_r2 = d2;
                }
            }
            let half_cm = (max_r2.isqrt() as i64).max(cell_cm / 2).min(SHAPE_LIMIT_CM);
            let min_y = verts[0][1].min(verts[1][1]).min(verts[2][1]);
            let max_y = verts[0][1].max(verts[1][1]).max(verts[2][1]);
            let dy_cm = max_y - min_y;
            let center_cell = frame.cell_of(cx, cz);
            let surf_cm = surface_y_cm(stat, center_cell);
            let depth_below_cm = surf_cm - cy;
            let is_open_cut = config.open_cut_depth_cm > 0
                && depth_below_cm > 0
                && depth_below_cm <= i64::from(config.open_cut_depth_cm);
            let ramp = dy_cm >= i64::from(config.ramp_min_dy_cm) || is_open_cut;
            kept.push(TriNodeCm {
                verts,
                centroid: [cx, cy, cz],
                area2,
                passage: tri.passage,
                is_open_cut,
            });
            nodes.push(TNode {
                x: cx as f32 / 100.0,
                y: cy as f32 / 100.0,
                z: cz as f32 / 100.0,
                passage: tri.passage,
                ramp,
                half: half_cm as f32 / 100.0,
                level: tri.level,
            });
        }

        let n = kept.len();
        let mut adj: Vec<Vec<(u32, u32)>> = vec![Vec::new(); n];
        // Weld vertices deterministically in ascending (node, corner) order.
        let mut welder = VertexWelder::new(i64::from(config.vertex_weld_cm));
        let mut tri_vids: Vec<[u32; 3]> = Vec::with_capacity(n);
        let mut edges: BTreeMap<(u32, u32), Vec<u32>> = BTreeMap::new();
        for (ti, tri) in kept.iter().enumerate() {
            let v0 = welder.weld(tri.verts[0]);
            let v1 = welder.weld(tri.verts[1]);
            let v2 = welder.weld(tri.verts[2]);
            tri_vids.push([v0, v1, v2]);
            for (a, b) in [(v0, v1), (v1, v2), (v2, v0)] {
                if a == b {
                    continue;
                }
                let key = if a < b { (a, b) } else { (b, a) };
                let list = edges.entry(key).or_default();
                let id = ti as u32;
                if list.last().copied() != Some(id) {
                    list.push(id);
                }
            }
        }

        let mut boundary_edges: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (ti, vids) in tri_vids.iter().enumerate() {
            for (ei, &(a, b)) in [(vids[0], vids[1]), (vids[1], vids[2]), (vids[2], vids[0])]
                .iter()
                .enumerate()
            {
                if a == b {
                    continue;
                }
                let key = if a < b { (a, b) } else { (b, a) };
                if edges.get(&key).is_some_and(|list| list.len() == 1) {
                    boundary_edges[ti].push(ei);
                }
            }
        }

        for list in edges.values() {
            if list.len() < 2 {
                continue;
            }
            for i in 0..list.len() {
                for j in (i + 1)..list.len() {
                    let a = list[i] as usize;
                    let b = list[j] as usize;
                    let c = octile_cm(
                        cell_cm,
                        kept[a].centroid[0],
                        kept[a].centroid[2],
                        kept[b].centroid[0],
                        kept[b].centroid[2],
                    )
                    .max(1);
                    push_undirected_edge(&mut adj, a, b, c);
                }
            }
        }

        // Optional proximity junction snap between boundary triangles of different passages.
        if config.junction_snap_xz_cm > 0 {
            let snap_cm = i128::from(config.junction_snap_xz_cm);
            let snap2 = snap_cm * snap_cm;
            let max_dy = i64::from(config.junction_max_dy_cm);
            for a in 0..n {
                if boundary_edges[a].is_empty() {
                    continue;
                }
                let ca = kept[a].centroid;
                let mut best: Option<(i128, usize)> = None;
                for (b, tb) in kept.iter().enumerate() {
                    if a == b || tb.passage == kept[a].passage {
                        continue;
                    }
                    if (tb.centroid[1] - ca[1]).abs() > max_dy {
                        continue;
                    }
                    let dx = i128::from(tb.centroid[0] - ca[0]);
                    let dz = i128::from(tb.centroid[2] - ca[2]);
                    let d2 = dx * dx + dz * dz;
                    if d2 <= snap2 && best.is_none_or(|(bd, bj)| d2 < bd || (d2 == bd && b < bj)) {
                        best = Some((d2, b));
                    }
                }
                if let Some((_, b)) = best {
                    let c = octile_cm(cell_cm, ca[0], ca[2], kept[b].centroid[0], kept[b].centroid[2]).max(1);
                    push_undirected_edge(&mut adj, a, b, c);
                }
            }
        }

        for row in &mut adj {
            row.sort_unstable();
        }

        let mut junctions: Vec<u32> = Vec::new();
        for (i, row) in adj.iter().enumerate() {
            let cross_passage = row
                .iter()
                .any(|&(nbr, _)| nodes[nbr as usize].passage != nodes[i].passage);
            if row.len() >= 3 || cross_passage {
                junctions.push(i as u32);
            }
        }
        junctions.sort_unstable();
        junctions.dedup();

        // Portal detection: boundary edges near the surface height attach to an outward surface cell.
        let mut portals: Vec<(u32, u32)> = Vec::new();
        let max_gap = i64::from(config.portal_max_y_gap_cm);
        for (ti, tri) in kept.iter().enumerate() {
            if boundary_edges[ti].is_empty() {
                continue;
            }
            let mut best_edge: Option<(i64, usize, u32)> = None;
            for &ei in &boundary_edges[ti] {
                let (ia, ib, ic) = match ei {
                    0 => (0, 1, 2),
                    1 => (1, 2, 0),
                    _ => (2, 0, 1),
                };
                let va = tri.verts[ia];
                let vb = tri.verts[ib];
                let vc = tri.verts[ic];
                let cell_a = frame.cell_of(va[0], va[2]);
                let cell_b = frame.cell_of(vb[0], vb[2]);
                let gap_a = (va[1] - surface_y_cm(stat, cell_a)).abs();
                let gap_b = (vb[1] - surface_y_cm(stat, cell_b)).abs();
                if gap_a > max_gap || gap_b > max_gap {
                    continue;
                }
                let mx = div_round_i128(i128::from(va[0]) + i128::from(vb[0]), 2) as i64;
                let my = div_round_i128(i128::from(va[1]) + i128::from(vb[1]), 2) as i64;
                let mz = div_round_i128(i128::from(va[2]) + i128::from(vb[2]), 2) as i64;
                let mid_cell = frame.cell_of(mx, mz);
                let gap_m = (my - surface_y_cm(stat, mid_cell)).abs();
                let edge = BoundaryEdge {
                    va,
                    vb,
                    vc,
                    mx,
                    mz,
                    mid_cell,
                };
                let cell = outward_portal_cell(stat, &frame, &edge);
                if best_edge.is_none_or(|(bg, be, _)| gap_m < bg || (gap_m == bg && ei < be)) {
                    best_edge = Some((gap_m, ei, cell));
                }
            }
            if let Some((_, _, cell)) = best_edge {
                portals.push((ti as u32, cell));
            } else {
                let c_cell = frame.cell_of(tri.centroid[0], tri.centroid[2]);
                let gap_c = (tri.centroid[1] - surface_y_cm(stat, c_cell)).abs();
                if gap_c <= max_gap {
                    portals.push((ti as u32, c_cell));
                }
            }
        }
        portals.sort_unstable();
        portals.dedup();

        // Open-cut mask: rasterize open-cut triangles in exact integer cm.
        let mut cut = vec![0u8; stat.width * stat.height];
        let margin_cm = i64::from(config.cut_margin_cm);
        let margin2 = i128::from(margin_cm) * i128::from(margin_cm);
        for tri in &kept {
            if !tri.is_open_cut {
                continue;
            }
            let poly = [
                [tri.verts[0][0], tri.verts[0][2]],
                [tri.verts[1][0], tri.verts[1][2]],
                [tri.verts[2][0], tri.verts[2][2]],
            ];
            let min_x = poly[0][0].min(poly[1][0]).min(poly[2][0]) - margin_cm;
            let max_x = poly[0][0].max(poly[1][0]).max(poly[2][0]) + margin_cm;
            let min_z = poly[0][1].min(poly[1][1]).min(poly[2][1]) - margin_cm;
            let max_z = poly[0][1].max(poly[1][1]).max(poly[2][1]) + margin_cm;
            let Some((lx, hx)) = frame.cell_span_x(min_x, max_x) else {
                continue;
            };
            let Some((lz, hz)) = frame.cell_span_z(min_z, max_z) else {
                continue;
            };
            for cz in lz..=hz {
                for cx in lx..=hx {
                    let p = frame.cell_center(cx, cz);
                    if tri_covers_cm(&poly, tri.area2, p, margin2) {
                        cut[cz * stat.width + cx] = 1;
                    }
                }
            }
        }
        // Portal cells stay open on the surface.
        for &(_, cell) in &portals {
            if let Some(slot) = cut.get_mut(cell as usize) {
                *slot = 0;
            }
        }

        Ok((
            TunnelLayer {
                nodes,
                adj,
                portals,
                junctions,
                cell_m: stat.cell_m,
                closed: Mutex::new(Arc::new(Vec::new())),
            },
            cut,
        ))
    }

    /// FNV-1a 64 over the tunnel layer's geometry, adjacency, portals, junctions and closed node
    /// set (canonical float bits), for determinism checks and cache invalidation.
    pub fn bits_hash(&self) -> u64 {
        self.bits_hash_with_closed(&self.closed_nodes())
    }

    /// [`Self::bits_hash`] with the closed set taken from `closed` (a [`Self::closed_nodes`]
    /// snapshot) instead of the live set.
    pub(crate) fn bits_hash_with_closed(&self, closed: &[u32]) -> u64 {
        let mut h = LayerFnv(0xcbf2_9ce4_8422_2325);
        h.u32(canonical(self.cell_m).to_bits());
        h.u64(self.nodes.len() as u64);
        for n in &self.nodes {
            h.u32(canonical(n.x).to_bits());
            h.u32(canonical(n.y).to_bits());
            h.u32(canonical(n.z).to_bits());
            h.u32(u32::from(n.passage));
            h.u32(u32::from(n.ramp));
            h.u32(canonical(n.half).to_bits());
            h.u32(u32::from(n.level as u8));
        }
        h.u64(self.adj.len() as u64);
        for row in &self.adj {
            h.u64(row.len() as u64);
            for &(nbr, cost) in row {
                h.u32(nbr);
                h.u32(cost);
            }
        }
        h.u64(self.portals.len() as u64);
        for &(node, cell) in &self.portals {
            h.u32(node);
            h.u32(cell);
        }
        h.u64(self.junctions.len() as u64);
        for &j in &self.junctions {
            h.u32(j);
        }
        h.u64(closed.len() as u64);
        for &id in closed {
            h.u32(id);
        }
        h.0
    }
}

/// One walkable tunnel floor triangle in integer centimeters (ADR-16508).
///
/// Coordinates are clamped to [`SHAPE_LIMIT_CM`] during build so all integer products fit `i128`.
/// Degenerate triangles (zero XZ area) are skipped by [`TunnelLayer::build_from_triangles`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FloorTriCm {
    /// Three vertices `[x_cm, y_cm, z_cm]`.
    pub verts: [[i32; 3]; 3],
    /// Passage or section id for grouping and junction detection (0 when unassigned).
    #[serde(default)]
    pub passage: u16,
    /// Mesh-layer level (negative below the surface; `-1` by default).
    #[serde(default = "default_tunnel_level")]
    pub level: i8,
}

fn default_tunnel_level() -> i8 {
    -1
}

impl FloorTriCm {
    /// Construct a floor triangle directly from centimeter vertices.
    pub const fn new(verts: [[i32; 3]; 3], passage: u16, level: i8) -> Self {
        Self {
            verts,
            passage,
            level,
        }
    }

    /// Convert world-meter vertices to integer centimeters (half away from zero via [`meters_to_cm`]).
    pub fn from_world_m(verts: [[f32; 3]; 3], passage: u16, level: i8) -> Self {
        Self {
            verts: [
                [
                    meters_to_cm(verts[0][0]),
                    meters_to_cm(verts[0][1]),
                    meters_to_cm(verts[0][2]),
                ],
                [
                    meters_to_cm(verts[1][0]),
                    meters_to_cm(verts[1][1]),
                    meters_to_cm(verts[1][2]),
                ],
                [
                    meters_to_cm(verts[2][0]),
                    meters_to_cm(verts[2][1]),
                    meters_to_cm(verts[2][2]),
                ],
            ],
            passage,
            level,
        }
    }

    fn clamped_verts(&self) -> [[i64; 3]; 3] {
        let lim = |v: i32| i64::from(v).clamp(-SHAPE_LIMIT_CM, SHAPE_LIMIT_CM);
        [
            [
                lim(self.verts[0][0]),
                lim(self.verts[0][1]),
                lim(self.verts[0][2]),
            ],
            [
                lim(self.verts[1][0]),
                lim(self.verts[1][1]),
                lim(self.verts[1][2]),
            ],
            [
                lim(self.verts[2][0]),
                lim(self.verts[2][1]),
                lim(self.verts[2][2]),
            ],
        ]
    }
}

/// Integer parameters for [`TunnelLayer::build_from_triangles`] (ADR-16508).
///
/// Every distance is in centimeters and must be non-negative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriangleLayerConfig {
    /// Two vertices within this 3D Chebyshev distance (cm) are welded for shared-edge adjacency.
    pub vertex_weld_cm: i32,
    /// Maximum vertical distance (cm) from the outdoor surface height for a boundary edge (or
    /// centroid fallback) to create a portal to the surface grid.
    pub portal_max_y_gap_cm: i32,
    /// Maximum depth below the outdoor surface (cm) at which a floor triangle marks surface cells
    /// in the open-cut mask. Deeper triangles sit under covered rock. `0` disables open-cut masking.
    pub open_cut_depth_cm: i32,
    /// Extra XZ margin (cm) expanded around open-cut triangles in the surface open-cut mask.
    pub cut_margin_cm: i32,
    /// Minimum vertical span (cm) across a triangle's vertices to flag `TNode::ramp = true`.
    pub ramp_min_dy_cm: i32,
    /// Maximum XZ centroid distance (cm) for linking boundary triangles of different passages that
    /// do not share a welded edge. `0` disables proximity junction linking.
    pub junction_snap_xz_cm: i32,
    /// Maximum vertical centroid difference (cm) for proximity junction linking.
    pub junction_max_dy_cm: i32,
}

impl Default for TriangleLayerConfig {
    fn default() -> Self {
        Self {
            vertex_weld_cm: 5,
            portal_max_y_gap_cm: 150,
            open_cut_depth_cm: 600,
            cut_margin_cm: 0,
            ramp_min_dy_cm: 25,
            junction_snap_xz_cm: 0,
            junction_max_dy_cm: 150,
        }
    }
}

impl TriangleLayerConfig {
    /// Validate that every centimeter parameter is non-negative.
    pub fn validate(&self) -> Result<(), TriangleLayerError> {
        let checks = [
            ("vertex_weld_cm", self.vertex_weld_cm),
            ("portal_max_y_gap_cm", self.portal_max_y_gap_cm),
            ("open_cut_depth_cm", self.open_cut_depth_cm),
            ("cut_margin_cm", self.cut_margin_cm),
            ("ramp_min_dy_cm", self.ramp_min_dy_cm),
            ("junction_snap_xz_cm", self.junction_snap_xz_cm),
            ("junction_max_dy_cm", self.junction_max_dy_cm),
        ];
        for (name, value) in checks {
            if value < 0 {
                return Err(TriangleLayerError::NegativeParam(name));
            }
        }
        Ok(())
    }
}

/// Why [`TunnelLayer::build_from_triangles`] refused its inputs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TriangleLayerError {
    /// A centimeter configuration parameter is negative.
    #[error("triangle tunnel layer parameter `{0}` must be >= 0 cm")]
    NegativeParam(&'static str),
    /// More triangles than a `u32` tunnel node index can represent.
    #[error("{0} triangles exceed u32 tunnel node capacity")]
    TooManyTriangles(usize),
    /// The static grid's cell size rounds to 0 cm or is not finite/positive.
    #[error("grid cell size must be a finite positive length of at least 1 cm")]
    BadCellSize,
}

/// Exact integer octile distance between two centimeter XZ points, in tenths of a cell (floored).
///
/// Matches the octile metric (`14 * min + 10 * (max - min)`) used by the surface grid search
/// without floating-point division or rounding.
#[inline]
pub fn octile_cm(cell_cm: i64, ax: i64, az: i64, bx: i64, bz: i64) -> u32 {
    let dx = (ax - bx).abs();
    let dz = (az - bz).abs();
    let (lo, hi) = if dx < dz { (dx, dz) } else { (dz, dx) };
    let num = 14i128 * i128::from(lo) + 10i128 * i128::from(hi - lo);
    let cost = num / i128::from(cell_cm.max(1));
    u32::try_from(cost).unwrap_or(u32::MAX)
}

struct GridCmFrame {
    origin_x_cm: i64,
    origin_z_cm: i64,
    cell_cm: i64,
    width: usize,
    height: usize,
}

impl GridCmFrame {
    fn cell_of(&self, x_cm: i64, z_cm: i64) -> u32 {
        let two_cell = 2 * self.cell_cm;
        let fx = (2 * (x_cm - self.origin_x_cm) + self.cell_cm).div_euclid(two_cell);
        let fz = (2 * (z_cm - self.origin_z_cm) + self.cell_cm).div_euclid(two_cell);
        let cx = fx.clamp(0, self.width as i64 - 1) as usize;
        let cz = fz.clamp(0, self.height as i64 - 1) as usize;
        (cz * self.width + cx) as u32
    }

    fn cell_center(&self, cx: usize, cz: usize) -> [i64; 2] {
        [
            (self.origin_x_cm + cx as i64 * self.cell_cm).clamp(-SHAPE_LIMIT_CM, SHAPE_LIMIT_CM),
            (self.origin_z_cm + cz as i64 * self.cell_cm).clamp(-SHAPE_LIMIT_CM, SHAPE_LIMIT_CM),
        ]
    }

    fn cell_span_x(&self, min_cm: i64, max_cm: i64) -> Option<(usize, usize)> {
        cell_span_1d(self.origin_x_cm, self.cell_cm, min_cm, max_cm, self.width)
    }

    fn cell_span_z(&self, min_cm: i64, max_cm: i64) -> Option<(usize, usize)> {
        cell_span_1d(self.origin_z_cm, self.cell_cm, min_cm, max_cm, self.height)
    }
}

fn cell_span_1d(origin: i64, step: i64, min: i64, max: i64, cells: usize) -> Option<(usize, usize)> {
    let lo = (min - origin + step - 1).div_euclid(step).max(0);
    let hi = (max - origin).div_euclid(step).min(cells as i64 - 1);
    (lo <= hi).then_some((lo as usize, hi as usize))
}

struct TriNodeCm {
    verts: [[i64; 3]; 3],
    centroid: [i64; 3],
    area2: i128,
    passage: u16,
    is_open_cut: bool,
}

/// Deterministic integer vertex welder using a `BTreeMap` spatial grid.
struct VertexWelder {
    weld_cm: i64,
    coords: Vec<[i64; 3]>,
    buckets: BTreeMap<(i64, i64, i64), Vec<u32>>,
}

impl VertexWelder {
    fn new(weld_cm: i64) -> Self {
        Self {
            weld_cm,
            coords: Vec::new(),
            buckets: BTreeMap::new(),
        }
    }

    fn weld(&mut self, p: [i64; 3]) -> u32 {
        if self.weld_cm == 0 {
            let key = (p[0], p[1], p[2]);
            if let Some(list) = self.buckets.get(&key)
                && let Some(&id) = list.first()
            {
                return id;
            }
            let id = self.coords.len() as u32;
            self.coords.push(p);
            self.buckets.entry(key).or_default().push(id);
            return id;
        }
        let w = self.weld_cm;
        let bx = p[0].div_euclid(w);
        let by = p[1].div_euclid(w);
        let bz = p[2].div_euclid(w);
        let mut found: Option<u32> = None;
        for dz in -1..=1 {
            for dy in -1..=1 {
                for dx in -1..=1 {
                    let Some(list) = self.buckets.get(&(bx + dx, by + dy, bz + dz)) else {
                        continue;
                    };
                    for &id in list {
                        let q = self.coords[id as usize];
                        if (p[0] - q[0]).abs() <= w
                            && (p[1] - q[1]).abs() <= w
                            && (p[2] - q[2]).abs() <= w
                            && found.is_none_or(|best| id < best)
                        {
                            found = Some(id);
                        }
                    }
                }
            }
        }
        if let Some(id) = found {
            return id;
        }
        let id = self.coords.len() as u32;
        self.coords.push(p);
        self.buckets.entry((bx, by, bz)).or_default().push(id);
        id
    }
}

#[inline]
fn div_round_i128(n: i128, d: i128) -> i128 {
    let half = d / 2;
    if n >= 0 {
        (n + half) / d
    } else {
        -((-n + half) / d)
    }
}

#[inline]
fn tri_twice_area_xz(v: [[i64; 3]; 3]) -> i128 {
    let ax = i128::from(v[1][0] - v[0][0]);
    let az = i128::from(v[1][2] - v[0][2]);
    let bx = i128::from(v[2][0] - v[0][0]);
    let bz = i128::from(v[2][2] - v[0][2]);
    ax * bz - az * bx
}

#[inline]
fn surface_y_cm(stat: &NavStatic, cell: u32) -> i64 {
    let h = stat.height_cells.get(cell as usize).copied().unwrap_or(0.0);
    i64::from(meters_to_cm(h))
}

fn terrain_has_passable_class(stat: &NavStatic, cell: u32) -> bool {
    let i = cell as usize;
    stat.cost
        .iter()
        .any(|layer| layer.get(i).copied().unwrap_or(0) != 0)
}

struct BoundaryEdge {
    va: [i64; 3],
    vb: [i64; 3],
    vc: [i64; 3],
    mx: i64,
    mz: i64,
    mid_cell: u32,
}

fn outward_portal_cell(stat: &NavStatic, frame: &GridCmFrame, edge: &BoundaryEdge) -> u32 {
    let ex = i128::from(edge.vb[0] - edge.va[0]);
    let ez = i128::from(edge.vb[2] - edge.va[2]);
    let cx = i128::from(edge.vc[0] - edge.va[0]);
    let cz = i128::from(edge.vc[2] - edge.va[2]);
    let mut nx = -ez;
    let mut nz = ex;
    if nx * cx + nz * cz > 0 {
        nx = -nx;
        nz = -nz;
    }
    let len = ((nx * nx + nz * nz) as u128).isqrt() as i128;
    if len > 0 {
        let step_x = div_round_i128(nx * i128::from(frame.cell_cm), len) as i64;
        let step_z = div_round_i128(nz * i128::from(frame.cell_cm), len) as i64;
        let out_cell = frame.cell_of(edge.mx.saturating_add(step_x), edge.mz.saturating_add(step_z));
        if terrain_has_passable_class(stat, out_cell) {
            return out_cell;
        }
    }
    edge.mid_cell
}

fn push_undirected_edge(adj: &mut [Vec<(u32, u32)>], a: usize, b: usize, c: u32) {
    if a == b || adj[a].iter().any(|(n, _)| *n == b as u32) {
        return;
    }
    adj[a].push((b as u32, c));
    adj[b].push((a as u32, c));
}

#[inline]
fn cross_xz(a: [i64; 2], b: [i64; 2], p: [i64; 2]) -> i128 {
    let ex = i128::from(b[0] - a[0]);
    let ez = i128::from(b[1] - a[1]);
    let px = i128::from(p[0] - a[0]);
    let pz = i128::from(p[1] - a[1]);
    ex * pz - ez * px
}

#[inline]
fn seg_within_cm2(a: [i64; 2], b: [i64; 2], p: [i64; 2], r2: i128) -> bool {
    let ex = i128::from(b[0] - a[0]);
    let ez = i128::from(b[1] - a[1]);
    let px = i128::from(p[0] - a[0]);
    let pz = i128::from(p[1] - a[1]);
    let len2 = ex * ex + ez * ez;
    let t = px * ex + pz * ez;
    if len2 == 0 || t <= 0 {
        return px * px + pz * pz <= r2;
    }
    if t >= len2 {
        let qx = i128::from(p[0] - b[0]);
        let qz = i128::from(p[1] - b[1]);
        return qx * qx + qz * qz <= r2;
    }
    let c = ex * pz - ez * px;
    c * c <= r2 * len2
}

fn tri_covers_cm(poly: &[[i64; 2]; 3], area2: i128, p: [i64; 2], margin2: i128) -> bool {
    let sign = area2.signum();
    let inside = sign != 0
        && cross_xz(poly[0], poly[1], p) * sign >= 0
        && cross_xz(poly[1], poly[2], p) * sign >= 0
        && cross_xz(poly[2], poly[0], p) * sign >= 0;
    if inside {
        return true;
    }
    if margin2 == 0 {
        return false;
    }
    seg_within_cm2(poly[0], poly[1], p, margin2)
        || seg_within_cm2(poly[1], poly[2], p, margin2)
        || seg_within_cm2(poly[2], poly[0], p, margin2)
}

/// FNV-1a 64 helper for [`TunnelLayer::bits_hash`].
struct LayerFnv(u64);

impl LayerFnv {
    fn bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x100_0000_01b3);
        }
    }
    fn u32(&mut self, v: u32) {
        self.bytes(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes());
    }
}

/// Shared handle so grid clones stay cheap.
pub type SharedLayer = Arc<TunnelLayer>;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::grid::{GridSettings, HeightCells, NavGrid, NavStatic, Profile};
    use crate::search::{self, PlanKind, Scratch};

    fn wall_stat() -> Arc<NavStatic> {
        let mut settings = GridSettings::three_class();
        settings.canvas_cells = [24, 12];
        settings.cell_m = 5.0;
        let cols = 24usize;
        let rows = 12usize;
        let spacing = 5.0f32;
        let half_x = cols as f32 * spacing * 0.5;
        let mut heights = vec![0.0f32; cols * rows];
        for z in 0..rows {
            for x in 0..cols {
                let wx = x as f32 * spacing - half_x;
                if (-5.0..=5.0).contains(&wx) {
                    heights[z * cols + x] = 60.0;
                }
            }
        }
        let ground = HeightCells::centered(cols, rows, spacing, heights);
        Arc::new(NavStatic::build(Some(&ground), Arc::new(settings)).expect("wall static"))
    }

    fn underpass_triangles() -> Vec<FloorTriCm> {
        // Quad strip from x = -25 m to +25 m, z in [-5, +5] m:
        // West ramp: (-25, 0) -> (-15, -4) -> (-10, -10)
        // Tube: (-10, -10) -> (10, -10) (under wall at x=0, deep covered rock)
        // East ramp: (10, -10) -> (15, -4) -> (25, 0)
        let quad = |x0: f32, y0: f32, x1: f32, y1: f32, passage: u16| {
            let a = [x0, y0, -5.0];
            let b = [x0, y0, 5.0];
            let c = [x1, y1, -5.0];
            let d = [x1, y1, 5.0];
            [
                FloorTriCm::from_world_m([a, b, c], passage, -1),
                FloorTriCm::from_world_m([b, d, c], passage, -1),
            ]
        };
        let mut tris = Vec::new();
        tris.extend(quad(-25.0, 0.0, -15.0, -4.0, 1));
        tris.extend(quad(-15.0, -4.0, -10.0, -10.0, 1));
        tris.extend(quad(-10.0, -10.0, 10.0, -10.0, 0));
        tris.extend(quad(10.0, -10.0, 15.0, -4.0, 2));
        tris.extend(quad(15.0, -4.0, 25.0, 0.0, 2));
        tris
    }

    #[test]
    fn triangle_tunnel_layer_routes_under_wall_and_cuts_ramps() {
        let stat = wall_stat();
        let tris = underpass_triangles();
        let cfg = TriangleLayerConfig::default();
        let (layer, cut) = TunnelLayer::build_from_triangles(&tris, &stat, &cfg).expect("build");
        assert_eq!(layer.len(), tris.len());
        assert_eq!(
            layer.portals.len(),
            2,
            "west and east mouth portals: {:?}",
            layer.portals
        );
        assert!(!layer.junctions.is_empty(), "passage transitions mark junctions");
        // Open-cut ramp cells (-20, 0) are closed; deep tube cells under x=0 stay unaffected by cut;
        // portal cells themselves stay open in the cut mask.
        let grid = NavGrid::with_closed_cells(Arc::clone(&stat), cut.clone()).expect("grid");
        let ramp_cell = grid.cell_at(-20.0, 0.0) as usize;
        assert_eq!(
            cut[ramp_cell], 1,
            "open-cut ramp cell is masked closed on surface"
        );
        for &(_, pcell) in &layer.portals {
            assert_eq!(cut[pcell as usize], 0, "portal cell stays open on surface");
        }
        let mut scratch = Scratch::default();
        // Without tunnel layer: wall blocks the straight route completely across x=0.
        let surface_only = search::plan(&grid, &mut scratch, Profile::HOVER, [-45.0, 0.0], [45.0, 0.0])
            .expect("surface partial");
        assert_eq!(surface_only.kind, PlanKind::Partial, "wall splits the surface");
        // With tunnel layer: full route goes underground through the triangle tunnel.
        let layered = search::plan_layered(
            &grid,
            Some(&layer),
            &mut scratch,
            Profile::HOVER,
            [-45.0, 0.0],
            None,
            [45.0, 0.0],
            None,
            TUNNEL_COST_PCT,
        )
        .expect("layered route");
        assert_eq!(layered.kind, PlanKind::Full);
        assert!(
            layered.layers.iter().any(|u| *u),
            "route uses the floor-triangle tunnel layer"
        );
    }

    #[test]
    fn triangle_builder_skips_degenerate_and_refuses_negative_config() {
        let stat = wall_stat();
        let degen = FloorTriCm::new([[0, 0, 0], [100, 0, 0], [200, 0, 0]], 0, -1);
        let (layer, cut) =
            TunnelLayer::build_from_triangles(&[degen], &stat, &TriangleLayerConfig::default())
                .expect("degenerate skipped");
        assert!(layer.is_empty());
        assert!(cut.iter().all(|&b| b == 0));

        let bad = TriangleLayerConfig {
            portal_max_y_gap_cm: -1,
            ..TriangleLayerConfig::default()
        };
        assert_eq!(
            TunnelLayer::build_from_triangles(&[], &stat, &bad),
            Err(TriangleLayerError::NegativeParam("portal_max_y_gap_cm"))
        );
    }

    #[test]
    fn triangle_builder_welds_close_vertices_and_snaps_junctions() {
        let stat = wall_stat();
        // Two triangles separated by 3 cm (within default 5 cm weld).
        let t0 = FloorTriCm::new(
            [[-1000, -1000, -500], [-1000, -1000, 500], [0, -1000, -500]],
            0,
            -1,
        );
        let t1 = FloorTriCm::new([[-997, -1000, 502], [1000, -1000, 500], [2, -1000, -498]], 0, -1);
        let (layer, _) = TunnelLayer::build_from_triangles(&[t0, t1], &stat, &TriangleLayerConfig::default())
            .expect("weld");
        assert_eq!(layer.adj[0].len(), 1);
        assert_eq!(layer.adj[0][0].0, 1);

        // Zero weld separates them.
        let strict = TriangleLayerConfig {
            vertex_weld_cm: 0,
            ..TriangleLayerConfig::default()
        };
        let (unwelded, _) = TunnelLayer::build_from_triangles(&[t0, t1], &stat, &strict).expect("no weld");
        assert!(unwelded.adj[0].is_empty());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR-16508: test thread verifies deterministic triangle tunnel builds across threads"
    )]
    fn triangle_tunnel_layer_is_bit_identical_across_runs_and_threads() {
        let stat = wall_stat();
        let tris = underpass_triangles();
        let cfg = TriangleLayerConfig::default();
        let (a, cut_a) = TunnelLayer::build_from_triangles(&tris, &stat, &cfg).expect("run a");
        let (b, cut_b) = TunnelLayer::build_from_triangles(&tris, &stat, &cfg).expect("run b");
        assert_eq!(a, b);
        assert_eq!(cut_a, cut_b);
        assert_eq!(a.bits_hash(), b.bits_hash());

        let stat_t = Arc::clone(&stat);
        let tris_t = tris.clone();
        let (c, cut_c) = std::thread::spawn(move || {
            TunnelLayer::build_from_triangles(&tris_t, &stat_t, &cfg).expect("thread build")
        })
        .join()
        .expect("join");
        assert_eq!(a, c);
        assert_eq!(cut_a, cut_c);
        assert_eq!(a.bits_hash(), c.bits_hash());
    }
}
