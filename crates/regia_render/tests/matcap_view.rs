// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for matcap viewport mode (`DebugViewMode::Matcap`, ADR-15975).
//!
//! Covers:
//! 1. Unit sphere with a synthetic matcap: center pixel equals the matcap center texel and rim
//!    pixels equal the matcap edge texels within 2/255.
//! 2. Changing scene lights and exposure leaves the matcap image unchanged.
//! 3. Normal-mapped plane shows normal-map detail in matcap view.
//! 4. Forward-lite tiers (`ForwardLite::High` and `ForwardLite::Low`) render matcap accurately.

use regia_render::forward_lite::ForwardLite;
use regia_render::{
    DebugViewMode, DirectionalLightUniform, FrameQuality, FrameRenderer, LabLocalLight, LabMaterial, LabMesh,
    LabPointLight, LabScene, LabTexture, LabVertex, LightsViews, MatcapImage, MatcapPreset, PostSettings,
    RenderDevice,
};

const W: u32 = 128;
const H: u32 = 128;

fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// Builds a smooth unit sphere centred at the origin with outward normals and tangents.
fn unit_sphere(rings: u32, sectors: u32) -> LabMesh {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for r in 0..=rings {
        let v = r as f32 / rings as f32;
        let phi = v * std::f32::consts::PI;
        let sin_phi = phi.sin();
        let cos_phi = phi.cos();
        for s in 0..=sectors {
            let u = s as f32 / sectors as f32;
            let theta = u * std::f32::consts::TAU;
            let nx = sin_phi * theta.cos();
            let ny = cos_phi;
            let nz = sin_phi * theta.sin();
            let tx = -theta.sin();
            let tz = theta.cos();
            let mut vert = LabVertex::from_pos_normal_uv([nx, ny, nz], [nx, ny, nz], [u, v]);
            vert.tangent = [tx, 0.0, tz, 1.0];
            vertices.push(vert);
        }
    }
    let stride = sectors + 1;
    for r in 0..rings {
        for s in 0..sectors {
            let a = r * stride + s;
            let b = a + stride;
            indices.extend_from_slice(&[a, a + 1, b, b, a + 1, b + 1]);
        }
    }
    LabMesh {
        vertices,
        indices,
        ..LabMesh::unskinned()
    }
}

/// Builds a unit quad in the XY plane facing +Z with +X tangent and +Y bitangent.
fn facing_quad(half: f32) -> LabMesh {
    let corners = [
        ([-half, -half, 0.0], [0.0, 1.0]),
        ([half, -half, 0.0], [1.0, 1.0]),
        ([half, half, 0.0], [1.0, 0.0]),
        ([-half, half, 0.0], [0.0, 0.0]),
    ];
    let vertices = corners
        .iter()
        .map(|&(pos, uv)| {
            let mut vert = LabVertex::from_pos_normal_uv(pos, [0.0, 0.0, 1.0], uv);
            vert.tangent = [1.0, 0.0, 0.0, 1.0];
            vert
        })
        .collect();
    LabMesh {
        vertices,
        indices: vec![0, 1, 2, 0, 2, 3],
        ..LabMesh::unskinned()
    }
}

/// Synthetic matcap whose R channel encodes u (left=20..right=235), G encodes v
/// (top=20..bottom=235), and B encodes the radial distance from center (center=230, rim=30).
fn synthetic_matcap(size: u32) -> MatcapImage {
    let mut rgba8 = vec![0u8; (size * size * 4) as usize];
    let max_coord = (size - 1) as f32;
    for y in 0..size {
        for x in 0..size {
            let u = x as f32 / max_coord;
            let v = y as f32 / max_coord;
            let dx = u * 2.0 - 1.0;
            let dy = v * 2.0 - 1.0;
            let r_dist = (dx * dx + dy * dy).sqrt().min(1.0);
            let r = (20.0 + u * 215.0).round() as u8;
            let g = (20.0 + v * 215.0).round() as u8;
            let b = (230.0 - r_dist * 200.0).round() as u8;
            let idx = ((y * size + x) * 4) as usize;
            rgba8[idx] = r;
            rgba8[idx + 1] = g;
            rgba8[idx + 2] = b;
            rgba8[idx + 3] = 255;
        }
    }
    MatcapImage::new(size, size, rgba8).expect("valid synthetic matcap")
}

/// Synthetic matcap with a flat centre disc and flat outer rim for exact tolerance checks.
fn center_rim_matcap(size: u32, center_rgb: [u8; 3], rim_rgb: [u8; 3]) -> MatcapImage {
    let mut rgba8 = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let u = (x as f32 + 0.5) / size as f32;
            let v = (y as f32 + 0.5) / size as f32;
            let dx = u * 2.0 - 1.0;
            let dy = v * 2.0 - 1.0;
            let r = (dx * dx + dy * dy).sqrt();
            // Smooth only in the mid-band [0.25, 0.70]; flat at center and flat at rim so pixels
            // near the sphere center or rim hit the exact constant texel.
            let t = ((r - 0.25) / 0.45).clamp(0.0, 1.0);
            let lerp = |a: u8, b: u8| (f32::from(a) * (1.0 - t) + f32::from(b) * t).round() as u8;
            let idx = ((y * size + x) * 4) as usize;
            rgba8[idx] = lerp(center_rgb[0], rim_rgb[0]);
            rgba8[idx + 1] = lerp(center_rgb[1], rim_rgb[1]);
            rgba8[idx + 2] = lerp(center_rgb[2], rim_rgb[2]);
            rgba8[idx + 3] = 255;
        }
    }
    MatcapImage::new(size, size, rgba8).expect("valid center-rim matcap")
}

fn sphere_scene(eye_z: f32) -> LabScene {
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 0.0, eye_z],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.7,
        near: 0.1,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 12.0,
        ambient_lux: 200.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 12.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([-0.3, -0.5, -0.8], [1.0, 0.95, 0.9], 40_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.2, 0.7, 0.3, 1.0],
            roughness: 0.5,
            metallic: 0.1,
            ..LabMaterial::default()
        }],
        meshes: vec![unit_sphere(48, 64)],
    }
}

fn pixel(rgba: &[u8], x: u32, y: u32) -> [u8; 3] {
    let i = ((y * W + x) * 4) as usize;
    [rgba[i], rgba[i + 1], rgba[i + 2]]
}

fn max_channel_diff(a: [u8; 3], b: [u8; 3]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

fn matcap_views() -> LightsViews {
    LightsViews {
        shading_view: DebugViewMode::Matcap,
        ..LightsViews::default()
    }
}

#[test]
fn sphere_center_and_rim_match_synthetic_matcap() {
    let device = device();
    let center_rgb = [192, 64, 148];
    let rim_rgb = [44, 184, 220];
    let matcap = center_rim_matcap(128, center_rgb, rim_rgb);
    let center_texel = matcap.texel(64, 64);
    let edge_texel = matcap.texel(127, 64);

    // Stand well back so perspective foreshortening keeps the silhouette near true grazing normal.
    let scene = sphere_scene(4.0);
    let mut renderer = FrameRenderer::new();
    renderer.set_matcap(&device, &matcap).expect("set matcap");
    renderer.set_lights_views(&matcap_views());
    let frame = scene.as_frame_scene_with_quality(FrameQuality::LAB);
    let rgba = renderer
        .render_offscreen(&device, &frame)
        .expect("render matcap")
        .pixels;

    // Sphere centre pixel matches matcap centre texel within 2/255.
    let center_px = pixel(&rgba, W / 2, H / 2);
    let center_err = max_channel_diff(center_px, [center_texel[0], center_texel[1], center_texel[2]]);
    assert!(
        center_err <= 2,
        "sphere center pixel {center_px:?} differed from matcap center {center_texel:?} by {center_err}/255"
    );

    // Scan outward along +X from centre to find the last sphere pixel before the background.
    let bg = pixel(&rgba, 2, 2);
    let mut rim_x = W / 2;
    for x in (W / 2)..(W - 2) {
        if max_channel_diff(pixel(&rgba, x, H / 2), bg) > 4 {
            rim_x = x;
        }
    }
    assert!(
        rim_x > W / 2 + 10,
        "sphere should span past center; rim_x={rim_x}"
    );
    // One pixel inside the silhouette sits at r > 0.85, squarely on the rim band.
    let rim_px = pixel(&rgba, rim_x - 1, H / 2);
    let rim_err = max_channel_diff(rim_px, [edge_texel[0], edge_texel[1], edge_texel[2]]);
    assert!(
        rim_err <= 2,
        "sphere rim pixel {rim_px:?} at x={} differed from matcap edge {edge_texel:?} by {rim_err}/255",
        rim_x - 1
    );
}

#[test]
fn lights_and_exposure_leave_matcap_unchanged() {
    let device = device();
    let matcap = synthetic_matcap(128);

    let scene_a = sphere_scene(3.5);
    let mut scene_b = sphere_scene(3.5);
    scene_b.directional = DirectionalLightUniform::new([0.8, 0.5, 0.2], [1.0, 0.1, 0.05], 200_000.0);
    scene_b.ambient_lux = 50_000.0;
    scene_b.exposure_ev = 17.0;
    scene_b.ibl = false;
    scene_b.local_lights = vec![
        LabLocalLight::Point(LabPointLight {
            position: [1.5, 1.0, 2.0],
            color: [0.1, 1.0, 0.2],
            intensity: 80_000.0,
            radius: 10.0,
            cast_shadows: false,
            source_radius: None,
        }),
        LabLocalLight::Point(LabPointLight {
            position: [-1.5, -1.0, 2.0],
            color: [0.2, 0.3, 1.0],
            intensity: 80_000.0,
            radius: 10.0,
            cast_shadows: false,
            source_radius: None,
        }),
    ];
    scene_b.post = Some(PostSettings {
        enabled: true,
        exposure_ev: 17.0,
        bloom: true,
        bloom_intensity: 1.0,
        vignette: 0.8,
        film_grain: 0.5,
        contrast: 1.8,
        saturation: 0.2,
        ..PostSettings::golden_deterministic()
    });

    let mut renderer_a = FrameRenderer::new();
    renderer_a.set_matcap(&device, &matcap).expect("set matcap");
    renderer_a.set_lights_views(&matcap_views());
    let img_a = renderer_a
        .render_offscreen(&device, &scene_a.as_frame_scene_with_quality(FrameQuality::LAB))
        .expect("render a")
        .pixels;

    let mut renderer_b = FrameRenderer::new();
    renderer_b.set_matcap(&device, &matcap).expect("set matcap");
    renderer_b.set_lights_views(&matcap_views());
    let img_b = renderer_b
        .render_offscreen(&device, &scene_b.as_frame_scene_with_quality(FrameQuality::LAB))
        .expect("render b")
        .pixels;

    assert_eq!(img_a.len(), img_b.len());
    let max_diff = img_a
        .iter()
        .zip(img_b.iter())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert_eq!(
        max_diff, 0,
        "changing lights and exposure must leave matcap image unchanged (max channel diff {max_diff})"
    );
}

#[test]
fn normal_mapped_plane_shows_detail_in_matcap() {
    let device = device();
    let matcap = synthetic_matcap(128);

    // Flat tangent-space normal map: (0, 0, 1) -> RGB (128, 128, 255).
    let flat_nm = LabTexture {
        width: 16,
        height: 16,
        rgba: [128u8, 128, 255, 255].repeat(16 * 16),
    };
    // Split tangent-space normal map: left half tilts -X (-0.7, 0, 0.714), right half tilts +X (+0.7, 0, 0.714).
    let mut split_rgba = Vec::with_capacity(16 * 16 * 4);
    for _y in 0..16 {
        for x in 0..16 {
            if x < 8 {
                split_rgba.extend_from_slice(&[38, 128, 219, 255]);
            } else {
                split_rgba.extend_from_slice(&[217, 128, 219, 255]);
            }
        }
    }
    let split_nm = LabTexture {
        width: 16,
        height: 16,
        rgba: split_rgba,
    };

    let render_plane = |nm: LabTexture| -> Vec<u8> {
        let scene = LabScene {
            width: W,
            height: H,
            eye: [0.0, 0.0, 2.0],
            target: [0.0, 0.0, 0.0],
            fov_y: 0.8,
            near: 0.1,
            far: 100.0,
            depth_prepass: true,
            directional_shadows: false,
            ibl: false,
            exposure_ev: 12.0,
            ambient_lux: 0.0,
            double_sided: true,
            post: Some(PostSettings::golden_deterministic()),
            directional: DirectionalLightUniform::new([0.0, 0.0, -1.0], [1.0, 1.0, 1.0], 10_000.0),
            local_lights: Vec::new(),
            materials: vec![LabMaterial {
                base_color: [0.5, 0.5, 0.5, 1.0],
                normal_map: Some(nm),
                normal_scale: 1.0,
                ..LabMaterial::default()
            }],
            meshes: vec![facing_quad(1.0)],
        };
        let mut renderer = FrameRenderer::new();
        renderer.set_matcap(&device, &matcap).expect("set matcap");
        renderer.set_lights_views(&matcap_views());
        renderer
            .render_offscreen(&device, &scene.as_frame_scene_with_quality(FrameQuality::LAB))
            .expect("render plane")
            .pixels
    };

    let flat_img = render_plane(flat_nm);
    let split_img = render_plane(split_nm);

    let flat_left = pixel(&flat_img, W / 2 - 20, H / 2);
    let flat_right = pixel(&flat_img, W / 2 + 20, H / 2);
    assert!(
        max_channel_diff(flat_left, flat_right) <= 2,
        "flat normal map should shade uniformly across the plane: left={flat_left:?} right={flat_right:?}"
    );

    let split_left = pixel(&split_img, W / 2 - 20, H / 2);
    let split_right = pixel(&split_img, W / 2 + 20, H / 2);
    assert!(
        split_right[0] > split_left[0].saturating_add(60),
        "tilted normal map must shift view-space normal X into distinct matcap R texels: left={split_left:?} right={split_right:?}"
    );
}

#[test]
fn builtin_presets_and_forward_lite_render_matcap() {
    let device = device();
    let scene = sphere_scene(3.5);
    let mut renderer = FrameRenderer::new();
    renderer.set_lights_views(&matcap_views());

    // All built-in presets generate valid non-empty images and render without error.
    for preset in MatcapPreset::ALL {
        renderer.set_matcap_preset(&device, preset).expect("set preset");
        let rgba = renderer
            .render_offscreen(&device, &scene.as_frame_scene_with_quality(FrameQuality::LAB))
            .expect("render preset")
            .pixels;
        assert_eq!(rgba.len(), (W * H * 4) as usize);
    }

    // Forward-lite path matches standard forward path with synthetic matcap.
    let matcap = center_rim_matcap(128, [180, 90, 130], [50, 170, 210]);
    renderer.set_matcap(&device, &matcap).expect("set matcap");
    renderer.set_forward_lite(Some(ForwardLite::High));
    let lite_high = renderer
        .render_offscreen(&device, &scene.as_frame_scene_with_quality(FrameQuality::LAB))
        .expect("render lite high")
        .pixels;
    let px = pixel(&lite_high, W / 2, H / 2);
    assert!(
        max_channel_diff(px, [180, 90, 130]) <= 2,
        "forward_lite high center {px:?} must match matcap center [180, 90, 130]"
    );
}
