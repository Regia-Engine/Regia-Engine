// SPDX-License-Identifier: MPL-2.0
//! Motion-vector flipbook blending (`.vfx.ron` v10 `render.motion_vectors`) on a headless adapter
//! (lavapipe in the gate). The sheet holds one bright blob that jumps from the left of frame 0 to
//! the right of frame 1. Between the frames a plain cross-fade shows two half-bright ghosts; with
//! the motion-vector texture one blob travels from one place to the other. The frame also matches
//! a CPU reference that composes the same in-between image from the source texels, a neutral
//! motion texture changes nothing, and a missing one is reported and falls back to the cross-fade.

use std::path::PathBuf;
use std::sync::OnceLock;

use regia_core::math::Vec3;
use regia_render::RenderDevice;
use regia_vfx::art::{ArtImage, VfxTexture};
use regia_vfx::format::{VFX_FORMAT_VERSION, VfxSystemDef};
use regia_vfx::offscreen::VfxHarness;
use regia_vfx::scene::{VfxLibrary, VfxScene};
use regia_vfx::sim::LodInput;
use regia_vfx::{VfxCamera, VfxProfile};

const W: u32 = 192;
const H: u32 = 144;
const DT: f32 = 1.0 / 60.0;
const AT: Vec3 = Vec3::new(0.0, 2.5, 0.0);
/// Texels per side of one flipbook cell in the source sheet.
const CELL: u32 = 128;
/// Blob centre in frame 0 and frame 1, in cell UV.
const FROM: [f32; 2] = [0.3, 0.4];
const TO: [f32; 2] = [0.7, 0.6];
/// `render.motion_vectors.strength`: frame widths a full-scale texel moves the image.
const STRENGTH: f32 = 0.5;

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    })
}

/// Encoded brightness (0..1) of the blob around `centre` at cell coordinate `uv`: a smooth bump
/// that is zero from 0.2 cell widths out.
fn blob(uv: [f32; 2], centre: [f32; 2]) -> f32 {
    let d2 = (uv[0] - centre[0]).powi(2) + (uv[1] - centre[1]).powi(2);
    let x = (1.0 - d2 / 0.04).max(0.0);
    x * x
}

/// A `cols × 1` sheet whose cell `k` is `f(k, uv)`.
fn sheet(cols: u32, f: impl Fn(u32, [f32; 2]) -> [u8; 4]) -> ArtImage {
    let mut rgba = Vec::new();
    for y in 0..CELL {
        for x in 0..cols * CELL {
            let uv = [
                ((x % CELL) as f32 + 0.5) / CELL as f32,
                (y as f32 + 0.5) / CELL as f32,
            ];
            rgba.extend_from_slice(&f(x / CELL, uv));
        }
    }
    ArtImage::from_rgba8(cols * CELL, CELL, rgba).expect("sheet")
}

fn grey(v: f32) -> [u8; 4] {
    let b = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [b, b, b, 255]
}

fn color_sheet() -> VfxTexture {
    VfxTexture::single(sheet(2, |k, uv| grey(blob(uv, if k == 0 { FROM } else { TO }))))
}

/// A motion texel for a displacement `d` in cell UV: 128 is no motion, 127 steps are full scale.
fn motion_texel(d: [f32; 2]) -> [u8; 4] {
    let enc = |v: f32| (128.0 + v / STRENGTH * 127.0).round().clamp(1.0, 255.0) as u8;
    [enc(d[0]), enc(d[1]), 0, 255]
}

/// Both frames move at the same steady velocity, so every texel holds the one displacement.
fn motion_sheet() -> VfxTexture {
    let d = [TO[0] - FROM[0], TO[1] - FROM[1]];
    VfxTexture::single(sheet(2, |_, _| motion_texel(d)))
}

fn neutral_sheet() -> VfxTexture {
    VfxTexture::single(sheet(2, |_, _| [128, 128, 0, 255]))
}

fn effect(render: &str) -> VfxSystemDef {
    VfxSystemDef::from_ron(&format!(
        r##"(
    version: {VFX_FORMAT_VERSION},
    name: "motion",
    emitters: [(
        name: "e",
        spawn: (mode: Burst(1), lifetime: (min: 30.0, max: 30.0)),
        init: (size: (min: 3.0, max: 3.0), color: [(t: 0.0, color: "#ffffff")]),
        render: (mode: Billboard, blend: Alpha, {render}),
    )],
)"##
    ))
    .expect("test effect parses")
}

const FLIP: &str = r#"texture: Some((name: "blob")),
    flipbook: Some((cols: 2, rows: 1, frames: 2, mode: Fps(1.0), blend_frames: true))"#;

/// The cross-fade, and the same flipbook with the motion texture `name`.
fn cross_fade() -> String {
    FLIP.to_string()
}
fn with_motion(name: &str) -> String {
    format!(r#"{FLIP}, motion_vectors: Some((texture: "{name}", strength: {STRENGTH}))"#)
}

/// The frame after `ticks` simulated ticks, and the art issues.
fn draw(
    render: Option<&str>,
    textures: &[(&str, VfxTexture)],
    ticks: u32,
) -> (Vec<u8>, Vec<(String, &'static str)>) {
    let mut library = VfxLibrary::new();
    for (name, texture) in textures {
        library.add_texture(name, texture.clone());
    }
    if let Some(render) = render {
        library.add(effect(render)).expect("valid effect");
    }
    let mut scene = VfxScene::new(library);
    if render.is_some() {
        scene.spawn("motion", AT, Vec3::Z, 3).expect("spawned");
    }
    let camera = VfxCamera::looking_at(AT + Vec3::new(0.0, 0.0, -6.0), AT);
    let profile = VfxProfile {
        particle_capacity: 1024,
        soft_particle_res: regia_vfx::gpu::SoftParticleRes::Full,
        ..VfxProfile::desktop_high()
    };
    let mut harness = VfxHarness::new(device(), profile).expect("harness");
    let mut last = None;
    for _ in 0..ticks {
        scene.update(
            DT,
            &LodInput {
                camera_pos: camera.eye,
            },
            1024,
        );
        scene.upload(harness.gpu());
        last = Some(harness.render(device(), &camera, W, H, DT).expect("frame"));
    }
    let issues = scene
        .art_issues()
        .iter()
        .map(|(name, (code, _))| (name.clone(), *code))
        .collect();
    (last.expect("frames ran").pixels, issues)
}

fn textures() -> Vec<(&'static str, VfxTexture)> {
    vec![
        ("blob", color_sheet()),
        ("blob_mv", motion_sheet()),
        ("still_mv", neutral_sheet()),
    ]
}

/// The sprite's pixel rectangle `(x0, y0, x1, y1)`, from a flat white texture.
fn sprite_rect() -> (u32, u32, u32, u32) {
    static RECT: OnceLock<(u32, u32, u32, u32)> = OnceLock::new();
    *RECT.get_or_init(|| {
        let (back, _) = draw(None, &[], 2);
        let white = [("white", VfxTexture::single(ArtImage::solid([255; 4])))];
        let (seen, _) = draw(Some(r#"texture: Some((name: "white"))"#), &white, 2);
        let mut r = (W, H, 0, 0);
        for i in 0..(W * H) as usize {
            if (0..3).any(|c| seen[i * 4 + c].abs_diff(back[i * 4 + c]) > 4) {
                let (x, y) = (i as u32 % W, i as u32 / W);
                r = (r.0.min(x), r.1.min(y), r.2.max(x), r.3.max(y));
            }
        }
        assert!(r.2 > r.0 + 40 && r.3 > r.1 + 40, "the sprite is on screen: {r:?}");
        r
    })
}

/// Red at cell coordinate `uv` of the sprite.
fn red_at(frame: &[u8], uv: [f32; 2]) -> f64 {
    let (x0, y0, x1, y1) = sprite_rect();
    let x = x0 + ((x1 - x0) as f32 * uv[0]).round() as u32;
    let y = y0 + ((y1 - y0) as f32 * uv[1]).round() as u32;
    f64::from(frame[((y * W + x) * 4) as usize])
}

fn between(t: f32) -> [f32; 2] {
    [FROM[0] + (TO[0] - FROM[0]) * t, FROM[1] + (TO[1] - FROM[1]) * t]
}

#[test]
fn motion_vectors_move_one_blob_where_a_cross_fade_shows_two_ghosts() {
    for ticks in [15u32, 30, 45] {
        let t = ticks as f32 / 60.0;
        let (fade, _) = draw(Some(&cross_fade()), &textures(), ticks);
        let (motion, issues) = draw(Some(&with_motion("blob_mv")), &textures(), ticks);
        assert!(issues.is_empty(), "{issues:?}");
        let full = red_at(&draw(Some(&cross_fade()), &textures(), 1).0, FROM);
        let at = red_at(&motion, between(t));
        println!(
            "t {t}: motion {at:.0} at the in-between place (frame 0's peak {full:.0}), {:.0}/{:.0} at the ends; fade {:.0}, ends {:.0}/{:.0}",
            red_at(&motion, FROM),
            red_at(&motion, TO),
            red_at(&fade, between(t)),
            red_at(&fade, FROM),
            red_at(&fade, TO),
        );
        assert!(
            at > full * 0.95,
            "one full-bright blob at {:?}: {at} of {full}",
            between(t)
        );
    }
    let (fade, _) = draw(Some(&cross_fade()), &textures(), 30);
    let (motion, _) = draw(Some(&with_motion("blob_mv")), &textures(), 30);
    for end in [FROM, TO] {
        assert!(red_at(&fade, end) > 60.0, "the cross-fade ghosts at {end:?}");
        assert!(
            red_at(&motion, end) < 25.0,
            "no ghost at {end:?}: {}",
            red_at(&motion, end)
        );
    }
    assert!(
        red_at(&fade, between(0.5)) < 60.0,
        "the cross-fade is dark in between"
    );
}

// ---- CPU reference ----------------------------------------------------------------------------

fn to_linear(b: f32) -> f32 {
    if b <= 0.040_45 {
        b / 12.92
    } else {
        ((b + 0.055) / 1.055).powf(2.4)
    }
}
fn to_srgb(l: f32) -> f32 {
    if l <= 0.003_130_8 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    }
}

/// The in-between image at `t`: per texel, frame 0 read back along the motion by `t` and frame 1
/// read ahead by `1 - t`, mixed by `t` in linear light. Both cells of a sheet laid out like the
/// flipbook hold it, so it takes the same resampling: a `2 × 1` sheet has half the texels across a
/// cell, and its mip level, picked for the finer axis, blurs it sideways.
fn reference(t: f32) -> VfxTexture {
    let d = [TO[0] - FROM[0], TO[1] - FROM[1]];
    let half = 0.5 / CELL as f32;
    let step = |uv: [f32; 2], by: f32| [0, 1].map(|i| (uv[i] + d[i] * by).clamp(half, 1.0 - half));
    VfxTexture::single(sheet(2, |_, uv| {
        let a = to_linear(blob(step(uv, -t), FROM));
        let b = to_linear(blob(step(uv, 1.0 - t), TO));
        grey(to_srgb(a * (1.0 - t) + b * t))
    }))
}

#[test]
fn the_blend_matches_a_cpu_reference() {
    // A particle's first tick already ages it by one step, so tick `n` draws age `n / 60`; at one
    // frame per second that is the blend weight.
    for ticks in [12u32, 30, 51] {
        let t = ticks as f32 / 60.0;
        let (gpu, _) = draw(Some(&with_motion("blob_mv")), &textures(), ticks);
        let off = |at: f32| {
            let (cpu, _) = draw(Some(&cross_fade()), &[("blob", reference(at))], ticks);
            gpu.iter()
                .zip(&cpu)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap_or(0)
        };
        let worst = off(t);
        let (early, late) = (off(t - DT), off(t + DT));
        println!("t {t}: worst difference {worst}; to the reference a tick early {early}, late {late}");
        // Two resamplings of a smooth 8-bit image and 8-bit vectors.
        assert!(worst <= 6, "t {t}: {worst} off the reference");
        assert!(
            early > 6 && late > 6,
            "t {t}: the bound sees one tick of motion: {early}, {late}"
        );
    }
}

#[test]
fn a_neutral_motion_texture_is_the_plain_cross_fade() {
    let (fade, _) = draw(Some(&cross_fade()), &textures(), 30);
    let (still, _) = draw(Some(&with_motion("still_mv")), &textures(), 30);
    let worst = fade.iter().zip(&still).map(|(a, b)| a.abs_diff(*b)).max();
    assert!(worst <= Some(1), "128 is no motion: {worst:?}");
}

#[test]
fn a_missing_motion_texture_is_reported_and_keeps_the_cross_fade() {
    let (fade, _) = draw(Some(&cross_fade()), &textures(), 30);
    let (missing, issues) = draw(Some(&with_motion("nowhere")), &textures(), 30);
    assert_eq!(issues, vec![("nowhere".to_string(), "missing_texture")]);
    assert!(missing == fade, "without its vectors the flipbook cross-fades");
}

/// Name of the golden: top row the cross-fade, bottom row the motion blend, at a
/// quarter, a half and three quarters of the way between the two frames.
const GOLDEN: &str = "vfx_flipbook_motion";

fn plate() -> (Vec<u8>, u32, u32) {
    let (w, h) = (W * 3, H * 2);
    let mut out = vec![0u8; (w * h * 4) as usize];
    for (row, render) in [cross_fade(), with_motion("blob_mv")].iter().enumerate() {
        for (col, ticks) in [15, 30, 45].into_iter().enumerate() {
            let (px, _) = draw(Some(render), &textures(), ticks);
            for y in 0..H as usize {
                let from = y * W as usize * 4;
                let to = ((row * H as usize + y) * w as usize + col * W as usize) * 4;
                out[to..to + W as usize * 4].copy_from_slice(&px[from..from + W as usize * 4]);
            }
        }
    }
    (out, w, h)
}

/// Writes the golden candidate to `REGIA_GOLDEN_CANDIDATE_DIR` for review. It blesses nothing.
#[test]
#[ignore = "writes the golden candidate for owner review"]
fn write_the_golden_candidate() {
    let dir = PathBuf::from(std::env::var_os("REGIA_GOLDEN_CANDIDATE_DIR").expect("a directory"));
    let (px, w, h) = plate();
    let file = std::fs::File::create(dir.join(format!("{GOLDEN}_candidate.png"))).expect("file");
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()
        .and_then(|mut writer| writer.write_image_data(&px))
        .expect("png");
}

/// Compares the plate with the blessed golden. Ignored while that golden does not exist.
#[test]
#[ignore = "the golden vfx_flipbook_motion is not blessed yet"]
fn golden_vfx_flipbook_motion() {
    let (px, w, h) = plate();
    let blessed = regia_test_utils::golden::golden_path(GOLDEN);
    regia_test_utils::golden::compare_rgba8_to_png(&px, w, h, &blessed, 0.99).expect("golden");
}
