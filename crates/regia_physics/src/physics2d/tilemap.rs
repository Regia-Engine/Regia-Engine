// SPDX-License-Identifier: MPL-2.0
//! Chunked 2D tilemap colliders on `regia_phys_core` planar geometry (ADR-15433, ADR-15739).
//!
//! Solid tile cells are stitched into oriented boundary chains per chunk (`16 x 16` cells by
//! default) with exact chunk-border ghost continuations (`PlanarChain::with_ghosts`) so sliding
//! bodies cross both internal tile boundaries and chunk seams with zero snagging. Per-tile custom
//! polygons (convex or concave) decompose deterministically into planar prism compounds in
//! canonical `(chunk_y, chunk_x)` order.

use std::collections::{BTreeMap, BTreeSet};

use regia_core::math::Vec2;
use regia_ecs::prelude::*;
use regia_phys_core::Shape;
use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::planar::{
    MAX_PLANAR_POLYGON_VERTICES, PlanarChain, decompose_planar_polygon_with_limit, planar_polygon_area,
};
use regia_phys_core::linalg::Transform as CoreTransform;
use regia_scene::Transform;

use super::shapes::point_ok;

/// Default tilemap collider chunk width and height in cells.
pub const DEFAULT_TILEMAP_CHUNK_SIZE: usize = 16;

/// Collision geometry for a single tile cell.
#[derive(Reflect, Clone, Debug, Default, PartialEq)]
pub enum TileCell2d {
    /// Open air (no collider).
    #[default]
    Empty,
    /// Full rectangular solid cell, merged seamlessly with neighboring solid cells into smooth
    /// planar outlines.
    Solid,
    /// One or more custom tile-local polygons (origin at cell bottom-left, `+Y` up, in world
    /// units). Both convex and concave rings are supported.
    Polygons(Vec<Vec<Vec2>>),
}

impl TileCell2d {
    /// Converts tile-pixel polygons in `+Y` down coordinates (origin top-left, matching
    /// `regia_2d::tile_data::TilePolygon`) into world-unit `+Y` up cell-local polygons.
    #[must_use]
    pub fn from_tile_pixels_y_down(
        polygons: &[Vec<[f32; 2]>],
        tile_pixels: Vec2,
        tile_world_size: Vec2,
    ) -> Self {
        if polygons.is_empty()
            || !tile_pixels.is_finite()
            || tile_pixels.x <= 0.0
            || tile_pixels.y <= 0.0
            || !tile_world_size.is_finite()
            || tile_world_size.x <= 0.0
            || tile_world_size.y <= 0.0
        {
            return Self::Empty;
        }
        let sx = tile_world_size.x / tile_pixels.x;
        let sy = tile_world_size.y / tile_pixels.y;
        let mut out = Vec::with_capacity(polygons.len());
        for poly in polygons {
            if poly.len() < 3 {
                continue;
            }
            let pts: Vec<Vec2> = poly
                .iter()
                .map(|p| Vec2::new(p[0] * sx, (tile_pixels.y - p[1]) * sy))
                .collect();
            out.push(pts);
        }
        if out.is_empty() {
            Self::Empty
        } else {
            Self::Polygons(out)
        }
    }
}

/// A 2D static tilemap collider grid (row 0 at the bottom, `+Y` up).
///
/// Spawn on an entity (with `Transform`; the tilemap's local `origin` is added to the entity's XY
/// translation). `Physics2dPlugin` automatically builds and updates static chunk bodies in
/// [`super::PhysicsWorld2d`].
#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component, Default)]
#[require(Transform)]
pub struct TilemapCollider2d {
    /// Grid width in tiles.
    pub width: usize,
    /// Grid height in tiles.
    pub height: usize,
    /// World size of one tile cell `(width, height)`.
    pub tile_size: Vec2,
    /// Bottom-left corner of cell `(0, 0)` in entity-local XY coordinates.
    pub origin: Vec2,
    /// Chunk dimension in cells (clamped to `>= 1`; defaults to [`DEFAULT_TILEMAP_CHUNK_SIZE`]).
    pub chunk_size: usize,
    /// Row-major cell table (`height * width` entries, row 0 at bottom).
    pub cells: Vec<TileCell2d>,
    /// Surface friction coefficient for all chunks.
    pub friction: f32,
    /// Surface restitution coefficient for all chunks.
    pub restitution: f32,
}

impl Default for TilemapCollider2d {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            tile_size: Vec2::ONE,
            origin: Vec2::ZERO,
            chunk_size: DEFAULT_TILEMAP_CHUNK_SIZE,
            cells: Vec::new(),
            friction: 0.5,
            restitution: 0.0,
        }
    }
}

impl TilemapCollider2d {
    /// Effective chunk dimension (`>= 1`).
    #[must_use]
    pub fn effective_chunk_size(&self) -> usize {
        self.chunk_size.max(1)
    }

    /// Number of chunks along `(X, Y)`.
    #[must_use]
    pub fn chunk_dims(&self) -> (usize, usize) {
        let cs = self.effective_chunk_size();
        (self.width.div_ceil(cs), self.height.div_ceil(cs))
    }

    /// Returns the cell at `(tx, ty)` if in bounds.
    #[must_use]
    pub fn cell(&self, tx: usize, ty: usize) -> Option<&TileCell2d> {
        if tx >= self.width || ty >= self.height {
            return None;
        }
        self.cells.get(ty * self.width + tx)
    }

    /// True when `(tx, ty)` is in bounds and holds [`TileCell2d::Solid`].
    #[must_use]
    pub fn is_solid(&self, tx: isize, ty: isize) -> bool {
        if tx < 0 || ty < 0 {
            return false;
        }
        matches!(self.cell(tx as usize, ty as usize), Some(TileCell2d::Solid))
    }

    /// Chunk coordinate `(cx, cy)` containing tile `(tx, ty)`.
    #[must_use]
    pub fn chunk_of_cell(&self, tx: usize, ty: usize) -> (usize, usize) {
        let cs = self.effective_chunk_size();
        (tx / cs, ty / cs)
    }

    /// Chunks that must be rebuilt when tile `(tx, ty)` changes: the owning chunk plus any
    /// adjacent chunk when `(tx, ty)` lies on a chunk border (because border edges and ghost
    /// continuations depend on neighbor cells). Returned in canonical `(cy, cx)` order.
    #[must_use]
    pub fn affected_chunks(&self, tx: usize, ty: usize) -> Vec<(usize, usize)> {
        if tx >= self.width || ty >= self.height {
            return Vec::new();
        }
        let cs = self.effective_chunk_size();
        let (cx, cy) = (tx / cs, ty / cs);
        let (nx, ny) = self.chunk_dims();
        let mut set: BTreeSet<(usize, usize)> = BTreeSet::new();
        set.insert((cy, cx));
        if tx.is_multiple_of(cs) && cx > 0 {
            set.insert((cy, cx - 1));
        }
        if (tx + 1).is_multiple_of(cs) && cx + 1 < nx {
            set.insert((cy, cx + 1));
        }
        if ty.is_multiple_of(cs) && cy > 0 {
            set.insert((cy - 1, cx));
        }
        if (ty + 1).is_multiple_of(cs) && cy + 1 < ny {
            set.insert((cy + 1, cx));
        }
        set.into_iter().map(|(y, x)| (x, y)).collect()
    }
}

/// A directed grid boundary edge `from -> to` in integer grid vertex coordinates.
/// Solid lies to the left of `from -> to`.
type GridPt = (i32, i32);
type GridEdge = (GridPt, GridPt);

/// Emits every boundary edge of solid cell `(tx, ty)` where the neighbor across that edge is not
/// solid in the full grid.
fn emit_cell_boundary_edges(grid: &TilemapCollider2d, tx: usize, ty: usize, out: &mut Vec<GridEdge>) {
    let x = tx as i32;
    let y = ty as i32;
    let ix = tx as isize;
    let iy = ty as isize;
    // Top face (outward +Y): solid below -> directed right-to-left (x+1, y+1) -> (x, y+1).
    if !grid.is_solid(ix, iy + 1) {
        out.push(((x + 1, y + 1), (x, y + 1)));
    }
    // Bottom face (outward -Y): solid above -> directed left-to-right (x, y) -> (x+1, y).
    if !grid.is_solid(ix, iy - 1) {
        out.push(((x, y), (x + 1, y)));
    }
    // Right face (outward +X): solid left -> directed bottom-to-top (x+1, y) -> (x+1, y+1).
    if !grid.is_solid(ix + 1, iy) {
        out.push(((x + 1, y), (x + 1, y + 1)));
    }
    // Left face (outward -X): solid right -> directed top-to-bottom (x, y+1) -> (x, y).
    if !grid.is_solid(ix - 1, iy) {
        out.push(((x, y + 1), (x, y)));
    }
}

/// Checks whether a directed unit edge `(u, v)` is a valid solid-left boundary edge in the full
/// grid (i.e., the cell to its left is solid and the cell to its right is not solid).
fn is_global_boundary_edge(grid: &TilemapCollider2d, u: GridPt, v: GridPt) -> bool {
    let dx = v.0 - u.0;
    let dy = v.1 - u.1;
    let (left_cell, right_cell) = match (dx, dy) {
        // Right-to-left (-1, 0): left is below (v.0, u.1 - 1), right is above (v.0, u.1).
        (-1, 0) => ((v.0 as isize, (u.1 - 1) as isize), (v.0 as isize, u.1 as isize)),
        // Left-to-right (+1, 0): left is above (u.0, u.1), right is below (u.0, u.1 - 1).
        (1, 0) => ((u.0 as isize, u.1 as isize), (u.0 as isize, (u.1 - 1) as isize)),
        // Bottom-to-top (0, +1): left is (u.0 - 1, u.1), right is (u.0, u.1).
        (0, 1) => (((u.0 - 1) as isize, u.1 as isize), (u.0 as isize, u.1 as isize)),
        // Top-to-bottom (0, -1): left is (u.0, v.1), right is (u.0 - 1, v.1).
        (0, -1) => ((u.0 as isize, v.1 as isize), ((u.0 - 1) as isize, v.1 as isize)),
        _ => return false,
    };
    grid.is_solid(left_cell.0, left_cell.1) && !grid.is_solid(right_cell.0, right_cell.1)
}

/// Given an open chain endpoint `p` with incoming/outgoing direction `(dx, dy)`, looks up the
/// continuing neighbor vertex outside this chunk along the full-grid boundary (if unique).
fn find_ghost_neighbor(
    grid: &TilemapCollider2d,
    p: GridPt,
    dir: (i32, i32),
    chunk_edges: &BTreeSet<GridEdge>,
    incoming: bool,
) -> Option<GridPt> {
    // Prefer straight continuation first, then right turn (outer convex corner), then left turn
    // (inner concave corner), matching solid-on-left boundary traversal.
    let straight = dir;
    let right_turn = (dir.1, -dir.0);
    let left_turn = (-dir.1, dir.0);
    for cand_dir in [straight, right_turn, left_turn] {
        let (u, v, neighbor) = if incoming {
            let prev = (p.0 - cand_dir.0, p.1 - cand_dir.1);
            (prev, p, prev)
        } else {
            let next = (p.0 + cand_dir.0, p.1 + cand_dir.1);
            (p, next, next)
        };
        if !chunk_edges.contains(&(u, v)) && is_global_boundary_edge(grid, u, v) {
            return Some(neighbor);
        }
    }
    None
}

/// Simplifies consecutive collinear vertices in a grid chain while preserving endpoints and closed
/// loop corners.
fn simplify_collinear(pts: &[GridPt], closed: bool) -> Vec<GridPt> {
    if pts.len() <= 2 {
        return pts.to_vec();
    }
    if !closed {
        let mut out = Vec::with_capacity(pts.len());
        out.push(pts[0]);
        for i in 1..(pts.len() - 1) {
            let a = *out.last().unwrap_or(&pts[0]);
            let b = pts[i];
            let c = pts[i + 1];
            let cross =
                i64::from(b.0 - a.0) * i64::from(c.1 - b.1) - i64::from(b.1 - a.1) * i64::from(c.0 - b.0);
            if cross != 0 {
                out.push(b);
            }
        }
        if let Some(&last) = pts.last() {
            out.push(last);
        }
        out
    } else {
        let n = pts.len();
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let a = pts[(i + n - 1) % n];
            let b = pts[i];
            let c = pts[(i + 1) % n];
            let cross =
                i64::from(b.0 - a.0) * i64::from(c.1 - b.1) - i64::from(b.1 - a.1) * i64::from(c.0 - b.0);
            if cross != 0 {
                out.push(b);
            }
        }
        out
    }
}

/// Stitches directed unit grid edges inside one chunk into closed loops and open chains (with
/// cross-chunk ghost continuations).
fn stitch_chunk_chains(grid: &TilemapCollider2d, edges: &[GridEdge], world_origin: Vec2) -> Vec<PlanarChain> {
    if edges.is_empty() {
        return Vec::new();
    }
    let chunk_edge_set: BTreeSet<GridEdge> = edges.iter().copied().collect();
    let mut outgoing: BTreeMap<GridPt, Vec<GridPt>> = BTreeMap::new();
    let mut incoming_count: BTreeMap<GridPt, usize> = BTreeMap::new();
    for &(u, v) in edges {
        outgoing.entry(u).or_default().push(v);
        *incoming_count.entry(v).or_insert(0) += 1;
    }
    for targets in outgoing.values_mut() {
        targets.sort_unstable();
    }

    let mut used: BTreeSet<GridEdge> = BTreeSet::new();
    let mut chains: Vec<PlanarChain> = Vec::new();

    // Helper: pick next unused outgoing edge from `cur`, preferring solid-on-left continuity.
    let pick_next =
        |cur: GridPt, prev_dir: Option<(i32, i32)>, used: &BTreeSet<GridEdge>| -> Option<GridPt> {
            let targets = outgoing.get(&cur)?;
            let unused: Vec<GridPt> = targets
                .iter()
                .copied()
                .filter(|&nxt| !used.contains(&(cur, nxt)))
                .collect();
            if unused.is_empty() {
                return None;
            }
            if unused.len() == 1 || prev_dir.is_none() {
                return Some(unused[0]);
            }
            let d = prev_dir.unwrap_or((1, 0));
            // At a 4-way saddle vertex, prefer a right turn (outer boundary stays simple), then
            // straight, then left turn.
            let right = (d.1, -d.0);
            let left = (-d.1, d.0);
            for pref in [right, d, left] {
                if let Some(&nxt) = unused.iter().find(|&&nxt| (nxt.0 - cur.0, nxt.1 - cur.1) == pref) {
                    return Some(nxt);
                }
            }
            Some(unused[0])
        };

    let to_world = |pt: GridPt| -> [f32; 2] {
        [
            world_origin.x + pt.0 as f32 * grid.tile_size.x,
            world_origin.y + pt.1 as f32 * grid.tile_size.y,
        ]
    };

    // Pass 1: trace open chains starting from vertices with more outgoing than incoming edges.
    let open_starts: Vec<GridPt> = outgoing
        .iter()
        .filter(|(u, outs)| outs.len() > incoming_count.get(u).copied().unwrap_or(0))
        .map(|(&u, _)| u)
        .collect();

    for start in open_starts {
        while let Some(first_next) = pick_next(start, None, &used) {
            let mut raw: Vec<GridPt> = vec![start, first_next];
            used.insert((start, first_next));
            let mut prev_dir = (first_next.0 - start.0, first_next.1 - start.1);
            let mut cur = first_next;
            while cur != start {
                let Some(nxt) = pick_next(cur, Some(prev_dir), &used) else {
                    break;
                };
                used.insert((cur, nxt));
                prev_dir = (nxt.0 - cur.0, nxt.1 - cur.1);
                raw.push(nxt);
                cur = nxt;
            }
            let closed = cur == start && raw.len() >= 4;
            if closed {
                raw.pop();
            }
            let first_dir = (raw[1].0 - raw[0].0, raw[1].1 - raw[0].1);
            let last_dir = {
                let k = raw.len();
                (raw[k - 1].0 - raw[k - 2].0, raw[k - 1].1 - raw[k - 2].1)
            };
            let simplified = simplify_collinear(&raw, closed);
            if simplified.len() < if closed { 3 } else { 2 } {
                continue;
            }
            let world_pts: Vec<[f32; 2]> = simplified.iter().copied().map(to_world).collect();
            if closed {
                chains.push(PlanarChain::closed(world_pts));
            } else {
                let ghost_prev =
                    find_ghost_neighbor(grid, simplified[0], first_dir, &chunk_edge_set, true).map(to_world);
                let ghost_next = find_ghost_neighbor(
                    grid,
                    *simplified.last().unwrap_or(&simplified[0]),
                    last_dir,
                    &chunk_edge_set,
                    false,
                )
                .map(to_world);
                chains.push(PlanarChain::open(world_pts).with_ghosts(ghost_prev, ghost_next));
            }
        }
    }

    // Pass 2: trace remaining edges as closed loops.
    let all_starts: Vec<GridPt> = outgoing.keys().copied().collect();
    for start in all_starts {
        while let Some(first_next) = pick_next(start, None, &used) {
            let mut raw: Vec<GridPt> = vec![start, first_next];
            used.insert((start, first_next));
            let mut prev_dir = (first_next.0 - start.0, first_next.1 - start.1);
            let mut cur = first_next;
            while cur != start {
                let Some(nxt) = pick_next(cur, Some(prev_dir), &used) else {
                    break;
                };
                used.insert((cur, nxt));
                prev_dir = (nxt.0 - cur.0, nxt.1 - cur.1);
                raw.push(nxt);
                cur = nxt;
            }
            let closed = cur == start && raw.len() >= 4;
            if closed {
                raw.pop();
            }
            let simplified = simplify_collinear(&raw, closed);
            if simplified.len() < if closed { 3 } else { 2 } {
                continue;
            }
            let world_pts: Vec<[f32; 2]> = simplified.iter().copied().map(to_world).collect();
            if closed {
                chains.push(PlanarChain::closed(world_pts));
            } else {
                let first_dir = (raw[1].0 - raw[0].0, raw[1].1 - raw[0].1);
                let k = raw.len();
                let last_dir = (raw[k - 1].0 - raw[k - 2].0, raw[k - 1].1 - raw[k - 2].1);
                let ghost_prev =
                    find_ghost_neighbor(grid, simplified[0], first_dir, &chunk_edge_set, true).map(to_world);
                let ghost_next = find_ghost_neighbor(
                    grid,
                    *simplified.last().unwrap_or(&simplified[0]),
                    last_dir,
                    &chunk_edge_set,
                    false,
                )
                .map(to_world);
                chains.push(PlanarChain::open(world_pts).with_ghosts(ghost_prev, ghost_next));
            }
        }
    }

    chains
}

/// Builds the static planar `Shape` for chunk `(cx, cy)` of `grid`, or `None` if the chunk is
/// empty or has invalid dimensions.
#[must_use]
pub fn build_tilemap_chunk_shape(
    grid: &TilemapCollider2d,
    world_offset: Vec2,
    cx: usize,
    cy: usize,
    slab: f32,
) -> Option<Shape> {
    if grid.width == 0
        || grid.height == 0
        || !point_ok(grid.origin)
        || !point_ok(world_offset)
        || !grid.tile_size.is_finite()
        || grid.tile_size.x <= 0.0
        || grid.tile_size.y <= 0.0
    {
        return None;
    }
    let cs = grid.effective_chunk_size();
    let x0 = cx * cs;
    let y0 = cy * cs;
    if x0 >= grid.width || y0 >= grid.height {
        return None;
    }
    let x1 = (x0 + cs).min(grid.width);
    let y1 = (y0 + cs).min(grid.height);
    let world_origin = world_offset + grid.origin;

    let mut edges: Vec<GridEdge> = Vec::new();
    let mut poly_children: Vec<CompoundChild> = Vec::new();

    for ty in y0..y1 {
        for tx in x0..x1 {
            match grid.cell(tx, ty) {
                Some(TileCell2d::Solid) => emit_cell_boundary_edges(grid, tx, ty, &mut edges),
                Some(TileCell2d::Polygons(polys)) => {
                    let cell_base = Vec2::new(
                        world_origin.x + tx as f32 * grid.tile_size.x,
                        world_origin.y + ty as f32 * grid.tile_size.y,
                    );
                    for poly in polys {
                        if poly.len() < 3 || !poly.iter().all(|p| point_ok(*p)) {
                            continue;
                        }
                        let mut ring: Vec<[f32; 2]> = poly
                            .iter()
                            .map(|p| [cell_base.x + p.x, cell_base.y + p.y])
                            .collect();
                        let area = planar_polygon_area(&ring);
                        if !area.is_finite() || area.abs() <= 1.0e-12 {
                            continue;
                        }
                        if area < 0.0 {
                            ring.reverse();
                        }
                        if let Ok(comp) =
                            decompose_planar_polygon_with_limit(&ring, slab, MAX_PLANAR_POLYGON_VERTICES)
                        {
                            for child in comp.children() {
                                poly_children.push(child.clone());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let outline_shape = if edges.is_empty() {
        None
    } else {
        let chains = stitch_chunk_chains(grid, &edges, world_origin);
        if chains.is_empty() {
            None
        } else {
            Shape::planar_outline(&chains, slab).ok()
        }
    };

    match (outline_shape, poly_children.len()) {
        (None, 0) => None,
        (Some(mesh), 0) => Some(mesh),
        (None, 1) => Some(poly_children.swap_remove(0).shape),
        (None, _) => Compound::new(poly_children).ok().map(Shape::Compound),
        (Some(mesh), _) => {
            let mut all = Vec::with_capacity(1 + poly_children.len());
            all.push(CompoundChild::new(mesh, CoreTransform::IDENTITY));
            all.extend(poly_children);
            Compound::new(all).ok().map(Shape::Compound)
        }
    }
}
