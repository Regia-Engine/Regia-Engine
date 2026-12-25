// SPDX-License-Identifier: ISC
// Portions ported from botanic-gen (https://github.com/Zicore/botanic-gen, commit edf3a8b90a440ac90e0e0e849b318ccdc5a0167d).
// Copyright (c) Zicore
//
// Permission to use, copy, modify, and/or distribute this software for any
// purpose with or without fee is hereby granted, provided that the above
// copyright notice and this permission notice appear in all copies.
//
// THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
// WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
// MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
// ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
// WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
// ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
// OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
//! Per-vertex sky visibility and crown normals for a plant mesh.
//!
//! Leaf triangle area is splatted into a coarse grid, blurred, and marched toward a fixed set of
//! sky directions. Beer-Lambert transmittance is the sky the vertex sees. Crown normals pull each
//! leaf normal toward the canopy hull and lift normals that point down. Vertex colour stores the
//! green-biased ambient occlusion in rgb and the sky visibility in alpha. Positions, indices,
//! uvs and wind attributes are left as they were.

use crate::plant::{PlantMesh, SlotKind};

/// Ambient-occlusion strength used when a plant export asks for crown light.
pub const CROWN_AO_STRENGTH: f32 = 0.7;
/// How far leaf normals blend toward the canopy hull when crown light is on.
pub const CROWN_NORMAL_BLEND: f32 = 0.55;

const GRID_MIN: usize = 3;
const GRID_MAX: usize = 28;

#[derive(Clone, Copy)]
struct SkyDir {
    x: f32,
    y: f32,
    z: f32,
    w: f32,
}

fn finite(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

fn clampf(v: f32, lo: f32, hi: f32) -> f32 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let span = edge1 - edge0;
    let t = if span.abs() < 1.0e-8 {
        if x >= edge1 { 1.0 } else { 0.0 }
    } else {
        clampf((x - edge0) / span, 0.0, 1.0)
    };
    t * t * (3.0 - 2.0 * t)
}

fn sky_dirs() -> [SkyDir; 13] {
    let mut dirs = [SkyDir {
        x: 0.0,
        y: 1.0,
        z: 0.0,
        w: 0.16,
    }; 13];
    let mut n = 1usize;
    for (el_deg, turn) in [(50.0_f32, 0.4_f32), (16.0, 0.9)] {
        let el = el_deg.to_radians();
        let (sy, cy) = el.sin_cos();
        for k in 0..6 {
            let az = (k as f32 / 6.0) * std::f32::consts::TAU + turn;
            let (sz, cz) = az.sin_cos();
            dirs[n] = SkyDir {
                x: cy * cz,
                y: sy,
                z: cy * sz,
                w: 0.07,
            };
            n += 1;
        }
    }
    dirs
}

fn cell_index(nx: usize, ny: usize, x: usize, y: usize, z: usize) -> usize {
    (z * ny + y) * nx + x
}

struct Grid {
    dens: Vec<f32>,
    nx: usize,
    ny: usize,
    nz: usize,
    origin: [f32; 3],
    cell: f32,
    empty: bool,
}

fn build_grid(mesh: &PlantMesh) -> Grid {
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    let mut any = false;
    for slot in &mesh.slots {
        for p in &slot.positions {
            if !p.iter().all(|c| c.is_finite()) {
                continue;
            }
            any = true;
            for k in 0..3 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
    }
    if !any {
        return Grid {
            dens: Vec::new(),
            nx: 0,
            ny: 0,
            nz: 0,
            origin: [0.0; 3],
            cell: 1.0,
            empty: true,
        };
    }
    let ext = [hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]];
    let cell = (ext[0].max(ext[1]).max(ext[2]) / 20.0).max(1.0e-3);
    let dims = ext.map(|e| {
        let n = (e / cell).ceil() as usize + 2;
        n.clamp(GRID_MIN, GRID_MAX)
    });
    let (nx, ny, nz) = (dims[0], dims[1], dims[2]);
    let origin = [lo[0] - cell, lo[1] - cell, lo[2] - cell];
    let k = (0.5 * 0.5 * 0.55) / (cell * cell * cell);
    let mut dens = vec![0.0_f32; nx * ny * nz];
    let mut leaf_area = 0.0_f32;
    for slot in mesh.slots.iter().filter(|s| s.kind == SlotKind::Leaf) {
        let pos = &slot.positions;
        let idx = &slot.indices;
        let mut t = 0usize;
        while t + 2 < idx.len() {
            let ia = idx[t] as usize;
            let ib = idx[t + 1] as usize;
            let ic = idx[t + 2] as usize;
            t += 3;
            if ia >= pos.len() || ib >= pos.len() || ic >= pos.len() {
                continue;
            }
            let a = pos[ia];
            let b = pos[ib];
            let c = pos[ic];
            if !a.iter().chain(b.iter()).chain(c.iter()).all(|v| v.is_finite()) {
                continue;
            }
            let ux = b[0] - a[0];
            let uy = b[1] - a[1];
            let uz = b[2] - a[2];
            let vx = c[0] - a[0];
            let vy = c[1] - a[1];
            let vz = c[2] - a[2];
            let cx = uy * vz - uz * vy;
            let cy = uz * vx - ux * vz;
            let cz = ux * vy - uy * vx;
            let area = 0.5 * (cx * cx + cy * cy + cz * cz).sqrt();
            if !area.is_finite() || area <= 0.0 {
                continue;
            }
            leaf_area += area;
            let mx = (a[0] + b[0] + c[0]) / 3.0;
            let my = (a[1] + b[1] + c[1]) / 3.0;
            let mz = (a[2] + b[2] + c[2]) / 3.0;
            let samples = [
                [mx, my, mz],
                [(mx + a[0]) * 0.5, (my + a[1]) * 0.5, (mz + a[2]) * 0.5],
                [(mx + b[0]) * 0.5, (my + b[1]) * 0.5, (mz + b[2]) * 0.5],
                [(mx + c[0]) * 0.5, (my + c[1]) * 0.5, (mz + c[2]) * 0.5],
            ];
            for s in samples {
                let ix = clampf((s[0] - origin[0]) / cell, 0.0, (nx - 1) as f32) as usize;
                let iy = clampf((s[1] - origin[1]) / cell, 0.0, (ny - 1) as f32) as usize;
                let iz = clampf((s[2] - origin[2]) / cell, 0.0, (nz - 1) as f32) as usize;
                dens[cell_index(nx, ny, ix, iy, iz)] += area * 0.25 * k;
            }
        }
    }
    if leaf_area <= 0.0 {
        return Grid {
            dens: Vec::new(),
            nx,
            ny,
            nz,
            origin,
            cell,
            empty: true,
        };
    }
    for (axis, len) in dims.iter().copied().enumerate() {
        let step = match axis {
            0 => 1,
            1 => nx,
            _ => nx * ny,
        };
        let mut out = vec![0.0_f32; dens.len()];
        for i in 0..dens.len() {
            let pos = match axis {
                0 => i % nx,
                1 => (i / nx) % ny,
                _ => i / (nx * ny),
            };
            let mut acc = dens[i] * 2.0;
            if pos > 0 {
                acc += dens[i - step];
            }
            if pos + 1 < len {
                acc += dens[i + step];
            }
            out[i] = acc * 0.25;
        }
        dens = out;
    }
    let dirs = sky_dirs();
    let mut vis = vec![0.0_f32; dens.len()];
    let max_steps = nx + ny + nz + 2;
    for iz in 0..nz {
        for iy in 0..ny {
            for ix in 0..nx {
                let mut sum = 0.0_f32;
                for d in &dirs {
                    // Start one cell out so a card does not hide the sky from itself.
                    // A step that leaves the grid, including below it, is outside the volume.
                    let mut x = ix as f32 + 0.5 + d.x;
                    let mut y = iy as f32 + 0.5 + d.y;
                    let mut z = iz as f32 + 0.5 + d.z;
                    let mut depth = 0.0_f32;
                    let mut steps = 0usize;
                    while x >= 0.0 && y >= 0.0 && z >= 0.0 && x < nx as f32 && y < ny as f32 && z < nz as f32
                    {
                        let sx = x as usize;
                        let sy = y as usize;
                        let sz = z as usize;
                        depth += dens[cell_index(nx, ny, sx, sy, sz)];
                        x += d.x;
                        y += d.y;
                        z += d.z;
                        steps += 1;
                        if steps > max_steps {
                            break;
                        }
                    }
                    let trans = (-depth * cell).exp();
                    sum += d.w * if trans.is_finite() { trans } else { 0.0 };
                }
                vis[cell_index(nx, ny, ix, iy, iz)] = sum;
            }
        }
    }
    Grid {
        dens: vis,
        nx,
        ny,
        nz,
        origin,
        cell,
        empty: false,
    }
}

impl Grid {
    fn sky_at(&self, p: [f32; 3]) -> f32 {
        if self.empty || self.nx < 2 || !p.iter().all(|c| c.is_finite()) {
            return 1.0;
        }
        let fx = clampf(
            (p[0] - self.origin[0]) / self.cell - 0.5,
            0.0,
            self.nx as f32 - 1.001,
        );
        let fy = clampf(
            (p[1] - self.origin[1]) / self.cell - 0.5,
            0.0,
            self.ny as f32 - 1.001,
        );
        let fz = clampf(
            (p[2] - self.origin[2]) / self.cell - 0.5,
            0.0,
            self.nz as f32 - 1.001,
        );
        let ix = fx as usize;
        let iy = fy as usize;
        let iz = fz as usize;
        let tx = fx - ix as f32;
        let ty = fy - iy as f32;
        let tz = fz - iz as f32;
        let sample = |x: usize, y: usize, z: usize| self.dens[cell_index(self.nx, self.ny, x, y, z)];
        let a = sample(ix, iy, iz) + (sample(ix + 1, iy, iz) - sample(ix, iy, iz)) * tx;
        let b = sample(ix, iy + 1, iz) + (sample(ix + 1, iy + 1, iz) - sample(ix, iy + 1, iz)) * tx;
        let c = sample(ix, iy, iz + 1) + (sample(ix + 1, iy, iz + 1) - sample(ix, iy, iz + 1)) * tx;
        let d =
            sample(ix, iy + 1, iz + 1) + (sample(ix + 1, iy + 1, iz + 1) - sample(ix, iy + 1, iz + 1)) * tx;
        let lo = a + (b - a) * ty;
        let hi = c + (d - c) * ty;
        clampf(lo + (hi - lo) * tz, 0.0, 1.0)
    }
}

fn bounds_of(positions: impl Iterator<Item = [f32; 3]>) -> Option<([f32; 3], [f32; 3])> {
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    let mut any = false;
    for p in positions {
        if !p.iter().all(|c| c.is_finite()) {
            continue;
        }
        any = true;
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    any.then_some((lo, hi))
}

fn blend_normal(n: [f32; 3], hull: [f32; 3], blend: f32) -> [f32; 3] {
    let mut n = n;
    if blend >= 0.25 && n[0] * hull[0] + n[1] * hull[1] + n[2] * hull[2] < 0.0 {
        n = [-n[0], -n[1], -n[2]];
    }
    let t = blend * 0.68;
    n = [
        n[0] + (hull[0] - n[0]) * t,
        n[1] + (hull[1] - n[1]) * t,
        n[2] + (hull[2] - n[2]) * t,
    ];
    if n[1] < 0.0 {
        n[1] *= 1.0 - 0.7 * (blend * 1.5).min(1.0);
    }
    let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
    if len > 1.0e-8 && len.is_finite() {
        [n[0] / len, n[1] / len, n[2] / len]
    } else {
        [0.0, 1.0, 0.0]
    }
}

/// Writes sky visibility and crown normals onto `mesh`.
///
/// `ao_strength` and `normal_blend` that are not finite are treated as zero. Leaf normals change
/// only when `normal_blend` is greater than zero. Every slot that has vertices receives one
/// colour per vertex: rgb is the occlusion tint (green-biased on leaves, scalar on bark) and
/// alpha is the sky visibility. An empty leaf area sees a sky of 1.
pub fn bake_crown_light(mesh: &mut PlantMesh, ao_strength: f32, normal_blend: f32) {
    let ao_k = finite(ao_strength).max(0.0);
    let blend = finite(normal_blend).max(0.0);
    let leaf_positions = mesh
        .slots
        .iter()
        .filter(|s| s.kind == SlotKind::Leaf)
        .flat_map(|s| s.positions.iter().copied());
    let all_positions = mesh.slots.iter().flat_map(|s| s.positions.iter().copied());
    let Some((all_lo, _)) = bounds_of(all_positions) else {
        return;
    };
    let (can_lo, can_hi) = bounds_of(leaf_positions).unwrap_or((all_lo, {
        let mut hi = [f32::NEG_INFINITY; 3];
        for slot in &mesh.slots {
            for p in &slot.positions {
                if p.iter().all(|c| c.is_finite()) {
                    for k in 0..3 {
                        hi[k] = hi[k].max(p[k]);
                    }
                }
            }
        }
        hi
    }));
    let mut center = [
        (can_lo[0] + can_hi[0]) * 0.5,
        (can_lo[1] + can_hi[1]) * 0.5,
        (can_lo[2] + can_hi[2]) * 0.5,
    ];
    let radii = [
        ((can_hi[0] - can_lo[0]) * 0.5).max(0.05),
        ((can_hi[1] - can_lo[1]) * 0.5).max(0.05),
        ((can_hi[2] - can_lo[2]) * 0.5).max(0.05),
    ];
    center[1] -= radii[1] * 0.1;
    let ground_y = all_lo[1].max(0.0);
    let grid = build_grid(mesh);
    for slot in &mut mesh.slots {
        if slot.positions.is_empty() {
            slot.colors.clear();
            continue;
        }
        let leaf = slot.kind == SlotKind::Leaf;
        let mut colors = Vec::with_capacity(slot.positions.len());
        for (vi, p) in slot.positions.iter().copied().enumerate() {
            if leaf && blend > 0.0 && p.iter().all(|c| c.is_finite()) {
                let q = [
                    (p[0] - center[0]) / radii[0],
                    (p[1] - center[1]) / radii[1],
                    (p[2] - center[2]) / radii[2],
                ];
                let hx = q[0] / radii[0];
                let hy = q[1] / radii[1];
                let hz = q[2] / radii[2];
                let hlen = (hx * hx + hy * hy + hz * hz).sqrt();
                if hlen > 1.0e-8 && hlen.is_finite() {
                    let hull = [hx / hlen, hy / hlen, hz / hlen];
                    let n = slot.normals.get(vi).copied().unwrap_or([0.0, 1.0, 0.0]);
                    let n = if n.iter().all(|c| c.is_finite()) {
                        n
                    } else {
                        [0.0, 1.0, 0.0]
                    };
                    let blended = blend_normal(n, hull, blend);
                    if vi < slot.normals.len() {
                        slot.normals[vi] = blended;
                    }
                }
            }
            let sky = grid.sky_at(p);
            let mut occ = 1.0 - sky;
            if !leaf {
                let ground = 1.0 - smoothstep(ground_y, ground_y + 0.6, p[1]);
                occ = occ * 0.55 + ground * 0.25;
            }
            let ao = 1.0 - ao_k * clampf(occ, 0.0, 0.9);
            let rgb = if leaf {
                let sun = smoothstep(0.45, 0.95, sky);
                let ao_r = ao.powf(1.3) * (0.97 + 0.06 * sun);
                let ao_g = ao.powf(0.86) * (0.99 + 0.04 * sun);
                let ao_b = ao.powf(1.35) * (1.02 - 0.04 * sun);
                [
                    clampf(ao_r, 0.0, 1.0),
                    clampf(ao_g, 0.0, 1.0),
                    clampf(ao_b, 0.0, 1.0),
                ]
            } else {
                let a = clampf(ao, 0.0, 1.0);
                [a, a, a]
            };
            colors.push([rgb[0], rgb[1], rgb[2], sky]);
        }
        slot.colors = colors;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plant::{PlantMeshSlot, SlotKind};

    fn card(origin: [f32; 3], normal: [f32; 3]) -> (Vec<[f32; 3]>, Vec<[f32; 3]>, Vec<u32>) {
        let positions = [
            [origin[0] - 0.2, origin[1], origin[2] - 0.2],
            [origin[0] + 0.2, origin[1], origin[2] - 0.2],
            [origin[0] + 0.2, origin[1], origin[2] + 0.2],
            [origin[0] - 0.2, origin[1], origin[2] + 0.2],
        ];
        let normals = [normal; 4];
        let indices = vec![0, 1, 2, 0, 2, 3];
        (positions.to_vec(), normals.to_vec(), indices)
    }

    fn leaf_slot(cards: &[([f32; 3], [f32; 3])]) -> PlantMeshSlot {
        let mut slot = PlantMeshSlot::new("leaf", SlotKind::Leaf);
        for (origin, normal) in cards {
            let base = slot.positions.len() as u32;
            let (p, n, idx) = card(*origin, *normal);
            slot.positions.extend(p);
            slot.normals.extend(n);
            slot.indices.extend(idx.into_iter().map(|i| base + i));
        }
        slot
    }

    #[test]
    fn empty_foliage_sees_a_full_sky() {
        let mut mesh = PlantMesh::default();
        let mut bark = PlantMeshSlot::new("bark", SlotKind::Bark);
        bark.positions.push([0.0, 1.0, 0.0]);
        bark.normals.push([0.0, 1.0, 0.0]);
        mesh.slots.push(bark);
        bake_crown_light(&mut mesh, CROWN_AO_STRENGTH, 0.0);
        assert_eq!(mesh.slots[0].colors.len(), 1);
        assert!((mesh.slots[0].colors[0][3] - 1.0).abs() < 1.0e-4);
    }

    #[test]
    fn an_outer_leaf_sees_more_sky_than_one_under_a_dense_crown() {
        let mut mesh = PlantMesh::default();
        let mut cards = Vec::new();
        for y in [0.4_f32, 0.8, 1.2, 1.6] {
            for x in [-0.35, 0.0, 0.35] {
                for z in [-0.35, 0.0, 0.35] {
                    cards.push(([x, y, z], [0.0, 1.0, 0.0]));
                }
            }
        }
        cards.push(([0.0, 2.4, 0.0], [0.0, 1.0, 0.0]));
        mesh.slots.push(leaf_slot(&cards));
        let before = mesh.slots[0].positions.clone();
        bake_crown_light(&mut mesh, CROWN_AO_STRENGTH, 0.0);
        assert_eq!(mesh.slots[0].positions, before);
        let colors = &mesh.slots[0].colors;
        let inner = colors[colors.len() / 2][3];
        let outer = colors[colors.len() - 1][3];
        assert!(outer > inner, "outer {outer} inner {inner}");
        assert!(inner < 0.95, "inner sky {inner} stayed open");
        assert!(colors.iter().all(|c| c.iter().all(|x| x.is_finite())));
    }

    #[test]
    fn a_downward_leaf_normal_is_lifted() {
        let mut mesh = PlantMesh::default();
        mesh.slots.push(leaf_slot(&[
            ([0.0, 1.5, 0.0], [0.0, 1.0, 0.0]),
            ([0.0, 0.2, 0.0], [0.0, -1.0, 0.0]),
        ]));
        bake_crown_light(&mut mesh, CROWN_AO_STRENGTH, CROWN_NORMAL_BLEND);
        let n = mesh.slots[0].normals[4];
        assert!(n.iter().all(|c| c.is_finite()), "{n:?}");
        assert!(n[1] > -0.85, "underside normal y {} was not lifted", n[1]);
        let up = mesh.slots[0].normals[0];
        assert!(up[1] > 0.5, "the top card kept an upward normal {up:?}");
    }
}
