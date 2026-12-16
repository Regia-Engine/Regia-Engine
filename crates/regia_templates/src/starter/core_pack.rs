// SPDX-License-Identifier: MPL-2.0
//! The engine's own `core` starter pack (`docs/specs/61` § 4.1): every asset is made here from
//! fixed tables and seeds, so the checked-in pack regenerates bit-identically.
//!
//! Textures are 1 m per repeat on materials (2 m on terrain), albedo and normal maps at
//! [`TEXTURE_SIZE`] and ORM and height maps at half that. Materials are `.material.ron` v7,
//! the terrain stack is `.terrain.layers.ron` v5 and the primitives are GLB.

use super::meshgen::{self, Mesh};
use super::texgen::{
    Relief, Texel, TextureSet, bond, cellular, clamp01, encode_png, fbm, fract, gradient, hash2, lerp, mix3,
    render_set, ridged, scale3, smoothstep, tri, unit, value,
};
use super::{
    ATTRIBUTION_FILE, COPYRIGHT_HOLDER, LICENSES_FILE, LicenseManifest, LicenseText, Origin, PACK_FILE,
    PROVENANCE_SUFFIX, PackBudget, PackManifest, Provenance, STARTER_FORMAT_VERSION, StarterError,
    content_hash, render_attribution, to_ron,
};
use std::collections::BTreeMap;
use std::path::Path;

/// The id of the engine's own pack.
pub const CORE_PACK_ID: &str = "core";

/// Side of the albedo and normal maps, in texels.
pub const TEXTURE_SIZE: usize = 512;

/// The `created` day written into every provenance record: the day the generators were frozen,
/// not the day they ran, so regeneration is stable.
const CREATED: &str = "2026-12-02";

/// Where an installed pack's files sit under a project's `assets/` folder (`docs/specs/61`
/// § 4.4); material and terrain texture paths are written relative to `assets/`.
const INSTALL_PREFIX: &str = "starter";

/// The CC0-1.0 legal code, as bundled with the templates.
const CC0_TEXT: &str = include_str!("../../templates/LICENSE-CC0-1.0.txt");

/// What [`build_core_pack`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorePackSummary {
    /// Assets listed in `pack.ron`.
    pub assets: usize,
    /// Files written, sidecars and pack files included.
    pub files: usize,
    /// Bytes written.
    pub bytes: u64,
}

// ---------------------------------------------------------------------------------------------
// Colors (sRGB-encoded, 0-1).

const fn rgb(r: u8, g: u8, b: u8) -> [f32; 3] {
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0]
}

fn flat(height: f32, albedo: [f32; 3], roughness: f32, metallic: f32) -> Texel {
    Texel {
        height,
        albedo,
        roughness,
        metallic,
        occlusion: 1.0,
    }
}

// ---------------------------------------------------------------------------------------------
// Surface functions: (u, v, seed) -> Texel over the unit square, tiling.

fn stone_cobble(u: f32, v: f32, s: u32) -> Texel {
    let c = cellular(u, v, 7, 0.8, s);
    let edge = c.f2 - c.f1;
    let wobble = (fbm(u, v, (8, 8), 3, 0.5, s ^ 1, true) - 0.5) * 0.12;
    let stone = smoothstep(0.05, 0.16, edge + wobble);
    let dome = smoothstep(0.0, 0.7, edge);
    let detail = fbm(u, v, (16, 16), 4, 0.5, s ^ 2, true);
    let t = unit(c.id);
    let warm = unit(c.id >> 3);
    let base = mix3(rgb(104, 99, 92), rgb(150, 143, 132), t);
    let base = mix3(base, rgb(140, 118, 96), warm * 0.35);
    let stone_col = scale3(base, 0.82 + 0.3 * detail);
    let dirt = mix3(
        rgb(52, 46, 38),
        rgb(78, 70, 58),
        fbm(u, v, (24, 24), 2, 0.5, s ^ 3, false),
    );
    let height = stone * (0.45 + 0.4 * dome + 0.15 * detail) + (1.0 - stone) * 0.1 * detail;
    Texel {
        height,
        albedo: mix3(dirt, stone_col, stone),
        roughness: lerp(0.95, 0.62 + 0.2 * (1.0 - detail), stone),
        metallic: 0.0,
        occlusion: lerp(0.7, 1.0, stone),
    }
}

fn stone_slate(u: f32, v: f32, s: u32) -> Texel {
    let jitter = (value(u, v, 16, 16, s ^ 5) - 0.5) * 0.006;
    let b = bond(u, v, 3, 6, 0.5, s);
    let gap = smoothstep(0.003, 0.007, b.edge + jitter);
    let tilt =
        (unit(b.id) - 0.5) * 0.3 * (b.local.0 - 0.5) + (unit(b.id >> 5) - 0.5) * 0.3 * (b.local.1 - 0.5);
    let flakes = ridged(u, v, (6, 3), 4, 0.55, s ^ 7);
    let layers = smoothstep(0.55, 0.75, flakes);
    let t = unit(b.id >> 9);
    let col = mix3(rgb(52, 58, 66), rgb(78, 84, 92), t);
    let col = mix3(col, rgb(96, 100, 104), layers * 0.5);
    let col = scale3(col, 0.9 + 0.2 * fbm(u, v, (12, 12), 3, 0.5, s ^ 8, true));
    Texel {
        height: gap * (0.6 + tilt + 0.15 * layers + 0.05 * flakes),
        albedo: mix3(rgb(30, 31, 33), col, gap),
        roughness: lerp(0.9, 0.55 + 0.25 * layers, gap),
        metallic: 0.0,
        occlusion: lerp(0.6, 1.0, gap),
    }
}

fn stone_rough(u: f32, v: f32, s: u32) -> Texel {
    let r = ridged(u, v, (3, 3), 6, 0.5, s);
    let f = fbm(u, v, (5, 5), 5, 0.55, s ^ 1, true);
    let h = 0.6 * r + 0.4 * f;
    let cracks = 1.0 - smoothstep(0.08, 0.2, r);
    let tone = fbm(u, v, (2, 2), 3, 0.5, s ^ 2, false);
    let col = mix3(rgb(92, 88, 82), rgb(150, 144, 134), smoothstep(0.25, 0.8, h));
    let col = mix3(col, rgb(120, 106, 88), tone * 0.4);
    Texel {
        height: h * (1.0 - 0.5 * cracks),
        albedo: mix3(col, rgb(40, 38, 35), cracks * 0.8),
        roughness: 0.78 + 0.15 * (1.0 - f),
        metallic: 0.0,
        occlusion: 1.0 - 0.3 * cracks,
    }
}

/// The shared brick layout: 4 by 14 bricks per meter (25 cm x 7 cm), 1 cm joints.
fn brick_field(u: f32, v: f32, s: u32) -> (f32, u32, f32) {
    let b = bond(u, v, 4, 14, 0.5, s);
    let chip = (fbm(u, v, (24, 24), 3, 0.5, s ^ 11, true) - 0.5) * 0.008;
    let mask = smoothstep(0.004, 0.0075, b.edge + chip);
    let bevel = smoothstep(0.004, 0.012, b.edge);
    (mask, b.id, bevel)
}

fn brick_red(u: f32, v: f32, s: u32) -> Texel {
    let (mask, id, bevel) = brick_field(u, v, s);
    let pits = fbm(u, v, (48, 48), 3, 0.5, s ^ 3, false);
    let t = unit(id);
    let burnt = smoothstep(0.82, 0.95, unit(id >> 7));
    let col = mix3(rgb(122, 52, 36), rgb(162, 82, 56), t);
    let col = mix3(col, rgb(70, 36, 30), burnt * 0.7);
    let col = scale3(col, 0.86 + 0.24 * fbm(u, v, (16, 16), 4, 0.5, s ^ 4, true));
    let mortar = mix3(rgb(150, 145, 134), rgb(176, 170, 158), pits);
    Texel {
        height: mask * (0.55 + 0.35 * bevel + 0.1 * pits) + (1.0 - mask) * 0.12 * pits,
        albedo: mix3(mortar, col, mask),
        roughness: lerp(0.95, 0.78 + 0.12 * pits, mask),
        metallic: 0.0,
        occlusion: lerp(0.75, 1.0, mask),
    }
}

fn brick_painted(u: f32, v: f32, s: u32) -> Texel {
    let brick = brick_red(u, v, s);
    let wear = fbm(u, v, (4, 4), 6, 0.55, s ^ 21, true);
    let paint = smoothstep(0.3, 0.36, wear + 0.18 * brick.height);
    let paint_col = scale3(
        rgb(222, 219, 208),
        0.94 + 0.08 * fbm(u, v, (32, 32), 2, 0.5, s ^ 22, false),
    );
    Texel {
        height: brick.height + 0.04 * paint,
        albedo: mix3(brick.albedo, paint_col, paint),
        roughness: lerp(brick.roughness, 0.7, paint),
        metallic: 0.0,
        occlusion: brick.occlusion,
    }
}

/// Wood grain along u: an anisotropic warped noise folded into growth rings.
fn grain(u: f32, v: f32, s: u32, rings: f32) -> (f32, f32) {
    let warp = fbm(u, v, (2, 8), 3, 0.5, s ^ 31, true) * 0.6;
    let g = fbm(u, v + warp * 0.08, (2, 24), 4, 0.5, s ^ 32, true);
    let ring = tri(g * rings + warp * 3.0);
    let fibre = value(u, v, 8, 256, s ^ 33);
    (smoothstep(0.55, 0.95, ring), fibre)
}

fn wood_planks(u: f32, v: f32, s: u32) -> Texel {
    let rows = 6;
    let y = v * rows as f32;
    let row = y.floor() as i32;
    let off = unit(hash2(row.rem_euclid(rows), 0, s));
    let x = u * 2.0 + off;
    let board = hash2((x.floor() as i32).rem_euclid(2), row.rem_euclid(rows), s ^ 41);
    let (fx, fy) = (fract(x), fract(y));
    let ex = fx.min(1.0 - fx) / 2.0;
    let ey = fy.min(1.0 - fy) / rows as f32;
    let seam = smoothstep(0.0015, 0.004, ex.min(ey));
    let (ring, fibre) = grain(u + unit(board), v, s ^ board, 9.0);
    let t = unit(board >> 4);
    let col = mix3(rgb(128, 86, 52), rgb(166, 118, 74), t);
    let col = mix3(col, rgb(92, 58, 34), ring * 0.55);
    let col = scale3(col, 0.92 + 0.12 * fibre);
    Texel {
        height: seam * (0.8 + 0.08 * ring + 0.06 * fibre),
        albedo: mix3(rgb(38, 26, 18), col, seam),
        roughness: lerp(0.9, 0.5 + 0.15 * ring, seam),
        metallic: 0.0,
        occlusion: lerp(0.55, 1.0, seam),
    }
}

fn wood_beam(u: f32, v: f32, s: u32) -> Texel {
    let (ring, fibre) = grain(u, v, s, 6.0);
    let checks = ridged(u, v, (1, 6), 3, 0.5, s ^ 51);
    let crack = smoothstep(0.93, 0.985, checks);
    let col = mix3(
        rgb(96, 66, 42),
        rgb(126, 90, 58),
        fbm(u, v, (2, 4), 3, 0.5, s ^ 52, false),
    );
    let col = mix3(col, rgb(66, 44, 28), ring * 0.6);
    let col = scale3(col, 0.88 + 0.18 * fibre);
    Texel {
        height: 0.7 + 0.12 * ring + 0.12 * fibre - 0.6 * crack,
        albedo: mix3(col, rgb(26, 18, 12), crack),
        roughness: 0.72 + 0.15 * fibre,
        metallic: 0.0,
        occlusion: 1.0 - 0.5 * crack,
    }
}

fn metal_brushed(u: f32, v: f32, s: u32) -> Texel {
    let streak = fbm(u, v, (2, 128), 3, 0.6, s, false);
    let fine = value(u, v, 4, 512, s ^ 61);
    let smudge = fbm(u, v, (3, 3), 4, 0.5, s ^ 62, true);
    let b = 0.9 + 0.06 * streak + 0.03 * fine;
    Texel {
        height: 0.5 + 0.3 * (streak - 0.5) + 0.2 * (fine - 0.5),
        albedo: scale3(rgb(232, 233, 235), b),
        roughness: 0.24 + 0.14 * streak + 0.12 * smoothstep(0.55, 0.8, smudge),
        metallic: 1.0,
        occlusion: 1.0,
    }
}

fn metal_rusted(u: f32, v: f32, s: u32) -> Texel {
    let n = fbm(u, v, (4, 4), 6, 0.55, s, true);
    let pits = cellular(u, v, 40, 1.0, s ^ 71);
    let pit = 1.0 - smoothstep(0.05, 0.3, pits.f1);
    let rust = smoothstep(0.46, 0.58, n + 0.15 * pit);
    let rust_tone = fbm(u, v, (12, 12), 4, 0.5, s ^ 72, false);
    let rust_col = mix3(rgb(104, 44, 20), rgb(160, 84, 34), rust_tone);
    let rust_col = mix3(rust_col, rgb(60, 30, 18), pit * 0.6);
    let steel = scale3(rgb(150, 152, 155), 0.9 + 0.1 * value(u, v, 4, 256, s ^ 73));
    Texel {
        height: 0.45 + 0.25 * rust + 0.2 * rust * rust_tone - 0.25 * pit * rust,
        albedo: mix3(steel, rust_col, rust),
        roughness: lerp(0.38, 0.88, rust),
        metallic: 1.0 - rust,
        occlusion: 1.0,
    }
}

fn metal_painted(u: f32, v: f32, s: u32) -> Texel {
    let wear = fbm(u, v, (6, 6), 6, 0.55, s, true);
    let chip = smoothstep(0.66, 0.7, wear);
    let scratch_line = 1.0 - (gradient(u, v, 2, 40, s ^ 81) * 2.0 - 1.0).abs();
    let scratch = smoothstep(0.97, 0.995, scratch_line)
        * smoothstep(0.45, 0.6, fbm(u, v, (4, 4), 3, 0.5, s ^ 82, false));
    let bare = clamp01(chip + scratch);
    let paint = scale3(
        rgb(52, 84, 70),
        0.92 + 0.1 * fbm(u, v, (16, 16), 3, 0.5, s ^ 83, true),
    );
    let steel = scale3(rgb(168, 170, 172), 0.9 + 0.1 * value(u, v, 4, 256, s ^ 84));
    Texel {
        height: 0.6 - 0.18 * bare,
        albedo: mix3(paint, steel, bare),
        roughness: lerp(0.42, 0.32, bare),
        metallic: bare,
        occlusion: 1.0,
    }
}

fn plaster(u: f32, v: f32, s: u32, tint: [f32; 3], stain: [f32; 3]) -> Texel {
    let trowel = fbm(u, v, (3, 3), 5, 0.55, s, true);
    let grit = value(u, v, 128, 128, s ^ 91);
    let blotch = smoothstep(0.55, 0.75, fbm(u, v, (2, 2), 5, 0.6, s ^ 92, false));
    let col = scale3(tint, 0.93 + 0.08 * trowel + 0.03 * grit);
    Texel {
        height: 0.5 * trowel + 0.12 * grit,
        albedo: mix3(col, stain, blotch * 0.35),
        roughness: 0.86 + 0.08 * grit,
        metallic: 0.0,
        occlusion: 1.0,
    }
}

fn plaster_white(u: f32, v: f32, s: u32) -> Texel {
    plaster(u, v, s, rgb(226, 222, 212), rgb(196, 188, 170))
}

fn plaster_ochre(u: f32, v: f32, s: u32) -> Texel {
    plaster(u, v, s, rgb(204, 156, 92), rgb(160, 112, 62))
}

fn concrete(u: f32, v: f32, s: u32) -> Texel {
    let agg = cellular(u, v, 56, 1.0, s);
    let stone = 1.0 - smoothstep(0.18, 0.32, agg.f1);
    let pore_n = value(u, v, 96, 96, s ^ 101);
    let pore = smoothstep(0.9, 0.96, pore_n);
    let blotch = fbm(u, v, (3, 3), 5, 0.55, s ^ 102, true);
    let col = scale3(rgb(140, 139, 134), 0.88 + 0.18 * blotch);
    let col = mix3(
        col,
        scale3(rgb(150, 146, 138), 0.8 + 0.4 * unit(agg.id)),
        stone * 0.35,
    );
    Texel {
        height: 0.6 + 0.08 * stone + 0.1 * blotch - 0.4 * pore,
        albedo: mix3(col, rgb(62, 61, 58), pore * 0.8),
        roughness: 0.82 + 0.1 * (1.0 - blotch),
        metallic: 0.0,
        occlusion: 1.0 - 0.4 * pore,
    }
}

fn fabric_canvas(u: f32, v: f32, s: u32) -> Texel {
    let threads = 96.0;
    let (x, y) = (u * threads, v * threads);
    let (i, j) = (x.floor() as i32, y.floor() as i32);
    let (fx, fy) = (fract(x), fract(y));
    let warp_top = (i + j).rem_euclid(2) == 0;
    let across = |f: f32| 1.0 - (2.0 * f - 1.0) * (2.0 * f - 1.0);
    let (pw, pf) = (across(fx), across(fy));
    let h = if warp_top {
        0.45 + 0.5 * pw * (0.6 + 0.4 * pf)
    } else {
        0.45 + 0.5 * pf * (0.6 + 0.4 * pw)
    };
    let slub = if warp_top {
        value(u, v, 96, 6, s ^ 111)
    } else {
        value(u, v, 6, 96, s ^ 112)
    };
    let gap = smoothstep(0.05, 0.25, pw.max(pf));
    let col = scale3(
        rgb(196, 178, 146),
        0.86 + 0.16 * slub + 0.06 * fbm(u, v, (4, 4), 3, 0.5, s ^ 113, false),
    );
    Texel {
        height: h * gap,
        albedo: scale3(col, 0.75 + 0.25 * gap),
        roughness: 0.88,
        metallic: 0.0,
        occlusion: 0.8 + 0.2 * gap,
    }
}

fn fabric_velvet(u: f32, v: f32, s: u32) -> Texel {
    let crush = fbm(u, v, (4, 4), 5, 0.55, s, true);
    let pile = value(u, v, 256, 256, s ^ 121);
    let col = scale3(rgb(112, 18, 30), 0.72 + 0.45 * crush + 0.06 * pile);
    Texel {
        height: 0.5 + 0.2 * crush + 0.1 * pile,
        albedo: col,
        roughness: 0.72 + 0.2 * (1.0 - crush),
        metallic: 0.0,
        occlusion: 1.0,
    }
}

fn terrain_grass(u: f32, v: f32, s: u32) -> Texel {
    let clump = cellular(u, v, 24, 0.9, s);
    let tuft = 1.0 - smoothstep(0.0, 0.75, clump.f1);
    let blades = value(u, v, 192, 192, s ^ 131);
    let dry = smoothstep(0.55, 0.75, fbm(u, v, (3, 3), 5, 0.55, s ^ 132, true));
    let t = unit(clump.id);
    let green = mix3(rgb(58, 86, 28), rgb(96, 120, 44), t);
    let col = mix3(green, rgb(128, 118, 66), dry * 0.7);
    let col = scale3(col, 0.62 + 0.3 * tuft + 0.22 * blades);
    flat(
        0.3 + 0.45 * tuft + 0.25 * blades,
        col,
        0.82 + 0.1 * (1.0 - blades),
        0.0,
    )
}

fn terrain_soil(u: f32, v: f32, s: u32) -> Texel {
    let n = fbm(u, v, (4, 4), 6, 0.55, s, true);
    let peb = cellular(u, v, 20, 1.0, s ^ 141);
    let pebble = (1.0 - smoothstep(0.18, 0.26, peb.f1)) * smoothstep(0.6, 0.7, unit(peb.id));
    let col = mix3(rgb(70, 52, 36), rgb(106, 80, 56), n);
    let col = mix3(
        col,
        scale3(rgb(130, 122, 110), 0.8 + 0.3 * unit(peb.id >> 3)),
        pebble,
    );
    Texel {
        height: 0.4 * n + 0.45 * pebble + 0.1 * value(u, v, 128, 128, s ^ 142),
        albedo: col,
        roughness: lerp(0.94, 0.7, pebble),
        metallic: 0.0,
        occlusion: 1.0,
    }
}

fn terrain_rock(u: f32, v: f32, s: u32) -> Texel {
    let warp = fbm(u, v, (3, 3), 4, 0.5, s ^ 151, true);
    let strata = tri(v * 5.0 + warp * 1.5);
    let r = ridged(u, v, (2, 2), 6, 0.5, s);
    let h = 0.5 * r + 0.3 * strata + 0.2 * warp;
    let col = mix3(rgb(98, 94, 88), rgb(152, 146, 136), smoothstep(0.3, 0.85, h));
    let col = mix3(col, rgb(116, 100, 82), smoothstep(0.4, 0.6, strata) * 0.3);
    let crack = 1.0 - smoothstep(0.05, 0.16, r);
    flat(
        h * (1.0 - 0.4 * crack),
        mix3(col, rgb(44, 42, 38), crack * 0.7),
        0.76 + 0.14 * (1.0 - r),
        0.0,
    )
}

fn terrain_sand(u: f32, v: f32, s: u32) -> Texel {
    let warp = fbm(u, v, (2, 2), 4, 0.5, s, true);
    let ripple = tri(v * 12.0 + warp * 2.5 + 0.3 * value(u, v, 4, 4, s ^ 161));
    let ripple = smoothstep(0.1, 0.9, ripple);
    let grains = value(u, v, 256, 256, s ^ 162);
    let col = scale3(rgb(196, 174, 128), 0.88 + 0.1 * ripple + 0.08 * grains);
    flat(
        0.65 * ripple + 0.2 * warp + 0.15 * grains,
        col,
        0.86 + 0.08 * grains,
        0.0,
    )
}

fn terrain_gravel(u: f32, v: f32, s: u32) -> Texel {
    let c = cellular(u, v, 28, 0.9, s);
    let edge = c.f2 - c.f1;
    let stone = smoothstep(0.04, 0.14, edge);
    let dome = smoothstep(0.0, 0.6, edge);
    let t = unit(c.id);
    let col = mix3(rgb(104, 100, 94), rgb(158, 150, 138), t);
    let col = mix3(col, rgb(130, 108, 86), unit(c.id >> 6) * 0.4);
    let col = scale3(col, 0.85 + 0.2 * value(u, v, 128, 128, s ^ 171));
    Texel {
        height: stone * (0.35 + 0.65 * dome),
        albedo: mix3(rgb(44, 40, 34), col, stone),
        roughness: lerp(0.95, 0.68, stone),
        metallic: 0.0,
        occlusion: lerp(0.6, 1.0, stone),
    }
}

fn terrain_snow(u: f32, v: f32, s: u32) -> Texel {
    let dune = fbm(u, v, (3, 3), 5, 0.5, s, true);
    let crust = value(u, v, 64, 64, s ^ 181);
    let col = mix3(rgb(200, 214, 236), rgb(240, 244, 250), smoothstep(0.3, 0.7, dune));
    flat(
        0.8 * dune + 0.2 * crust,
        scale3(col, 0.97 + 0.03 * crust),
        0.62 + 0.15 * crust,
        0.0,
    )
}

// ---------------------------------------------------------------------------------------------
// The catalogue.

/// One texture set's recipe.
struct SetRecipe {
    /// File stem of its maps and the generator suffix.
    name: &'static str,
    /// The generator's seed.
    seed: u32,
    /// Normal and cavity response.
    relief: Relief,
    /// The surface function.
    surface: fn(f32, f32, u32) -> Texel,
}

const fn set(
    name: &'static str,
    seed: u32,
    depth: f32,
    cavity: f32,
    surface: fn(f32, f32, u32) -> Texel,
) -> SetRecipe {
    SetRecipe {
        name,
        seed,
        relief: Relief { depth, cavity },
        surface,
    }
}

/// The material texture sets (albedo, normal, ORM, height each; the height map is listed only
/// for terrain, see [`set_maps`]).
const MATERIAL_SETS: [SetRecipe; 15] = [
    set("stone_cobble", 0x5e01, 0.012, 0.8, stone_cobble),
    set("stone_slate", 0x5e02, 0.006, 0.6, stone_slate),
    set("stone_rough", 0x5e03, 0.014, 0.7, stone_rough),
    set("brick_red", 0x5e04, 0.008, 0.8, brick_red),
    set("brick_painted", 0x5e05, 0.008, 0.7, brick_painted),
    set("wood_planks", 0x5e06, 0.004, 0.6, wood_planks),
    set("wood_beam", 0x5e07, 0.006, 0.6, wood_beam),
    set("metal_brushed", 0x5e08, 0.0008, 0.0, metal_brushed),
    set("metal_rusted", 0x5e09, 0.004, 0.4, metal_rusted),
    set("metal_painted", 0x5e0a, 0.002, 0.3, metal_painted),
    set("plaster_white", 0x5e0b, 0.003, 0.3, plaster_white),
    set("plaster_ochre", 0x5e0c, 0.003, 0.3, plaster_ochre),
    set("concrete", 0x5e0d, 0.003, 0.5, concrete),
    set("fabric_canvas", 0x5e0e, 0.0015, 0.5, fabric_canvas),
    set("fabric_velvet", 0x5e0f, 0.002, 0.2, fabric_velvet),
];

/// The terrain texture sets, in splat order.
const TERRAIN_SETS: [SetRecipe; 6] = [
    set("terrain_soil", 0x7e01, 0.006, 0.5, terrain_soil),
    set("terrain_grass", 0x7e02, 0.006, 0.6, terrain_grass),
    set("terrain_rock", 0x7e03, 0.012, 0.7, terrain_rock),
    set("terrain_sand", 0x7e04, 0.003, 0.3, terrain_sand),
    set("terrain_gravel", 0x7e05, 0.008, 0.7, terrain_gravel),
    set("terrain_snow", 0x7e06, 0.003, 0.2, terrain_snow),
];

/// One terrain layer's blend bands: (slope_min, slope_max, altitude_min, altitude_max, triplanar).
const TERRAIN_BANDS: [(f32, f32, f32, f32, bool); 6] = [
    (0.0, 1.6, -1000.0, 1000.0, false),
    (0.0, 0.45, 2.0, 60.0, false),
    (0.7, 1.6, -1000.0, 1000.0, true),
    (0.0, 0.35, -1000.0, 2.0, false),
    (0.45, 0.7, -1000.0, 1000.0, false),
    (0.0, 0.6, 60.0, 1000.0, false),
];

/// How a starter material is made.
#[derive(Debug, Clone, Copy)]
enum Surface {
    /// From a texture set's maps (material set or terrain set name).
    Textured(&'static str),
    /// Clear or frosted glass: (tint, roughness, transmission, transmission roughness).
    Glass([f32; 3], f32, f32, f32),
    /// Emissive: (emissive color, strength in nits).
    Emissive([f32; 3], f32),
    /// A flat color: (linear base color, roughness).
    Flat([f32; 3], f32),
}

/// The 24 starter materials: (file stem, material name, surface).
const MATERIALS: [(&str, &str, Surface); 24] = [
    ("stone_cobble", "M_StoneCobble", Surface::Textured("stone_cobble")),
    ("stone_slate", "M_StoneSlate", Surface::Textured("stone_slate")),
    ("stone_rough", "M_StoneRough", Surface::Textured("stone_rough")),
    ("brick_red", "M_BrickRed", Surface::Textured("brick_red")),
    (
        "brick_painted",
        "M_BrickPainted",
        Surface::Textured("brick_painted"),
    ),
    ("wood_planks", "M_WoodPlanks", Surface::Textured("wood_planks")),
    ("wood_beam", "M_WoodBeam", Surface::Textured("wood_beam")),
    (
        "metal_brushed",
        "M_MetalBrushed",
        Surface::Textured("metal_brushed"),
    ),
    ("metal_rusted", "M_MetalRusted", Surface::Textured("metal_rusted")),
    (
        "metal_painted",
        "M_MetalPainted",
        Surface::Textured("metal_painted"),
    ),
    (
        "plaster_white",
        "M_PlasterWhite",
        Surface::Textured("plaster_white"),
    ),
    (
        "plaster_ochre",
        "M_PlasterOchre",
        Surface::Textured("plaster_ochre"),
    ),
    ("concrete", "M_Concrete", Surface::Textured("concrete")),
    (
        "fabric_canvas",
        "M_FabricCanvas",
        Surface::Textured("fabric_canvas"),
    ),
    (
        "fabric_velvet",
        "M_FabricVelvet",
        Surface::Textured("fabric_velvet"),
    ),
    ("grass", "M_Grass", Surface::Textured("terrain_grass")),
    ("soil", "M_Soil", Surface::Textured("terrain_soil")),
    (
        "glass_clear",
        "M_GlassClear",
        Surface::Glass([0.95, 0.97, 1.0], 0.02, 1.0, 0.0),
    ),
    (
        "glass_frosted",
        "M_GlassFrosted",
        Surface::Glass([0.92, 0.95, 0.98], 0.25, 0.9, 0.45),
    ),
    (
        "emissive_warm",
        "M_EmissiveWarm",
        Surface::Emissive([1.0, 0.62, 0.3], 200.0),
    ),
    (
        "emissive_cool",
        "M_EmissiveCool",
        Surface::Emissive([0.55, 0.75, 1.0], 200.0),
    ),
    ("flat_light", "M_FlatLight", Surface::Flat([0.8, 0.8, 0.8], 0.6)),
    ("flat_dark", "M_FlatDark", Surface::Flat([0.04, 0.04, 0.045], 0.5)),
    (
        "flat_accent",
        "M_FlatAccent",
        Surface::Flat([0.9, 0.35, 0.06], 0.45),
    ),
];

/// The primitives: (file stem, builder).
fn primitives() -> Vec<(&'static str, Mesh)> {
    vec![
        ("cube", meshgen::cube(1.0, 1.0, 1.0)),
        ("sphere", meshgen::sphere(0.5, 48, 24)),
        ("capsule", meshgen::capsule(0.5, 2.0, 48, 12)),
        ("cylinder", meshgen::cylinder(0.5, 1.0, 48)),
        ("plane", meshgen::plane(4.0, 4)),
        ("stairs", meshgen::stairs(1.0, 6, 0.2, 0.3)),
        ("ramp", meshgen::ramp(1.0, 2.0, 1.0)),
        ("arch", meshgen::arch(1.0, 2.5, 0.6, 1.4, 0.5)),
    ]
}

/// The canonical parameter text of each primitive, hashed into its provenance.
const PRIMITIVE_PARAMS: [&str; 8] = [
    "cube(w=1,h=1,d=1)",
    "sphere(radius=0.5,segments=48,rings=24)",
    "capsule(radius=0.5,height=2,segments=48,cap_rings=12)",
    "cylinder(radius=0.5,height=1,segments=48)",
    "plane(size=4,cells=4)",
    "stairs(width=1,steps=6,rise=0.2,run=0.3)",
    "ramp(width=1,length=2,height=1)",
    "arch(half_width=1,height=2.5,radius=0.6,spring=1.4,depth=0.5)",
];

// ---------------------------------------------------------------------------------------------
// Building.

/// One generated asset before it is written.
struct Generated {
    class: &'static str,
    id: String,
    bytes: Vec<u8>,
    generator: String,
    seed: u64,
    params: String,
}

fn png_err(id: &str, e: String) -> StarterError {
    StarterError::Corrupt {
        path: id.to_owned(),
        reason: format!("png encode: {e}"),
    }
}

/// The maps of one texture set: albedo, normal and ORM always, height for terrain sets.
fn set_maps(recipe: &SetRecipe, with_height: bool) -> Result<Vec<Generated>, StarterError> {
    let _span = tracing::info_span!("starter_texture_set", name = recipe.name).entered();
    let surface = recipe.surface;
    let seed = recipe.seed;
    let set: TextureSet = render_set(TEXTURE_SIZE, recipe.relief, &|u, v| surface(u, v, seed));
    let params = |map: &str| {
        format!(
            "texgen/{};map={map};size={};seed={seed};relief=(depth={:?},cavity={:?})",
            recipe.name, TEXTURE_SIZE, recipe.relief.depth, recipe.relief.cavity
        )
    };
    let mut maps = vec![
        ("albedo", set.albedo, set.size, 3),
        ("normal", set.normal, set.size, 3),
        ("orm", set.orm, set.small, 3),
    ];
    if with_height {
        maps.push(("height", set.height, set.small, 1));
    }
    maps.into_iter()
        .map(|(map, pixels, side, channels)| {
            let id = format!("textures/{}_{map}.png", recipe.name);
            let bytes = encode_png(&pixels, side, channels).map_err(|e| png_err(&id, e))?;
            Ok(Generated {
                class: "textures",
                id,
                bytes,
                generator: format!("regia_templates:texgen/{}", recipe.name),
                seed: u64::from(seed),
                params: params(map),
            })
        })
        .collect()
}

/// A texture path as a material or terrain file writes it (relative to the project's `assets/`).
fn tex_path(set: &str, map: &str) -> String {
    format!("{INSTALL_PREFIX}/textures/{set}_{map}.png")
}

/// The `.material.ron` version the pack's materials are written at. `regia_asset` is only a
/// dev-dependency here, so the number is restated; `core_materials_parse_and_name_pack_textures`
/// fails when it falls behind `regia_asset::MATERIAL_FORMAT_VERSION`.
const MATERIAL_FORMAT_VERSION: u32 = 8;

fn material_ron(name: &str, surface: Surface) -> String {
    let f = |v: f32| format!("{v:?}");
    let (base, extra) = match surface {
        Surface::Textured(set) => (
            format!(
                concat!(
                    "        base_color: (1.0, 1.0, 1.0, 1.0),\n",
                    "        metallic: 1.0,\n",
                    "        roughness: 1.0,\n",
                    "        normal_map: Some(\"{n}\"),\n",
                    "        orm_map: Some(\"{o}\"),\n",
                    "        base_color_map: Some(\"{a}\"),\n",
                    "        emissive: (0.0, 0.0, 0.0),\n",
                    "        emissive_strength: 1.0,\n",
                    "        orm_packed: true,\n",
                    "        ior: 1.5,\n"
                ),
                n = tex_path(set, "normal"),
                o = tex_path(set, "orm"),
                a = tex_path(set, "albedo"),
            ),
            String::new(),
        ),
        Surface::Glass(tint, roughness, transmission, t_rough) => (
            format!(
                concat!(
                    "        base_color: ({}, {}, {}, 1.0),\n",
                    "        metallic: 0.0,\n",
                    "        roughness: {},\n",
                    "        emissive: (0.0, 0.0, 0.0),\n",
                    "        emissive_strength: 1.0,\n",
                    "        orm_packed: true,\n",
                    "        ior: 1.5,\n"
                ),
                f(tint[0]),
                f(tint[1]),
                f(tint[2]),
                f(roughness)
            ),
            format!(
                "    transmission: (factor: {}),\n    transmission_roughness: {},\n",
                f(transmission),
                f(t_rough)
            ),
        ),
        Surface::Emissive(color, nits) => (
            format!(
                concat!(
                    "        base_color: (0.05, 0.05, 0.05, 1.0),\n",
                    "        metallic: 0.0,\n",
                    "        roughness: 0.5,\n",
                    "        emissive: ({}, {}, {}),\n",
                    "        emissive_strength: {},\n",
                    "        orm_packed: true,\n",
                    "        ior: 1.5,\n"
                ),
                f(color[0]),
                f(color[1]),
                f(color[2]),
                f(nits)
            ),
            String::new(),
        ),
        Surface::Flat(color, roughness) => (
            format!(
                concat!(
                    "        base_color: ({}, {}, {}, 1.0),\n",
                    "        metallic: 0.0,\n",
                    "        roughness: {},\n",
                    "        emissive: (0.0, 0.0, 0.0),\n",
                    "        emissive_strength: 1.0,\n",
                    "        orm_packed: true,\n",
                    "        ior: 1.5,\n"
                ),
                f(color[0]),
                f(color[1]),
                f(color[2]),
                f(roughness)
            ),
            String::new(),
        ),
    };
    format!(
        concat!(
            "(\n",
            "    format_version: {version},\n",
            "    name: \"{name}\",\n",
            "    shader: Standard,\n",
            "    base: (\n{base}    ),\n",
            "    hard_surface: (multi_scatter: true, specular_occlusion: true),\n",
            "{extra}",
            "    render_state: (alpha_mode: opaque, queue_offset: 0, alpha_cutoff: 0.5),\n",
            ")\n"
        ),
        version = MATERIAL_FORMAT_VERSION,
        name = name,
        base = base,
        extra = extra
    )
}

fn terrain_ron() -> String {
    let f = |v: f32| format!("{v:?}");
    let mut out = String::from("TerrainLayers(\n    version: 5,\n    wetness_default: 0.0,\n    layers: [\n");
    for (recipe, band) in TERRAIN_SETS.iter().zip(TERRAIN_BANDS) {
        let (slope_min, slope_max, alt_min, alt_max, triplanar) = band;
        let name = recipe.name.trim_start_matches("terrain_");
        out.push_str(&format!(
            concat!(
                "        LayerDesc(\n",
                "            name: \"{name}\",\n",
                "            albedo: (1.0, 1.0, 1.0),\n",
                "            roughness: 0.85,\n",
                "            tiling: 0.5,\n",
                "            slope_min: {smin},\n",
                "            slope_max: {smax},\n",
                "            altitude_min: {amin},\n",
                "            altitude_max: {amax},\n",
                "            blend_sharpness: 0.2,\n",
                "            triplanar: {tri},\n",
                "            albedo_texture: Some(\"{a}\"),\n",
                "            normal_texture: Some(\"{n}\"),\n",
                "            height_texture: Some(\"{h}\"),\n",
                "            orm_texture: Some(\"{o}\"),\n",
                "            detail_normal_strength: 0.5,\n",
                "            height_blend: 0.6,\n",
                "        ),\n"
            ),
            name = name,
            smin = f(slope_min),
            smax = f(slope_max),
            amin = f(alt_min),
            amax = f(alt_max),
            tri = triplanar,
            a = tex_path(recipe.name, "albedo"),
            n = tex_path(recipe.name, "normal"),
            h = tex_path(recipe.name, "height"),
            o = tex_path(recipe.name, "orm"),
        ));
    }
    out.push_str("    ],\n    puddles: true,\n)\n");
    out
}

/// Generates every asset of the `core` pack, texture sets on parallel threads; the result is in
/// a fixed order whatever the thread timing.
fn generate_all() -> Result<Vec<Generated>, StarterError> {
    let _span = tracing::info_span!("starter_generate_core").entered();
    let recipes: Vec<(&SetRecipe, bool)> = MATERIAL_SETS
        .iter()
        .map(|r| (r, false))
        .chain(TERRAIN_SETS.iter().map(|r| (r, true)))
        .collect();
    let threads = std::thread::available_parallelism()
        .map_or(4, std::num::NonZero::get)
        .clamp(1, 16);
    let mut results: Vec<Option<Result<Vec<Generated>, StarterError>>> =
        (0..recipes.len()).map(|_| None).collect();
    std::thread::scope(|scope| {
        for (chunk_index, chunk) in results.chunks_mut(recipes.len().div_ceil(threads)).enumerate() {
            let recipes = &recipes;
            let start = chunk_index * recipes.len().div_ceil(threads);
            scope.spawn(move || {
                for (offset, slot) in chunk.iter_mut().enumerate() {
                    let (recipe, with_height) = recipes[start + offset];
                    *slot = Some(set_maps(recipe, with_height));
                }
            });
        }
    });
    let mut out = Vec::new();
    for result in results {
        match result {
            Some(maps) => out.extend(maps?),
            None => {
                return Err(StarterError::Corrupt {
                    path: "textures".into(),
                    reason: "a texture worker stopped early".into(),
                });
            }
        }
    }
    for (stem, name, surface) in MATERIALS {
        out.push(Generated {
            class: "materials",
            id: format!("materials/{stem}.material.ron"),
            bytes: material_ron(name, surface).into_bytes(),
            generator: "regia_templates:material".into(),
            seed: 0,
            params: format!("{name};{surface:?}"),
        });
    }
    out.push(Generated {
        class: "terrain",
        id: "terrain/core.terrain.layers.ron".into(),
        bytes: terrain_ron().into_bytes(),
        generator: "regia_templates:terrain_layers".into(),
        seed: 0,
        params: format!(
            "{:?}",
            TERRAIN_SETS
                .iter()
                .map(|r| r.name)
                .zip(TERRAIN_BANDS)
                .collect::<Vec<_>>()
        ),
    });
    for ((stem, mesh), params) in primitives().into_iter().zip(PRIMITIVE_PARAMS) {
        out.push(Generated {
            class: "meshes",
            id: format!("meshes/{stem}.glb"),
            bytes: meshgen::write_glb(&mesh, stem, "regia_templates:meshgen", COPYRIGHT_HOLDER),
            generator: format!("regia_templates:meshgen/{stem}"),
            seed: 0,
            params: params.into(),
        });
    }
    Ok(out)
}

/// The pack budget written into `pack.ron`, in MiB.
fn budget() -> PackBudget {
    let per_class = [
        ("audio", 8),
        ("fonts", 2),
        ("materials", 1),
        ("meshes", 4),
        ("terrain", 1),
        ("textures", 18),
        ("ui", 1),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    PackBudget {
        source_mb: 60,
        cooked_mb: 35,
        per_class,
    }
}

fn write(root: &Path, rel: &str, bytes: &[u8], summary: &mut CorePackSummary) -> Result<(), StarterError> {
    let path = root.join(rel);
    let io = |source| StarterError::Io {
        path: path.display().to_string(),
        source,
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    std::fs::write(&path, bytes).map_err(io)?;
    summary.files += 1;
    summary.bytes += bytes.len() as u64;
    Ok(())
}

/// Generates the `core` pack into `out` (normally `<repo>/starter-content/core`): every asset,
/// its provenance sidecar, `pack.ron`, `licenses.ron` and `ATTRIBUTION.md`. The output depends
/// only on the tables in this module, never on the clock or the thread count.
///
/// # Errors
///
/// [`StarterError::Io`] when a file cannot be written, [`StarterError::Corrupt`] when an
/// encoder fails.
pub fn build_core_pack(out: &Path) -> Result<CorePackSummary, StarterError> {
    let assets = generate_all()?;
    let mut summary = CorePackSummary {
        assets: assets.len(),
        files: 0,
        bytes: 0,
    };
    let mut classes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut entries = Vec::new();
    for asset in &assets {
        write(out, &asset.id, &asset.bytes, &mut summary)?;
        let record = Provenance {
            format_version: STARTER_FORMAT_VERSION,
            asset: asset.id.clone(),
            origin: Origin::Generated {
                generator: asset.generator.clone(),
                seed: asset.seed,
                params_hash: content_hash(asset.params.as_bytes()),
            },
            license: "CC0-1.0".into(),
            attribution_required: false,
            attribution_text: None,
            copyright_holder: Some(COPYRIGHT_HOLDER.into()),
            created: CREATED.into(),
            content_hash: content_hash(&asset.bytes),
        };
        write(
            out,
            &format!("{}{PROVENANCE_SUFFIX}", asset.id),
            to_ron(&record)?.as_bytes(),
            &mut summary,
        )?;
        classes
            .entry(asset.class.to_owned())
            .or_default()
            .push(asset.id.clone());
        entries.push(record);
    }
    for ids in classes.values_mut() {
        ids.sort();
    }
    entries.sort_by(|a, b| a.asset.cmp(&b.asset));
    let manifest = PackManifest {
        format_version: STARTER_FORMAT_VERSION,
        id: CORE_PACK_ID.into(),
        version: "0.9.0".into(),
        min_engine: "0.9".into(),
        budget: budget(),
        classes,
        locales_covered: vec!["en".into()],
    };
    write(out, PACK_FILE, to_ron(&manifest)?.as_bytes(), &mut summary)?;
    let mut licenses = BTreeMap::new();
    licenses.insert(
        "CC0-1.0".to_owned(),
        LicenseText {
            name: "Creative Commons Zero v1.0 Universal".into(),
            url: "https://creativecommons.org/publicdomain/zero/1.0/legalcode".into(),
            text: CC0_TEXT.replace("\r\n", "\n"),
        },
    );
    let mut counts = BTreeMap::new();
    counts.insert(
        "CC0-1.0".to_owned(),
        u32::try_from(entries.len()).unwrap_or(u32::MAX),
    );
    let license_manifest = LicenseManifest {
        format_version: STARTER_FORMAT_VERSION,
        entries,
        licenses,
        summary: counts,
    };
    write(
        out,
        LICENSES_FILE,
        to_ron(&license_manifest)?.as_bytes(),
        &mut summary,
    )?;
    write(
        out,
        ATTRIBUTION_FILE,
        render_attribution(&license_manifest).as_bytes(),
        &mut summary,
    )?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_counts_match_the_spec_targets() {
        assert_eq!(MATERIALS.len(), 24);
        assert_eq!(TERRAIN_SETS.len(), 6);
        assert_eq!(primitives().len(), 8);
        // 15 material sets x 3 maps + 6 terrain sets x 4 maps.
        assert_eq!(MATERIAL_SETS.len() * 3 + TERRAIN_SETS.len() * 4, 69);
        for (_, _, surface) in MATERIALS {
            if let Surface::Textured(set) = surface {
                assert!(
                    MATERIAL_SETS.iter().chain(&TERRAIN_SETS).any(|r| r.name == set),
                    "material uses unknown set {set}"
                );
            }
        }
    }
}
