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
//! Opt-in leaf light for a foliage material (ADR-16503).
//!
//! [`crate::foliage_leaf_light::FOLIAGE_LEAF_SURFACE`] is the standard foliage surface plus a card puff and a two-sided
//! wrap. Both stay off while graph slot 14 `z` and `w` are 0, and then the surface matches
//! [`crate::foliage_sway_material::FOLIAGE_SURFACE`]. The vertex stage is still
//! [`crate::foliage_wind::FOLIAGE_SWAY_VERTEX`]: puff only tips the shading normal, so the
//! shadow pass (which splices the vertex stage and not this surface) does not shear cards.
//!
//! A material that uses this surface is drawn on the forward path. The visibility-buffer sway
//! gate accepts only the standard foliage surface string, so this look does not switch that path.
//!
//! Slot 14 `w` above 0 ignores vertex alpha (sky visibility must not punch holes), multiplies
//! occlusion by that alpha, wraps the shading normal toward the light on a back face, adds
//! transmitted light as emissive at 0.35 of the through term, fades the silhouette, and lifts
//! roughness toward 0.7. The 0.35 scale is how this surface carries transmission: it cannot
//! scale the sun term itself.

/// Card puff written when a host turns leaf light on.
pub const LEAF_LIGHT_PUFF: f32 = 0.45;
/// Two-sided strength written when a host turns leaf light on.
pub const LEAF_LIGHT_STRENGTH: f32 = 1.0;

/// The leaf surface: the helpers in `shaders/foliage_leaf_light.wgsl`, then `material_surface`.
///
/// Pair it with [`crate::foliage_wind::FoliageSway::graph_code`]. Slot 14 `z` is the puff and `w`
/// is the two-sided strength ([`crate::foliage_wind::FoliageSway::apply_leaf_light`]).
pub const FOLIAGE_LEAF_SURFACE: &str = concat!(
    include_str!("../shaders/foliage_leaf_light.wgsl"),
    r#"
fn material_surface(in: regia::pbr::surface::SurfaceInput) -> regia::pbr::surface::Surface {
    let flags = material.graph[1];
    let albedo = graph_sample_biased(albedo_tex, tex_samp, in.uv);
    let packed = graph_sample_biased(normal_tex, tex_samp, in.uv);
    let orm = graph_sample_biased(occlusion_tex, tex_samp, in.uv);
    let glow = graph_sample_biased(emissive_tex, tex_samp, in.uv);
    let vertex_alpha = select(in.vertex_color.a, 1.0, flags.z > 0.5);
    let color = albedo.rgb * material.base_color.rgb * in.vertex_color.rgb;
    var alpha = albedo.a * material.base_color.a * vertex_alpha;
    var n = in.world_normal;
    if (flags.x > 0.5 && length(in.world_tangent.xyz) > 1e-5) {
        let raw = packed.xy * 2.0 - 1.0;
        let z = sqrt(max(1.0 - dot(raw, raw), 0.0));
        let t = normalize(in.world_tangent.xyz);
        let b = cross(in.world_normal, t) * in.world_tangent.w;
        let m = mat3x3<f32>(t, b, in.world_normal) * vec3<f32>(raw * material.factors.z, z);
        if (dot(m, m) > 1e-8) {
            n = normalize(m);
        }
    }
    var metallic = material.factors.x;
    var roughness = material.factors.y;
    if (flags.y > 0.5) {
        metallic = clamp(metallic * orm.b, 0.0, 1.0);
        roughness = clamp(roughness * orm.g, 0.0, 1.0);
    }
    var occlusion = 1.0 + material.factors.w * (orm.r - 1.0);
    var emissive = material.emissive.rgb * material.emissive.w * glow.rgb;
    let leaf = material.graph[14];
    let puff_amt = leaf.z;
    let lit = leaf.w;
    if (puff_amt > 0.0) {
        let k = botanica_puff_k(n, in.view_dir, puff_amt);
        let tipped = n + in.view_dir * k;
        if (dot(tipped, tipped) > 1e-8) {
            n = normalize(tipped);
        }
    }
    if (lit > 0.0) {
        alpha = albedo.a * material.base_color.a;
        occlusion = occlusion * clamp(in.vertex_color.a, 0.0, 1.0);
        let llen = length(dir_light.direction);
        let ldir = select(-dir_light.direction / max(llen, 1e-4), vec3<f32>(0.0, 1.0, 0.0), llen < 1e-4);
        let back = clamp(-dot(in.world_normal, ldir), 0.0, 1.0) * clamp(lit, 0.0, 1.0);
        let wrapped = n + ldir * back * 0.65;
        if (dot(wrapped, wrapped) > 1e-8) {
            n = normalize(wrapped);
        }
        let parts = botanica_foliage_light(dot(n, ldir), botanica_through(in.world_normal, ldir), dot(in.view_dir, ldir));
        emissive = emissive + botanica_transmission_tint(color) * parts.y * 0.35;
        alpha = alpha * smoothstep(0.05, 0.2, abs(dot(n, in.view_dir)));
        roughness = mix(roughness, max(roughness, 0.7), clamp(lit, 0.0, 1.0));
    }
    return regia::pbr::surface::Surface(color, alpha, metallic, roughness, n, occlusion, emissive, 0.0);
}
"#
);

/// Sun on a leaf relative to Lambert. `x` is reflected, `y` is transmitted.
///
/// `nol` is the shading normal dotted with the direction toward the light. `through` is 0 on
/// the lit face and 1 on the far face. `vol` is the view direction dotted with the light.
#[must_use]
pub fn foliage_light(nol: f32, through: f32, vol: f32) -> [f32; 2] {
    let sun = mix(0.25, 1.0, clampf((nol + 0.35) / 1.35, 0.0, 1.0));
    let sun_through = mix(0.45, 1.0, clampf((nol + 0.7) / 1.7, 0.0, 1.0));
    let toward = clampf(-vol, 0.0, 1.0);
    [
        sun * (1.0 - through),
        sun_through * through * (0.6 + 1.4 * toward * toward),
    ]
}

/// 0 when `face` points at `light`, 1 when it points away.
#[must_use]
pub fn through_face(face: [f32; 3], light: [f32; 3]) -> f32 {
    1.0 - smoothstep(-0.15, 0.15, dot3(face, light))
}

/// Shears `dp` about the card so the face turns toward `view`. A puff of 0 is the identity.
///
/// The leaf surface does not call this. It tips the shading normal instead, so shadows stay
/// on the unsheared card. The preview raster uses the same expression on the CPU.
#[must_use]
pub fn puff(dp: [f32; 3], n0: [f32; 3], view: [f32; 3], puff: f32) -> [f32; 3] {
    let c = dot3(n0, view);
    let k = puff * 0.8 * (1.0 - c.abs()) * clampf(c * 5.0, -1.0, 1.0);
    let along = dot3(dp, view) * k;
    let sheared = [
        dp[0] - n0[0] * along,
        dp[1] - n0[1] * along,
        dp[2] - n0[2] * along,
    ];
    let scale = 1.0 / (1.0 + 0.5 * k * k * (1.0 - c * c)).sqrt();
    [sheared[0] * scale, sheared[1] * scale, sheared[2] * scale]
}

/// Colour of light that has passed through a leaf, relative to its albedo `pigment`.
#[must_use]
pub fn transmission_tint(pigment: [f32; 3]) -> [f32; 3] {
    let mut out = [0.0; 3];
    for i in 0..3 {
        let s = pigment[i].max(0.0).sqrt();
        out[i] = (1.0 + (s - 1.0) * 0.8) * 2.4;
    }
    out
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

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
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

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foliage_wind::{FOLIAGE_SWAY_VERTEX, FoliageSway};

    #[test]
    fn the_shader_text_carries_the_light_terms() {
        let src = include_str!("../shaders/foliage_leaf_light.wgsl");
        assert!(src.contains("botanica_foliage_light"));
        assert!(src.contains("botanica_puff"));
        assert!(src.contains("0.35"));
        assert!(src.contains("0.45"));
        assert!(src.contains("0.8"));
        assert!(!src.contains("@vertex") && !src.contains("@fragment") && !src.contains("@compute"));
        assert!(FOLIAGE_LEAF_SURFACE.contains("fn material_surface"));
        assert!(FOLIAGE_LEAF_SURFACE.contains("dir_light"));
    }

    #[test]
    fn front_and_back_light_match_the_wrapped_terms() {
        let front = foliage_light(1.0, 0.0, 1.0);
        assert!((front[0] - 1.0).abs() < 1.0e-5, "{front:?}");
        assert!(front[1].abs() < 1.0e-5, "{front:?}");
        let back = foliage_light(-1.0, 1.0, -1.0);
        assert!(back[0].abs() < 1.0e-5, "{back:?}");
        assert!((back[1] - 0.9).abs() < 1.0e-5, "{back:?}");
        assert!(through_face([0.0, 0.0, 1.0], [0.0, 0.0, 1.0]) < 0.05);
        assert!(through_face([0.0, 0.0, 1.0], [0.0, 0.0, -1.0]) > 0.95);
    }

    #[test]
    fn puff_is_the_identity_at_zero_and_shears_otherwise() {
        let dp = [1.0, 0.0, 0.0];
        let n0 = [0.0, 0.0, 1.0];
        let view = [0.6, 0.0, 0.8];
        let same = puff(dp, n0, view, 0.0);
        for k in 0..3 {
            assert!((same[k] - dp[k]).abs() < 1.0e-6, "{same:?}");
        }
        let sheared = puff(dp, n0, view, LEAF_LIGHT_PUFF);
        assert!(
            sheared[2] < 0.0,
            "puff should push the near side back: {sheared:?}"
        );
        assert!(sheared[0] > 0.9, "{sheared:?}");
        assert!((LEAF_LIGHT_STRENGTH - 1.0).abs() < 1.0e-6);
    }

    #[test]
    fn the_leaf_surface_compiles_with_the_sway_vertex_stage() {
        let code = FoliageSway::graph_code(FOLIAGE_LEAF_SURFACE);
        assert_eq!(code.vertex.as_deref(), Some(FOLIAGE_SWAY_VERTEX));
        crate::surface_graph::validate_graph_code(&code).expect("leaf surface");
    }

    #[test]
    fn the_leaf_surface_uses_more_graph_instructions_than_the_plain_surface() {
        let plain = FoliageSway::graph_code(crate::foliage_sway_material::FOLIAGE_SURFACE);
        let leaf = FoliageSway::graph_code(FOLIAGE_LEAF_SURFACE);
        let plain_stats = crate::surface_graph::graph_shader_stats(&plain, false).expect("plain surface");
        let leaf_stats = crate::surface_graph::graph_shader_stats(&leaf, false).expect("leaf surface");
        eprintln!(
            "foliage graph_instructions plain {} leaf {} (leaf extra {})",
            plain_stats.graph_instructions,
            leaf_stats.graph_instructions,
            leaf_stats
                .graph_instructions
                .saturating_sub(plain_stats.graph_instructions)
        );
        assert!(
            leaf_stats.graph_instructions > plain_stats.graph_instructions,
            "plain {plain_stats:?} leaf {leaf_stats:?}"
        );
    }
}
