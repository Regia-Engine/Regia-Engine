// SPDX-License-Identifier: MPL-2.0
//! Media files shipped inside the project templates (`docs/specs/143` § 7.1): a 512x288
//! thumbnail per template, HUD icons, screen frames and the UI font for every gallery template,
//! and sound effects, a music loop and pickup/door/enemy meshes for the 3D templates.
//!
//! Shared files live once under `templates/shared/<project path>` and each template's thumbnail
//! under `templates/<id>/assets/thumbnail.png`; every media file has a CC0-1.0
//! `*.provenance.ron` sidecar next to it, which [`check_template_licenses`] enforces.

use super::core2d_pack::{
    AUDIO_GEN, Asset, FONT_GEN, PIXEL_GEN, frames, hud_icons, music, png, sfx_wav, write,
};
use super::fontgen;
use super::meshgen::{self, Mesh};
use super::pixelgen::{Canvas, Rgba, bayer, blend, pal};
use super::{
    CC0_LICENSE, COPYRIGHT_HOLDER, CorePackSummary, PROVENANCE_SUFFIX, Provenance, StarterError,
    VerifyProblem, from_ron, to_ron,
};
use std::path::Path;

/// Where a template's thumbnail sits, relative to the project root.
pub const THUMBNAIL_FILE: &str = "assets/thumbnail.png";
/// Thumbnail width in pixels.
pub const THUMBNAIL_WIDTH: u32 = 512;
/// Thumbnail height in pixels.
pub const THUMBNAIL_HEIGHT: u32 = 288;
/// The templates that ship a thumbnail (`quick` has no assets folder).
pub const THUMBNAIL_TEMPLATES: [&str; 5] = ["blank", "first_person", "third_person", "top_down", "net_game"];

/// The UI files every gallery template ships, relative to the project root.
pub const TEMPLATE_UI_ASSETS: [&str; 5] = [
    "assets/ui/hud_icons.png",
    "assets/ui/frame_pause.png",
    "assets/ui/frame_win.png",
    "assets/ui/frame_lose.png",
    "assets/fonts/regia_pixel.ttf",
];

/// The audio files the 3D templates ship, relative to the project root.
pub const TEMPLATE_AUDIO_3D: [&str; 9] = [
    "assets/audio/footstep.wav",
    "assets/audio/pickup.wav",
    "assets/audio/door.wav",
    "assets/audio/hit.wav",
    "assets/audio/death.wav",
    "assets/audio/win.wav",
    "assets/audio/lose.wav",
    "assets/audio/ui_click.wav",
    "assets/audio/loop_explore.wav",
];

/// The meshes the 3D templates ship, relative to the project root.
pub const TEMPLATE_MESHES_3D: [&str; 5] = [
    "assets/meshes/key.glb",
    "assets/meshes/coin.glb",
    "assets/meshes/door.glb",
    "assets/meshes/flag.glb",
    "assets/meshes/enemy.glb",
];

/// The folder under `templates/` that holds the files shared by several templates.
pub const SHARED_TEMPLATE_DIR: &str = "shared";

const MESH_GEN: &str = "regia_templates:meshgen";

/// File extensions treated as media under a template's `assets/`: each needs a CC0 sidecar.
/// Text project files (levels, configs) are covered by the template folder's licence instead.
const MEDIA_EXTENSIONS: [&str; 14] = [
    "png", "jpg", "jpeg", "ktx2", "hdr", "exr", "wav", "ogg", "flac", "mp3", "ttf", "otf", "glb", "gltf",
];

// ---------------------------------------------------------------------------------------------
// Meshes: primitives placed and merged.

/// A copy of `mesh` scaled by `s`, turned a quarter turn about +X when `upright` (so a +Y
/// cylinder faces +Z) and moved by `at`. Normals follow the inverse-transpose of the scale.
fn place(mesh: &Mesh, s: [f32; 3], upright: bool, at: [f32; 3]) -> Mesh {
    let turn = |v: [f32; 3]| if upright { [v[0], -v[2], v[1]] } else { v };
    let positions = mesh
        .positions
        .iter()
        .map(|p| {
            let q = turn([p[0] * s[0], p[1] * s[1], p[2] * s[2]]);
            [q[0] + at[0], q[1] + at[1], q[2] + at[2]]
        })
        .collect();
    let normals = mesh
        .normals
        .iter()
        .map(|n| {
            let q = [n[0] / s[0], n[1] / s[1], n[2] / s[2]];
            let len = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2]).sqrt().max(1e-12);
            turn([q[0] / len, q[1] / len, q[2] / len])
        })
        .collect();
    Mesh {
        positions,
        normals,
        uvs: mesh.uvs.clone(),
        indices: mesh.indices.clone(),
    }
}

fn merge(parts: &[Mesh]) -> Mesh {
    let mut out = Mesh::default();
    for part in parts {
        let base = out.positions.len() as u32;
        out.positions.extend_from_slice(&part.positions);
        out.normals.extend_from_slice(&part.normals);
        out.uvs.extend_from_slice(&part.uvs);
        out.indices.extend(part.indices.iter().map(|i| i + base));
    }
    out
}

const ONE: [f32; 3] = [1.0, 1.0, 1.0];

/// The five pickup and set-piece meshes by name, in metres, standing on y = 0 (coin and key
/// hover at their pickup height).
fn mesh(name: &str) -> Mesh {
    match name {
        "coin" => merge(&[
            place(&meshgen::cylinder(0.25, 0.05, 32), ONE, true, [0.0, 0.5, 0.0]),
            place(&meshgen::cylinder(0.17, 0.07, 32), ONE, true, [0.0, 0.5, 0.0]),
        ]),
        "key" => merge(&[
            place(&meshgen::cylinder(0.11, 0.04, 24), ONE, true, [-0.16, 0.5, 0.0]),
            place(&meshgen::cube(0.32, 0.05, 0.04), ONE, false, [0.08, 0.5, 0.0]),
            place(&meshgen::cube(0.04, 0.08, 0.04), ONE, false, [0.14, 0.45, 0.0]),
            place(&meshgen::cube(0.04, 0.11, 0.04), ONE, false, [0.22, 0.435, 0.0]),
        ]),
        "door" => merge(&[
            place(&meshgen::cube(0.15, 2.3, 0.25), ONE, false, [-0.62, 1.15, 0.0]),
            place(&meshgen::cube(0.15, 2.3, 0.25), ONE, false, [0.62, 1.15, 0.0]),
            place(&meshgen::cube(1.39, 0.15, 0.25), ONE, false, [0.0, 2.375, 0.0]),
            place(&meshgen::cube(1.08, 2.2, 0.08), ONE, false, [0.0, 1.1, 0.0]),
            place(&meshgen::sphere(0.05, 12, 8), ONE, false, [0.4, 1.05, 0.07]),
        ]),
        "flag" => merge(&[
            place(&meshgen::cylinder(0.25, 0.1, 24), ONE, false, [0.0, 0.05, 0.0]),
            place(&meshgen::cylinder(0.035, 2.2, 12), ONE, false, [0.0, 1.2, 0.0]),
            place(&meshgen::sphere(0.07, 12, 8), ONE, false, [0.0, 2.33, 0.0]),
            place(&meshgen::cube(0.7, 0.45, 0.02), ONE, false, [0.37, 2.0, 0.0]),
        ]),
        _ => merge(&[
            // Enemy: a squashed blob with two eyes and two feet, facing +Z.
            place(
                &meshgen::sphere(0.45, 24, 16),
                [1.0, 0.8, 1.0],
                false,
                [0.0, 0.42, 0.0],
            ),
            place(&meshgen::sphere(0.09, 12, 8), ONE, false, [-0.15, 0.55, 0.36]),
            place(&meshgen::sphere(0.09, 12, 8), ONE, false, [0.15, 0.55, 0.36]),
            place(
                &meshgen::sphere(0.12, 12, 8),
                [1.0, 0.5, 1.3],
                false,
                [-0.22, 0.05, 0.05],
            ),
            place(
                &meshgen::sphere(0.12, 12, 8),
                [1.0, 0.5, 1.3],
                false,
                [0.22, 0.05, 0.05],
            ),
        ]),
    }
}

// ---------------------------------------------------------------------------------------------
// Thumbnails: 512x288 scenes with smooth gradients and flat shapes, so they stay small as PNG.

const TW: i32 = THUMBNAIL_WIDTH as i32;
const TH: i32 = THUMBNAIL_HEIGHT as i32;

fn gradient(c: &mut Canvas, y0: i32, y1: i32, top: Rgba, bottom: Rgba) {
    for y in y0..y1 {
        let t = (y - y0) as f32 / (y1 - y0).max(1) as f32;
        for x in 0..TW {
            // Ordered dither between 32 bands keeps the ramp smooth and the PNG small.
            let q = ((t * 32.0) + bayer(x, y) - 0.5).floor().clamp(0.0, 32.0) / 32.0;
            c.set(x, y, blend(top, bottom, q));
        }
    }
}

/// A quad from four corners, as two triangles.
fn quad(c: &mut Canvas, p: [(f32, f32); 4], col: Rgba) {
    c.triangle(p[0], p[1], p[2], col);
    c.triangle(p[0], p[2], p[3], col);
}

/// A ground plane seen in perspective from the horizon at `horizon` to the bottom edge, with
/// grid lines converging on the centre.
fn perspective_floor(c: &mut Canvas, horizon: i32, near: Rgba, far: Rgba, line: Rgba) {
    gradient(c, horizon, TH, far, near);
    let vx = TW / 2;
    for k in -12..=12 {
        c.line(vx, horizon, vx + k * 64, TH + 40, 1, line);
    }
    let mut d = 1.0f32;
    while d < 40.0 {
        let y = horizon + ((TH - horizon) as f32 * 2.0 / (d + 1.0)) as i32;
        if y < TH {
            c.line(0, y, TW - 1, y, 1, line);
        }
        d += d * 0.6;
    }
}

/// A box drawn as three faces from a viewpoint above and in front.
fn block(c: &mut Canvas, x: f32, y: f32, w: f32, h: f32, depth: f32, col: Rgba) {
    let top = blend(col, pal::WHITE, 0.35);
    let side = blend(col, pal::INK, 0.35);
    quad(
        c,
        [
            (x, y),
            (x + w, y),
            (x + w + depth, y - depth),
            (x + depth, y - depth),
        ],
        top,
    );
    quad(
        c,
        [
            (x + w, y),
            (x + w + depth, y - depth),
            (x + w + depth, y + h - depth),
            (x + w, y + h),
        ],
        side,
    );
    c.rect(x as i32, y as i32, w as i32, h as i32, col);
}

/// A rounded figure (capsule body and head) standing with its feet at `(x, y)`.
fn figure(c: &mut Canvas, x: f32, y: f32, scale: f32, body: Rgba) {
    c.ellipse(
        x,
        y + 2.0 * scale,
        16.0 * scale,
        5.0 * scale,
        blend(pal::INK, body, 0.2),
    );
    let r = 11.0 * scale;
    c.rect(
        (x - r) as i32,
        (y - 40.0 * scale) as i32,
        (2.0 * r) as i32,
        (32.0 * scale) as i32,
        body,
    );
    c.disc(x, y - 40.0 * scale, r, body);
    c.disc(x, y - 8.0 * scale, r, body);
    c.disc(x, y - 60.0 * scale, 9.0 * scale, pal::SKIN);
    c.rect(
        (x - 3.0 * scale) as i32,
        (y - 40.0 * scale) as i32,
        (5.0 * scale) as i32,
        (26.0 * scale) as i32,
        blend(body, pal::WHITE, 0.25),
    );
}

fn tree(c: &mut Canvas, x: f32, y: f32, s: f32) {
    c.rect(
        (x - 3.0 * s) as i32,
        (y - 18.0 * s) as i32,
        (6.0 * s) as i32,
        (18.0 * s) as i32,
        pal::WOOD_SHADE,
    );
    c.disc(x, y - 30.0 * s, 16.0 * s, pal::GRASS_SHADE);
    c.disc(x - 4.0 * s, y - 34.0 * s, 9.0 * s, pal::GRASS);
}

/// Draws `text` in the starter pixel font at `scale`, with a one-step drop shadow.
fn label(c: &mut Canvas, text: &str, x: i32, y: i32, scale: i32, col: Rgba) {
    for (colour, d) in [(pal::INK, scale / 2), (col, 0)] {
        let mut pen = x;
        for ch in text.chars() {
            for (gx, gy) in fontgen::glyph_pixels(ch) {
                c.rect(
                    pen + i32::from(gx) * scale + d,
                    y + i32::from(gy) * scale + d,
                    scale,
                    scale,
                    colour,
                );
            }
            pen += 6 * scale;
        }
    }
}

fn thumbnail(id: &str) -> Canvas {
    let mut c = Canvas::new(TW, TH);
    match id {
        "blank" => {
            gradient(&mut c, 0, 170, [0x5a, 0x7c, 0xb0, 255], [0xc8, 0xd8, 0xe8, 255]);
            perspective_floor(
                &mut c,
                170,
                [0x6c, 0x70, 0x80, 255],
                [0xa8, 0xae, 0xbc, 255],
                [0x8a, 0x90, 0x9e, 255],
            );
            block(&mut c, 216.0, 170.0, 80.0, 70.0, 24.0, pal::STONE);
            label(&mut c, "BLANK", 24, 24, 5, pal::WHITE);
        }
        "first_person" => {
            gradient(&mut c, 0, 144, [0x3a, 0x40, 0x5a, 255], [0x7a, 0x80, 0x9a, 255]);
            perspective_floor(
                &mut c,
                144,
                [0x4a, 0x40, 0x3a, 255],
                [0x8a, 0x7a, 0x6a, 255],
                [0x6a, 0x5c, 0x50, 255],
            );
            // Corridor walls toward the vanishing point.
            quad(
                &mut c,
                [(0.0, 0.0), (200.0, 104.0), (200.0, 184.0), (0.0, 288.0)],
                [0x5a, 0x5e, 0x74, 255],
            );
            quad(
                &mut c,
                [(512.0, 0.0), (312.0, 104.0), (312.0, 184.0), (512.0, 288.0)],
                [0x4a, 0x4e, 0x64, 255],
            );
            c.rect(200, 104, 112, 80, [0xf2, 0xd8, 0x9a, 255]);
            c.rect(244, 130, 24, 54, pal::WOOD_SHADE);
            // Crosshair and a held tool at the lower right.
            c.rect(254, 143, 4, 2, pal::WHITE);
            c.rect(255, 136, 2, 16, pal::WHITE);
            c.rect(248, 143, 16, 2, pal::WHITE);
            quad(
                &mut c,
                [(380.0, 288.0), (420.0, 210.0), (452.0, 216.0), (440.0, 288.0)],
                pal::STONE_SHADE,
            );
            quad(
                &mut c,
                [(404.0, 240.0), (418.0, 212.0), (450.0, 218.0), (440.0, 244.0)],
                pal::STONE_LIGHT,
            );
            label(&mut c, "FIRST PERSON", 24, 24, 4, pal::WHITE);
        }
        "third_person" => {
            gradient(&mut c, 0, 180, [0x6f, 0xb4, 0xe6, 255], [0xd8, 0xee, 0xf4, 255]);
            for (cx, r, col) in [
                (90.0, 120.0, [0x8c, 0xc8, 0x78, 255]),
                (400.0, 150.0, [0x7c, 0xbc, 0x6c, 255]),
            ] {
                c.ellipse(cx, 200.0, r * 1.6, r * 0.55, col);
            }
            gradient(&mut c, 196, TH, [0x6c, 0xb0, 0x5a, 255], [0x4e, 0x94, 0x4a, 255]);
            tree(&mut c, 70.0, 210.0, 1.6);
            tree(&mut c, 430.0, 205.0, 1.3);
            figure(&mut c, 256.0, 262.0, 1.5, pal::TEAL);
            label(&mut c, "THIRD PERSON", 24, 24, 4, pal::WHITE);
        }
        "top_down" => {
            for y in 0..TH {
                for x in 0..TW {
                    let checker = ((x / 32) + (y / 32)) % 2 == 0;
                    c.set(
                        x,
                        y,
                        if checker {
                            [0x7c, 0xc0, 0x5e, 255]
                        } else {
                            [0x72, 0xb6, 0x56, 255]
                        },
                    );
                }
            }
            c.rect(0, 128, TW, 40, [0xc8, 0xa8, 0x74, 255]);
            c.rect(232, 0, 40, TH, [0xc8, 0xa8, 0x74, 255]);
            for (x, y) in [
                (80.0, 60.0),
                (140.0, 230.0),
                (380.0, 70.0),
                (440.0, 220.0),
                (60.0, 220.0),
            ] {
                c.disc(x + 4.0, y + 4.0, 24.0, [0x3a, 0x6a, 0x3a, 255]);
                c.disc(x, y, 24.0, pal::GRASS_SHADE);
                c.disc(x - 6.0, y - 6.0, 12.0, pal::GRASS);
            }
            c.disc(252.0, 148.0, 13.0, pal::INK);
            c.disc(252.0, 148.0, 11.0, pal::TEAL);
            c.disc(252.0, 141.0, 5.0, pal::HAIR);
            c.disc(330.0, 200.0, 9.0, pal::GOLD);
            label(&mut c, "TOP DOWN", 24, 24, 4, pal::WHITE);
        }
        _ => {
            gradient(&mut c, 0, 150, [0x2a, 0x2a, 0x4a, 255], [0x6a, 0x5a, 0x8a, 255]);
            perspective_floor(
                &mut c,
                150,
                [0x3a, 0x3e, 0x52, 255],
                [0x6a, 0x6e, 0x86, 255],
                [0x58, 0x5c, 0x74, 255],
            );
            block(&mut c, 120.0, 168.0, 50.0, 40.0, 16.0, pal::STONE_SHADE);
            block(&mut c, 340.0, 168.0, 50.0, 40.0, 16.0, pal::STONE_SHADE);
            figure(&mut c, 170.0, 262.0, 1.2, pal::BLUE);
            figure(&mut c, 342.0, 262.0, 1.2, pal::RED);
            label(&mut c, "NET GAME", 24, 24, 4, pal::WHITE);
        }
    }
    c
}

// ---------------------------------------------------------------------------------------------
// Writing and checking.

/// Every template media file: path relative to `templates/` and the generated asset.
fn template_media() -> Result<Vec<Asset>, StarterError> {
    let shared = |rel: &str| format!("{SHARED_TEMPLATE_DIR}/{rel}");
    let mut out = Vec::new();
    for (i, id) in THUMBNAIL_TEMPLATES.into_iter().enumerate() {
        let rel = format!("{id}/{THUMBNAIL_FILE}");
        out.push(asset(
            &rel,
            png(&rel, &thumbnail(id), true)?,
            PIXEL_GEN,
            1000 + i as u64,
            &format!("thumbnail {id} 512x288"),
        ));
    }
    let ui = shared(TEMPLATE_UI_ASSETS[0]);
    out.push(asset(
        &ui,
        png(&ui, &hud_icons(), false)?,
        PIXEL_GEN,
        800,
        "hud icons 6x1 cells 16",
    ));
    for (i, (name, canvas)) in frames().into_iter().enumerate() {
        let rel = shared(&format!("assets/ui/frame_{name}.png"));
        out.push(asset(
            &rel,
            png(&rel, &canvas, false)?,
            PIXEL_GEN,
            810 + i as u64,
            &format!("frame {name} 48 border 8"),
        ));
    }
    out.push(asset(
        &shared(TEMPLATE_UI_ASSETS[4]),
        fontgen::build_font(),
        FONT_GEN,
        0,
        "regia pixel 5x7 ascii",
    ));
    for (i, rel) in TEMPLATE_AUDIO_3D.into_iter().enumerate() {
        let name = rel.trim_start_matches("assets/audio/").trim_end_matches(".wav");
        let bytes = match name.strip_prefix("loop_") {
            Some(song) => music(song),
            None => sfx_wav(name, 1100 + i as u32),
        };
        out.push(asset(
            &shared(rel),
            bytes,
            AUDIO_GEN,
            1100 + i as u64,
            &format!("template audio {name}"),
        ));
    }
    for rel in TEMPLATE_MESHES_3D {
        let name = rel.trim_start_matches("assets/meshes/").trim_end_matches(".glb");
        let glb = meshgen::write_glb(&mesh(name), name, MESH_GEN, COPYRIGHT_HOLDER);
        out.push(asset(
            &shared(rel),
            glb,
            MESH_GEN,
            0,
            &format!("template mesh {name}"),
        ));
    }
    Ok(out)
}

fn asset(rel: &str, bytes: Vec<u8>, generator: &'static str, seed: u64, params: &str) -> Asset {
    Asset {
        class: "template",
        id: rel.to_owned(),
        bytes,
        generator,
        seed,
        params: params.to_owned(),
    }
}

/// Generates every template media file and its CC0 sidecar under `templates_dir` (normally
/// `crates/regia_templates/templates`) and returns the written paths relative to it, sorted.
///
/// # Errors
///
/// [`StarterError::Io`] when a file cannot be written, [`StarterError::Corrupt`] when an
/// encoder fails.
pub fn build_template_assets(templates_dir: &Path) -> Result<Vec<String>, StarterError> {
    let _span = tracing::info_span!("starter_template_assets").entered();
    let mut summary = CorePackSummary {
        assets: 0,
        files: 0,
        bytes: 0,
    };
    let mut written = Vec::new();
    for a in template_media()? {
        write(templates_dir, &a.id, &a.bytes, &mut summary)?;
        let sidecar = format!("{}{PROVENANCE_SUFFIX}", a.id);
        write(
            templates_dir,
            &sidecar,
            to_ron(&a.provenance())?.as_bytes(),
            &mut summary,
        )?;
        written.push(a.id);
        written.push(sidecar);
    }
    written.sort();
    Ok(written)
}

fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) -> Result<(), StarterError> {
    let io = |source| StarterError::Io {
        path: dir.display().to_string(),
        source,
    };
    let mut entries = std::fs::read_dir(dir)
        .map_err(io)?
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(io)?;
    entries.sort();
    for path in entries {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        let child = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        if path.is_dir() {
            walk(&path, &child, out)?;
        } else {
            out.push(child);
        }
    }
    Ok(())
}

fn is_media(rel: &str) -> bool {
    let ext = rel.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
    !rel.ends_with(PROVENANCE_SUFFIX) && MEDIA_EXTENSIONS.contains(&ext.as_str())
}

/// Checks the CC0-only rule for the template folders: every media file under a template's
/// `assets/` (and under `shared/assets/`) needs a `*.provenance.ron` sidecar whose licence is
/// CC0-1.0 and whose content hash matches. Returns the problems, empty when the folders pass;
/// a missing or non-CC0 sidecar is `starter_license_rejected`, an unreadable sidecar or a stale
/// hash `starter_pack_corrupt`.
///
/// # Errors
///
/// [`StarterError::Io`] when the folder cannot be listed.
pub fn check_template_licenses(templates_dir: &Path) -> Result<Vec<VerifyProblem>, StarterError> {
    let _span = tracing::info_span!("starter_template_licenses").entered();
    let mut files = Vec::new();
    walk(templates_dir, "", &mut files)?;
    let mut problems = Vec::new();
    let problem = |asset: &str, code: &str, detail: String| VerifyProblem {
        asset: asset.to_owned(),
        code: code.to_owned(),
        detail,
    };
    for rel in files.iter().filter(|f| f.contains("/assets/") && is_media(f)) {
        let sidecar = templates_dir.join(format!("{rel}{PROVENANCE_SUFFIX}"));
        let Ok(text) = std::fs::read_to_string(&sidecar) else {
            problems.push(problem(
                rel,
                "starter_license_rejected",
                format!("no {PROVENANCE_SUFFIX} sidecar; template media must be recorded as {CC0_LICENSE}"),
            ));
            continue;
        };
        let record: Provenance = match from_ron(rel, &text) {
            Ok(record) => record,
            Err(e) => {
                problems.push(problem(rel, "starter_pack_corrupt", e.to_string()));
                continue;
            }
        };
        if record.license != CC0_LICENSE {
            problems.push(problem(
                rel,
                "starter_license_rejected",
                format!(
                    "license {:?} is not {CC0_LICENSE}; template media accept {CC0_LICENSE} only",
                    record.license
                ),
            ));
            continue;
        }
        let bytes = std::fs::read(templates_dir.join(rel)).map_err(|source| StarterError::Io {
            path: rel.clone(),
            source,
        })?;
        let hash = super::content_hash(&bytes);
        if record.content_hash != hash {
            problems.push(problem(
                rel,
                "starter_pack_corrupt",
                format!("sidecar records {}, file hashes to {hash}", record.content_hash),
            ));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placed_normals_stay_unit_length() {
        let m = place(
            &meshgen::sphere(1.0, 8, 6),
            [1.0, 0.5, 2.0],
            true,
            [1.0, 2.0, 3.0],
        );
        for n in &m.normals {
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            assert!((len - 1.0).abs() < 1e-4, "{len}");
        }
    }

    #[test]
    fn merge_offsets_indices() {
        let a = meshgen::cube(1.0, 1.0, 1.0);
        let m = merge(&[a.clone(), a.clone()]);
        assert_eq!(m.positions.len(), a.positions.len() * 2);
        assert_eq!(
            m.indices[a.indices.len()],
            a.indices[0] + a.positions.len() as u32
        );
    }

    #[test]
    fn media_extensions_skip_sidecars_and_text() {
        assert!(is_media("blank/assets/thumbnail.png"));
        assert!(!is_media("blank/assets/thumbnail.png.provenance.ron"));
        assert!(!is_media("blank/assets/levels/main.level.ron"));
    }
}
