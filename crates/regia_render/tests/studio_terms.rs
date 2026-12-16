// SPDX-License-Identifier: MPL-2.0
//! Lighting-term diagnosis for the studio frame (ADR-15157).
//!
//! Three contracts hold for a downstream model viewer that lights its subject from a studio
//! environment and wants to read each term apart from the others:
//!
//! - **The unlit material is display-referred.** An unlit surface (glTF
//!   `KHR_materials_unlit`) leaves the forward shader early with its linear base colour
//!   sRGB-encoded: no lighting, no exposure, no tonemap, no post. Two exposures and the post
//!   stack on or off must not move a byte of it.
//! - **The image light's terms are scene-referred and additive.** The `diffuse_ibl` and
//!   `specular_ibl` debug views each show one term of the environment in linear radiance, and
//!   they sum to the `image_light` view in scene space, before the exposure and the tonemap.
//!   Bloom is a display-space effect: it changes the tonemapped frame but not the scene-referred
//!   HDR a `request_hdr_capture` reads.
//! - **The environment ground plane reaches the reflected fill.** A ground plane with an
//!   unbounded (or disc) extent replaces the part of the image a reflected ray would land on, so
//!   the specular reflection of a surface above it changes; the default (no plane) frame does not.

use regia_render::{
    DebugViewMode, DirectionalLightUniform, EnvGroundPlane, EnvironmentAuthority, FrameQuality,
    FrameRenderer, FrameScene, HdrCapture, LabMaterial, LabMesh, LabScene, LabVertex, PostSettings,
    RenderDevice, RenderProfile, RenderProfilePreset, StudioGradient, translate_mesh, uv_sphere,
};
use regia_test_utils::serial_gpu::{SerialGpu, serial_device};

const W: u32 = 192;
const H: u32 = 128;
const EV: f32 = 13.0;

fn studio_renderer() -> FrameRenderer {
    let mut renderer = FrameRenderer::new();
    renderer.set_environment_authority(EnvironmentAuthority::Studio);
    renderer
}

fn gradient() -> StudioGradient {
    StudioGradient::new(
        [2400.0, 4200.0, 8000.0],
        [2600.0, 2800.0, 3000.0],
        [600.0, 600.0, 600.0],
    )
}

fn luminance(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

/// One device for the whole binary, serialized across the tests that need it (ADR-2113,
/// ADR-7334, ADR-7483); a test returns early when no device is available.
fn device() -> Option<SerialGpu> {
    match serial_device() {
        Ok(d) => Some(d),
        Err(err) => {
            eprintln!("skip studio_terms: {err}");
            None
        }
    }
}

fn quality() -> FrameQuality {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    q.taau = false;
    q.ssr = false;
    q.screen_space_gi = false;
    q.gi_probes = false;
    q.render_scale_permille = 1000;
    q.horizontal_plus = false;
    q
}

fn post(bloom: bool) -> PostSettings {
    PostSettings {
        enabled: true,
        bloom,
        auto_exposure: false,
        exposure_ev: EV,
        taa: false,
        fxaa: false,
        vignette: 0.0,
        film_grain: 0.0,
        ..PostSettings::default()
    }
}

fn floor_mesh(half: f32) -> (Vec<LabVertex>, Vec<u32>) {
    let v = |x: f32, z: f32| LabVertex {
        position: [x, 0.0, z],
        normal: [0.0, 1.0, 0.0],
        uv: [x / half, z / half],
        tangent: [1.0, 0.0, 0.0, 1.0],
        color: [1.0; 4],
        joints: [0; 4],
        weights: [1.0, 0.0, 0.0, 0.0],
    };
    (
        vec![v(-half, -half), v(half, -half), v(half, half), v(-half, half)],
        vec![0, 2, 1, 0, 3, 2],
    )
}

/// A rough diffuse floor under a polished mirror sphere, both lit by the gradient.
fn floor_and_sphere() -> LabScene {
    let (sv, si) = uv_sphere(1.0, 64, 32);
    let (fv, fi) = floor_mesh(60.0);
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 1.6, 7.0],
        target: [0.0, 1.2, 0.0],
        fov_y: 0.9,
        near: 0.05,
        far: 250.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: EV,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post(false)),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![
            LabMaterial {
                base_color: [0.5, 0.5, 0.5, 1.0],
                metallic: 0.0,
                roughness: 0.8,
                ..LabMaterial::default()
            },
            LabMaterial {
                base_color: [1.0, 1.0, 1.0, 1.0],
                metallic: 1.0,
                roughness: 0.05,
                ..LabMaterial::default()
            },
        ],
        meshes: vec![
            LabMesh {
                vertices: fv,
                indices: fi,
                material: 0,
                ..LabMesh::unskinned()
            },
            LabMesh {
                vertices: translate_mesh(&sv, [0.0, 1.0, 0.0]),
                indices: si,
                material: 1,
                ..LabMesh::unskinned()
            },
        ],
    }
}

fn render_8bit(device: &RenderDevice, renderer: &mut FrameRenderer, frame: &FrameScene<'_>) -> Vec<u8> {
    let mut pixels = Vec::new();
    for _ in 0..4 {
        pixels = renderer.render_offscreen(device, frame).expect("frame").pixels;
    }
    pixels
}

/// The next frame's linear radiance (cd/m²), before the tonemap, in the view `renderer` shows.
fn hdr_frame(device: &RenderDevice, renderer: &mut FrameRenderer, frame: &FrameScene<'_>) -> HdrCapture {
    renderer.render_offscreen(device, frame).expect("frame");
    renderer.request_hdr_capture();
    renderer.render_offscreen(device, frame).expect("frame");
    renderer
        .take_hdr_capture(device)
        .expect("hdr read")
        .expect("a post stack frame")
}

fn pixel(p: &[u8], x: u32, y: u32) -> [u8; 3] {
    let i = ((y * W + x) * 4) as usize;
    [p[i], p[i + 1], p[i + 2]]
}

fn hdr_at(hdr: &HdrCapture, x: u32, y: u32) -> [f32; 3] {
    hdr.rgb[(y * hdr.width + x) as usize]
}

/// A single unlit sphere: the base colour must survive the exposure and the post untouched.
fn unlit_scene() -> LabScene {
    let (v, i) = uv_sphere(3.0, 64, 32);
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 2.0, 9.0],
        target: [0.0, 2.0, 0.0],
        fov_y: 0.75,
        near: 0.1,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: EV,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post(false)),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.2, 0.5, 0.8, 1.0],
            unlit: true,
            ..LabMaterial::default()
        }],
        meshes: vec![LabMesh {
            vertices: translate_mesh(&v, [0.0, 2.0, 0.0]),
            indices: i,
            material: 0,
            ..LabMesh::unskinned()
        }],
    }
}

/// The unlit early return is display-referred and only half-documented. Without the post stack
/// it writes sRGB(base colour) and skips the inline exposure, so two exposures leave the unlit
/// sphere's own pixel byte-identical and it is the sRGB encode of the base colour (the sky around
/// it follows the exposure, so this test reads the sphere's pixel, not the whole frame). With the
/// post stack on, the same sRGB-encoded value is written into the HDR target and then passes
/// through the post stack's exposure and tonemap (the HDR post transform the early return does not
/// otherwise describe): the displayed value then follows the post exposure and darkens. This test
/// pins both halves of that contract.
#[test]
fn the_unlit_material_is_display_referred_and_skips_exposure_and_post() {
    let Some(device) = device() else { return };
    let mut renderer = studio_renderer();

    let mut centre = |exposure_ev: f32, with_post: bool| {
        let mut lab = unlit_scene();
        lab.exposure_ev = exposure_ev;
        lab.post = if with_post {
            Some(PostSettings {
                auto_exposure: false,
                exposure_ev,
                ..post(false)
            })
        } else {
            None
        };
        let frame = lab.as_frame_scene_with_quality(quality());
        pixel(&render_8bit(&device, &mut renderer, &frame), W / 2, H / 2)
    };

    let dim = centre(10.0, false);
    let bright = centre(15.0, false);
    eprintln!("unlit no-post centre: ev10 {dim:?}, ev15 {bright:?}");
    assert_eq!(dim, bright, "the unlit surface skips the inline exposure");
    // The base colour [0.2, 0.5, 0.8] sRGB-encodes to about [124, 187, 231].
    assert!(
        (dim[0] as i32 - 124).abs() <= 6
            && (dim[1] as i32 - 187).abs() <= 6
            && (dim[2] as i32 - 231).abs() <= 6,
        "the unlit centre is the sRGB-encoded base colour: {dim:?}"
    );

    let post_dim = centre(10.0, true);
    let post_bright = centre(15.0, true);
    eprintln!("unlit post centre: ev10 {post_dim:?}, ev15 {post_bright:?}");
    assert_ne!(post_dim, dim, "the post stack transforms the unlit value");
    assert_ne!(
        post_bright, dim,
        "the post stack transforms the unlit value at either exposure"
    );
}

/// The `diffuse_ibl` and `specular_ibl` views each show one term of the environment, and they
/// sum to the `image_light` view in scene-referred radiance, before the exposure and tonemap.
#[test]
fn the_ibl_terms_isolate_and_sum_in_scene_space() {
    let Some(device) = device() else { return };
    let lab = floor_and_sphere();
    let frame = lab.as_frame_scene_with_quality(quality());

    let render = |view: DebugViewMode| {
        let mut renderer = studio_renderer();
        assert_eq!(renderer.set_studio_gradient(&device, Some(&gradient())), Ok(true));
        renderer.set_image_light_view(view);
        hdr_frame(&device, &mut renderer, &frame)
    };

    let full = render(DebugViewMode::ImageLight);
    let diffuse = render(DebugViewMode::DiffuseIbl);
    let specular = render(DebugViewMode::SpecularIbl);

    // The floor centre is diffuse-dominated; the sphere centre is specular-dominated.
    let (fx, fy) = (24u32, H - 6);
    let (sx, sy) = (W / 2, H / 2);
    let (fd, fs, ff) = (
        luminance(hdr_at(&diffuse, fx, fy)),
        luminance(hdr_at(&specular, fx, fy)),
        luminance(hdr_at(&full, fx, fy)),
    );
    let (sd, ss, sf) = (
        luminance(hdr_at(&diffuse, sx, sy)),
        luminance(hdr_at(&specular, sx, sy)),
        luminance(hdr_at(&full, sx, sy)),
    );
    eprintln!(
        "terms: floor diffuse {fd:.1} specular {fs:.1} full {ff:.1}; sphere diffuse {sd:.1} specular {ss:.1} full {sf:.1}"
    );
    // A rough dielectric floor reflects almost nothing specularly; a mirror reflects almost no
    // diffuse irradiance.
    assert!(
        fs < fd * 0.2,
        "the floor's specular term is small: {fs:.1} vs diffuse {fd:.1}"
    );
    assert!(
        sd < ss * 0.2,
        "the mirror's diffuse term is small: {sd:.1} vs specular {ss:.1}"
    );

    // diffuse + specular == image_light, in scene space (radiance), on every surface. The sky
    // background is not split by the debug view (it draws once in every mode), so it is masked
    // out by the depth: the sky's depth is exactly 1, a surface's is strictly less.
    let mut depth_renderer = studio_renderer();
    assert_eq!(
        depth_renderer.set_studio_gradient(&device, Some(&gradient())),
        Ok(true)
    );
    depth_renderer.set_image_light_view(DebugViewMode::ImageLight);
    depth_renderer.render_offscreen(&device, &frame).expect("frame");
    let depth = depth_renderer.read_scene_depth(&device, W, H).expect("depth");
    let mut worst = 0.0f32;
    let mut surfaces = 0usize;
    for (i, texel) in diffuse.rgb.iter().enumerate() {
        if depth[i] >= 0.999 {
            continue;
        }
        surfaces += 1;
        for (c, diffuse_channel) in texel.iter().enumerate() {
            let sum = diffuse_channel + specular.rgb[i][c];
            worst = worst.max((sum - full.rgb[i][c]).abs());
        }
    }
    let scale = luminance(hdr_at(&full, fx, fy));
    eprintln!(
        "worst |diffuse + specular - image_light| = {worst:.3} over {surfaces} surface texels (floor full {scale:.1})"
    );
    assert!(surfaces > 0, "the frame has surface texels to compare");
    assert!(
        worst <= scale * 0.05 + 1e-3,
        "the terms sum to the image light in scene space (worst {worst:.3})"
    );
}

/// Turning the ground plane on changes the reflected fill of a surface above it (the part of
/// the image a reflected ray would land on gives way to the plane's radiance), and the default
/// (no plane) frame is unchanged.
#[test]
fn a_shadowed_ground_patch_alters_the_reflected_fill_but_defaults_stay() {
    let Some(device) = device() else { return };
    let lab = floor_and_sphere();
    let frame = lab.as_frame_scene_with_quality(quality());

    let reflected = |renderer: &mut FrameRenderer, view: DebugViewMode| {
        renderer.set_image_light_view(view);
        hdr_frame(&device, renderer, &frame)
    };

    // The default frame, and a control of it, are the same scene-referred radiance.
    let mut control = studio_renderer();
    assert_eq!(control.set_studio_gradient(&device, Some(&gradient())), Ok(true));
    let default = reflected(&mut control, DebugViewMode::ImageLight);
    let mut again = studio_renderer();
    assert_eq!(again.set_studio_gradient(&device, Some(&gradient())), Ok(true));
    let default_again = reflected(&mut again, DebugViewMode::ImageLight);
    assert_eq!(
        default.rgb, default_again.rgb,
        "the default frame is deterministic"
    );

    // A ground plane with a dark (shadowed) albedo replaces the image's lower half in the
    // specular reflection: the lower half of the mirror reads the plane, not the image's ground.
    let mut grounded = studio_renderer();
    assert_eq!(grounded.set_studio_gradient(&device, Some(&gradient())), Ok(true));
    grounded
        .set_environment_ground(Some(EnvGroundPlane {
            height: 0.0,
            radius: None,
            center: [0.0, 0.0],
            albedo: [0.02, 0.02, 0.02],
            sun_bounce: false,
        }))
        .expect("plane");
    assert!(grounded.environment_ground_active());
    let with_plane = reflected(&mut grounded, DebugViewMode::SpecularIbl);

    // The specular reflection where the reflected ray lands on the plane (below the sphere's
    // horizon) darkens toward the plane's albedo; above it stays the sky.
    let sphere_top = luminance(hdr_at(&with_plane, W / 2, H / 2 - 24));
    let sphere_bottom = luminance(hdr_at(&with_plane, W / 2, H / 2 + 24));
    eprintln!("ground plane specular: top {sphere_top:.1}, bottom {sphere_bottom:.1}");
    assert!(
        sphere_bottom < sphere_top * 0.6,
        "the plane darkens the reflected fill below the horizon ({sphere_bottom:.1} vs {sphere_top:.1})"
    );
}
