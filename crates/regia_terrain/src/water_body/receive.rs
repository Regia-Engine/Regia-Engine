// SPDX-License-Identifier: MPL-2.0
//! The water's extra directional lights and their shadows (ADR-10495, KI-RN-001).
//!
//! The frame renderer hands every translucent layer its shadow tile list, shadow atlas and extra
//! directional lights through [`regia_render::TranslucentLayer::bind_light_shadows`]. The water
//! layer keeps them and shades each extra light's glint and the light it sends into the water,
//! shadowed by the light's cascades in the atlas (`water_body.wgsl` `water_extra_lights`).
//!
//! The functions here are the CPU mirror of that shader: [`extra_light_visibility`] is
//! `water_extra_light_vis` step for step (same decode, same rect clamp, same 3 × 3 compare), and
//! [`extra_light_input`] the `light_in` term it feeds. Tests check the mirror against fake tiles
//! and a fake atlas, without a GPU.
//!
//! Sources (docs/provenance.md, ADR-10495): percentage-closer filtering (Reeves, Salesin and Cook
//! 1987) as a 3 × 3 point-compare kernel; the normal offset and the slope-scaled receiver bias of
//! the engine's other shadow receivers (ADR-10214).

use bytemuck::{Pod, Zeroable};
use regia_render::MAX_EXTRA_DIRECTIONAL;

/// One entry of the frame's shadow tile list as the water reads it (`WaterShadowTile` in
/// `water_body.wgsl`; the frame's `ShadowTile`, 96 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Pod, Zeroable)]
pub struct ExtraLightTile {
    /// World to the tile's clip space (column-major; depth in `[0, 1]`, near at 0).
    pub view_proj: [[f32; 4]; 4],
    /// The tile's rect in the atlas, as UV scale `xy` and offset `zw`.
    pub uv: [f32; 4],
    /// Receiver bias: `x` world size of one texel, `y` depth per world unit, `w` the cascade's
    /// view range in meters (0: no range, the cascade holds any distance).
    pub bias: [f32; 4],
}

/// Bytes of one [`ExtraLightTile`] (the stride of the tile buffer).
pub const EXTRA_LIGHT_TILE_BYTES: u64 = size_of::<ExtraLightTile>() as u64;

const _: () = assert!(size_of::<ExtraLightTile>() == 96);
const _: () = assert!(EXTRA_LIGHT_TILE_BYTES == regia_render::SHARED_LIGHTS_TILE_BYTES);

/// The Rust and WGSL struct row of the tile (`shader_contract`, ADR-3002).
pub(crate) fn contract_rows() -> Vec<regia_render::ContractRow> {
    vec![regia_render::contract_row!(
        "water_body.wgsl",
        "WaterShadowTile",
        ExtraLightTile { view_proj, uv, bias }
    )]
}

/// A depth atlas on the CPU: `width × height` depths, row-major, top row first.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DepthTexels<'a> {
    /// Texels per row.
    pub width: u32,
    /// Rows.
    pub height: u32,
    /// The depths (`width × height` of them).
    pub depth: &'a [f32],
}

impl DepthTexels<'_> {
    fn load(&self, x: i32, y: i32) -> f32 {
        let i = y.max(0) as usize * self.width as usize + x.max(0) as usize;
        // A short slice reads as the far plane (lit), never a panic.
        self.depth.get(i).copied().unwrap_or(1.0)
    }
}

/// The tiles a code names: `Some((first, count))`, or `None` for an unshadowed light (code 0, or
/// a code whose low byte is 0, which no frame writes). Count is capped at 4, as in the shader.
#[must_use]
pub fn extra_tile_range(code: f32) -> Option<(u32, u32)> {
    let c = (code.max(0.0) + 0.5) as u32;
    if c == 0 || c & 255 == 0 {
        return None;
    }
    Some(((c & 255) - 1, ((c >> 8) + 1).min(4)))
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn length(a: [f32; 3]) -> f32 {
    dot(a, a).sqrt()
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Where a receiver sits relative to the frame: its position in the bodies' space, the bodies'
/// origin offset (the frame's world is body space minus it) and the eye in body space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Receiver {
    /// The point, body space.
    pub p: [f32; 3],
    /// The geometric normal (the normal offset).
    pub normal: [f32; 3],
    /// The bodies' origin offset.
    pub origin: [f32; 3],
    /// The eye, body space.
    pub eye: [f32; 3],
}

/// Visibility (1 lit, 0 shadowed) of the extra light toward `l` (unit) at `at`, with shadow tile
/// code `code` over `tiles` and `atlas`: `water_extra_light_vis` in `water_body.wgsl`.
#[must_use]
pub fn extra_light_visibility(
    code: f32,
    at: &Receiver,
    l: [f32; 3],
    tiles: &[ExtraLightTile],
    atlas: &DepthTexels<'_>,
) -> f32 {
    let Some((first, count)) = extra_tile_range(code) else {
        return 1.0;
    };
    let dims = [atlas.width as i32, atlas.height as i32];
    let size_px = [atlas.width as f32, atlas.height as f32];
    let world = sub(at.p, at.origin);
    let view_z = length(sub(at.p, at.eye));
    let no_l = dot(at.normal, l).clamp(0.0, 1.0);
    let sin_t = (1.0 - no_l * no_l).max(0.0).sqrt();
    let tan_t = (sin_t / no_l.max(1.0e-3)).min(4.0);
    for k in 0..count {
        let Some(tile) = tiles.get((first + k) as usize) else {
            break;
        };
        let range = tile.bias[3];
        if range > 0.0 && view_z > range {
            continue;
        }
        let texel_world = tile.bias[0].max(1.0e-6);
        let depth_scale = tile.bias[1].max(1.0e-9);
        let off = 1.5 * texel_world * sin_t;
        let q = [
            world[0] + at.normal[0] * off,
            world[1] + at.normal[1] * off,
            world[2] + at.normal[2] * off,
        ];
        let m = &tile.view_proj;
        let clip: [f32; 4] =
            std::array::from_fn(|r| m[0][r] * q[0] + m[1][r] * q[1] + m[2][r] * q[2] + m[3][r]);
        if clip[3] <= 0.0 {
            continue;
        }
        let ndc = [clip[0] / clip[3], clip[1] / clip[3], clip[2] / clip[3]];
        let local = [ndc[0] * 0.5 + 0.5, 0.5 - ndc[1] * 0.5, ndc[2]];
        if local[0] < 0.0 || local[1] < 0.0 || local[0] > 1.0 || local[1] > 1.0 || local[2] > 1.0 {
            continue;
        }
        let compare_z = local[2] - (2.0 + 2.0 * tan_t) * texel_world * depth_scale;
        let lo = [tile.uv[2] * size_px[0], tile.uv[3] * size_px[1]];
        let size = [tile.uv[0] * size_px[0], tile.uv[1] * size_px[1]];
        let t_min: [i32; 2] = std::array::from_fn(|a| (lo[a].floor() as i32).clamp(0, dims[a] - 1));
        let t_max: [i32; 2] =
            std::array::from_fn(|a| ((lo[a] + size[a]).ceil() as i32 - 1).clamp(t_min[a], dims[a] - 1));
        let centre: [i32; 2] = std::array::from_fn(|a| (lo[a] + local[a] * size[a]).floor() as i32);
        let mut lit = 0.0;
        for dy in -1..=1 {
            for dx in -1..=1 {
                let x = (centre[0] + dx).clamp(t_min[0], t_max[0]);
                let y = (centre[1] + dy).clamp(t_min[1], t_max[1]);
                if compare_z <= atlas.load(x, y) {
                    lit += 1.0;
                }
            }
        }
        let vis = lit / 9.0;
        if k + 1 == count && range > 0.0 {
            let fade = smoothstep(0.9 * range, range, view_z);
            // WGSL `mix(vis, 1.0, fade)`.
            return vis * (1.0 - fade) + fade;
        }
        return vis;
    }
    1.0
}

/// The light the extra lights send into the water at `at` (`light_in` of `water_extra_lights`:
/// irradiance on the level surface / π, in the rows' units), each light shadowed by
/// [`extra_light_visibility`]. `rows` are packed as the uniform packs them (per slot the travel
/// direction, `w` = 1 when on; then the colour, `w` the tile code).
#[must_use]
pub fn extra_light_input(
    rows: &[[f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL],
    at: &Receiver,
    tiles: &[ExtraLightTile],
    atlas: &DepthTexels<'_>,
) -> [f32; 3] {
    let mut out = [0.0f32; 3];
    for i in 0..MAX_EXTRA_DIRECTIONAL {
        let dir = rows[2 * i];
        if dir[3] < 0.5 {
            continue;
        }
        let d = [dir[0], dir[1], dir[2]];
        let len = length(d);
        if len <= 0.0 || !len.is_finite() {
            continue;
        }
        let l = [-d[0] / len, -d[1] / len, -d[2] / len];
        if l[1] <= 0.0 {
            continue;
        }
        let colour = rows[2 * i + 1];
        let vis = extra_light_visibility(colour[3], at, l, tiles, atlas);
        if vis <= 0.0 {
            continue;
        }
        let k = l[1] * vis / std::f32::consts::PI;
        for (o, c) in out.iter_mut().zip(colour) {
            *o += c * k;
        }
    }
    out
}

/// The extra rows the water's frame uniform carries: `rows` from the frame (colour in lux) with
/// the colour scaled by `out_scale` (the same scale as the sun's illuminance) and every slot that
/// is off, not finite or dark zeroed; and the count of lit slots.
#[must_use]
pub fn scaled_extra_rows(
    rows: &[[f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL],
    out_scale: f32,
) -> ([[f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL], u32) {
    let mut out = [[0.0f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL];
    let mut lit = 0;
    for i in 0..MAX_EXTRA_DIRECTIONAL {
        let dir = rows[2 * i];
        let colour = rows[2 * i + 1];
        let finite = dir.iter().chain(&colour).all(|v| v.is_finite());
        let bright = colour[..3].iter().any(|c| *c > 0.0);
        if dir[3] < 0.5 || !finite || !bright || length([dir[0], dir[1], dir[2]]) <= 0.0 {
            continue;
        }
        out[2 * i] = [dir[0], dir[1], dir[2], 1.0];
        out[2 * i + 1] = [
            colour[0].max(0.0) * out_scale,
            colour[1].max(0.0) * out_scale,
            colour[2].max(0.0) * out_scale,
            colour[3].max(0.0),
        ];
        lit += 1;
    }
    (out, lit)
}

/// The tile list's declaration in `water_body.wgsl`.
pub(crate) const STORAGE_DECL: &str =
    "@group(2) @binding(16) var<storage, read> water_recv_tiles: array<WaterShadowTile>;";
/// What replaces it on a device without fragment storage buffers: no variable at all (a private
/// array or struct would break the SPIR-V layout rule of ADR-026).
const NO_LIST_DECL: &str = "// No tile list on this device (ADR-10495): every extra light is unshadowed.";
/// The list's length in the shader (0 without the list).
const LENGTH_EXPR: &str = "arrayLength(&water_recv_tiles)";
/// A read of one tile (a zero tile without the list; never reached, the length is 0).
const INDEX_EXPR: &str = "water_recv_tiles[first + k]";

/// The water shader for a device: `source` as written when the fragment stage can read a storage
/// buffer, else without the tile list: its length is 0 and a tile read is a zero tile (every extra
/// light then unshadowed, no storage binding).
#[must_use]
pub fn shader_source(source: &str, fragment_storage: bool) -> std::borrow::Cow<'_, str> {
    if fragment_storage {
        std::borrow::Cow::Borrowed(source)
    } else {
        std::borrow::Cow::Owned(
            source
                .replace(STORAGE_DECL, NO_LIST_DECL)
                .replace(LENGTH_EXPR, "0u")
                .replace(INDEX_EXPR, "WaterShadowTile()"),
        )
    }
}

/// `true` when `limits` let the water's fragment stage read the tile list.
#[must_use]
pub fn fragment_storage(limits: &wgpu::Limits) -> bool {
    limits.max_storage_buffers_per_shader_stage >= 1
}

/// The render pipelines' group 2 (ADR-10495, ADR-14835, ADR-15783): the tile list at 16 (when
/// the device has fragment storage), the atlas at 17, the planar reflection at 18, the outdoor
/// aerial-perspective LUT at 19 and the outdoor froxel volumetric fog atlas at 20.
pub(crate) fn layout_entries(fragment_storage: bool) -> Vec<wgpu::BindGroupLayoutEntry> {
    let mut entries = Vec::with_capacity(5);
    if fragment_storage {
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: 16,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        });
    }
    entries.push(wgpu::BindGroupLayoutEntry {
        binding: 17,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    });
    entries.push(wgpu::BindGroupLayoutEntry {
        binding: PLANAR_BINDING,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    });
    for binding in [AERIAL_LUT_BINDING, FROXEL_FOG_BINDING] {
        entries.push(wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        });
    }
    entries
}

/// Group 2 binding of the planar reflection's color (ADR-14835), sampled filtered.
pub(crate) const PLANAR_BINDING: u32 = 18;

/// Group 2 binding of the outdoor aerial-perspective LUT (ADR-15783), loaded unfiltered.
pub(crate) const AERIAL_LUT_BINDING: u32 = 19;

/// Group 2 binding of the outdoor froxel volumetric-fog atlas (ADR-15783), loaded unfiltered.
pub(crate) const FROXEL_FOG_BINDING: u32 = 20;

/// What the layer holds between frames: the bound tile list and atlas (by handle) and the rows.
#[derive(Debug, Default)]
pub(crate) struct LightReceive {
    /// The frame's tile list and atlas, `None` until a frame bound them (the stand-ins draw).
    pub bound: Option<(wgpu::Buffer, wgpu::TextureView)>,
    /// The frame's extra rows (colour in lux).
    pub rows: [[f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL],
    /// Calls that changed the bound tile list or atlas (the group is rebuilt on the next draw).
    pub generation: u64,
}

impl LightReceive {
    /// Takes the frame's shadows (`None`: back to no extra lights and the stand-ins). Returns
    /// `true` when the bound tile list or atlas changed.
    pub fn take(&mut self, shadows: Option<&regia_render::LayerLightShadows<'_>>) -> bool {
        let next = shadows.map(|s| (s.lights.tiles.clone(), s.lights.atlas.clone()));
        self.rows = shadows.map_or([[0.0; 4]; 2 * MAX_EXTRA_DIRECTIONAL], |s| s.extra_directional);
        if next == self.bound {
            return false;
        }
        self.bound = next;
        self.generation += 1;
        true
    }

    /// Extra lights the frame names (slots on), and of them those with a shadow tile code.
    pub fn counts(&self) -> (u32, u32) {
        let mut lights = 0;
        let mut shadowed = 0;
        for i in 0..MAX_EXTRA_DIRECTIONAL {
            if self.rows[2 * i][3] >= 0.5 {
                lights += 1;
                if self.bound.is_some() && extra_tile_range(self.rows[2 * i + 1][3]).is_some() {
                    shadowed += 1;
                }
            }
        }
        (lights, shadowed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An orthographic light looking straight down (+y up, travelling −y): world x, z in [−1, 1]
    /// map to the tile; depth is 0 at y = 10 and 1 at y = −10.
    fn down_tile(range: f32) -> ExtraLightTile {
        // clip.x = x, clip.y = −z (so +z is the bottom row), clip.z = (10 − y) / 20, w = 1.
        ExtraLightTile {
            view_proj: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 0.0, -0.05, 0.0],
                [0.0, -1.0, 0.0, 0.0],
                [0.0, 0.0, 0.5, 1.0],
            ],
            uv: [1.0, 1.0, 0.0, 0.0],
            bias: [0.01, 0.05, 0.0, range],
        }
    }

    fn at_origin() -> Receiver {
        Receiver {
            p: [0.0, 0.0, 0.0],
            normal: [0.0, 1.0, 0.0],
            origin: [0.0; 3],
            eye: [0.0, 2.0, -5.0],
        }
    }

    /// One extra light from straight above with tile code 1 (the first tile, one cascade).
    fn rows_one_light(code: f32) -> [[f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL] {
        let mut rows = [[0.0; 4]; 2 * MAX_EXTRA_DIRECTIONAL];
        rows[0] = [0.0, -1.0, 0.0, 1.0];
        rows[1] = [2.0, 3.0, 4.0, code];
        rows
    }

    #[test]
    fn tile_codes_decode_as_the_frame_writes_them() {
        assert_eq!(extra_tile_range(0.0), None);
        assert_eq!(extra_tile_range(-3.0), None);
        // first + 1 + 256 × (count − 1)
        assert_eq!(extra_tile_range(1.0), Some((0, 1)));
        assert_eq!(extra_tile_range(5.0 + 256.0), Some((4, 2)));
        assert_eq!(
            extra_tile_range(10.0 + 256.0 * 7.0),
            Some((9, 4)),
            "count capped at 4"
        );
        // A low byte of 0 is no frame's code.
        assert_eq!(extra_tile_range(256.0), None);
    }

    /// ADR-10495 acceptance: a 1 × 1 fake tile list and a 1 × 1 fake atlas. The surface point is
    /// at depth 0.5; a texel at the far plane leaves it lit, a texel in front of it (a caster
    /// above the water) shadows it, and the light the water takes in follows the texel.
    #[test]
    fn the_water_light_input_follows_the_fake_atlas_texel() {
        let tiles = [down_tile(0.0)];
        let at = at_origin();
        let l = [0.0, 1.0, 0.0];
        let far = [1.0f32];
        let near = [0.25f32];
        let lit_atlas = DepthTexels {
            width: 1,
            height: 1,
            depth: &far,
        };
        let shadow_atlas = DepthTexels {
            width: 1,
            height: 1,
            depth: &near,
        };
        assert_eq!(extra_light_visibility(1.0, &at, l, &tiles, &lit_atlas), 1.0);
        assert_eq!(extra_light_visibility(1.0, &at, l, &tiles, &shadow_atlas), 0.0);
        let rows = rows_one_light(1.0);
        let lit = extra_light_input(&rows, &at, &tiles, &lit_atlas);
        let shadowed = extra_light_input(&rows, &at, &tiles, &shadow_atlas);
        let k = 1.0 / std::f32::consts::PI;
        assert_eq!(lit, [2.0 * k, 3.0 * k, 4.0 * k]);
        assert_eq!(shadowed, [0.0; 3]);
        // The same light without a tile code is not looked up: lit whatever the texel says.
        let unshadowed = extra_light_input(&rows_one_light(0.0), &at, &tiles, &shadow_atlas);
        assert_eq!(unshadowed, lit);
    }

    /// Without tiles, past the tile list, outside the tile's rect or behind its far plane the
    /// light is lit (no shadow is invented); a code past the list reads nothing.
    #[test]
    fn a_point_the_tiles_do_not_hold_is_lit() {
        let near = [0.0f32];
        let atlas = DepthTexels {
            width: 1,
            height: 1,
            depth: &near,
        };
        let l = [0.0, 1.0, 0.0];
        let at = at_origin();
        assert_eq!(extra_light_visibility(1.0, &at, l, &[], &atlas), 1.0);
        assert_eq!(
            extra_light_visibility(3.0, &at, l, &[down_tile(0.0)], &atlas),
            1.0
        );
        let outside = Receiver {
            p: [1.5, 0.0, 0.0],
            ..at
        };
        assert_eq!(
            extra_light_visibility(1.0, &outside, l, &[down_tile(0.0)], &atlas),
            1.0
        );
        let below_far = Receiver {
            p: [0.0, -11.0, 0.0],
            ..at
        };
        assert_eq!(
            extra_light_visibility(1.0, &below_far, l, &[down_tile(0.0)], &atlas),
            1.0
        );
    }

    /// The bodies' origin offset moves the lookup: a point in body space at x = 2 with the bodies
    /// shifted by 2 is the frame's x = 0, inside the tile.
    #[test]
    fn the_lookup_runs_in_the_frames_world() {
        let near = [0.25f32];
        let atlas = DepthTexels {
            width: 1,
            height: 1,
            depth: &near,
        };
        let shifted = Receiver {
            p: [2.0, 0.0, 0.0],
            origin: [2.0, 0.0, 0.0],
            eye: [2.0, 2.0, -5.0],
            ..at_origin()
        };
        assert_eq!(
            extra_light_visibility(1.0, &shifted, [0.0, 1.0, 0.0], &[down_tile(0.0)], &atlas),
            0.0
        );
    }

    /// Two cascades: the near one (range 3 m) is skipped past its range, the far one fades to lit
    /// over its last tenth.
    #[test]
    fn cascades_follow_the_view_distance_and_the_last_fades_out() {
        // 2 × 1 atlas: the near cascade's texel (left) is clear, the far one's (right) shadows.
        let texels = [1.0f32, 0.25];
        let atlas = DepthTexels {
            width: 2,
            height: 1,
            depth: &texels,
        };
        let mut near = down_tile(3.0);
        near.uv = [0.5, 1.0, 0.0, 0.0];
        let mut far = down_tile(100.0);
        far.uv = [0.5, 1.0, 0.5, 0.0];
        let tiles = [near, far];
        let code = 1.0 + 256.0; // first 0, two cascades
        let l = [0.0, 1.0, 0.0];
        let close = Receiver {
            eye: [0.0, 2.0, 0.0],
            ..at_origin()
        };
        assert_eq!(
            extra_light_visibility(code, &close, l, &tiles, &atlas),
            1.0,
            "near cascade"
        );
        let mid = Receiver {
            eye: [0.0, 50.0, 0.0],
            ..at_origin()
        };
        assert_eq!(
            extra_light_visibility(code, &mid, l, &tiles, &atlas),
            0.0,
            "far cascade"
        );
        let edge = Receiver {
            eye: [0.0, 95.0, 0.0],
            ..at_origin()
        };
        let v = extra_light_visibility(code, &edge, l, &tiles, &atlas);
        assert!(v > 0.0 && v < 1.0, "fading: {v}");
        let past = Receiver {
            eye: [0.0, 101.0, 0.0],
            ..at_origin()
        };
        assert_eq!(
            extra_light_visibility(code, &past, l, &tiles, &atlas),
            1.0,
            "past every range"
        );
    }

    /// The 3 × 3 kernel stays inside the tile's rect: a shadowing texel just outside a 1-texel
    /// tile does not leak in, and half a kernel over a shadow edge gives a partial value.
    #[test]
    fn the_kernel_stays_inside_the_tile() {
        // 3 × 1 atlas, the tile is the middle texel; both neighbors would shadow.
        let texels = [0.0f32, 1.0, 0.0];
        let atlas = DepthTexels {
            width: 3,
            height: 1,
            depth: &texels,
        };
        let mut tile = down_tile(0.0);
        tile.uv = [1.0 / 3.0, 1.0, 1.0 / 3.0, 0.0];
        assert_eq!(
            extra_light_visibility(1.0, &at_origin(), [0.0, 1.0, 0.0], &[tile], &atlas),
            1.0
        );
        // A 4 × 1 tile with the right half shadowed: at x = −0.1 the kernel's centre is texel 1,
        // its columns 0, 1 (lit) and 2 (shadowed).
        let edge_texels = [1.0f32, 1.0, 0.0, 0.0];
        let edge_atlas = DepthTexels {
            width: 4,
            height: 1,
            depth: &edge_texels,
        };
        let at = Receiver {
            p: [-0.1, 0.0, 0.0],
            ..at_origin()
        };
        let v = extra_light_visibility(1.0, &at, [0.0, 1.0, 0.0], &[down_tile(0.0)], &edge_atlas);
        assert!((v - 2.0 / 3.0).abs() < 1.0e-6, "{v}");
    }

    #[test]
    fn uniform_rows_scale_the_colour_and_drop_dark_or_broken_slots() {
        let mut rows = [[0.0; 4]; 2 * MAX_EXTRA_DIRECTIONAL];
        rows[0] = [0.0, -2.0, 0.0, 1.0];
        rows[1] = [1.0, 2.0, 3.0, 257.0];
        rows[2] = [1.0, -1.0, 0.0, 1.0];
        rows[3] = [0.0, 0.0, 0.0, 0.0]; // dark
        rows[4] = [f32::NAN, -1.0, 0.0, 1.0];
        rows[5] = [1.0, 1.0, 1.0, 0.0];
        let (out, lit) = scaled_extra_rows(&rows, 0.5);
        assert_eq!(lit, 1);
        assert_eq!(out[0], [0.0, -2.0, 0.0, 1.0]);
        assert_eq!(out[1], [0.5, 1.0, 1.5, 257.0], "the tile code is not scaled");
        assert_eq!(out[2..], [[0.0; 4]; 4]);
        assert_eq!(
            scaled_extra_rows(&[[0.0; 4]; 2 * MAX_EXTRA_DIRECTIONAL], 1.0).1,
            0
        );
    }

    /// The device variant without fragment storage: the list is gone (no variable), its length is 0
    /// and a tile read is a zero tile, so the lookup compiles and finds no tile. Every replacement
    /// must hit, and the variant passes the engine's SPIR-V layout rule (ADR-026).
    #[test]
    fn the_no_storage_variant_drops_the_list() {
        let src = super::super::gpu::SHADER;
        assert_eq!(src.matches(STORAGE_DECL).count(), 1);
        assert_eq!(src.matches(LENGTH_EXPR).count(), 1);
        assert_eq!(src.matches(INDEX_EXPR).count(), 3);
        assert!(matches!(shader_source(src, true), std::borrow::Cow::Borrowed(_)));
        let plain = shader_source(src, false);
        assert!(!plain.contains("water_recv_tiles"));
        assert!(plain.contains(NO_LIST_DECL));
        assert_eq!(layout_entries(true).len(), 5);
        assert_eq!(layout_entries(false).len(), 4);
        let found = regia_render::wgsl_function_layout_errors("water_body.wgsl (no storage)", &plain)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(found.is_empty(), "{found:?}");
        for variant in [src.to_string(), plain.into_owned()] {
            let module = naga::front::wgsl::parse_str(&variant)
                .unwrap_or_else(|e| panic!("{}", e.emit_to_string(&variant)));
            naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::all(),
            )
            .validate(&module)
            .unwrap_or_else(|e| panic!("{e:?}"));
        }
    }

    /// The shader is the mirror: the decode, the compare and the kernel read as here, and the
    /// surface shading adds the extra lights' glint and light only while a slot is lit.
    #[test]
    fn the_shader_mirrors_the_cpu_lookup() {
        let src = super::super::gpu::SHADER;
        for needle in [
            "let first = (c & 255u) - 1u;",
            "let count = min((c >> 8u) + 1u, 4u);",
            "let world = p - frame.extra_origin.xyz;",
            "let compare_z = local.z - (2.0 + 2.0 * tan_t) * texel_world * depth_scale;",
            "lit = lit + select(0.0, 1.0, compare_z <= stored);",
            "return mix(vis, 1.0, smoothstep(0.9 * range, range, view_z));",
            "light_in = light_in + colour.rgb * (l.y * vis / PI);",
            "@group(2) @binding(17) var water_recv_atlas: texture_2d<f32>;",
            "let extra = water_extra_lights(s, n, v, cos_v, a2, body.wet.w);",
            "light_in = light_in + extra.light_in;",
            "glint = glint + extra.glint;",
            "extra_dir: array<vec4<f32>, 6>,",
        ] {
            assert!(src.contains(needle), "water_body.wgsl lost `{needle}`");
        }
        assert_eq!(2 * MAX_EXTRA_DIRECTIONAL, 6);
    }
}
