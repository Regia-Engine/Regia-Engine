// SPDX-License-Identifier: MPL-2.0
//! Cutout mask sampling for the ray-query sun trace (ADR-16426).
//!
//! A masked caster on a device with a texture binding array samples its albedo alpha at the
//! hit's texture coordinate. The same triangle list is split with [`super::cutout`]: opaque
//! triangles go in an opaque geometry (hits commit with no any-hit), fully transparent
//! triangles are dropped, and the mixed remainder stays non-opaque so the shader can test it.
//! A device without binding arrays, and a masked caster with no albedo, keep the fixed
//! per-instance coverage in [`super::casters::MASKED_COVERAGE`].

use super::cutout::{AlphaPyramid, CutoutClass};

/// Views in the ray-query mask binding array. Further distinct albedos stay on the coverage hash.
pub const CUTOUT_MASK_CAPACITY: u32 = 64;

/// Which mask path a device can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutoutMaskTier {
    /// No texture is bound. Any-hit uses the instance coverage byte.
    FixedCoverage,
    /// The trace binds the mask array and samples albedo alpha.
    BindingArray,
}

/// The tier `features` and `limits` can run on `backend`.
///
/// Binding arrays need both the array feature and non-uniform indexing, and room for
/// [`CUTOUT_MASK_CAPACITY`] views. GL and browser WebGPU stay on the coverage hash: their
/// binding-array support does not match this layout.
#[must_use]
pub fn cutout_mask_tier(
    features: wgpu::Features,
    limits: &wgpu::Limits,
    backend: wgpu::Backend,
) -> CutoutMaskTier {
    if matches!(backend, wgpu::Backend::Gl | wgpu::Backend::BrowserWebGpu) {
        return CutoutMaskTier::FixedCoverage;
    }
    let arrays = features.contains(wgpu::Features::TEXTURE_BINDING_ARRAY)
        && features.contains(wgpu::Features::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING)
        && limits.max_binding_array_elements_per_shader_stage >= CUTOUT_MASK_CAPACITY;
    if arrays {
        CutoutMaskTier::BindingArray
    } else {
        CutoutMaskTier::FixedCoverage
    }
}

/// Nearest texel of `uv`, matching the mask shader.
///
/// The coordinate is `uv * size - 0.5`, rounded half away from zero (Rust [`f32::round`], not
/// WGSL's half-to-even `round`), then wrapped with the sign of the dividend. `width` or
/// `height` of 0 is treated as one texel.
#[must_use]
pub fn nearest_texel(width: u32, height: u32, uv: [f32; 2]) -> (u32, u32) {
    let w = width.max(1) as i32;
    let h = height.max(1) as i32;
    let x = (uv[0] * w as f32 - 0.5).round() as i32;
    let y = (uv[1] * h as f32 - 0.5).round() as i32;
    (wrap_texel(x, w) as u32, wrap_texel(y, h) as u32)
}

/// Alpha byte at [`nearest_texel`]. A short `alpha` slice reads as 0.
#[must_use]
pub fn nearest_alpha_byte(alpha: &[u8], width: u32, height: u32, uv: [f32; 2]) -> u8 {
    let (x, y) = nearest_texel(width.max(1), height.max(1), uv);
    let index = y as usize * (width.max(1) as usize) + x as usize;
    alpha.get(index).copied().unwrap_or(0)
}

/// `true` when the unorm alpha is at or above `clip` (`byte / 255 >= clip`).
#[must_use]
pub fn cutout_accepts(alpha_byte: u8, clip: f32) -> bool {
    f32::from(alpha_byte) / 255.0 >= clip
}

/// Hit texture coordinate from a triangle's UVs and Vulkan barycentrics.
///
/// `bary[0]` is vertex 1's weight and `bary[1]` is vertex 2's. Vertex 0's weight is
/// `1 - bary[0] - bary[1]`, the same values `rayQueryGetCandidateIntersection` reports.
#[must_use]
pub fn interpolate_hit_uv(uvs: [[f32; 2]; 3], bary: [f32; 2]) -> [f32; 2] {
    let w0 = 1.0 - bary[0] - bary[1];
    [
        w0 * uvs[0][0] + bary[0] * uvs[1][0] + bary[1] * uvs[2][0],
        w0 * uvs[0][1] + bary[0] * uvs[1][1] + bary[1] * uvs[2][1],
    ]
}

/// Where a split triangle lives, and which source triangle a primitive is.
///
/// Geometry 0 is the opaque list when that list is non-empty, and the mixed list otherwise.
/// Geometry 1 is the mixed list only when an opaque geometry was also emitted. That is the
/// order a bottom-level build emits the geometries: an empty class is not a geometry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutoutPrimitiveMap {
    /// Instance slot the caller asked to keep on this map.
    pub instance_slot: u32,
    /// Material index the caller asked to keep (`draw_index + 1` on the frame path).
    pub material_index: u32,
    /// Source triangle of each opaque primitive, in geometry order.
    pub opaque_primitive_to_triangle: Vec<u32>,
    /// Source triangle of each mixed primitive, in geometry order.
    pub mixed_primitive_to_triangle: Vec<u32>,
}

impl CutoutPrimitiveMap {
    /// Source triangle for `(geometry_index, primitive_index)`, or `None` when that slot is
    /// not in the map (a dropped transparent triangle, or a geometry this split did not emit).
    ///
    /// Geometry 0 is the opaque list when that list is non-empty, and the mixed list otherwise.
    /// Geometry 1 is the mixed list only when an opaque geometry was also emitted. A mixed-only
    /// split has no geometry 1, matching a build that skips an empty geometry.
    #[must_use]
    pub fn source_triangle(&self, geometry_index: u32, primitive_index: u32) -> Option<u32> {
        let opaque_emitted = !self.opaque_primitive_to_triangle.is_empty();
        let table: &[u32] = if geometry_index == 0 {
            if opaque_emitted {
                &self.opaque_primitive_to_triangle
            } else {
                &self.mixed_primitive_to_triangle
            }
        } else if geometry_index == 1 && opaque_emitted {
            &self.mixed_primitive_to_triangle
        } else {
            return None;
        };
        table.get(primitive_index as usize).copied()
    }
}

/// One masked mesh after the opaque / dropped / mixed split.
#[derive(Debug, Clone, PartialEq)]
pub struct CutoutSplit {
    /// Index list of the opaque geometry. Empty when no triangle is opaque.
    pub opaque_indices: Vec<u32>,
    /// Index list of the mixed geometry. Empty when every triangle was decisive.
    pub mixed_indices: Vec<u32>,
    /// Three UVs per opaque triangle, same order as `opaque_indices`.
    pub opaque_uvs: Vec<[f32; 2]>,
    /// Three UVs per mixed triangle, same order as `mixed_indices`.
    pub mixed_uvs: Vec<[f32; 2]>,
    /// Primitive index to source triangle, plus the caller's instance and material indices.
    pub map: CutoutPrimitiveMap,
    /// Triangles left out of both geometries.
    pub dropped_transparent: u32,
}

/// Splits `indices` (a triangle list) by [`AlphaPyramid::classify_triangle`].
///
/// A triangle with a vertex index past `uvs`, or a non-finite coordinate, is mixed: it stays
/// in the alpha-tested geometry rather than being dropped. A trailing index that does not
/// complete a triangle is ignored. `instance_slot` and `material_index` are stored on the map
/// unchanged so a later hit can still name the draw.
#[must_use]
pub fn split_cutout_triangles(
    indices: &[u32],
    uvs: &[[f32; 2]],
    pyramid: &AlphaPyramid,
    alpha_clip: f32,
    instance_slot: u32,
    material_index: u32,
) -> CutoutSplit {
    let mut opaque_indices = Vec::new();
    let mut mixed_indices = Vec::new();
    let mut opaque_uvs = Vec::new();
    let mut mixed_uvs = Vec::new();
    let mut opaque_map = Vec::new();
    let mut mixed_map = Vec::new();
    let mut dropped_transparent = 0u32;
    let (triangles, _) = indices.as_chunks::<3>();
    for (triangle, tri) in triangles.iter().enumerate() {
        let corners = [tri[0] as usize, tri[1] as usize, tri[2] as usize];
        let class = match (uvs.get(corners[0]), uvs.get(corners[1]), uvs.get(corners[2])) {
            (Some(a), Some(b), Some(c))
                if a.iter().chain(b).chain(c).all(|component| component.is_finite()) =>
            {
                pyramid.classify_triangle([*a, *b, *c], alpha_clip)
            }
            _ => CutoutClass::Mixed,
        };
        let tri_uvs = [
            uvs.get(corners[0]).copied().unwrap_or([0.0, 0.0]),
            uvs.get(corners[1]).copied().unwrap_or([0.0, 0.0]),
            uvs.get(corners[2]).copied().unwrap_or([0.0, 0.0]),
        ];
        let source = triangle as u32;
        match class {
            CutoutClass::Opaque => {
                push_triangle(
                    &mut opaque_indices,
                    &mut opaque_uvs,
                    &mut opaque_map,
                    tri,
                    tri_uvs,
                    source,
                );
            }
            CutoutClass::Transparent => dropped_transparent += 1,
            CutoutClass::Mixed => {
                push_triangle(
                    &mut mixed_indices,
                    &mut mixed_uvs,
                    &mut mixed_map,
                    tri,
                    tri_uvs,
                    source,
                );
            }
        }
    }
    CutoutSplit {
        opaque_indices,
        mixed_indices,
        opaque_uvs,
        mixed_uvs,
        map: CutoutPrimitiveMap {
            instance_slot,
            material_index,
            opaque_primitive_to_triangle: opaque_map,
            mixed_primitive_to_triangle: mixed_map,
        },
        dropped_transparent,
    }
}

fn push_triangle(
    indices_out: &mut Vec<u32>,
    uvs_out: &mut Vec<[f32; 2]>,
    map_out: &mut Vec<u32>,
    tri: &[u32; 3],
    tri_uvs: [[f32; 2]; 3],
    source: u32,
) {
    indices_out.extend_from_slice(tri);
    uvs_out.extend_from_slice(&tri_uvs);
    map_out.push(source);
}

/// FNV-1a of the alpha image and the cutoff bits. A texture edit changes the scene signature
/// so the bottom-level structure is rebuilt instead of refitted.
#[must_use]
pub(crate) fn alpha_fingerprint(width: u32, height: u32, alpha: &[u8], clip: f32) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    fnv(&mut hash, u64::from(width));
    fnv(&mut hash, u64::from(height));
    fnv(&mut hash, u64::from(clip.to_bits()));
    for byte in alpha {
        fnv(&mut hash, u64::from(*byte));
    }
    hash
}

fn fnv(hash: &mut u64, value: u64) {
    *hash ^= value;
    *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
}

fn wrap_texel(v: i32, size: i32) -> i32 {
    if size <= 0 {
        return 0;
    }
    let mut wrapped = v % size;
    if wrapped < 0 {
        wrapped += size;
    }
    wrapped
}

/// GPU record. 32 bytes, field for field the `MaskRecord` in `sun_trace_ray_query_mask.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct GpuMaskRecord {
    pub(crate) use_mask: u32,
    pub(crate) texture_index: u32,
    pub(crate) material_index: u32,
    pub(crate) opaque_base: u32,
    pub(crate) opaque_count: u32,
    pub(crate) mixed_base: u32,
    pub(crate) mixed_count: u32,
    pub(crate) clip: f32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits_with_array(elements: u32) -> wgpu::Limits {
        wgpu::Limits {
            max_binding_array_elements_per_shader_stage: elements,
            ..wgpu::Limits::default()
        }
    }

    #[test]
    fn the_tier_follows_the_binding_array_features() {
        let limits = limits_with_array(CUTOUT_MASK_CAPACITY);
        let both = wgpu::Features::TEXTURE_BINDING_ARRAY
            | wgpu::Features::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING;
        assert_eq!(
            cutout_mask_tier(wgpu::Features::empty(), &limits, wgpu::Backend::Vulkan),
            CutoutMaskTier::FixedCoverage
        );
        assert_eq!(
            cutout_mask_tier(
                wgpu::Features::TEXTURE_BINDING_ARRAY,
                &limits,
                wgpu::Backend::Vulkan
            ),
            CutoutMaskTier::FixedCoverage
        );
        assert_eq!(
            cutout_mask_tier(
                both,
                &limits_with_array(CUTOUT_MASK_CAPACITY - 1),
                wgpu::Backend::Vulkan
            ),
            CutoutMaskTier::FixedCoverage
        );
        assert_eq!(
            cutout_mask_tier(both, &limits, wgpu::Backend::Vulkan),
            CutoutMaskTier::BindingArray
        );
        assert_eq!(
            cutout_mask_tier(both, &limits, wgpu::Backend::Gl),
            CutoutMaskTier::FixedCoverage
        );
        assert_eq!(
            cutout_mask_tier(both, &limits, wgpu::Backend::BrowserWebGpu),
            CutoutMaskTier::FixedCoverage
        );
    }

    #[test]
    fn nearest_texel_matches_half_away_and_the_sign_of_the_dividend() {
        assert_eq!(nearest_texel(2, 2, [0.25, 0.25]), (0, 0));
        assert_eq!(nearest_texel(2, 2, [0.75, 0.75]), (1, 1));
        // -0.5 rounds half away from zero to -1, which wraps to the last texel.
        assert_eq!(nearest_texel(4, 4, [0.0, 0.0]), (3, 3));
        assert_eq!(nearest_alpha_byte(&[0, 255, 0, 255], 2, 2, [0.25, 0.25]), 0);
        assert_eq!(nearest_alpha_byte(&[0, 255, 0, 255], 2, 2, [0.75, 0.25]), 255);
        assert!(cutout_accepts(255, 0.5));
        assert!(!cutout_accepts(0, 0.5));
        assert!(cutout_accepts(128, 0.5));
        assert!(!cutout_accepts(127, 0.5));
    }

    fn ray_triangle(origin: [f32; 3], dir: [f32; 3], tri: [[f32; 3]; 3]) -> Option<[f32; 2]> {
        let edge1 = [
            tri[1][0] - tri[0][0],
            tri[1][1] - tri[0][1],
            tri[1][2] - tri[0][2],
        ];
        let edge2 = [
            tri[2][0] - tri[0][0],
            tri[2][1] - tri[0][1],
            tri[2][2] - tri[0][2],
        ];
        let p = [
            dir[1] * edge2[2] - dir[2] * edge2[1],
            dir[2] * edge2[0] - dir[0] * edge2[2],
            dir[0] * edge2[1] - dir[1] * edge2[0],
        ];
        let det = edge1[0] * p[0] + edge1[1] * p[1] + edge1[2] * p[2];
        if det.abs() < 1.0e-6 {
            return None;
        }
        let inv = 1.0 / det;
        let tvec = [
            origin[0] - tri[0][0],
            origin[1] - tri[0][1],
            origin[2] - tri[0][2],
        ];
        let u = (tvec[0] * p[0] + tvec[1] * p[1] + tvec[2] * p[2]) * inv;
        if !(0.0..=1.0).contains(&u) {
            return None;
        }
        let q = [
            tvec[1] * edge1[2] - tvec[2] * edge1[1],
            tvec[2] * edge1[0] - tvec[0] * edge1[2],
            tvec[0] * edge1[1] - tvec[1] * edge1[0],
        ];
        let v = (dir[0] * q[0] + dir[1] * q[1] + dir[2] * q[2]) * inv;
        if v < 0.0 || u + v > 1.0 {
            return None;
        }
        let t = (edge2[0] * q[0] + edge2[1] * q[1] + edge2[2] * q[2]) * inv;
        if t < 0.0 {
            return None;
        }
        Some([u, v])
    }

    fn quad() -> (Vec<[f32; 3]>, Vec<[f32; 2]>, Vec<u32>) {
        (
            vec![
                [-1.0, 2.0, -1.0],
                [1.0, 2.0, -1.0],
                [1.0, 2.0, 1.0],
                [-1.0, 2.0, 1.0],
            ],
            vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            vec![0, 1, 2, 0, 2, 3],
        )
    }

    fn accepts_ray(origin: [f32; 3], alpha: &[u8], clip: f32) -> bool {
        let (positions, uvs, indices) = quad();
        let mut hit = false;
        for triangle in 0..indices.len() / 3 {
            let tri = [
                positions[indices[triangle * 3] as usize],
                positions[indices[triangle * 3 + 1] as usize],
                positions[indices[triangle * 3 + 2] as usize],
            ];
            let Some(bary) = ray_triangle(origin, [0.0, 1.0, 0.0], tri) else {
                continue;
            };
            let corner = [
                uvs[indices[triangle * 3] as usize],
                uvs[indices[triangle * 3 + 1] as usize],
                uvs[indices[triangle * 3 + 2] as usize],
            ];
            let uv = interpolate_hit_uv(corner, bary);
            let byte = nearest_alpha_byte(alpha, 2, 2, uv);
            hit |= cutout_accepts(byte, clip);
        }
        hit
    }

    #[test]
    fn a_ray_through_a_transparent_texel_misses_and_an_opaque_texel_hits() {
        // 2×2: column 0 is transparent, column 1 is opaque. Texel centers are UV 0.25 and 0.75.
        let alpha = [0u8, 255, 0, 255];
        let clip = 0.5;
        // World x = -0.5 is UV 0.25 on the card (x, z in [-1, 1]). World x = 0.5 is UV 0.75.
        assert!(!accepts_ray([-0.5, 0.0, -0.5], &alpha, clip), "transparent texel");
        assert!(accepts_ray([0.5, 0.0, -0.5], &alpha, clip), "opaque texel");
        assert_eq!(std::mem::size_of::<GpuMaskRecord>(), 32);
    }

    fn checker_pyramid() -> AlphaPyramid {
        let mut alpha = vec![0u8; 64];
        for y in 0..8 {
            for x in 0..8 {
                if x < 4 {
                    alpha[y * 8 + x] = 255;
                }
            }
        }
        AlphaPyramid::build(8, 8, &alpha)
    }

    #[test]
    fn the_primitive_map_names_the_source_triangle_and_keeps_the_draw_indices() {
        let pyramid = checker_pyramid();
        let clip = 0.5;
        let uvs = [
            [0.22, 0.35],
            [0.30, 0.45],
            [0.34, 0.38],
            [0.72, 0.35],
            [0.80, 0.45],
            [0.76, 0.38],
            [0.30, 0.34],
            [0.70, 0.34],
            [0.50, 0.46],
        ];
        assert_eq!(
            pyramid.classify_triangle([uvs[0], uvs[1], uvs[2]], clip),
            CutoutClass::Opaque
        );
        assert_eq!(
            pyramid.classify_triangle([uvs[3], uvs[4], uvs[5]], clip),
            CutoutClass::Transparent
        );
        assert_eq!(
            pyramid.classify_triangle([uvs[6], uvs[7], uvs[8]], clip),
            CutoutClass::Mixed
        );
        let indices: Vec<u32> = (0..9).collect();
        let split = split_cutout_triangles(&indices, &uvs, &pyramid, clip, 7, 11);
        assert_eq!(split.map.instance_slot, 7);
        assert_eq!(split.map.material_index, 11);
        assert_eq!(split.dropped_transparent, 1);
        assert_eq!(split.map.source_triangle(0, 0), Some(0), "opaque geometry");
        assert_eq!(split.map.source_triangle(1, 0), Some(2), "mixed geometry");
        assert_eq!(split.map.source_triangle(0, 1), None);
        assert!(split.map.opaque_primitive_to_triangle.iter().all(|t| *t != 1));
        assert!(split.map.mixed_primitive_to_triangle.iter().all(|t| *t != 1));
        assert_eq!(split.opaque_indices, vec![0, 1, 2]);
        assert_eq!(split.mixed_indices, vec![6, 7, 8]);

        let mixed_only = split_cutout_triangles(&indices[6..9], &uvs, &pyramid, clip, 3, 4);
        assert!(mixed_only.opaque_indices.is_empty());
        assert_eq!(mixed_only.map.source_triangle(0, 0), Some(0));
        assert_eq!(mixed_only.map.source_triangle(1, 0), None);
        assert_eq!(mixed_only.map.instance_slot, 3);
        assert_eq!(mixed_only.map.material_index, 4);
    }

    #[test]
    fn an_index_past_the_vertices_stays_mixed_and_a_short_tail_is_ignored() {
        let pyramid = AlphaPyramid::build(1, 1, &[255]);
        let uvs = [[0.5, 0.5], [0.5, 0.5], [0.5, 0.5]];
        let split = split_cutout_triangles(&[0, 1, 9, 0], &uvs, &pyramid, 0.5, 0, 1);
        assert_eq!(split.dropped_transparent, 0);
        assert!(split.opaque_indices.is_empty());
        assert_eq!(split.mixed_indices, vec![0, 1, 9]);
        assert_eq!(split.map.material_index, 1);
        assert_eq!(split.map.source_triangle(0, 0), Some(0));
    }
}
