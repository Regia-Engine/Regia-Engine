// SPDX-License-Identifier: MIT
// Portions ported from Wicked Engine (https://github.com/turanszkij/WickedEngine, commit d801e9eab2),
// Copyright (c) 2026 Turánszki János, MIT licence.
// shaders/mesh_blend_prepareCS.hlsl, shaders/mesh_blend_expandCS.hlsl, shaders/mesh_blendPS.hlsl.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE
// OR OTHER DEALINGS IN THE SOFTWARE.

//! Screen-space mesh blend (ADR-16524).
//!
//! A pixel whose object id differs from a neighbour, and whose depths are close, is an edge.
//! A jump flood spreads that edge across the blend width, and the resolve mirrors colour from
//! the other side of the edge. Width 0 does not blend. The pass keeps the source colour where
//! it has no edge, so the frame stays intact away from the seam.
//!
//! The GPU pass is `shaders/mesh_blend.wgsl`. This module is the CPU image of that pass, used
//! by tests and by the uniform layout shared with the shader.

/// Widest blend, in pixels. A material width above this is clamped.
pub(crate) const MAX_BLEND_PX: u32 = 16;

/// Bytes of a storage binding: the prefix of `buffer_size` that fits `limit`, rounded down to
/// `stride`. The visibility cluster buffer is a power of two and can outgrow
/// `max_storage_buffer_binding_size`; the shader's `arrayLength` then stops at this prefix.
/// Returns 0 when no whole element fits.
pub(crate) fn storage_bind_bytes(buffer_size: u64, limit: u64, stride: u64) -> u64 {
    let stride = stride.max(4);
    let capped = buffer_size.min(limit);
    let aligned = capped - capped % stride;
    if aligned < stride { 0 } else { aligned }
}

/// Relative depth gate: `abs(a - b) <= DEPTH_GATE * max(|a|, |b|, 1e-4)`.
pub(crate) const DEPTH_GATE: f32 = 0.08;

/// Jump-flood steps. `MAX_BLEND_PX` is 16, so the flood starts at half of that.
#[cfg(test)]
const STEPS: [i32; 4] = [8, 4, 2, 1];

/// Neighbour offsets, cardinals first, then diagonals. The first qualifying neighbour wins.
#[cfg(test)]
const NEIGHBORS: [(i32, i32); 8] = [
    (1, 0),
    (-1, 0),
    (0, 1),
    (0, -1),
    (1, 1),
    (1, -1),
    (-1, 1),
    (-1, -1),
];

/// Per-dispatch sizes for the prepare and expand computes (`mesh_blend.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct MeshBlendParams {
    /// Target width, pixels.
    pub(crate) size_x: u32,
    /// Target height, pixels.
    pub(crate) size_y: u32,
    /// Jump-flood step, pixels. Prepare ignores it.
    pub(crate) step: u32,
    /// [`DEPTH_GATE`].
    pub(crate) depth_gate: f32,
}

/// One rigid draw's matrices and packed blend id (`vs_id` / `fs_id`).
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct IdUniform {
    /// View-projection, column-major.
    pub(crate) view_proj: [[f32; 4]; 4],
    /// Object-to-world, column-major.
    pub(crate) model: [[f32; 4]; 4],
    /// [`pack_blend_id`].
    pub(crate) packed: u32,
    /// Pad so the uniform is 16-byte aligned (144 bytes).
    pub(crate) _pad0: u32,
    /// Pad.
    pub(crate) _pad1: u32,
    /// Pad.
    pub(crate) _pad2: u32,
}

/// Cluster-buffer capacity for the visibility-id resolve (`cs_from_vis`).
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct VisParams {
    /// `vis_clusters` stride: `(id >> 31) * capacity + ((id >> 7) & 0xffffff)`.
    pub(crate) capacity: u32,
    /// Pad.
    pub(crate) _pad0: u32,
    /// Pad.
    pub(crate) _pad1: u32,
    /// Pad.
    pub(crate) _pad2: u32,
}

/// Rust and WGSL struct rows of `mesh_blend.wgsl` (`shader_contract`).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![
        crate::contract_row!(
            "mesh_blend.wgsl",
            "MeshBlendParams",
            MeshBlendParams {
                size_x,
                size_y,
                step,
                depth_gate
            }
        ),
        crate::contract_row!(
            "mesh_blend.wgsl",
            "IdUniform",
            IdUniform {
                view_proj,
                model,
                packed,
                _pad0,
                _pad1,
                _pad2
            }
        ),
        crate::contract_row!(
            "mesh_blend.wgsl",
            "VisParams",
            VisParams {
                capacity,
                _pad0,
                _pad1,
                _pad2
            }
        ),
    ]
}

/// Packs an object id and a blend width. Returns 0 when the width is 0 or the id is 0
/// (no blend). The low 24 bits are the object id. The high 8 bits are the width, clamped
/// to [`MAX_BLEND_PX`].
#[must_use]
pub(crate) fn pack_blend_id(object_id: u32, width_px: u32) -> u32 {
    let id = object_id & 0x00ff_ffff;
    let width = width_px.min(MAX_BLEND_PX);
    if id == 0 || width == 0 {
        return 0;
    }
    (width << 24) | id
}

/// Object id in the low 24 bits of a packed blend id.
#[cfg(test)]
#[must_use]
pub(crate) fn object_id(packed: u32) -> u32 {
    packed & 0x00ff_ffff
}

/// Blend width in the high 8 bits, already clamped when packed.
#[cfg(test)]
#[must_use]
fn width_px(packed: u32) -> u32 {
    packed >> 24
}

#[cfg(test)]
fn depths_close(a: f32, b: f32) -> bool {
    let scale = a.abs().max(b.abs()).max(1e-4);
    (a - b).abs() <= DEPTH_GATE * scale
}

#[cfg(test)]
fn encode_edge(x: u32, y: u32) -> u32 {
    (x + 1) | ((y + 1) << 16)
}

#[cfg(test)]
fn decode_edge(edge: u32) -> (i32, i32) {
    let x = i32::from((edge & 0xffff) as u16) - 1;
    let y = i32::from((edge >> 16) as u16) - 1;
    (x, y)
}

#[cfg(test)]
fn idx(x: i32, y: i32, width: i32) -> usize {
    (y * width + x) as usize
}

/// Squared distance to `edge`, or `i64::MAX` when the edge cannot blend this pixel.
#[cfg(test)]
fn edge_score(x: i32, y: i32, edge: u32, packed: &[u32], width: i32, height: i32) -> i64 {
    if edge == 0 {
        return i64::MAX;
    }
    let (ex, ey) = decode_edge(edge);
    if ex < 0 || ey < 0 || ex >= width || ey >= height || x < 0 || y < 0 || x >= width || y >= height {
        return i64::MAX;
    }
    let here = packed[idx(x, y, width)];
    let there = packed[idx(ex, ey, width)];
    if object_id(there) == object_id(here) {
        return i64::MAX;
    }
    let dx = i64::from(ex - x);
    let dy = i64::from(ey - y);
    let d2 = dx * dx + dy * dy;
    let fall = i64::from(width_px(here).max(width_px(there)).min(MAX_BLEND_PX));
    if fall <= 0 || d2 > fall * fall {
        return i64::MAX;
    }
    d2
}

#[cfg(test)]
fn prepare(packed: &[u32], depths: &[f32], width: i32, height: i32) -> Vec<u32> {
    let mut edges = vec![0u32; packed.len()];
    for y in 0..height {
        for x in 0..width {
            let here = packed[idx(x, y, width)];
            let here_id = object_id(here);
            let here_w = width_px(here);
            let here_d = depths[idx(x, y, width)];
            let mut found = 0u32;
            for (dx, dy) in NEIGHBORS {
                if found != 0 {
                    break;
                }
                let nx = x + dx;
                let ny = y + dy;
                if nx < 0 || ny < 0 || nx >= width || ny >= height {
                    continue;
                }
                let there = packed[idx(nx, ny, width)];
                if object_id(there) == here_id {
                    continue;
                }
                if !depths_close(here_d, depths[idx(nx, ny, width)]) {
                    continue;
                }
                if here_w.max(width_px(there)) == 0 {
                    continue;
                }
                found = encode_edge(nx as u32, ny as u32);
            }
            edges[idx(x, y, width)] = found;
        }
    }
    edges
}

#[cfg(test)]
fn expand(mut edges: Vec<u32>, packed: &[u32], width: i32, height: i32) -> Vec<u32> {
    let mut next = vec![0u32; edges.len()];
    for step in STEPS {
        for y in 0..height {
            for x in 0..width {
                let mut best = edges[idx(x, y, width)];
                let mut best_d2 = edge_score(x, y, best, packed, width, height);
                if best_d2 == i64::MAX {
                    best = 0;
                }
                for (dx, dy) in NEIGHBORS {
                    let sx = x + dx * step;
                    let sy = y + dy * step;
                    if sx < 0 || sy < 0 || sx >= width || sy >= height {
                        continue;
                    }
                    let cand = edges[idx(sx, sy, width)];
                    let d2 = edge_score(x, y, cand, packed, width, height);
                    if d2 < best_d2 {
                        best = cand;
                        best_d2 = d2;
                    }
                }
                next[idx(x, y, width)] = best;
            }
        }
        std::mem::swap(&mut edges, &mut next);
    }
    edges
}

#[cfg(test)]
fn mix_channel(src: u8, sample: u8, weight: f32) -> u8 {
    let v = (1.0 - weight) * f32::from(src) + weight * f32::from(sample);
    v.round().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
fn resolve(colors: &[[u8; 4]], packed: &[u32], edges: &[u32], width: i32, height: i32) -> Vec<[u8; 4]> {
    let mut out = colors.to_vec();
    for y in 0..height {
        for x in 0..width {
            let i = idx(x, y, width);
            let edge = edges[i];
            let d2 = edge_score(x, y, edge, packed, width, height);
            if d2 == i64::MAX {
                continue;
            }
            let (ex, ey) = decode_edge(edge);
            let here = packed[i];
            let there = packed[idx(ex, ey, width)];
            let fall = (width_px(here).max(width_px(there)).min(MAX_BLEND_PX)) as f32;
            let dist = (d2 as f32).sqrt();
            let weight = if fall <= 0.0 {
                0.0
            } else {
                (0.5 - dist / fall).clamp(0.0, 1.0)
            };
            // A non-positive weight keeps the source bytes. No float round trip.
            if weight <= 0.0 {
                continue;
            }
            let here_id = object_id(here);
            let there_id = object_id(there);
            let mx = x + 2 * (ex - x);
            let my = y + 2 * (ey - y);
            let sample = if mx >= 0 && my >= 0 && mx < width && my < height {
                let mid = object_id(packed[idx(mx, my, width)]);
                if mid == there_id && mid != here_id {
                    colors[idx(mx, my, width)]
                } else if there_id != here_id {
                    colors[idx(ex, ey, width)]
                } else {
                    continue;
                }
            } else if there_id != here_id {
                colors[idx(ex, ey, width)]
            } else {
                continue;
            };
            let src = colors[i];
            out[i] = [
                mix_channel(src[0], sample[0], weight),
                mix_channel(src[1], sample[1], weight),
                mix_channel(src[2], sample[2], weight),
                mix_channel(src[3], sample[3], weight),
            ];
        }
    }
    out
}

/// Blends `colors` in place. Returns without writing when `enabled` is false, when a
/// dimension is 0 or above 65535, when a buffer is short, or when every packed id has
/// width 0. Interiors and rejected pixels keep their bytes.
#[cfg(test)]
pub(crate) fn apply_mesh_blend_rgba8(
    colors: &mut [[u8; 4]],
    packed_ids: &[u32],
    depths: &[f32],
    width: u32,
    height: u32,
    enabled: bool,
) {
    if !enabled || width == 0 || height == 0 || width > 65535 || height > 65535 {
        return;
    }
    let pixels = (width as usize).saturating_mul(height as usize);
    if colors.len() < pixels || packed_ids.len() < pixels || depths.len() < pixels {
        return;
    }
    let packed = &packed_ids[..pixels];
    if packed.iter().all(|p| width_px(*p) == 0) {
        return;
    }
    let w = width as i32;
    let h = height as i32;
    let edges = prepare(packed, &depths[..pixels], w, h);
    let edges = expand(edges, packed, w, h);
    let blended = resolve(&colors[..pixels], packed, &edges, w, h);
    colors[..pixels].copy_from_slice(&blended);
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u32 = 64;
    const H: u32 = 64;
    const TAN: [u8; 4] = [194, 168, 120, 255];
    const RED: [u8; 4] = [180, 40, 30, 255];
    const BLUE: [u8; 4] = [30, 40, 180, 255];
    const SLAB: [u8; 4] = [20, 20, 20, 255];

    fn at(x: u32, y: u32) -> usize {
        (y * W + x) as usize
    }

    struct Stamp {
        x0: u32,
        x1: u32,
        y0: u32,
        y1: u32,
        color: [u8; 4],
        id: u32,
        depth: f32,
        width: u32,
    }

    fn paint(colors: &mut [[u8; 4]], ids: &mut [u32], depths: &mut [f32], stamp: Stamp) {
        for y in stamp.y0..stamp.y1 {
            for x in stamp.x0..stamp.x1 {
                let i = at(x, y);
                colors[i] = stamp.color;
                ids[i] = pack_blend_id(stamp.id, stamp.width);
                depths[i] = stamp.depth;
            }
        }
    }

    /// Sand, two boxes that share a vertical seam, and a far slab that touches box A.
    fn scene(width: u32) -> (Vec<[u8; 4]>, Vec<u32>, Vec<f32>) {
        let n = (W * H) as usize;
        let mut colors = vec![TAN; n];
        let mut ids = vec![0u32; n];
        let mut depths = vec![1.0f32; n];
        paint(
            &mut colors,
            &mut ids,
            &mut depths,
            Stamp {
                x0: 16,
                x1: 32,
                y0: 20,
                y1: 44,
                color: RED,
                id: 1,
                depth: 0.96,
                width,
            },
        );
        paint(
            &mut colors,
            &mut ids,
            &mut depths,
            Stamp {
                x0: 32,
                x1: 48,
                y0: 20,
                y1: 44,
                color: BLUE,
                id: 2,
                depth: 0.97,
                width,
            },
        );
        paint(
            &mut colors,
            &mut ids,
            &mut depths,
            Stamp {
                x0: 16,
                x1: 32,
                y0: 12,
                y1: 20,
                color: SLAB,
                id: 3,
                depth: 0.15,
                width,
            },
        );
        (colors, ids, depths)
    }

    #[test]
    fn pack_rejects_a_zero_id_or_width_and_clamps() {
        assert_eq!(pack_blend_id(0, 8), 0);
        assert_eq!(pack_blend_id(1, 0), 0);
        assert_eq!(pack_blend_id(0x0100_0001, 4) & 0x00ff_ffff, 1);
        assert_eq!(pack_blend_id(3, 40) >> 24, 16);
        assert_eq!(object_id(pack_blend_id(3, 40)), 3);
    }

    #[test]
    fn storage_bind_bytes_stops_at_the_device_limit() {
        let mib = 1024 * 1024;
        assert_eq!(storage_bind_bytes(32 * mib, 128 * mib, 8), 32 * mib);
        assert_eq!(storage_bind_bytes(256 * mib, 128 * mib, 8), 128 * mib);
        assert_eq!(storage_bind_bytes(100, 128, 8), 96);
        assert_eq!(storage_bind_bytes(4, 128, 8), 0);
    }

    #[test]
    fn disabled_returns_without_reading_the_other_buffers() {
        let mut colors = [[9, 8, 7, 6]];
        apply_mesh_blend_rgba8(&mut colors, &[], &[], 1, 1, false);
        assert_eq!(colors, [[9, 8, 7, 6]]);
    }

    #[test]
    fn off_or_zero_width_keeps_every_byte() {
        let (colors, ids, depths) = scene(8);
        let mut off = colors.clone();
        apply_mesh_blend_rgba8(&mut off, &ids, &depths, W, H, false);
        assert_eq!(off, colors);

        let (mut zeroed, _, depths) = scene(0);
        let before = zeroed.clone();
        apply_mesh_blend_rgba8(&mut zeroed, &vec![0u32; (W * H) as usize], &depths, W, H, true);
        assert_eq!(zeroed, before);
    }

    #[test]
    fn seam_band_blends_and_interiors_stay_byte_exact() {
        let (base, ids, depths) = scene(8);
        let mut colors = base.clone();
        apply_mesh_blend_rgba8(&mut colors, &ids, &depths, W, H, true);

        // dist 1, falloff 8, weight 0.375. Rounded half away from zero.
        assert_eq!(colors[at(31, 32)], [124, 40, 86, 255], "box A against box B");
        assert_eq!(colors[at(32, 32)], [86, 40, 124, 255], "box B against box A");
        assert_eq!(colors[at(16, 32)], [185, 88, 64, 255], "rock into sand");
        assert_eq!(colors[at(15, 32)], [189, 120, 86, 255], "sand into rock");
        // dist 2, weight 0.25.
        assert_eq!(colors[at(30, 32)], [143, 40, 68, 255]);

        // dist >= 4 is weight 0: the source bytes, including the far slab's boundary.
        assert_eq!(colors[at(24, 32)], RED, "deep interior of A");
        assert_eq!(colors[at(28, 32)], RED, "weight 0 inside the width");
        assert_eq!(colors[at(4, 4)], TAN);
        assert_eq!(colors[at(2, 2)], TAN);
        assert_eq!(colors[at(24, 19)], SLAB, "far slab does not blend into the box");
        assert_eq!(colors[at(24, 20)], RED, "box does not blend into the far slab");
    }

    fn face(
        verts: &mut Vec<crate::LabVertex>,
        indices: &mut Vec<u32>,
        corners: [[f32; 3]; 4],
        normal: [f32; 3],
    ) {
        let base = verts.len() as u32;
        for (i, position) in corners.into_iter().enumerate() {
            let uv = [(i % 2) as f32, (i / 2) as f32];
            verts.push(crate::LabVertex::from_pos_normal_uv(position, normal, uv));
        }
        indices.extend([base, base + 2, base + 1, base, base + 3, base + 2]);
    }

    fn rock_and_sand(
        width: u32,
    ) -> (
        Vec<crate::LabVertex>,
        Vec<u32>,
        Vec<crate::LabVertex>,
        Vec<u32>,
        crate::LabMaterial,
        crate::LabMaterial,
    ) {
        let mut sand_v = Vec::new();
        let mut sand_i = Vec::new();
        face(
            &mut sand_v,
            &mut sand_i,
            [
                [-1.2, 0.0, -1.2],
                [1.2, 0.0, -1.2],
                [1.2, 0.0, 1.2],
                [-1.2, 0.0, 1.2],
            ],
            [0.0, 1.0, 0.0],
        );
        let (x0, x1, y0, y1, z0, z1) = (-0.18, 0.18, -0.04, 0.42, -0.18, 0.18);
        let mut rock_v = Vec::new();
        let mut rock_i = Vec::new();
        face(
            &mut rock_v,
            &mut rock_i,
            [[x0, y0, z1], [x1, y0, z1], [x1, y1, z1], [x0, y1, z1]],
            [0.0, 0.0, 1.0],
        );
        face(
            &mut rock_v,
            &mut rock_i,
            [[x1, y0, z0], [x0, y0, z0], [x0, y1, z0], [x1, y1, z0]],
            [0.0, 0.0, -1.0],
        );
        face(
            &mut rock_v,
            &mut rock_i,
            [[x0, y1, z0], [x0, y1, z1], [x1, y1, z1], [x1, y1, z0]],
            [0.0, 1.0, 0.0],
        );
        face(
            &mut rock_v,
            &mut rock_i,
            [[x0, y0, z1], [x0, y0, z0], [x1, y0, z0], [x1, y0, z1]],
            [0.0, -1.0, 0.0],
        );
        face(
            &mut rock_v,
            &mut rock_i,
            [[x0, y0, z0], [x0, y0, z1], [x0, y1, z1], [x0, y1, z0]],
            [-1.0, 0.0, 0.0],
        );
        face(
            &mut rock_v,
            &mut rock_i,
            [[x1, y0, z1], [x1, y0, z0], [x1, y1, z0], [x1, y1, z1]],
            [1.0, 0.0, 0.0],
        );
        let sand = crate::LabMaterial {
            base_color: [0.76, 0.66, 0.42, 1.0],
            roughness: 1.0,
            unlit: true,
            mesh_blend_px: width,
            ..crate::LabMaterial::EMPTY
        };
        let rock = crate::LabMaterial {
            base_color: [0.28, 0.22, 0.18, 1.0],
            roughness: 1.0,
            unlit: true,
            mesh_blend_px: width,
            ..crate::LabMaterial::EMPTY
        };
        (sand_v, sand_i, rock_v, rock_i, sand, rock)
    }

    fn render_seam(
        renderer: &mut crate::FrameRenderer,
        device: &crate::RenderDevice,
        width_px: u32,
        enabled: bool,
        pixels_w: u32,
        pixels_h: u32,
    ) -> Vec<u8> {
        let (sand_v, sand_i, rock_v, rock_i, sand, rock) = rock_and_sand(width_px);
        let meshes = vec![
            crate::FrameMesh {
                is_static: false,
                mesh_key: 1,
                material_key: 1,
                object_key: 1,
                vertices: &sand_v,
                indices: &sand_i,
                material: &sand,
                model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
                joints: &[],
                receiver_layer: 0,
                shadow: crate::ShadowCast::All,
                uv1: &[],
                lod_dither: 0.0,
            },
            crate::FrameMesh {
                is_static: false,
                mesh_key: 2,
                material_key: 2,
                object_key: 2,
                vertices: &rock_v,
                indices: &rock_i,
                material: &rock,
                model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
                joints: &[],
                receiver_layer: 0,
                shadow: crate::ShadowCast::All,
                uv1: &[],
                lod_dither: 0.0,
            },
        ];
        let mut quality = crate::FrameQuality::LAB;
        quality.mesh_blend = enabled;
        let scene = crate::FrameScene {
            width: pixels_w,
            height: pixels_h,
            eye: [0.55, 0.28, 0.72],
            target: [0.0, 0.04, 0.0],
            fov_y: 0.7,
            near: 0.05,
            far: 20.0,
            depth_prepass: true,
            directional_shadows: false,
            ibl: false,
            exposure_ev: 0.0,
            ambient_lux: 0.0,
            double_sided: false,
            post: None,
            fog: crate::FogSettings::default(),
            directional: crate::DirectionalLightUniform::new([0.2, -1.0, 0.1], [1.0, 1.0, 1.0], 1.0),
            local_lights: &[],
            quality,
            meshes,
        };
        renderer
            .render_offscreen(device, &scene)
            .expect("seam frame")
            .pixels
    }

    fn write_png(path: &std::path::Path, width: u32, height: u32, pixels: &[u8]) {
        let file = std::fs::File::create(path).expect("png file");
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .expect("png header")
            .write_image_data(pixels)
            .expect("png pixels");
    }

    /// Two meshes on lavapipe: the flag off matches a zero-width frame byte for byte, and the
    /// flag on changes the seam. `MESHBLEND_CAPTURE` writes PNGs and frame times.
    #[test]
    fn gpu_seam_is_byte_exact_off_and_changes_when_on() {
        let device = crate::test_device();
        let mut renderer = crate::FrameRenderer::new();
        let off = render_seam(&mut renderer, &device, 8, false, 96, 64);
        let zero = render_seam(&mut renderer, &device, 0, true, 96, 64);
        assert_eq!(off, zero, "width 0 with the flag on matches the flag off");
        let on = render_seam(&mut renderer, &device, 8, true, 96, 64);
        let id_draws = renderer.mesh_blend_id_draws();
        assert!(id_draws >= 2, "the id pass drew both meshes, saw {id_draws}");
        assert_ne!(on, off, "the blend changes the seam");
        let dir = std::env::var("MESHBLEND_CAPTURE").ok();
        let Some(dir) = dir else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("capture dir");
        for (name, w, h) in [("1080p", 1920, 1080), ("4k", 3840, 2160)] {
            for (tag, enabled, width_px) in [("off", false, 8), ("on", true, 8)] {
                let _warm = render_seam(&mut renderer, &device, width_px, enabled, w, h);
                let started = std::time::Instant::now();
                let pixels = render_seam(&mut renderer, &device, width_px, enabled, w, h);
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                write_png(&dir.join(format!("rock-sand-{name}-{tag}.png")), w, h, &pixels);
                std::fs::write(
                    dir.join(format!("rock-sand-{name}-{tag}-ms.txt")),
                    format!("{ms:.3}\n"),
                )
                .expect("timing");
            }
        }
    }
}
