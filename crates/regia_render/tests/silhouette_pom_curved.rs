// SPDX-License-Identifier: MPL-2.0
//! GPU image tests for flat and curved silhouette POM (ADR-16683, ADR-16822).
//!
//! Exercises:
//! 1. Byte-identical Part A output when `CURVATURE` is absent, even after the curved pipeline has
//!    been compiled on the same renderer.
//! 2. Flat silhouette edge clipping (discard when the marched UV leaves `[0, 1]`).
//! 3. Beach rock scene: flat vs curved silhouette POM edge error against a high-poly displaced
//!    reference mesh.
//! 4. Depth-offset shadow landing on the displaced surface.

use std::f32::consts::{PI, TAU};
use std::sync::Arc;

use regia_core::glam::Vec3;
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, FrameScene, HardSurfaceFactors, LabMaterial,
    LabMesh, LabScene, LabTexture, LabVertex, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset,
    SsaoMode,
};

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

fn identity() -> [[f32; 4]; 4] {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn solid_height_texture(width: u32, height: u32, r: u8, g: u8) -> LabTexture {
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..(width * height) {
        rgba.extend_from_slice(&[r, g, 0, 255]);
    }
    LabTexture { width, height, rgba }
}

/// Deterministic bumpy beach-rock heightfield in `[0, 1]`: valleys down to ~0.25, ridges up to 1.0.
fn rock_height(u: f32, v: f32) -> f32 {
    let a = (u * TAU * 4.0).sin() * (v * PI * 5.0).cos();
    let b = (u * TAU * 7.0 + 1.1).cos() * (v * PI * 9.0 + 0.7).sin();
    let combined = 0.5 + 0.32 * a + 0.18 * b;
    (0.22 + 0.78 * combined.clamp(0.0, 1.0)).clamp(0.0, 1.0)
}

fn rock_height_texture(size: u32) -> LabTexture {
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        let v = (y as f32 + 0.5) / size as f32;
        for x in 0..size {
            let u = (x as f32 + 0.5) / size as f32;
            let h = (rock_height(u, v) * 255.0).round().clamp(0.0, 255.0) as u8;
            rgba.extend_from_slice(&[h, 255, 0, 255]);
        }
    }
    LabTexture {
        width: size,
        height: size,
        rgba,
    }
}

/// Builds a UV sphere of `radius` metres. When `displace_scale > 0`, vertices are displaced
/// radially inward by `(1 - rock_height(u, v)) * displace_scale` for the high-poly reference.
fn beach_rock_sphere(
    radius: f32,
    rings: usize,
    sectors: usize,
    displace_scale: f32,
) -> (Vec<LabVertex>, Vec<u32>, Vec<[f32; 2]>) {
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut uvs = Vec::new();
    let mut tangents = Vec::new();
    let mut indices = Vec::new();

    for r in 0..=rings {
        let v = r as f32 / rings as f32;
        let theta = 0.04 + v * (PI - 0.08);
        let (st, ct) = theta.sin_cos();
        for s in 0..=sectors {
            let u = s as f32 / sectors as f32;
            let phi = u * TAU;
            let (sp, cp) = phi.sin_cos();
            let dir = [st * cp, ct, st * sp];
            let rad = if displace_scale > 0.0 {
                radius - (1.0 - rock_height(u, v)) * displace_scale
            } else {
                radius
            };
            positions.push([dir[0] * rad, dir[1] * rad, dir[2] * rad]);
            normals.push(dir);
            uvs.push([u, v]);
            tangents.push([-sp, 0.0, cp, 1.0]);
        }
    }
    let stride = sectors + 1;
    for r in 0..rings {
        for s in 0..sectors {
            let a = (r * stride + s) as u32;
            let b = ((r + 1) * stride + s) as u32;
            let c = ((r + 1) * stride + s + 1) as u32;
            let d = (r * stride + s + 1) as u32;
            // Counter-clockwise seen from outside: the pipelines cull back faces.
            indices.extend_from_slice(&[a, c, b, a, d, c]);
        }
    }
    let curvatures = regia_asset::compute_vertex_curvatures(&positions, &normals, &tangents, &indices);
    let vertices: Vec<LabVertex> = (0..positions.len())
        .map(|i| LabVertex {
            position: positions[i],
            normal: normals[i],
            uv: uvs[i],
            tangent: tangents[i],
            color: [1.0; 4],
            joints: [0; 4],
            weights: [0.0; 4],
        })
        .collect();
    (vertices, indices, curvatures)
}

fn pom_quality(silhouette_on: bool) -> FrameQuality {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    q.screen_space_gi = false;
    q.ssr = false;
    q.ssao = SsaoMode::Off;
    q.reflection_probes = false;
    q.volumetric_fog = false;
    q.volumetric_clouds = false;
    q.physical_atmosphere = false;
    q.taau = false;
    q.gpu_driven = false;
    q.silhouette_pom = silhouette_on;
    q
}

fn rock_material(scale: f32, opt_in: bool) -> LabMaterial {
    LabMaterial {
        base_color: [0.65, 0.58, 0.50, 1.0],
        roughness: 0.85,
        height_map: Some(rock_height_texture(64)),
        hard_surface: HardSurfaceFactors {
            pom_scale: scale,
            pom_min_steps: 8.0,
            pom_max_steps: 16.0,
            pom_fade_start: 12.0,
            pom_fade_end: 24.0,
            pom_opt_in: opt_in,
            pom_clip_mask: false,
            ..HardSurfaceFactors::OFF
        },
        ..LabMaterial::default()
    }
}

fn count_foreground_pixels(pixels: &[u8]) -> usize {
    let (chunks, _) = pixels.as_chunks::<4>();
    // Background clears to dark/sky; foreground rock has warm non-background luminance.
    let bg = chunks[0];
    chunks
        .iter()
        .filter(|px| {
            let dr = (i32::from(px[0]) - i32::from(bg[0])).abs();
            let dg = (i32::from(px[1]) - i32::from(bg[1])).abs();
            let db = (i32::from(px[2]) - i32::from(bg[2])).abs();
            dr + dg + db > 18
        })
        .count()
}

fn foreground_mask(pixels: &[u8]) -> Vec<bool> {
    let (chunks, _) = pixels.as_chunks::<4>();
    let bg = chunks[0];
    chunks
        .iter()
        .map(|px| {
            let dr = (i32::from(px[0]) - i32::from(bg[0])).abs();
            let dg = (i32::from(px[1]) - i32::from(bg[1])).abs();
            let db = (i32::from(px[2]) - i32::from(bg[2])).abs();
            dr + dg + db > 18
        })
        .collect()
}

fn silhouette_mismatch_count(a: &[bool], b: &[bool]) -> usize {
    a.iter().zip(b.iter()).filter(|(x, y)| x != y).count()
}

/// The rock's triangles face outward. Wound the other way, the near side is culled and the image
/// tests below compare the inside of the far side.
#[test]
fn the_beach_rock_faces_outward() {
    for displace_scale in [0.0, 0.07] {
        let (vertices, indices, _) = beach_rock_sphere(0.5, 18, 28, displace_scale);
        let (triangles, rest) = indices.as_chunks::<3>();
        assert!(rest.is_empty());
        assert_eq!(triangles.len(), 18 * 28 * 2);
        for tri in triangles {
            let [a, b, c] = tri.map(|i| Vec3::from_array(vertices[i as usize].position));
            let facing = (b - a).cross(c - a).dot(a + b + c);
            assert!(facing > 0.0, "triangle {tri:?} faces inward ({facing})");
        }
    }
}

/// ADR-16822 item 7: when `CURVATURE` is absent, the Part A flat silhouette POM path runs
/// unchanged and produces byte-identical pixels even after the curved pipeline is compiled in.
#[test]
fn part_a_without_curvature_is_byte_identical_with_curved_feature_compiled() {
    let _gpu = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let dev = device();

    let (quad_v, quad_i) = regia_render::box_mesh([0.5, 0.5, 0.5]);
    let mat = LabMaterial {
        base_color: [0.7, 0.65, 0.6, 1.0],
        height_map: Some(solid_height_texture(16, 16, 0, 255)),
        hard_surface: HardSurfaceFactors {
            pom_scale: 0.06,
            pom_min_steps: 8.0,
            pom_max_steps: 16.0,
            pom_fade_start: 12.0,
            pom_fade_end: 24.0,
            pom_opt_in: false,
            pom_clip_mask: false,
            ..HardSurfaceFactors::OFF
        },
        ..LabMaterial::default()
    };

    let lab = LabScene {
        width: 96,
        height: 96,
        eye: [1.1, 0.9, 1.8],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.85,
        near: 0.1,
        far: 50.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 14.5,
        ambient_lux: 20_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([-0.4, -0.7, -0.5], [1.0, 1.0, 1.0], 80_000.0),
        local_lights: Vec::new(),
        materials: vec![mat],
        meshes: vec![LabMesh {
            vertices: quad_v,
            indices: quad_i,
            material: 0,
            model: identity(),
            ..LabMesh::unskinned()
        }],
    };
    let frame_a = lab.as_frame_scene_with_quality(pom_quality(true));

    // Fresh renderer: curved pipeline never compiled.
    let mut clean_renderer = FrameRenderer::new();
    let img_clean = clean_renderer
        .render_offscreen(&dev, &frame_a)
        .expect("clean part A");

    // Second renderer: warm curved pipeline on a curved sphere first, then render Part A with no attribute.
    let (sphere_v, sphere_i, sphere_curv) = beach_rock_sphere(0.5, 10, 16, 0.0);
    let curved_lab = LabScene {
        meshes: vec![LabMesh {
            vertices: sphere_v,
            indices: sphere_i,
            material: 0,
            model: identity(),
            ..LabMesh::unskinned()
        }],
        materials: vec![rock_material(0.05, false)],
        ..lab.clone()
    };
    let curved_frame = curved_lab.as_frame_scene_with_quality(pom_quality(true));
    let mut warm_renderer = FrameRenderer::new();
    let curved_key = curved_frame.meshes[0].mesh_key;
    warm_renderer.set_mesh_curvature(curved_key, Some(Arc::new(sphere_curv)));
    warm_renderer
        .render_offscreen(&dev, &curved_frame)
        .expect("curved warm");
    warm_renderer.set_mesh_curvature(curved_key, None);

    let img_after_curved = warm_renderer
        .render_offscreen(&dev, &frame_a)
        .expect("part A after curved");

    assert_eq!(
        img_clean.pixels, img_after_curved.pixels,
        "Part A output with no CURVATURE attribute must be byte-identical after compiling curved pipelines"
    );
}

/// Part A item 2: flat silhouette clipping discards pixels whose marched UV leaves `[0, 1]`.
#[test]
fn flat_silhouette_edge_discards_outside_uv_bounds() {
    let _gpu = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let dev = device();

    let (box_v, box_i) = regia_render::box_mesh([0.5, 0.5, 0.5]);
    let mat = LabMaterial {
        base_color: [0.85, 0.75, 0.65, 1.0],
        // Uniform recessed height 0.0 forces UV travel to exit `[0, 1]` near the silhouette edges.
        height_map: Some(solid_height_texture(16, 16, 0, 255)),
        hard_surface: HardSurfaceFactors {
            pom_scale: 0.14,
            pom_min_steps: 8.0,
            pom_max_steps: 16.0,
            pom_fade_start: 12.0,
            pom_fade_end: 24.0,
            pom_opt_in: false,
            pom_clip_mask: false,
            ..HardSurfaceFactors::OFF
        },
        ..LabMaterial::default()
    };

    let lab = LabScene {
        width: 128,
        height: 128,
        eye: [1.1, 0.7, 1.6],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.85,
        near: 0.1,
        far: 50.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 14.5,
        ambient_lux: 20_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([-0.3, -0.8, -0.5], [1.0, 1.0, 1.0], 80_000.0),
        local_lights: Vec::new(),
        materials: vec![mat],
        meshes: vec![LabMesh {
            vertices: box_v,
            indices: box_i,
            material: 0,
            model: identity(),
            ..LabMesh::unskinned()
        }],
    };

    let mut renderer = FrameRenderer::new();
    let off = renderer
        .render_offscreen(&dev, &lab.as_frame_scene_with_quality(pom_quality(false)))
        .expect("flat OFF");
    let on = renderer
        .render_offscreen(&dev, &lab.as_frame_scene_with_quality(pom_quality(true)))
        .expect("flat ON");

    let fg_off = count_foreground_pixels(&off.pixels);
    let fg_on = count_foreground_pixels(&on.pixels);
    assert!(
        fg_on < fg_off,
        "flat silhouette discard must shrink covered box pixels near UV bounds: off={fg_off}, on={fg_on}"
    );
}

/// Part B beach rock scene: curved silhouette POM tracks the high-poly displaced rock silhouette
/// with lower silhouette edge error than flat silhouette POM.
#[test]
fn curved_beach_rock_silhouette_reduces_edge_error_vs_displaced_reference() {
    let _gpu = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let dev = device();

    let radius = 0.5_f32;
    let scale = 0.07_f32;
    let (low_v, low_i, low_curv) = beach_rock_sphere(radius, 18, 28, 0.0);
    let (ref_v, ref_i, _) = beach_rock_sphere(radius, 64, 96, scale);

    let base_scene = |vertices: Vec<LabVertex>, indices: Vec<u32>, mat: LabMaterial| LabScene {
        width: 160,
        height: 160,
        eye: [0.0, 0.15, 1.55],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.85,
        near: 0.1,
        far: 50.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 14.5,
        ambient_lux: 25_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([-0.3, -0.6, -0.7], [1.0, 1.0, 1.0], 80_000.0),
        local_lights: Vec::new(),
        materials: vec![mat],
        meshes: vec![LabMesh {
            vertices,
            indices,
            material: 0,
            model: identity(),
            ..LabMesh::unskinned()
        }],
    };

    let ref_scene = base_scene(ref_v, ref_i, rock_material(0.0, false));
    let pom_scene = base_scene(low_v, low_i, rock_material(scale, false));

    let mut renderer = FrameRenderer::new();
    let ref_img = renderer
        .render_offscreen(&dev, &ref_scene.as_frame_scene_with_quality(pom_quality(false)))
        .expect("high-poly reference");

    let flat_frame = pom_scene.as_frame_scene_with_quality(pom_quality(true));
    let mesh_key = flat_frame.meshes[0].mesh_key;
    renderer.set_mesh_curvature(mesh_key, None);
    let flat_img = renderer.render_offscreen(&dev, &flat_frame).expect("flat POM");

    renderer.set_mesh_curvature(mesh_key, Some(Arc::new(low_curv)));
    let curved_img = renderer.render_offscreen(&dev, &flat_frame).expect("curved POM");

    let ref_mask = foreground_mask(&ref_img.pixels);
    let flat_mask = foreground_mask(&flat_img.pixels);
    let curved_mask = foreground_mask(&curved_img.pixels);

    let flat_err = silhouette_mismatch_count(&flat_mask, &ref_mask);
    let curved_err = silhouette_mismatch_count(&curved_mask, &ref_mask);
    assert!(
        curved_err < flat_err,
        "curved beach-rock silhouette error ({curved_err} px) must be lower than flat ({flat_err} px)"
    );
}

/// Meshes share vertex buffers, and the curvature stream is a buffer of its own: a mesh uploaded
/// behind another one has to read the same curvature as a mesh that was uploaded alone.
#[test]
fn a_curved_silhouette_does_not_depend_on_meshes_uploaded_before_it() {
    let _gpu = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let dev = device();
    let scale = 0.07_f32;
    let scene = |vertices: Vec<LabVertex>, indices: Vec<u32>| LabScene {
        width: 128,
        height: 128,
        eye: [0.0, 0.15, 1.55],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.85,
        near: 0.1,
        far: 50.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 14.5,
        ambient_lux: 25_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([-0.3, -0.6, -0.7], [1.0, 1.0, 1.0], 80_000.0),
        local_lights: Vec::new(),
        materials: vec![rock_material(scale, false)],
        meshes: vec![LabMesh {
            vertices,
            indices,
            material: 0,
            model: identity(),
            ..LabMesh::unskinned()
        }],
    };
    // More vertices than the rock: a smaller offset reads a neighbor's curvature, which on a sphere
    // is nearly the same number.
    let (other_v, other_i, _) = beach_rock_sphere(0.3, 64, 96, 0.0);
    let (rock_v, rock_i, curvature) = beach_rock_sphere(0.5, 18, 28, 0.0);
    assert!(other_v.len() > rock_v.len(), "the offset passes the stream's end");
    let (other, rock) = (scene(other_v, other_i), scene(rock_v, rock_i));
    let other = other.as_frame_scene_with_quality(pom_quality(true));
    let rock = rock.as_frame_scene_with_quality(pom_quality(true));
    let curvature = Arc::new(curvature);
    // The second frame of a renderer whose first frame drew `before`.
    let after = |before: &FrameScene<'_>, stream: Option<&Arc<Vec<[f32; 2]>>>| {
        let mut renderer = FrameRenderer::new();
        renderer.set_mesh_curvature(rock.meshes[0].mesh_key, stream.cloned());
        renderer.render_offscreen(&dev, before).expect("first frame");
        let image = renderer.render_offscreen(&dev, &rock).expect("rock");
        foreground_mask(&image.pixels)
    };
    let alone = after(&rock, Some(&curvature));
    let flat = after(&rock, None);
    assert!(
        silhouette_mismatch_count(&alone, &flat) > 0,
        "the curvature stream moves this silhouette"
    );
    assert_eq!(
        silhouette_mismatch_count(&after(&other, Some(&curvature)), &alone),
        0,
        "the rock behind another mesh in the vertex arena keeps its curved silhouette"
    );
}

/// A still camera on Desktop High keeps last frame's screen-space passes while the frame's key
/// holds. Turning silhouette POM on, adding a curvature stream, replacing it and removing it each
/// change the picture without changing a mesh, material or object key, so each has to miss.
#[test]
fn a_held_view_misses_when_the_silhouette_or_its_curvature_changes() {
    let _gpu = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let dev = device();
    let (vertices, indices, curvatures) = beach_rock_sphere(0.5, 10, 16, 0.0);
    let lab = LabScene {
        width: 96,
        height: 96,
        eye: [0.0, 0.15, 1.55],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.85,
        near: 0.1,
        far: 50.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 14.5,
        ambient_lux: 25_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([-0.3, -0.6, -0.7], [1.0, 1.0, 1.0], 80_000.0),
        local_lights: Vec::new(),
        materials: vec![rock_material(0.07, false)],
        meshes: vec![LabMesh {
            vertices,
            indices,
            material: 0,
            model: identity(),
            ..LabMesh::unskinned()
        }],
    };
    let held_quality = |silhouette_on: bool| {
        let mut q = pom_quality(silhouette_on);
        q.screen_space_gi = true;
        assert!(q.reuse_static_screen(), "Desktop High holds a still view");
        q
    };
    // Screen-space passes run, and so can be held, only on a linear HDR frame.
    let post = PostSettings {
        auto_exposure: false,
        exposure_ev: 14.5,
        bloom: false,
        taa: false,
        ..PostSettings::golden_deterministic()
    };
    let mut off = lab.as_frame_scene_with_quality(held_quality(false));
    off.post = Some(&post);
    let mut on = lab.as_frame_scene_with_quality(held_quality(true));
    on.post = Some(&post);
    let key = on.meshes[0].mesh_key;
    let doubled: Vec<[f32; 2]> = curvatures.iter().map(|k| [k[0] * 2.0, k[1] * 2.0]).collect();

    let mut renderer = FrameRenderer::new();
    let held = |renderer: &mut FrameRenderer, frame: &FrameScene<'_>, what: &str| {
        renderer.render_offscreen(&dev, frame).expect(what);
        renderer.screen_reuse_report().held_frames
    };
    // Probes that have just seen the scene keep the key moving for a few frames.
    let settle = |renderer: &mut FrameRenderer, frame: &FrameScene<'_>, what: &str| {
        assert!(
            (0..24).any(|_| held(renderer, frame, what) > 0),
            "an unchanged view never held: {what}"
        );
    };
    settle(&mut renderer, &off, "geometric");
    assert_eq!(held(&mut renderer, &on, "flat"), 0, "the march was turned on");
    settle(&mut renderer, &on, "flat");
    renderer.set_mesh_curvature(key, Some(Arc::new(curvatures)));
    assert_eq!(
        held(&mut renderer, &on, "curved"),
        0,
        "a curvature stream was added"
    );
    settle(&mut renderer, &on, "curved");
    renderer.set_mesh_curvature(key, Some(Arc::new(doubled)));
    assert_eq!(
        held(&mut renderer, &on, "replaced"),
        0,
        "the curvature stream was replaced"
    );
    settle(&mut renderer, &on, "replaced");
    renderer.set_mesh_curvature(key, None);
    assert_eq!(
        held(&mut renderer, &on, "removed"),
        0,
        "the curvature stream was removed"
    );
}

/// Part A item 3 / depth-offset shadow: directional shadow shifts onto the displaced surface.
#[test]
fn depth_offset_shadow_matches_displaced_surface() {
    let _gpu = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let dev = device();

    let (ground_v, ground_i) = regia_render::box_mesh([1.5, 0.05, 1.5]);
    let (caster_v, caster_i) = regia_render::box_mesh([0.25, 0.5, 0.25]);

    let ground_mat = LabMaterial {
        base_color: [0.75, 0.72, 0.68, 1.0],
        height_map: Some(solid_height_texture(16, 16, 0, 255)),
        hard_surface: HardSurfaceFactors {
            pom_scale: 0.12,
            pom_min_steps: 8.0,
            pom_max_steps: 16.0,
            pom_fade_start: 12.0,
            pom_fade_end: 24.0,
            pom_opt_in: false,
            pom_clip_mask: false,
            ..HardSurfaceFactors::OFF
        },
        ..LabMaterial::default()
    };
    let caster_mat = LabMaterial::default();

    let caster_model = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [-0.35, 0.55, 0.0, 1.0],
    ];
    let lab = LabScene {
        width: 128,
        height: 128,
        eye: [0.0, 1.8, 2.2],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.85,
        near: 0.1,
        far: 50.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 14.5,
        ambient_lux: 5_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.65, -0.75, 0.0], [1.0, 1.0, 1.0], 100_000.0),
        local_lights: Vec::new(),
        materials: vec![ground_mat, caster_mat],
        meshes: vec![
            LabMesh {
                vertices: ground_v,
                indices: ground_i,
                material: 0,
                model: identity(),
                ..LabMesh::unskinned()
            },
            LabMesh {
                vertices: caster_v,
                indices: caster_i,
                material: 1,
                model: caster_model,
                ..LabMesh::unskinned()
            },
        ],
    };

    let mut renderer = FrameRenderer::new();
    let off = renderer
        .render_offscreen(&dev, &lab.as_frame_scene_with_quality(pom_quality(false)))
        .expect("shadow OFF");
    let on = renderer
        .render_offscreen(&dev, &lab.as_frame_scene_with_quality(pom_quality(true)))
        .expect("shadow ON");

    let (off_px, _) = off.pixels.as_chunks::<4>();
    let (on_px, _) = on.pixels.as_chunks::<4>();
    let moved_pixels = off_px
        .iter()
        .zip(on_px.iter())
        .filter(|(a, b)| {
            (i32::from(a[0]) - i32::from(b[0])).abs()
                + (i32::from(a[1]) - i32::from(b[1])).abs()
                + (i32::from(a[2]) - i32::from(b[2])).abs()
                > 12
        })
        .count();
    assert!(
        moved_pixels > 20,
        "displaced depth and shadow sampling must move the shadow edge across the recessed surface (moved={moved_pixels})"
    );
}
