// SPDX-License-Identifier: MPL-2.0
//! `.vfx.ron` v10 host art for particles (ADR-16083) on a headless adapter (lavapipe in the
//! gate): a textured billboard draws its texture the right way up and round; a 4 × 4 flipbook
//! shows the frame its age selects, a cross-faded one mixes its two frames, and an explicit UV
//! rect replaces the grid; a premultiplied texture adds light where its coverage is zero while
//! the alpha-blended control draws nothing there; a lit particle material answers the sun
//! through its normal map while the unlit control ignores it; a mesh particle maps its texture
//! through the mesh's UVs and tints by its vertex colours; a missing texture is reported and
//! falls back to the procedural sprite. No golden image: every number comes from the run itself,
//! against a no-particle backdrop frame and a control run.

use std::sync::OnceLock;

use regia_core::math::Vec3;
use regia_render::RenderDevice;
use regia_vfx::art::{ArtImage, VfxTexture};
use regia_vfx::format::{VFX_FORMAT_VERSION, VfxSystemDef};
use regia_vfx::gpu::VfxLighting;
use regia_vfx::mesh_shape::VfxMesh;
use regia_vfx::offscreen::VfxHarness;
use regia_vfx::scene::{VfxLibrary, VfxScene};
use regia_vfx::sim::LodInput;
use regia_vfx::{VfxCamera, VfxProfile};

const W: u32 = 160;
const H: u32 = 120;
const DT: f32 = 1.0 / 60.0;
/// Where the particle sits: 2.5 m above the backdrop's ground plane.
const AT: Vec3 = Vec3::new(0.0, 2.5, 0.0);

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    })
}

fn profile(capacity: u32) -> VfxProfile {
    VfxProfile {
        particle_capacity: capacity,
        soft_particle_res: regia_vfx::gpu::SoftParticleRes::Full,
        ..VfxProfile::desktop_high()
    }
}

/// One still particle at `AT`, 2 m across, white, with the render module `render` (RON fields
/// inside `render: ( ... )`).
fn effect(render: &str) -> VfxSystemDef {
    VfxSystemDef::from_ron(&format!(
        r##"(
    version: {VFX_FORMAT_VERSION},
    name: "art",
    emitters: [(
        name: "e",
        spawn: (mode: Burst(1), lifetime: (min: 30.0, max: 30.0)),
        init: (size: (min: 2.0, max: 2.0), color: [(t: 0.0, color: "#ffffff")]),
        render: ({render}),
    )],
)"##
    ))
    .expect("test effect parses")
}

/// A `side × side` image whose texel `(x, y)` (y down) is `f(x, y)`.
fn image(side: u32, f: impl Fn(u32, u32) -> [u8; 4]) -> ArtImage {
    let mut rgba = Vec::with_capacity((side * side * 4) as usize);
    for y in 0..side {
        for x in 0..side {
            rgba.extend_from_slice(&f(x, y));
        }
    }
    ArtImage::from_rgba8(side, side, rgba).expect("test image")
}

/// Four quadrants: red top left, green top right, blue bottom left, white bottom right.
fn quadrants() -> VfxTexture {
    VfxTexture::single(image(64, |x, y| match (x < 32, y < 32) {
        (true, true) => [255, 0, 0, 255],
        (false, true) => [0, 255, 0, 255],
        (true, false) => [0, 0, 255, 255],
        (false, false) => [255, 255, 255, 255],
    }))
}

/// The colour of flipbook cell `k` of [`grid4`]: red by column, green by row, blue on.
fn cell_color(k: u32) -> [u8; 4] {
    let (col, row) = (k % 4, k / 4);
    [(col * 85) as u8, (row * 85) as u8, 160, 255]
}

/// A 4 × 4 sheet, cell `k` (row major from the top left) flat [`cell_color`]`(k)`.
fn grid4() -> VfxTexture {
    VfxTexture::single(image(256, |x, y| cell_color(y / 64 * 4 + x / 64)))
}

/// What one run produced.
struct Run {
    pixels: Vec<u8>,
    art_issues: Vec<(String, &'static str)>,
}

/// Plays `def` (or nothing) for `frames` frames with `textures` and `meshes` registered, under
/// `lighting` (the harness default when `None`), and returns the last frame.
fn run(
    def: Option<VfxSystemDef>,
    textures: Vec<(&str, VfxTexture)>,
    meshes: Vec<(&str, VfxMesh)>,
    lighting: Option<VfxLighting>,
    frames: u32,
) -> Run {
    let mut library = VfxLibrary::new();
    for (name, texture) in textures {
        library.add_texture(name, texture);
    }
    for (name, mesh) in meshes {
        library.add_mesh(name, mesh);
    }
    let spawn = def.as_ref().map(|d| d.name.clone());
    if let Some(def) = def {
        library.add(def).expect("valid effect");
    }
    let mut scene = VfxScene::new(library);
    if let Some(name) = spawn {
        scene.spawn(&name, AT, Vec3::Z, 3).expect("spawned");
    }
    let camera = VfxCamera::looking_at(AT + Vec3::new(0.0, 0.0, -6.0), AT);
    let mut harness = VfxHarness::new(device(), profile(1024)).expect("harness");
    if let Some(lighting) = lighting {
        harness.set_lighting(lighting);
    }
    let mut last = None;
    for _ in 0..frames {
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
    Run {
        pixels: last.expect("frames ran").pixels,
        art_issues: scene
            .art_issues()
            .iter()
            .map(|(name, (code, _))| (name.clone(), *code))
            .collect(),
    }
}

/// [`run`] of a billboard `render` module with `textures`, 4 frames, default lighting.
fn sprite(render: &str, textures: Vec<(&str, VfxTexture)>) -> Run {
    run(Some(effect(render)), textures, Vec::new(), None, 4)
}

fn backdrop() -> Vec<u8> {
    run(None, Vec::new(), Vec::new(), None, 4).pixels
}

fn covered(a: &[u8], b: &[u8]) -> bool {
    (0..3).any(|c| a[c].abs_diff(b[c]) > 4)
}

/// The bounding box `(x0, y0, x1, y1)` (inclusive) of the pixels that differ from `backdrop`.
fn bbox(frame: &[u8], backdrop: &[u8]) -> Option<(u32, u32, u32, u32)> {
    let mut out: Option<(u32, u32, u32, u32)> = None;
    for (i, (a, b)) in frame
        .as_chunks::<4>()
        .0
        .iter()
        .zip(backdrop.as_chunks::<4>().0)
        .enumerate()
    {
        if !covered(a, b) {
            continue;
        }
        let (x, y) = (i as u32 % W, i as u32 / W);
        out = Some(match out {
            None => (x, y, x, y),
            Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
        });
    }
    out
}

/// Mean RGB of the 5 × 5 pixels around `(x, y)`.
fn mean_at(frame: &[u8], x: u32, y: u32) -> [f64; 3] {
    let mut sum = [0.0f64; 3];
    let mut n = 0.0;
    for v in y.saturating_sub(2)..=(y + 2).min(H - 1) {
        for u in x.saturating_sub(2)..=(x + 2).min(W - 1) {
            let i = ((v * W + u) * 4) as usize;
            for c in 0..3 {
                sum[c] += f64::from(frame[i + c]);
            }
            n += 1.0;
        }
    }
    sum.map(|s| s / n)
}

/// The point at fractions `(fx, fy)` of `bbox`.
fn at_fraction(bbox: (u32, u32, u32, u32), fx: f32, fy: f32) -> (u32, u32) {
    let (x0, y0, x1, y1) = bbox;
    (
        x0 + ((x1 - x0) as f32 * fx).round() as u32,
        y0 + ((y1 - y0) as f32 * fy).round() as u32,
    )
}

fn dominant(rgb: [f64; 3]) -> usize {
    (0..3).max_by(|a, b| rgb[*a].total_cmp(&rgb[*b])).unwrap_or(0)
}

#[test]
fn a_textured_emitter_draws_its_texture_the_right_way_up() {
    let back = backdrop();
    let procedural = sprite("mode: Billboard, blend: Alpha", Vec::new());
    let textured = sprite(
        r#"mode: Billboard, blend: Alpha, texture: Some((name: "quads", filter: Nearest))"#,
        vec![("quads", quadrants())],
    );
    assert!(textured.art_issues.is_empty(), "{:?}", textured.art_issues);
    assert_ne!(
        textured.pixels, procedural.pixels,
        "the texture changes the sprite"
    );
    let bbox = bbox(&textured.pixels, &back).expect("the textured sprite is visible");
    println!("textured sprite bbox {bbox:?}");
    assert!(bbox.2 - bbox.0 > 20 && bbox.3 - bbox.1 > 20, "{bbox:?}");
    // Image left stays screen left and the image's top row stays on top.
    let probe = |fx, fy| {
        let (x, y) = at_fraction(bbox, fx, fy);
        mean_at(&textured.pixels, x, y)
    };
    let (tl, tr, bl, br) = (
        probe(0.25, 0.25),
        probe(0.75, 0.25),
        probe(0.25, 0.75),
        probe(0.75, 0.75),
    );
    println!("quadrants: tl {tl:?} tr {tr:?} bl {bl:?} br {br:?}");
    assert_eq!(dominant(tl), 0, "top left is red: {tl:?}");
    assert_eq!(dominant(tr), 1, "top right is green: {tr:?}");
    assert_eq!(dominant(bl), 2, "bottom left is blue: {bl:?}");
    for (name, rgb) in [("tl", tl), ("tr", tr), ("bl", bl)] {
        let d = dominant(rgb);
        let others = (0..3).filter(|c| *c != d).map(|c| rgb[c]).fold(0.0, f64::max);
        assert!(rgb[d] - others > 40.0, "{name} is a clear primary: {rgb:?}");
    }
    assert!(br.iter().all(|c| *c > 150.0), "bottom right is white: {br:?}");
}

#[test]
fn a_missing_texture_is_reported_and_falls_back_to_the_procedural_sprite() {
    let procedural = sprite("mode: Billboard, blend: Alpha", Vec::new());
    let missing = sprite(
        r#"mode: Billboard, blend: Alpha, texture: Some((name: "nowhere"))"#,
        vec![("quads", quadrants())],
    );
    assert_eq!(
        missing.art_issues,
        vec![("nowhere".to_string(), "missing_texture")]
    );
    assert!(
        missing.pixels == procedural.pixels,
        "a missing texture draws the procedural sprite"
    );
}

/// The centre colour of a 4 × 4 flipbook sprite after `frames` frames at `fps`, or of `render`
/// with the grid sheet.
fn sheet_centre(render: &str, frames: u32) -> [f64; 3] {
    let back = backdrop();
    let r = run(
        Some(effect(render)),
        vec![("grid", grid4())],
        Vec::new(),
        None,
        frames,
    );
    assert!(r.art_issues.is_empty(), "{:?}", r.art_issues);
    let bbox = bbox(&r.pixels, &back).expect("the sheet sprite is visible");
    let (x, y) = at_fraction(bbox, 0.5, 0.5);
    mean_at(&r.pixels, x, y)
}

/// The centre colour of a sprite whose whole texture is [`cell_color`]`(k)`: the control for
/// "frame k is on screen".
fn solid_centre(k: u32) -> [f64; 3] {
    let back = backdrop();
    let solid = VfxTexture::single(ArtImage::solid(cell_color(k)));
    let r = sprite(
        r#"mode: Billboard, blend: Alpha, texture: Some((name: "solid"))"#,
        vec![("solid", solid)],
    );
    let bbox = bbox(&r.pixels, &back).expect("the solid sprite is visible");
    let (x, y) = at_fraction(bbox, 0.5, 0.5);
    mean_at(&r.pixels, x, y)
}

fn distance(a: [f64; 3], b: [f64; 3]) -> f64 {
    (0..3).map(|c| (a[c] - b[c]).powi(2)).sum::<f64>().sqrt()
}

/// Asserts `seen` matches the solid control of cell `want` and none of the cells next to it in
/// the sheet (the neighbouring frames, the transposed cell and the vertically flipped cell).
fn assert_frame(seen: [f64; 3], want: u32, what: &str) {
    let (col, row) = (want % 4, want / 4);
    let mut rivals = vec![
        (want + 15) % 16,
        (want + 1) % 16,
        col * 4 + row,
        (3 - row) * 4 + col,
    ];
    rivals.retain(|k| *k != want);
    let own = distance(seen, solid_centre(want));
    for k in rivals {
        let other = distance(seen, solid_centre(k));
        assert!(
            own + 8.0 < other,
            "{what}: centre {seen:?} is frame {want} (distance {own:.1}), not frame {k} ({other:.1})"
        );
    }
    assert!(
        own < 6.0,
        "{what}: centre {seen:?} matches frame {want}'s colour: {own:.1}"
    );
}

#[test]
fn a_four_by_four_flipbook_shows_the_frame_its_age_selects() {
    // 15 frames per second advance a quarter frame per 60 Hz tick, so the particle's age after
    // 22 ticks (±1 for when the spawn lands) is frame 5.25 to 5.75: frame 5. After 58 ticks it
    // is 14.25 to 14.75: frame 14.
    let render = r#"mode: Billboard, blend: Alpha, texture: Some((name: "grid", filter: Nearest)),
        flipbook: Some((cols: 4, rows: 4, frames: 16, mode: Fps(15.0)))"#;
    assert_frame(sheet_centre(render, 22), 5, "after 22 ticks");
    assert_frame(sheet_centre(render, 58), 14, "after 58 ticks");
    // Explicit rects replace the grid: a one-rect list over cell 9 (column 1, row 2).
    let rect = r#"mode: Billboard, blend: Alpha, texture: Some((name: "grid", filter: Nearest)),
        uv_rects: [(u: 0.25, v: 0.5, w: 0.25, h: 0.25)]"#;
    assert_frame(sheet_centre(rect, 4), 9, "explicit rect");
}

#[test]
fn a_cross_faded_flipbook_mixes_its_two_frames() {
    // After 22 ticks at 15 frames per second the cursor is 5.25 to 5.75 (see the test above),
    // so a cross-fade weighs frame 6 by a quarter to three quarters. Frames 5 and 6 differ in
    // red only (columns 1 and 2 of row 1).
    let render = r#"mode: Billboard, blend: Alpha, texture: Some((name: "grid", filter: Nearest)),
        flipbook: Some((cols: 4, rows: 4, frames: 16, mode: Fps(15.0), blend_frames: true))"#;
    let seen = sheet_centre(render, 22);
    let (five, six) = (solid_centre(5), solid_centre(6));
    println!("cross-faded centre {seen:?} between frame 5 {five:?} and frame 6 {six:?}");
    assert!(
        seen[0] > five[0] + 8.0 && seen[0] < six[0] - 8.0,
        "red lies strictly between the two frames: {seen:?} vs {five:?} and {six:?}"
    );
    for c in 1..3 {
        assert!(
            (seen[c] - five[c]).abs() < 6.0 && (seen[c] - six[c]).abs() < 6.0,
            "channel {c} is the frames' shared value: {seen:?} vs {five:?} and {six:?}"
        );
    }
}

#[test]
fn a_premultiplied_texture_adds_light_where_its_coverage_is_zero() {
    let back = backdrop();
    // A glow texel: colour with zero coverage (premultiplied, it adds to the backdrop).
    let glow = || VfxTexture::single(ArtImage::solid([128, 128, 128, 0]));
    let premultiplied = sprite(
        r#"mode: Billboard, blend: Premultiplied, texture: Some((name: "glow"))"#,
        vec![("glow", glow())],
    );
    let alpha = sprite(
        r#"mode: Billboard, blend: Alpha, texture: Some((name: "glow"))"#,
        vec![("glow", glow())],
    );
    assert!(
        alpha.pixels == back,
        "alpha blend: a zero-alpha texel draws nothing"
    );
    let bbox = bbox(&premultiplied.pixels, &back).expect("the premultiplied glow is visible");
    let (x, y) = at_fraction(bbox, 0.5, 0.5);
    let (lit, under) = (mean_at(&premultiplied.pixels, x, y), mean_at(&back, x, y));
    println!("premultiplied glow {lit:?} over backdrop {under:?}");
    assert!(
        (0..3).all(|c| lit[c] > under[c] + 10.0),
        "the glow adds light over the backdrop: {lit:?} vs {under:?}"
    );
}

/// A sun straight along world `x`, white, low ambient.
fn side_sun(x: f32) -> VfxLighting {
    VfxLighting {
        sun_direction: [x, 0.0, 0.0],
        sun_color: [1.0, 1.0, 1.0],
        ambient: 0.2,
        exposure: 1.0,
    }
}

/// A normal map tilted 45° toward the image's right (+u) everywhere.
fn tilted_normals() -> VfxTexture {
    // Tangent-space (0.707, 0, 0.707) encoded as 0.5 + n / 2, then stored as sRGB bytes (the art
    // array is sRGB; the shader re-encodes the sample before unpacking).
    let enc = |v: f32| {
        let e = 0.5 + v * 0.5;
        (e * 255.0).round() as u8
    };
    let d = std::f32::consts::FRAC_1_SQRT_2;
    VfxTexture::single(ArtImage::solid([enc(d), enc(0.0), enc(d), 255]))
}

/// Mean luma of the pixels that differ from `backdrop`, and their count.
fn mean_luma(frame: &[u8], backdrop: &[u8]) -> (f64, usize) {
    let (mut sum, mut n) = (0.0f64, 0usize);
    for (a, b) in frame.as_chunks::<4>().0.iter().zip(backdrop.as_chunks::<4>().0) {
        if covered(a, b) {
            sum += 0.2126 * f64::from(a[0]) + 0.7152 * f64::from(a[1]) + 0.0722 * f64::from(a[2]);
            n += 1;
        }
    }
    (if n == 0 { 0.0 } else { sum / n as f64 }, n)
}

#[test]
fn a_lit_particle_material_answers_the_sun_through_its_normal_map() {
    let back = backdrop();
    let white = || VfxTexture::single(ArtImage::solid([255, 255, 255, 255]));
    let shade = |material: &str, x: f32| {
        let render = format!(r#"mode: Billboard, blend: Alpha, texture: Some((name: "white")), {material}"#);
        let r = run(
            Some(effect(&render)),
            vec![("white", white()), ("bump", tilted_normals())],
            Vec::new(),
            Some(side_sun(x)),
            4,
        );
        assert!(r.art_issues.is_empty(), "{:?}", r.art_issues);
        mean_luma(&r.pixels, &back)
    };
    let bumped = r#"material: Some((shading: Lit, normal_map: Some("bump")))"#;
    let flat = "material: Some((shading: Lit))";
    let unlit = "material: Some((shading: Unlit))";
    let (bump_e, bump_n) = shade(bumped, 1.0);
    let (bump_w, _) = shade(bumped, -1.0);
    let (flat_e, _) = shade(flat, 1.0);
    let (flat_w, _) = shade(flat, -1.0);
    let (unlit_e, unlit_n) = shade(unlit, 1.0);
    let (unlit_w, _) = shade(unlit, -1.0);
    println!(
        "luma: normal-mapped sun +x {bump_e:.1} / -x {bump_w:.1}; flat {flat_e:.1} / {flat_w:.1}; \
         unlit {unlit_e:.1} / {unlit_w:.1} ({bump_n} / {unlit_n} px)"
    );
    assert!(bump_n > 200 && unlit_n > 200, "visible: {bump_n} / {unlit_n} px");
    // A card facing the camera meets a sun along x edge-on: a flat lit card gets the ambient
    // only from either side, so it is even and darker than the unlit control.
    assert!(
        (flat_e - flat_w).abs() < 3.0,
        "flat lit card is even: {flat_e:.1} vs {flat_w:.1}"
    );
    assert!(
        unlit_e - flat_e > 40.0,
        "the lit card is shaded: {flat_e:.1} vs unlit {unlit_e:.1}"
    );
    assert!((unlit_e - unlit_w).abs() < 1.0, "unlit ignores the sun");
    // The normal map tilts every texel toward one side: the sun on that side lights it.
    assert!(
        (bump_e - bump_w).abs() > 30.0,
        "the normal map turns the card toward one sun: {bump_e:.1} vs {bump_w:.1}"
    );
}

/// A unit quad in the `xy` plane facing the camera (`-z`), `u` along world `+x`, `v` down `-y`,
/// with vertex colour `tint`.
fn uv_quad(tint: [f32; 4]) -> VfxMesh {
    VfxMesh::from_triangles(
        &[
            [-0.5, -0.5, 0.0],
            [0.5, -0.5, 0.0],
            [0.5, 0.5, 0.0],
            [-0.5, 0.5, 0.0],
        ],
        &[0, 2, 1, 0, 3, 2],
    )
    .expect("quad")
    .with_uvs(&[[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]])
    .expect("uvs")
    .with_colors(&[tint; 4])
    .expect("colours")
}

/// Red on the image's left half, blue on its right half.
fn halves() -> VfxTexture {
    VfxTexture::single(image(64, |x, _| {
        if x < 32 {
            [255, 0, 0, 255]
        } else {
            [0, 0, 255, 255]
        }
    }))
}

#[test]
fn a_mesh_particle_maps_its_texture_through_its_uvs() {
    let back = backdrop();
    let mesh_run = |texture: bool, tint: [f32; 4]| {
        let tex = if texture {
            r#"texture: Some((name: "halves", filter: Nearest)), "#
        } else {
            ""
        };
        let render = format!(r#"mode: Mesh, blend: Alpha, {tex}mesh: Some("quad")"#);
        run(
            Some(effect(&render)),
            vec![("halves", halves())],
            vec![("quad", uv_quad(tint))],
            None,
            4,
        )
    };
    let plain = mesh_run(false, [1.0; 4]);
    let textured = mesh_run(true, [1.0; 4]);
    assert!(textured.art_issues.is_empty(), "{:?}", textured.art_issues);
    let bbox = bbox(&textured.pixels, &back).expect("the quad is visible");
    let left = {
        let (x, y) = at_fraction(bbox, 0.25, 0.5);
        mean_at(&textured.pixels, x, y)
    };
    let right = {
        let (x, y) = at_fraction(bbox, 0.75, 0.5);
        mean_at(&textured.pixels, x, y)
    };
    let plain_mid = {
        let (x, y) = at_fraction(bbox, 0.25, 0.5);
        mean_at(&plain.pixels, x, y)
    };
    println!("mesh quad {bbox:?}: left {left:?} right {right:?}; untextured {plain_mid:?}");
    // The camera looks along +z, so world +x (u = 1, blue) is on the screen's left.
    assert_eq!(dominant(left), 2, "u = 1 (blue) on the screen's left: {left:?}");
    assert_eq!(dominant(right), 0, "u = 0 (red) on the screen's right: {right:?}");
    assert!(
        left[2] - left[0] > 40.0 && right[0] - right[2] > 40.0,
        "{left:?} / {right:?}"
    );
    assert!(
        plain_mid.iter().all(|c| *c > 150.0),
        "the untextured control is white: {plain_mid:?}"
    );
    // Vertex colours multiply in: a green tint over the red half leaves it dark.
    let tinted = mesh_run(true, [0.0, 1.0, 0.0, 1.0]);
    let tinted_right = {
        let (x, y) = at_fraction(bbox, 0.75, 0.5);
        mean_at(&tinted.pixels, x, y)
    };
    println!("green-tinted red half {tinted_right:?}");
    assert!(
        tinted_right[0] < right[0] - 60.0,
        "the vertex colour multiplies the texture: {tinted_right:?} vs {right:?}"
    );
}

/// Width and height of the perf frame: the draw pass is fill bound at this size, as in a game.
const PERF_W: u32 = 1920;
const PERF_H: u32 = 1080;
/// Frames rendered before measuring (pipeline creation, first uploads, mip build).
const PERF_WARMUP: u32 = 10;
/// Frames measured per arm.
const PERF_FRAMES: usize = 60;

/// Median of `samples` (sorted in place).
fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

/// 50,000 textured flipbook sprites (and 50,000 drawn by a constant-color particle material
/// graph) against the same count of procedural sprites at 1920 × 1080:
/// per arm, the median over 60 frames of the VFX draw pass's GPU time (timestamp queries) and of
/// the compute pass's, or of the frame's wall time when the adapter has no timestamps. A
/// measurement for the report, not a gate: no assertion on time.
#[test]
#[ignore = "perf measurement: run by hand with --ignored --nocapture"]
fn perf_textured_flipbook_against_procedural_at_50k() {
    const N: u32 = 50_000;
    let timer = regia_vfx::timing::GpuTimer::new(&device().device, 4);
    let def = |render: &str| {
        VfxSystemDef::from_ron(&format!(
            r##"(
    version: {VFX_FORMAT_VERSION},
    name: "crowd",
    system: (budget: 60000),
    emitters: [(
        name: "e",
        spawn: (mode: Burst({N}), lifetime: (min: 30.0, max: 30.0)),
        init: (shape: Box(half_extents: (3.0, 2.0, 1.0)), size: (min: 0.3, max: 0.3), color: [(t: 0.0, color: "#ffffff80")]),
        render: ({render}),
    )],
)"##
        ))
        .expect("crowd parses")
    };
    let time = |render: &str, mode: u32| {
        let mut library = VfxLibrary::new();
        library.add_texture("grid", grid4());
        // A particle material graph writing a constant color (ADR-16099): the cost of the
        // graph billboard pipeline next to the procedural and textured sprites.
        let flat = regia_matgraph::MaterialGraph::from_ron(
            r#"(format_version: 8, name: "flat", domain: Particle,
                nodes: { "c": Vec3((0.8, 0.5, 0.2)), "a": Float(0.5) },
                output: (base_color: Some("c"), alpha: Some("a")))"#,
        )
        .expect("flat graph parses");
        library
            .add_material_graph("flat", &flat)
            .expect("flat graph cooks");
        library.add(def(render)).expect("valid effect");
        let mut scene = VfxScene::new(library);
        scene.spawn("crowd", AT, Vec3::Z, 3).expect("spawned");
        let camera = VfxCamera::looking_at(AT + Vec3::new(0.0, 0.0, -8.0), AT);
        let mut harness = VfxHarness::new(device(), profile(65_536)).expect("harness");
        // 0 is the shipped two-sample cross-fade. Other values are the ADR-16460 trials.
        harness.gpu().set_art_blend_mode(mode);
        let (mut draws, mut sims) = (Vec::new(), Vec::new());
        for frame in 0..PERF_WARMUP + PERF_FRAMES as u32 {
            scene.update(
                DT,
                &LodInput {
                    camera_pos: camera.eye,
                },
                65_536,
            );
            scene.upload(harness.gpu());
            let start = std::time::Instant::now();
            let (draw, sim) = match &timer {
                Some(timer) => {
                    harness
                        .render_timed(device(), &camera, PERF_W, PERF_H, DT, timer)
                        .expect("frame");
                    let ms = timer
                        .read_ms(&device().device, &device().queue)
                        .expect("timestamps");
                    (f64::from(ms[1]), f64::from(ms[0]))
                }
                None => {
                    harness
                        .render(device(), &camera, PERF_W, PERF_H, DT)
                        .expect("frame");
                    (start.elapsed().as_secs_f64() * 1e3, 0.0)
                }
            };
            if frame >= PERF_WARMUP {
                draws.push(draw);
                sims.push(sim);
            }
        }
        (median(&mut draws), median(&mut sims))
    };
    // The procedural arm runs first and last so the spread between its two medians shows the
    // adapter's run-to-run noise next to the textured arms' differences.
    let blend = r#"mode: Billboard, blend: Alpha, texture: Some((name: "grid")),
        flipbook: Some((cols: 4, rows: 4, frames: 16, mode: Fps(15.0), blend_frames: true))"#;
    let arms = [
        ("procedural", "mode: Billboard, blend: Alpha", 0),
        (
            "textured, one image",
            r#"mode: Billboard, blend: Alpha, texture: Some((name: "grid"))"#,
            0,
        ),
        (
            "textured, nearest, no mips",
            r#"mode: Billboard, blend: Alpha, texture: Some((name: "grid", filter: Nearest, mipmaps: false))"#,
            0,
        ),
        (
            "4x4 flipbook",
            r#"mode: Billboard, blend: Alpha, texture: Some((name: "grid")),
        flipbook: Some((cols: 4, rows: 4, frames: 16, mode: Fps(15.0)))"#,
            0,
        ),
        ("4x4 flipbook, frame blend", blend, 0),
        ("frame blend, mip bias +1", blend, 1),
        ("frame blend, mip bias +2", blend, 2),
        ("frame blend, skip under 16 px", blend, 3),
        ("frame blend, skip under 48 px", blend, 5),
        ("frame blend, lod floor 4", blend, 6),
        (
            "graph, constant color",
            r#"mode: Billboard, blend: Alpha, graph: Some("flat")"#,
            0,
        ),
        ("procedural again", "mode: Billboard, blend: Alpha", 0),
    ];
    let what = if timer.is_some() {
        "GPU draw pass (timestamps)"
    } else {
        "frame wall time (no timestamps)"
    };
    let (procedural, procedural_sim) = time(arms[0].1, arms[0].2);
    println!(
        "50k sprites, {PERF_W}x{PERF_H}, {what}, median of {PERF_FRAMES} frames (compute pass in brackets):"
    );
    println!(
        "  {:<32} {procedural:8.3} ms  [{procedural_sim:.3} ms]",
        arms[0].0
    );
    for (name, render, mode) in &arms[1..] {
        let (ms, sim) = time(render, *mode);
        println!(
            "  {name:<32} {ms:8.3} ms  [{sim:.3} ms] ({:+.1} % against procedural)",
            (ms / procedural - 1.0) * 100.0
        );
    }
}
