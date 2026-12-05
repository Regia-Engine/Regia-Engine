// SPDX-License-Identifier: MPL-2.0
//! `.vfx.ron` v8 mesh-asset particles (ADR-7210) on a headless adapter (lavapipe in the gate):
//! a `Mesh` emitter whose `render.mesh` names a registered mesh draws that mesh (its index count
//! and its pixel coverage differ from the built-in cube control), and a mesh that is missing or
//! refused is reported (`missing_mesh` / `bad_mesh`) and draws nothing. A `lit` mesh is shaded
//! by the frame's sun and ambient (ADR-7261): brighter on its sun side, while the unlit control
//! ignores the sun. With several registered meshes each mesh's draw covers only its own
//! instances. ADR-7285: a lit positions-only sphere shades smoothly while the same sphere
//! registered faceted keeps flat faces, an open lit mesh seen from behind is lit by the sun on its
//! side, and while a mesh is registered the cube draws only its own instances, pixel for pixel
//! like the cube pass. No golden image: every number comes from the run itself, against a
//! no-particle backdrop frame and the unlit, faceted or cube control.

use std::sync::OnceLock;

use regia_core::math::Vec3;
use regia_render::RenderDevice;
use regia_vfx::format::{VFX_FORMAT_VERSION, VfxSystemDef};
use regia_vfx::gpu::VfxLighting;
use regia_vfx::gpu::mesh_draw::{CubeDraw, RenderMeshDraw};
use regia_vfx::mesh_shape::VfxMesh;
use regia_vfx::offscreen::VfxHarness;
use regia_vfx::scene::{VfxLibrary, VfxScene};
use regia_vfx::sim::LodInput;
use regia_vfx::{VfxCamera, VfxProfile};

const W: u32 = 160;
const H: u32 = 120;
const DT: f32 = 1.0 / 60.0;
const FRAMES: u32 = 4;
/// Where the particle sits: 2.5 m above the backdrop's ground plane (y = 0), so the ground
/// never hides part of it.
const AT: Vec3 = Vec3::new(0.0, 2.5, 0.0);

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    })
}

fn profile() -> VfxProfile {
    VfxProfile {
        particle_capacity: 1024,
        soft_particle_res: regia_vfx::gpu::SoftParticleRes::Full,
        ..VfxProfile::desktop_high()
    }
}

/// One still mesh particle at `AT`, 2 m across; `mesh` is the `render.mesh` value.
fn effect(mesh: &str) -> VfxSystemDef {
    effect_lit(mesh, false)
}

/// [`effect`] with the render module's `lit` flag.
fn effect_lit(mesh: &str, lit: bool) -> VfxSystemDef {
    VfxSystemDef::from_ron(&format!(
        r##"(
    version: {VFX_FORMAT_VERSION},
    name: "shard",
    emitters: [(
        name: "e",
        spawn: (mode: Burst(1), lifetime: (min: 30.0, max: 30.0)),
        init: (size: (min: 2.0, max: 2.0), color: [(t: 0.0, color: "#ffffff")]),
        render: (mode: Mesh, blend: Alpha, lit: {lit}, mesh: {mesh}),
    )],
)"##
    ))
    .expect("test effect parses")
}

/// A regular octahedron (vertices on the axes at 0.5), every face wound counter-clockwise seen
/// from outside (glTF's front face), checked here by the face normal pointing away from the
/// center.
fn octahedron() -> VfxMesh {
    let positions = [
        [0.5, 0.0, 0.0],
        [-0.5, 0.0, 0.0],
        [0.0, 0.5, 0.0],
        [0.0, -0.5, 0.0],
        [0.0, 0.0, 0.5],
        [0.0, 0.0, -0.5],
    ];
    let mut indices = Vec::new();
    for x in [0u32, 1] {
        for y in [2u32, 3] {
            for z in [4u32, 5] {
                let [a, b, c] = [x, y, z].map(|i| Vec3::from_array(positions[i as usize]));
                let outward = (b - a).cross(c - a).dot(a + b + c) > 0.0;
                indices.extend_from_slice(&if outward { [x, y, z] } else { [x, z, y] });
            }
        }
    }
    VfxMesh::from_triangles(&positions, &indices).expect("octahedron")
}

/// A regular tetrahedron inside the unit cube's corners (4 triangles, 12 indices).
fn tetrahedron() -> VfxMesh {
    VfxMesh::from_triangles(
        &[
            [0.5, 0.5, 0.5],
            [-0.5, -0.5, 0.5],
            [-0.5, 0.5, -0.5],
            [0.5, -0.5, -0.5],
        ],
        &[0, 1, 2, 0, 3, 1, 0, 2, 3, 1, 3, 2],
    )
    .expect("tetrahedron")
}

/// A mesh with more triangles than a particle mesh may draw (the GPU refuses it).
fn oversized() -> VfxMesh {
    let n = regia_vfx::gpu::mesh_draw::MAX_RENDER_MESH_TRIANGLES + 1;
    let mut positions = Vec::with_capacity(n * 3);
    let mut indices = Vec::with_capacity(n * 3);
    for i in 0..n {
        let x = i as f32 * 1e-4;
        let base = positions.len() as u32;
        positions.extend_from_slice(&[[x, 0.0, 0.0], [x + 1e-4, 0.0, 0.0], [x, 1e-4, 0.0]]);
        indices.extend_from_slice(&[base, base + 1, base + 2]);
    }
    VfxMesh::from_triangles(&positions, &indices).expect("many triangles")
}

/// What one run produced.
struct Run {
    pixels: Vec<u8>,
    /// Mesh-list particles the GPU counted on the last frame.
    mesh_particles: u32,
    render_meshes: u32,
    index_count: Option<u32>,
    issues: Vec<(String, &'static str)>,
}

/// Plays `def` (or nothing) for a few frames with `meshes` registered and returns the last frame.
fn run(def: Option<VfxSystemDef>, meshes: Vec<(&str, VfxMesh)>) -> Run {
    run_with(def, meshes, None).0
}

/// [`run`] under `lighting` (the harness default when `None`); also returns the per-mesh draws
/// the GPU recorded for the last frame.
fn run_with(
    def: Option<VfxSystemDef>,
    meshes: Vec<(&str, VfxMesh)>,
    lighting: Option<VfxLighting>,
) -> (Run, Vec<RenderMeshDraw>) {
    let mut library = VfxLibrary::new();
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
    let mut harness = VfxHarness::new(device(), profile()).expect("harness");
    if let Some(lighting) = lighting {
        harness.set_lighting(lighting);
    }
    let mut last = None;
    for _ in 0..FRAMES {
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
    let frame = last.expect("frames ran");
    let gpu = harness.gpu();
    let draws = gpu.read_render_mesh_draws();
    let run = Run {
        pixels: frame.pixels,
        mesh_particles: frame.counters[2],
        render_meshes: gpu.render_mesh_count(),
        index_count: gpu.render_mesh_index_count(1),
        issues: scene
            .render_mesh_issues()
            .iter()
            .map(|(name, (code, _))| (name.clone(), *code))
            .collect(),
    };
    (run, draws)
}

/// Pixels that differ from `backdrop` by more than a rounding step in any colour channel.
fn coverage(frame: &[u8], backdrop: &[u8]) -> usize {
    frame
        .as_chunks::<4>()
        .0
        .iter()
        .zip(backdrop.as_chunks::<4>().0)
        .filter(|(a, b)| (0..3).any(|c| a[c].abs_diff(b[c]) > 4))
        .count()
}

#[test]
fn a_registered_mesh_particle_draws_the_mesh_not_the_cube() {
    let backdrop = run(None, Vec::new());
    let cube = run(Some(effect("None")), Vec::new());
    let tetra = run(Some(effect(r#"Some("tetra")"#)), vec![("tetra", tetrahedron())]);
    assert_eq!(
        (cube.mesh_particles, tetra.mesh_particles),
        (1, 1),
        "one mesh particle each"
    );
    assert_eq!(cube.render_meshes, 0, "the cube control uploads no mesh");
    assert_eq!(tetra.render_meshes, 1);
    assert_eq!(
        tetra.index_count,
        Some(12),
        "the tetrahedron's indices, not the cube's 36"
    );
    assert!(tetra.issues.is_empty(), "{:?}", tetra.issues);
    let cube_px = coverage(&cube.pixels, &backdrop.pixels);
    let tetra_px = coverage(&tetra.pixels, &backdrop.pixels);
    println!("coverage: cube {cube_px} px, tetrahedron {tetra_px} px");
    assert!(cube_px > 200, "the cube control is visible: {cube_px} px");
    assert!(tetra_px > 50, "the tetrahedron is visible: {tetra_px} px");
    // Same particle (seed, size, rotation): the tetrahedron inside the cube's corners covers
    // well under the cube's silhouette.
    assert!(
        (tetra_px as f64) < 0.85 * cube_px as f64,
        "the tetrahedron ({tetra_px} px) must cover less than the cube ({cube_px} px)"
    );
    assert_ne!(tetra.pixels, cube.pixels);
}

#[test]
fn a_missing_mesh_is_reported_and_draws_nothing() {
    let backdrop = run(None, Vec::new());
    let missing = run(Some(effect(r#"Some("nowhere")"#)), vec![("tetra", tetrahedron())]);
    assert_eq!(missing.mesh_particles, 1, "the particle still simulates");
    assert_eq!(missing.render_meshes, 0, "nothing uploaded for a missing mesh");
    assert_eq!(missing.issues, vec![("nowhere".to_string(), "missing_mesh")]);
    assert_eq!(
        coverage(&missing.pixels, &backdrop.pixels),
        0,
        "a missing mesh draws nothing"
    );
}

#[test]
fn a_refused_mesh_is_reported_as_bad_and_draws_nothing() {
    let backdrop = run(None, Vec::new());
    let refused = run(Some(effect(r#"Some("huge")"#)), vec![("huge", oversized())]);
    assert_eq!(refused.render_meshes, 0, "the GPU refused the mesh");
    assert_eq!(refused.issues, vec![("huge".to_string(), "bad_mesh")]);
    assert_eq!(
        coverage(&refused.pixels, &backdrop.pixels),
        0,
        "a refused mesh draws nothing"
    );
}

/// A sun straight along `x` (world), white, with a low ambient.
fn side_sun(x: f32) -> VfxLighting {
    VfxLighting {
        sun_direction: [x, 0.0, 0.0],
        sun_color: [1.0, 1.0, 1.0],
        ambient: 0.2,
        exposure: 1.0,
    }
}

/// Mean luminance (0..=255, Rec. 709 weights) of the covered pixels left and right of the
/// frame's center column, and how many pixels each side has.
fn side_luma(frame: &[u8], backdrop: &[u8]) -> ([f64; 2], [usize; 2]) {
    let mut sum = [0.0f64; 2];
    let mut n = [0usize; 2];
    for (i, (a, b)) in frame
        .as_chunks::<4>()
        .0
        .iter()
        .zip(backdrop.as_chunks::<4>().0)
        .enumerate()
    {
        if !(0..3).any(|c| a[c].abs_diff(b[c]) > 4) {
            continue;
        }
        let x = i as u32 % W;
        if x == W / 2 {
            continue;
        }
        let side = usize::from(x > W / 2);
        sum[side] += 0.2126 * f64::from(a[0]) + 0.7152 * f64::from(a[1]) + 0.0722 * f64::from(a[2]);
        n[side] += 1;
    }
    let mean = |s: usize| if n[s] == 0 { 0.0 } else { sum[s] / n[s] as f64 };
    ([mean(0), mean(1)], n)
}

#[test]
fn a_lit_mesh_particle_is_brighter_on_its_sun_side() {
    let backdrop = run(None, Vec::new());
    let shade = |lit: bool, x: f32| {
        run_with(
            Some(effect_lit(r#"Some("octa")"#, lit)),
            vec![("octa", octahedron())],
            Some(side_sun(x)),
        )
        .0
    };
    // Unlit control: the sun does not reach it, so moving the sun changes nothing.
    let unlit_east = shade(false, 1.0);
    let unlit_west = shade(false, -1.0);
    assert!(
        coverage(&unlit_east.pixels, &backdrop.pixels) > 200,
        "the unlit octahedron is visible"
    );
    assert!(
        unlit_east.pixels == unlit_west.pixels,
        "an unlit mesh particle ignores the sun (the frames differ)"
    );
    // Lit: the half facing the sun is brighter than the half facing away, and moving the sun to
    // the other side swaps them.
    let lit_east = shade(true, 1.0);
    let lit_west = shade(true, -1.0);
    assert!(lit_east.issues.is_empty(), "{:?}", lit_east.issues);
    let (east, east_n) = side_luma(&lit_east.pixels, &backdrop.pixels);
    let (west, west_n) = side_luma(&lit_west.pixels, &backdrop.pixels);
    let (unlit, _) = side_luma(&unlit_east.pixels, &backdrop.pixels);
    println!(
        "luma left/right: lit sun +x {east:?} ({east_n:?} px), lit sun -x {west:?} ({west_n:?} px), unlit {unlit:?}"
    );
    assert!(
        east_n[0] > 50 && east_n[1] > 50,
        "both halves covered: {east_n:?}"
    );
    assert!(
        lit_east.pixels != unlit_east.pixels,
        "lighting changes the lit particle (the lit and unlit frames are identical)"
    );
    let east_gap = east[0] - east[1];
    let west_gap = west[0] - west[1];
    assert!(
        east_gap.abs() > 20.0,
        "the lit octahedron must have a bright sun side and a dark back: {east:?}"
    );
    assert!(
        east_gap.signum() != west_gap.signum() && west_gap.abs() > 20.0,
        "moving the sun across must move the bright side: sun +x {east:?}, sun -x {west:?}"
    );
    assert!(
        (unlit[0] - unlit[1]).abs() < 4.0,
        "the unlit control is even across: {unlit:?}"
    );
}

/// Burst `n` still mesh particles of `mesh` (a `render.mesh` value), 2 m apart along `x`.
fn emitter_ron(name: &str, n: u32, mesh: &str) -> String {
    format!(
        r##"(
        name: "{name}",
        spawn: (mode: Burst({n}), lifetime: (min: 30.0, max: 30.0)),
        init: (shape: Box(half_extents: (3.0, 0.5, 0.5)), size: (min: 0.5, max: 0.5), color: [(t: 0.0, color: "#ffffff")]),
        render: (mode: Mesh, blend: Alpha, mesh: {mesh}),
    )"##
    )
}

#[test]
fn each_registered_mesh_draws_only_its_own_instances() {
    let def = VfxSystemDef::from_ron(&format!(
        "(version: {VFX_FORMAT_VERSION}, name: \"pair\", emitters: [{}, {}, {}])",
        emitter_ron("tetras", 3, r#"Some("tetra")"#),
        emitter_ron("octas", 5, r#"Some("octa")"#),
        emitter_ron("cubes", 2, "None"),
    ))
    .expect("pair effect parses");
    let (run, mut draws) = run_with(
        Some(def),
        vec![("tetra", tetrahedron()), ("octa", octahedron())],
        None,
    );
    assert!(run.issues.is_empty(), "{:?}", run.issues);
    assert_eq!(
        run.mesh_particles, 10,
        "3 tetrahedra, 5 octahedra and 2 cubes simulate"
    );
    assert_eq!(run.render_meshes, 2);
    draws.sort_by(|a, b| a.mesh.cmp(&b.mesh));
    let summary: Vec<(&str, u32, u32)> = draws
        .iter()
        .map(|d| (d.mesh.as_str(), d.indices, d.instances))
        .collect();
    println!("per-mesh draws: {summary:?}");
    assert_eq!(
        summary,
        vec![("octa", 24, 5), ("tetra", 12, 3)],
        "one draw per mesh over only that mesh's live instances (the cubes draw in the cube pass)"
    );
}

/// A UV sphere of radius `r` (`lon` segments around `y`, `lat` rings pole to pole), positions
/// only with shared vertices, every triangle wound counter-clockwise seen from outside.
fn uv_sphere(r: f32, lon: u32, lat: u32) -> VfxMesh {
    let mut positions = vec![[0.0, r, 0.0], [0.0, -r, 0.0]];
    for i in 1..lat {
        let theta = std::f32::consts::PI * i as f32 / lat as f32;
        for j in 0..lon {
            let phi = std::f32::consts::TAU * j as f32 / lon as f32;
            positions.push([
                r * theta.sin() * phi.cos(),
                r * theta.cos(),
                r * theta.sin() * phi.sin(),
            ]);
        }
    }
    let ring = |i: u32, j: u32| 2 + (i - 1) * lon + j % lon;
    let mut triangles: Vec<[u32; 3]> = Vec::new();
    for j in 0..lon {
        triangles.push([0, ring(1, j), ring(1, j + 1)]);
        triangles.push([1, ring(lat - 1, j), ring(lat - 1, j + 1)]);
        for i in 1..lat - 1 {
            let (a, b, c, d) = (ring(i, j), ring(i, j + 1), ring(i + 1, j), ring(i + 1, j + 1));
            triangles.push([a, b, c]);
            triangles.push([b, d, c]);
        }
    }
    let mut indices = Vec::new();
    for [x, y, z] in triangles {
        let [a, b, c] = [x, y, z].map(|i| Vec3::from_array(positions[i as usize]));
        let outward = (b - a).cross(c - a).dot(a + b + c) > 0.0;
        indices.extend_from_slice(&if outward { [x, y, z] } else { [x, z, y] });
    }
    VfxMesh::from_triangles(&positions, &indices).expect("sphere")
}

/// Rec. 709 luma of every pixel, and whether it differs from `backdrop` (covered).
fn luma_and_cover(frame: &[u8], backdrop: &[u8]) -> (Vec<f64>, Vec<bool>) {
    frame
        .as_chunks::<4>()
        .0
        .iter()
        .zip(backdrop.as_chunks::<4>().0)
        .map(|(a, b)| {
            let luma = 0.2126 * f64::from(a[0]) + 0.7152 * f64::from(a[1]) + 0.0722 * f64::from(a[2]);
            (luma, (0..3).any(|c| a[c].abs_diff(b[c]) > 4))
        })
        .unzip()
}

/// Luma steps between horizontally and vertically adjacent pixels that both lie inside the
/// particle (each pixel and its four neighbours covered, so the silhouette never counts): the
/// largest step, how many pairs there are and how many of them step by more than 8.
fn interior_steps(frame: &[u8], backdrop: &[u8]) -> (f64, usize, usize) {
    let (luma, cover) = luma_and_cover(frame, backdrop);
    let (w, h) = (W as usize, H as usize);
    let inside = |x: usize, y: usize| {
        x > 0
            && y > 0
            && x + 1 < w
            && y + 1 < h
            && [(x, y), (x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)]
                .iter()
                .all(|&(u, v)| cover[v * w + u])
    };
    let (mut max, mut pairs, mut big) = (0.0f64, 0usize, 0usize);
    for y in 0..h {
        for x in 0..w {
            if !inside(x, y) {
                continue;
            }
            for (u, v) in [(x + 1, y), (x, y + 1)] {
                if u < w && v < h && inside(u, v) {
                    let step = (luma[y * w + x] - luma[v * w + u]).abs();
                    max = max.max(step);
                    pairs += 1;
                    big += usize::from(step > 8.0);
                }
            }
        }
    }
    (max, pairs, big)
}

/// A sun from the upper side along `x`, white, with a low ambient: the terminator crosses the
/// sphere's visible face.
fn slant_sun() -> VfxLighting {
    VfxLighting {
        sun_direction: [0.8, 0.5, -0.33],
        sun_color: [1.0, 1.0, 1.0],
        ambient: 0.2,
        exposure: 1.0,
    }
}

#[test]
fn a_lit_sphere_shades_smoothly_while_a_faceted_mesh_keeps_flat_faces() {
    let backdrop = run(None, Vec::new());
    let shade = |mesh: VfxMesh| {
        run_with(
            Some(effect_lit(r#"Some("ball")"#, true)),
            vec![("ball", mesh)],
            Some(slant_sun()),
        )
        .0
    };
    // 12 segments around, 8 rings: neighbouring faces meet at 22.5° to 30°, under the crease.
    let smooth = shade(uv_sphere(1.0, 12, 8));
    let faceted = shade(uv_sphere(1.0, 12, 8).faceted());
    assert!(smooth.issues.is_empty(), "{:?}", smooth.issues);
    let (smooth_max, smooth_pairs, smooth_big) = interior_steps(&smooth.pixels, &backdrop.pixels);
    let (flat_max, flat_pairs, flat_big) = interior_steps(&faceted.pixels, &backdrop.pixels);
    println!(
        "interior luma steps: smooth max {smooth_max:.1} ({smooth_big} of {smooth_pairs} pairs over 8), \
         faceted max {flat_max:.1} ({flat_big} of {flat_pairs} pairs over 8)"
    );
    assert!(
        smooth_pairs > 1000 && flat_pairs > 1000,
        "the sphere fills the middle of the frame: {smooth_pairs} / {flat_pairs} interior pairs"
    );
    // Faceted: flat patches with a jump at every edge between faces.
    assert!(
        flat_max > 24.0 && flat_big > 20,
        "the faceted sphere shows facet steps: max {flat_max:.1}, {flat_big} pairs over 8"
    );
    // Smooth: interpolated vertex normals, so neighbouring pixels differ by a few luma steps.
    assert!(
        smooth_max < 16.0,
        "the smooth sphere has no facet step: max adjacent-pixel luma step {smooth_max:.1}"
    );
    assert!(
        smooth_big * 10 < flat_big,
        "the smooth sphere has far fewer large steps than the faceted one: {smooth_big} vs {flat_big}"
    );
}

/// One unit quad in the `xy` plane (2 m across at the effect's size 2), its front face (counter-
/// clockwise) toward `+z` when `toward_plus_z`, else toward `-z` (the camera). Open: no back.
fn quad(toward_plus_z: bool) -> VfxMesh {
    let positions = [
        [-0.5, -0.5, 0.0],
        [0.5, -0.5, 0.0],
        [0.5, 0.5, 0.0],
        [-0.5, 0.5, 0.0],
    ];
    let indices: &[u32] = if toward_plus_z {
        &[0, 1, 2, 0, 2, 3]
    } else {
        &[0, 2, 1, 0, 3, 2]
    };
    VfxMesh::from_triangles(&positions, indices).expect("quad")
}

/// A sun along `z` (world): `-1` sits behind the camera (lights the side the camera sees).
fn sun_z(z: f32) -> VfxLighting {
    VfxLighting {
        sun_direction: [0.0, 0.0, z],
        sun_color: [1.0, 1.0, 1.0],
        ambient: 0.2,
        exposure: 1.0,
    }
}

/// Mean luma and pixel count of the covered pixels.
fn mean_luma(frame: &[u8], backdrop: &[u8]) -> (f64, usize) {
    let (luma, cover) = luma_and_cover(frame, backdrop);
    let n = cover.iter().filter(|c| **c).count();
    let sum: f64 = luma.iter().zip(&cover).filter(|(_, c)| **c).map(|(l, _)| l).sum();
    (if n == 0 { 0.0 } else { sum / n as f64 }, n)
}

#[test]
fn an_open_lit_mesh_seen_from_behind_is_shaded_by_the_sun() {
    let backdrop = run(None, Vec::new());
    let shade = |toward_plus_z: bool, sun: f32| {
        run_with(
            Some(effect_lit(r#"Some("leaf")"#, true)),
            vec![("leaf", quad(toward_plus_z))],
            Some(sun_z(sun)),
        )
        .0
    };
    // The camera sits at -z looking along +z: a quad facing +z shows it its back face.
    let back_lit = shade(true, -1.0);
    let back_dark = shade(true, 1.0);
    let front_lit = shade(false, -1.0);
    let (back_lit_luma, back_n) = mean_luma(&back_lit.pixels, &backdrop.pixels);
    let (back_dark_luma, dark_n) = mean_luma(&back_dark.pixels, &backdrop.pixels);
    let (front_lit_luma, front_n) = mean_luma(&front_lit.pixels, &backdrop.pixels);
    println!(
        "back face: sun at the camera {back_lit_luma:.1} ({back_n} px), sun behind {back_dark_luma:.1} \
         ({dark_n} px); front face, sun at the camera {front_lit_luma:.1} ({front_n} px)"
    );
    assert!(front_n > 200, "the quad's front face is visible: {front_n} px");
    assert!(
        back_n > 200 && dark_n > 200,
        "a lit open mesh seen from behind is drawn, not culled: {back_n} / {dark_n} px"
    );
    // The back face is shaded with the flipped normal: lit by a sun on the camera's side ...
    assert!(
        back_lit_luma > 180.0,
        "the back face under a sun on its side is lit, not black: luma {back_lit_luma:.1}"
    );
    // ... and only by the ambient with the sun behind the quad.
    assert!(
        back_lit_luma - back_dark_luma > 80.0,
        "the sun's side decides the back face's light: {back_lit_luma:.1} vs {back_dark_luma:.1}"
    );
    // Two-sided: the back face seen from its side looks like the front face seen from its side.
    assert!(
        (back_lit_luma - front_lit_luma).abs() < 2.0 && back_n.abs_diff(front_n) < back_n / 20,
        "back face {back_lit_luma:.1} ({back_n} px) vs front face {front_lit_luma:.1} ({front_n} px)"
    );
}

/// [`effect`]'s particle profile with room for 10,000 mesh-asset instances.
fn big_profile() -> VfxProfile {
    VfxProfile {
        particle_capacity: 16_384,
        ..profile()
    }
}

/// Plays `def` with `meshes` registered under `profile` for a few frames; returns the last frame,
/// the mesh draws and the cube draw.
fn run_draws(
    def: VfxSystemDef,
    meshes: Vec<(&str, VfxMesh)>,
    profile: VfxProfile,
) -> (Vec<u8>, u32, Vec<RenderMeshDraw>, Option<CubeDraw>) {
    let mut library = VfxLibrary::new();
    for (name, mesh) in meshes {
        library.add_mesh(name, mesh);
    }
    let name = def.name.clone();
    library.add(def).expect("valid effect");
    let mut scene = VfxScene::new(library);
    scene.spawn(&name, AT, Vec3::Z, 3).expect("spawned");
    let camera = VfxCamera::looking_at(AT + Vec3::new(0.0, 0.0, -6.0), AT);
    let mut harness = VfxHarness::new(device(), profile).expect("harness");
    let mut last = None;
    for _ in 0..FRAMES {
        scene.update(
            DT,
            &LodInput {
                camera_pos: camera.eye,
            },
            profile.particle_capacity,
        );
        scene.upload(harness.gpu());
        last = Some(harness.render(device(), &camera, W, H, DT).expect("frame"));
    }
    let frame = last.expect("frames ran");
    let gpu = harness.gpu();
    (
        frame.pixels,
        frame.counters[2],
        gpu.read_render_mesh_draws(),
        gpu.read_cube_draw(),
    )
}

#[test]
fn a_cube_emitter_next_to_ten_thousand_mesh_instances_draws_only_its_own() {
    let def = VfxSystemDef::from_ron(&format!(
        "(version: {VFX_FORMAT_VERSION}, name: \"crowd\", system: (budget: 12000), emitters: [{}, {}])",
        emitter_ron("cubes", 2, "None"),
        emitter_ron("tetras", 10_000, r#"Some("tetra")"#),
    ))
    .expect("crowd effect parses");
    let (_, mesh_particles, draws, cube) = run_draws(def, vec![("tetra", tetrahedron())], big_profile());
    let summary: Vec<(&str, u32, u32)> = draws
        .iter()
        .map(|d| (d.mesh.as_str(), d.indices, d.instances))
        .collect();
    println!("mesh particles {mesh_particles}, mesh draws {summary:?}, cube draw {cube:?}");
    assert_eq!(mesh_particles, 10_002, "2 cubes and 10,000 tetrahedra simulate");
    assert_eq!(summary, vec![("tetra", 12, 10_000)]);
    let cube = cube.expect("the cube draw reads back");
    assert_eq!(
        (cube.vertices, cube.instances),
        (36, 2),
        "the cube draw covers only the 2 cubes, not the whole mesh list ({cube:?})"
    );
}

#[test]
fn the_bucketed_cube_draws_the_same_pixels_as_the_cube_pass() {
    // The control: cubes only, no registered mesh, so the cube pass walks the mesh list.
    let cubes = VfxSystemDef::from_ron(&format!(
        "(version: {VFX_FORMAT_VERSION}, name: \"cubes\", emitters: [{}])",
        emitter_ron("cubes", 3, "None"),
    ))
    .expect("cubes parse");
    // The same cubes next to fully transparent tetrahedra (premultiplied alpha 0 leaves every
    // pixel as it was), so the cube draws from its bucket. (Zero-size tetrahedra are no control:
    // lavapipe lights a pixel for some of their degenerate triangles.)
    let tetra = emitter_ron("tetras", 40, r#"Some("tetra")"#).replace(
        r##"color: [(t: 0.0, color: "#ffffff")]"##,
        r##"color: [(t: 0.0, color: "#ffffff00")]"##,
    );
    assert!(tetra.contains("#ffffff00"));
    let both = VfxSystemDef::from_ron(&format!(
        "(version: {VFX_FORMAT_VERSION}, name: \"cubes\", emitters: [{}, {tetra}])",
        emitter_ron("cubes", 3, "None"),
    ))
    .expect("cubes and tetrahedra parse");
    let (control, _, _, control_draw) = run_draws(cubes, Vec::new(), profile());
    let (bucketed, n, _, bucketed_draw) = run_draws(both, vec![("tetra", tetrahedron())], profile());
    println!("cube draws: control {control_draw:?}, bucketed {bucketed_draw:?}");
    assert_eq!(n, 43);
    assert_eq!(
        bucketed_draw.map(|d| (d.instances, d.bucketed)),
        Some((3, true)),
        "the cube draws its 3 instances from its bucket"
    );
    let differing: Vec<(usize, [u8; 4], [u8; 4])> = control
        .as_chunks::<4>()
        .0
        .iter()
        .zip(bucketed.as_chunks::<4>().0)
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(i, (a, b))| (i, *a, *b))
        .collect();
    for (i, a, b) in differing.iter().take(8) {
        println!(
            "pixel ({}, {}): cube pass {a:?}, bucketed {b:?}",
            i % W as usize,
            i / W as usize
        );
    }
    let differ = differing.len();
    assert_eq!(
        differ, 0,
        "the bucketed cube draw must match the cube pass pixel for pixel ({differ} pixels differ)"
    );
}
