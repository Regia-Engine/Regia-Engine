// SPDX-License-Identifier: MPL-2.0
//! Conservative integer-millimeter 3D voxelization for sparse voxel octree tiles (ADR-17305).
//!
//! Uses an exact `i128` separating-axis test (Akenine-Möller 2001) against each voxel AABB
//! inflated by `agent_radius_mm`, so no free voxel contains any point within `agent_radius_mm` of
//! any input triangle. Top-down triangle filtering skips empty octants without allocating, and
//! bottom-up collapse merges uniform free or occupied subtrees.

use super::solid::{Shell, closed_shells};
use super::{FlightBuildParams, FlightTile, NodeKind, NodeLink, OctreeNode, TileCoord};

/// Precomputed triangle data for exact integer-millimeter AABB overlap testing (Akenine-Möller
/// 2001, 13 separating axes in `i128`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct TriSat {
    v0: [i64; 3],
    v1: [i64; 3],
    v2: [i64; 3],
    /// Inflated triangle AABB min (tri_min - radius).
    inf_min: [i64; 3],
    /// Inflated triangle AABB max (tri_max + radius).
    inf_max: [i64; 3],
    /// Edges `e0 = v1 - v0`, `e1 = v2 - v1`, `e2 = v0 - v2`.
    edges: [[i64; 3]; 3],
    /// Face normal `e0 x e1` and its component absolute values.
    normal: [i128; 3],
    abs_normal: [i128; 3],
}

impl TriSat {
    /// Precomputes SAT invariants for one triangle in millimeters, inflated by `radius_mm`.
    pub(crate) fn new(tri: [[i32; 3]; 3], radius_mm: i64) -> Self {
        let v0 = [i64::from(tri[0][0]), i64::from(tri[0][1]), i64::from(tri[0][2])];
        let v1 = [i64::from(tri[1][0]), i64::from(tri[1][1]), i64::from(tri[1][2])];
        let v2 = [i64::from(tri[2][0]), i64::from(tri[2][1]), i64::from(tri[2][2])];

        let min3 = |a: i64, b: i64, c: i64| a.min(b).min(c);
        let max3 = |a: i64, b: i64, c: i64| a.max(b).max(c);

        let inf_min = [
            min3(v0[0], v1[0], v2[0]) - radius_mm,
            min3(v0[1], v1[1], v2[1]) - radius_mm,
            min3(v0[2], v1[2], v2[2]) - radius_mm,
        ];
        let inf_max = [
            max3(v0[0], v1[0], v2[0]) + radius_mm,
            max3(v0[1], v1[1], v2[1]) + radius_mm,
            max3(v0[2], v1[2], v2[2]) + radius_mm,
        ];

        let e0 = [v1[0] - v0[0], v1[1] - v0[1], v1[2] - v0[2]];
        let e1 = [v2[0] - v1[0], v2[1] - v1[1], v2[2] - v1[2]];
        let e2 = [v0[0] - v2[0], v0[1] - v2[1], v0[2] - v2[2]];

        let nx = i128::from(e0[1]) * i128::from(e1[2]) - i128::from(e0[2]) * i128::from(e1[1]);
        let ny = i128::from(e0[2]) * i128::from(e1[0]) - i128::from(e0[0]) * i128::from(e1[2]);
        let nz = i128::from(e0[0]) * i128::from(e1[1]) - i128::from(e0[1]) * i128::from(e1[0]);

        Self {
            v0,
            v1,
            v2,
            inf_min,
            inf_max,
            edges: [e0, e1, e2],
            normal: [nx, ny, nz],
            abs_normal: [nx.abs(), ny.abs(), nz.abs()],
        }
    }

    /// Exact AABB-vs-inflated-triangle overlap test against `[box_min, box_max]`.
    ///
    /// Equivalently tests the uninflated triangle against `[box_min - radius, box_max + radius]`.
    /// All arithmetic is exact `i128` after doubling coordinates so half-extents stay exact
    /// integers even for odd box sizes.
    #[inline]
    pub(crate) fn overlaps_box(&self, box_min: [i64; 3], box_max: [i64; 3], radius_mm: i64) -> bool {
        // 1. Box-face axes (fast AABB rejection using pre-inflated triangle bounds).
        if self.inf_max[0] < box_min[0]
            || self.inf_min[0] > box_max[0]
            || self.inf_max[1] < box_min[1]
            || self.inf_min[1] > box_max[1]
            || self.inf_max[2] < box_min[2]
            || self.inf_min[2] > box_max[2]
        {
            return false;
        }

        // Scale by 2 so center `c2 = min + max` and inflated half-extent
        // `h2 = (max - min) + 2 * radius` are exact integers with no division truncation.
        let c2 = [
            box_min[0] + box_max[0],
            box_min[1] + box_max[1],
            box_min[2] + box_max[2],
        ];
        let h2 = [
            i128::from((box_max[0] - box_min[0]) + 2 * radius_mm),
            i128::from((box_max[1] - box_min[1]) + 2 * radius_mm),
            i128::from((box_max[2] - box_min[2]) + 2 * radius_mm),
        ];

        let u0 = [
            i128::from(2 * self.v0[0] - c2[0]),
            i128::from(2 * self.v0[1] - c2[1]),
            i128::from(2 * self.v0[2] - c2[2]),
        ];
        let u1 = [
            i128::from(2 * self.v1[0] - c2[0]),
            i128::from(2 * self.v1[1] - c2[1]),
            i128::from(2 * self.v1[2] - c2[2]),
        ];
        let u2 = [
            i128::from(2 * self.v2[0] - c2[0]),
            i128::from(2 * self.v2[1] - c2[1]),
            i128::from(2 * self.v2[2] - c2[2]),
        ];

        // 2. Triangle plane normal axis: `|normal · u0| <= |normal| · h2`.
        let plane_dist = (self.normal[0] * u0[0] + self.normal[1] * u0[1] + self.normal[2] * u0[2]).abs();
        let plane_rad = self.abs_normal[0] * h2[0] + self.abs_normal[1] * h2[1] + self.abs_normal[2] * h2[2];
        if plane_dist > plane_rad {
            return false;
        }

        // 3. Nine edge cross-product axes `edge x {X, Y, Z}`.
        for e in &self.edges {
            let ex = i128::from(e[0]);
            let ey = i128::from(e[1]);
            let ez = i128::from(e[2]);
            let aex = ex.abs();
            let aey = ey.abs();
            let aez = ez.abs();

            // Axis a_x = e x (1, 0, 0) = (0, ez, -ey)
            if aez != 0 || aey != 0 {
                let p0 = ez * u0[1] - ey * u0[2];
                let p1 = ez * u1[1] - ey * u1[2];
                let p2 = ez * u2[1] - ey * u2[2];
                let r = aez * h2[1] + aey * h2[2];
                if p0.min(p1).min(p2) > r || p0.max(p1).max(p2) < -r {
                    return false;
                }
            }

            // Axis a_y = e x (0, 1, 0) = (-ez, 0, ex)
            if aez != 0 || aex != 0 {
                let p0 = -ez * u0[0] + ex * u0[2];
                let p1 = -ez * u1[0] + ex * u1[2];
                let p2 = -ez * u2[0] + ex * u2[2];
                let r = aez * h2[0] + aex * h2[2];
                if p0.min(p1).min(p2) > r || p0.max(p1).max(p2) < -r {
                    return false;
                }
            }

            // Axis a_z = e x (0, 0, 1) = (ey, -ex, 0)
            if aey != 0 || aex != 0 {
                let p0 = ey * u0[0] - ex * u0[1];
                let p1 = ey * u1[0] - ex * u1[1];
                let p2 = ey * u2[0] - ex * u2[1];
                let r = aey * h2[0] + aex * h2[1];
                if p0.min(p1).min(p2) > r || p0.max(p1).max(p2) < -r {
                    return false;
                }
            }
        }

        true
    }
}

/// Exact bit index `(0..64)` inside a 4×4×4 leaf brick mask for local coordinates `lx, ly, lz ∈ 0..4`.
#[inline]
pub(crate) const fn leaf_bit(lx: u8, ly: u8, lz: u8) -> u8 {
    (lx & 3) | ((ly & 3) << 2) | ((lz & 3) << 4)
}

/// Builds one deterministic [`FlightTile`] from the input triangles overlapping its radius-inflated
/// bounds. Pure function of `(params, coord, triangles_mm)`: safe to invoke across any number of
/// threads and stitch in canonical tile order.
pub(crate) fn build_tile(
    params: &FlightBuildParams,
    coord: TileCoord,
    triangles_mm: &[[[i32; 3]; 3]],
) -> FlightTile {
    let shells = closed_shells(triangles_mm);
    build_prepared(params, coord, triangles_mm, &shells)
}

pub(super) fn build_prepared(
    params: &FlightBuildParams,
    coord: TileCoord,
    triangles_mm: &[[[i32; 3]; 3]],
    shells: &[Shell],
) -> FlightTile {
    let _span = tracing::trace_span!(
        "det_flight_build_tile",
        tx = coord.x,
        ty = coord.y,
        tz = coord.z,
        triangles = triangles_mm.len()
    )
    .entered();

    let voxel_mm = i64::from(params.voxel_size_mm);
    let tile_voxels = i64::from(params.tile_voxels);
    let radius_mm = i64::from(params.agent_radius_mm);
    let root_size_log2 = params.root_size_log2();

    let tile_origin_mm = [
        i64::from(coord.x) * tile_voxels * voxel_mm,
        i64::from(coord.y) * tile_voxels * voxel_mm,
        i64::from(coord.z) * tile_voxels * voxel_mm,
    ];
    let tile_max_mm = [
        tile_origin_mm[0] + tile_voxels * voxel_mm,
        tile_origin_mm[1] + tile_voxels * voxel_mm,
        tile_origin_mm[2] + tile_voxels * voxel_mm,
    ];

    // Cull triangles once against the full tile box before allocating any octree nodes.
    let mut tris = Vec::new();
    for &tri in triangles_mm {
        let sat = TriSat::new(tri, radius_mm);
        if sat.overlaps_box(tile_origin_mm, tile_max_mm, radius_mm) {
            tris.push(sat);
        }
    }

    let local_shells: Vec<_> = shells
        .iter()
        .filter(|shell| shell.overlaps(tile_origin_mm, tile_max_mm))
        .collect();
    if tris.is_empty() && local_shells.is_empty() {
        // Empty sky tile: single root node (zero leaf bricks).
        return FlightTile {
            coord,
            nodes: vec![OctreeNode {
                size_log2: root_size_log2,
                kind: NodeKind::Free,
                parent: u32::MAX,
                payload: 0,
                voxel_min: [0, 0, 0],
                neighbors: [NodeLink::NONE; 6],
            }],
            leaf_masks: Vec::new(),
            occupied_voxels: 0,
        };
    }

    let mut nodes = Vec::with_capacity(64);
    let mut leaf_masks = Vec::with_capacity(32);
    let all_indices: Vec<u32> = (0..tris.len() as u32).collect();

    // Reserve root node at index 0.
    nodes.push(OctreeNode {
        size_log2: root_size_log2,
        kind: NodeKind::Free,
        parent: u32::MAX,
        payload: 0,
        voxel_min: [0, 0, 0],
        neighbors: [NodeLink::NONE; 6],
    });

    let mut ctx = BuildCtx {
        tris: &tris,
        shells: &local_shells,
        tile_origin_mm,
        voxel_mm,
        radius_mm,
        nodes: &mut nodes,
        leaf_masks: &mut leaf_masks,
        occupied_voxels: 0,
    };

    ctx.subdivide(0, root_size_log2, [0, 0, 0], &all_indices);

    let occupied_voxels = ctx.occupied_voxels;
    FlightTile {
        coord,
        nodes,
        leaf_masks,
        occupied_voxels,
    }
}

struct BuildCtx<'a> {
    tris: &'a [TriSat],
    shells: &'a [&'a Shell],
    tile_origin_mm: [i64; 3],
    voxel_mm: i64,
    radius_mm: i64,
    nodes: &'a mut Vec<OctreeNode>,
    leaf_masks: &'a mut Vec<u64>,
    occupied_voxels: u32,
}

impl BuildCtx<'_> {
    fn subdivide(&mut self, node_idx: u32, size_log2: u8, voxel_min: [u16; 3], tri_ids: &[u32]) {
        if tri_ids.is_empty() {
            // No surface intersects this octant, so a single interior sample classifies it all.
            let point = std::array::from_fn(|i| {
                self.tile_origin_mm[i] + i64::from(voxel_min[i]) * self.voxel_mm + self.voxel_mm / 2
            });
            if self.shells.iter().any(|shell| shell.contains(point)) {
                self.nodes[node_idx as usize].kind = NodeKind::Occupied;
                self.occupied_voxels += 1u32 << (3 * size_log2);
            }
            return;
        }

        // Base case: 4×4×4 leaf brick (`size_log2 == 2`).
        if size_log2 == 2 {
            let mask = self.rasterize_leaf_brick(voxel_min, tri_ids);
            if mask == 0 {
                self.nodes[node_idx as usize].kind = NodeKind::Free;
                self.nodes[node_idx as usize].payload = 0;
            } else if mask == u64::MAX {
                self.nodes[node_idx as usize].kind = NodeKind::Occupied;
                self.nodes[node_idx as usize].payload = 0;
                self.occupied_voxels = self.occupied_voxels.saturating_add(64);
            } else {
                let mask_idx = self.leaf_masks.len() as u32;
                self.leaf_masks.push(mask);
                self.nodes[node_idx as usize].kind = NodeKind::LeafMask;
                self.nodes[node_idx as usize].payload = mask_idx;
                self.occupied_voxels = self.occupied_voxels.saturating_add(mask.count_ones());
            }
            return;
        }

        // Interior node: allocate 8 children contiguously in fixed octant order
        // `oct = (ox & 1) | ((oy & 1) << 1) | ((oz & 1) << 2)`.
        let child_size_log2 = size_log2 - 1;
        let half_voxels = 1u16 << child_size_log2;
        let child_span_mm = i64::from(half_voxels) * self.voxel_mm;
        let child_base = self.nodes.len() as u32;
        let leaf_mark_before = self.leaf_masks.len();
        let occ_before = self.occupied_voxels;

        self.nodes[node_idx as usize].kind = NodeKind::Mixed;
        self.nodes[node_idx as usize].payload = child_base;

        for oct in 0..8u16 {
            let cx = voxel_min[0] + (oct & 1) * half_voxels;
            let cy = voxel_min[1] + ((oct >> 1) & 1) * half_voxels;
            let cz = voxel_min[2] + ((oct >> 2) & 1) * half_voxels;
            self.nodes.push(OctreeNode {
                size_log2: child_size_log2,
                kind: NodeKind::Free,
                parent: node_idx,
                payload: 0,
                voxel_min: [cx, cy, cz],
                neighbors: [NodeLink::NONE; 6],
            });
        }

        let mut child_tris = Vec::new();
        for oct in 0..8u32 {
            let child_idx = child_base + oct;
            let cmin_v = self.nodes[child_idx as usize].voxel_min;
            let cmin_mm = [
                self.tile_origin_mm[0] + i64::from(cmin_v[0]) * self.voxel_mm,
                self.tile_origin_mm[1] + i64::from(cmin_v[1]) * self.voxel_mm,
                self.tile_origin_mm[2] + i64::from(cmin_v[2]) * self.voxel_mm,
            ];
            let cmax_mm = [
                cmin_mm[0] + child_span_mm,
                cmin_mm[1] + child_span_mm,
                cmin_mm[2] + child_span_mm,
            ];

            child_tris.clear();
            for &tid in tri_ids {
                if self.tris[tid as usize].overlaps_box(cmin_mm, cmax_mm, self.radius_mm) {
                    child_tris.push(tid);
                }
            }
            if !child_tris.is_empty() || !self.shells.is_empty() {
                self.subdivide(child_idx, child_size_log2, cmin_v, &child_tris);
            }
        }

        // Bottom-up uniform collapse: if all 8 children are Free or all 8 are Occupied, drop them.
        let base = child_base as usize;
        let all_free = (0..8).all(|k| self.nodes[base + k].kind == NodeKind::Free);
        let all_occ = (0..8).all(|k| self.nodes[base + k].kind == NodeKind::Occupied);
        if all_free || all_occ {
            // Because children were appended last and uniform children have no deeper nodes or
            // leaf masks, truncating to `child_base` reclaims all 8 slots cleanly.
            self.nodes.truncate(base);
            self.leaf_masks.truncate(leaf_mark_before);
            self.nodes[node_idx as usize].kind = if all_free {
                NodeKind::Free
            } else {
                NodeKind::Occupied
            };
            self.nodes[node_idx as usize].payload = 0;
            if all_free {
                self.occupied_voxels = occ_before;
            }
        }
    }

    fn rasterize_leaf_brick(&self, voxel_min: [u16; 3], tri_ids: &[u32]) -> u64 {
        let mut mask = 0u64;
        let brick_min_mm = [
            self.tile_origin_mm[0] + i64::from(voxel_min[0]) * self.voxel_mm,
            self.tile_origin_mm[1] + i64::from(voxel_min[1]) * self.voxel_mm,
            self.tile_origin_mm[2] + i64::from(voxel_min[2]) * self.voxel_mm,
        ];
        let v = self.voxel_mm;

        for &tid in tri_ids {
            if mask == u64::MAX {
                break;
            }
            let sat = &self.tris[tid as usize];

            // Clamp the inflated triangle's AABB to local 0..4 voxel indices inside this brick.
            let x0 = ((sat.inf_min[0] - brick_min_mm[0]).div_euclid(v)).clamp(0, 3) as u8;
            let x1 = ((sat.inf_max[0] - brick_min_mm[0]).div_euclid(v)).clamp(0, 3) as u8;
            let y0 = ((sat.inf_min[1] - brick_min_mm[1]).div_euclid(v)).clamp(0, 3) as u8;
            let y1 = ((sat.inf_max[1] - brick_min_mm[1]).div_euclid(v)).clamp(0, 3) as u8;
            let z0 = ((sat.inf_min[2] - brick_min_mm[2]).div_euclid(v)).clamp(0, 3) as u8;
            let z1 = ((sat.inf_max[2] - brick_min_mm[2]).div_euclid(v)).clamp(0, 3) as u8;

            for lz in z0..=z1 {
                let vz_min = brick_min_mm[2] + i64::from(lz) * v;
                let vz_max = vz_min + v;
                for ly in y0..=y1 {
                    let vy_min = brick_min_mm[1] + i64::from(ly) * v;
                    let vy_max = vy_min + v;
                    for lx in x0..=x1 {
                        let bit = 1u64 << leaf_bit(lx, ly, lz);
                        if (mask & bit) != 0 {
                            continue;
                        }
                        let vx_min = brick_min_mm[0] + i64::from(lx) * v;
                        let vx_max = vx_min + v;
                        if sat.overlaps_box(
                            [vx_min, vy_min, vz_min],
                            [vx_max, vy_max, vz_max],
                            self.radius_mm,
                        ) {
                            mask |= bit;
                        }
                    }
                }
            }
        }
        if !self.shells.is_empty() {
            let mut untested = !mask;
            while untested != 0 {
                let bit = untested.trailing_zeros();
                untested &= untested - 1;
                let point =
                    std::array::from_fn(|i| brick_min_mm[i] + i64::from((bit >> (2 * i)) & 3) * v + v / 2);
                if self.shells.iter().any(|shell| shell.contains(point)) {
                    mask |= 1u64 << bit;
                }
            }
        }
        mask
    }
}
