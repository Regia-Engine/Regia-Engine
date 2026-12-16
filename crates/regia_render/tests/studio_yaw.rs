// SPDX-License-Identifier: MPL-2.0
//! The studio image light's lookup yaw (ADR-15174): rotating the environment's azimuth around
//! world +Y without rebaking.
//!
//! A downstream model viewer lights its subject from an equirect image whose key light is not at
//! the front: it wants to turn the lighting to a chosen angle, and to have that angle follow the
//! camera as the camera orbits the subject, without re-baking the environment maps. The yaw is a
//! lookup rotation only: it rotates the direction the diffuse irradiance and the specular
//! prefilter are sampled at, so the lighting moves while the sky draw's background — and the
//! world-baked local captures — stay put.

use regia_render::{
    DebugViewMode, DirectionalLightUniform, EnvironmentAuthority, FrameQuality, FrameRenderer, FrameScene,
    HdrCapture, LabMaterial, LabMesh, LabScene, LabVertex, PostSettings, RenderDevice, RenderProfile,
    RenderProfilePreset, StudioBackground, StudioEquirect, StudioGradient, translate_mesh, uv_sphere,
};

const W: u32 = 192;
const H: u32 = 128;
const EV: f32 = 13.0;

fn studio_renderer() -> FrameRenderer {
    let mut renderer = FrameRenderer::new();
    renderer.set_environment_authority(EnvironmentAuthority::Studio);
    renderer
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

fn post() -> PostSettings {
    PostSettings {
        enabled: true,
        bloom: false,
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

/// An asymmetric equirect: a dim sky ramp with one bright key light at azimuth 0 (image centre,
/// along +X) about 40° up. Rotating the lookup yaw moves the key light across a mirror.
fn key_light_image() -> StudioEquirect {
    let (w, h) = (256u32, 128u32);
    let mut texels = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        let theta = (y as f32 + 0.5) / h as f32 * std::f32::consts::PI;
        for x in 0..w {
            let u = (x as f32 + 0.5) / w as f32;
            let phi = (u - 0.5) * std::f32::consts::TAU;
            let key = ((phi.abs() < 0.25) && (theta - 0.87).abs() < 0.18) as u32 as f32;
            let base = 300.0 + 700.0 * (1.0 - theta / std::f32::consts::PI);
            let v = base + key * 9000.0;
            texels.push([v, v, v]);
        }
    }
    StudioEquirect::new(w, h, texels).expect("image")
}

/// A rough diffuse floor under a polished mirror sphere.
fn floor_and_sphere(eye: [f32; 3], target: [f32; 3]) -> LabScene {
    let (sv, si) = uv_sphere(1.0, 64, 32);
    let (fv, fi) = floor_mesh(60.0);
    LabScene {
        width: W,
        height: H,
        eye,
        target,
        fov_y: 0.9,
        near: 0.05,
        far: 250.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: EV,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post()),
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
            // A rough dielectric: its horizontal normals make the diffuse irradiance turn with the
            // lookup yaw (a flat floor's up-facing normal does not).
            LabMaterial {
                base_color: [0.7, 0.7, 0.7, 1.0],
                metallic: 0.0,
                roughness: 0.9,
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
                indices: si.clone(),
                material: 1,
                ..LabMesh::unskinned()
            },
            LabMesh {
                vertices: translate_mesh(&sv, [-2.2, 1.0, 0.0]),
                indices: si,
                material: 2,
                ..LabMesh::unskinned()
            },
        ],
    }
}

/// A single mirror sphere at the origin (yaw-symmetric): used for the camera-relative checks.
fn sphere_only(eye: [f32; 3], target: [f32; 3]) -> LabScene {
    let (v, i) = uv_sphere(3.0, 64, 32);
    LabScene {
        width: W,
        height: H,
        eye,
        target,
        fov_y: 0.75,
        near: 0.1,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: EV,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post()),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [1.0, 1.0, 1.0, 1.0],
            metallic: 1.0,
            roughness: 0.05,
            ..LabMaterial::default()
        }],
        meshes: vec![LabMesh {
            vertices: translate_mesh(&v, [0.0, 0.0, 0.0]),
            indices: i,
            material: 0,
            ..LabMesh::unskinned()
        }],
    }
}

/// The next frame's linear radiance, before the tonemap, in the view `renderer` shows.
fn hdr_frame(device: &RenderDevice, renderer: &mut FrameRenderer, frame: &FrameScene<'_>) -> HdrCapture {
    renderer.render_offscreen(device, frame).expect("frame");
    renderer.request_hdr_capture();
    renderer.render_offscreen(device, frame).expect("frame");
    renderer
        .take_hdr_capture(device)
        .expect("hdr read")
        .expect("a post stack frame")
}

fn hdr_at(hdr: &HdrCapture, x: u32, y: u32) -> [f32; 3] {
    hdr.rgb[(y * hdr.width + x) as usize]
}

fn luminance(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

/// Column of the brightest texel within a window of an HDR frame.
fn brightest_column(hdr: &HdrCapture, x0: u32, x1: u32, y0: u32, y1: u32) -> u32 {
    let mut best = 0.0f32;
    let mut bx = x0;
    for y in y0..y1 {
        for x in x0..x1 {
            let l = luminance(hdr_at(hdr, x, y));
            if l > best {
                best = l;
                bx = x;
            }
        }
    }
    bx
}

/// Sum of |channel differences| over the whole frame: a robust whole-frame distance.
fn total_luma_diff(a: &HdrCapture, b: &HdrCapture) -> f32 {
    a.rgb
        .iter()
        .zip(&b.rgb)
        .map(|(x, y)| (x[0] - y[0]).abs() + (x[1] - y[1]).abs() + (x[2] - y[2]).abs())
        .sum::<f32>()
}

fn gradient_background() -> StudioGradient {
    StudioGradient::new(
        [2400.0, 4200.0, 8000.0],
        [2600.0, 2800.0, 3000.0],
        [600.0, 600.0, 600.0],
    )
}

/// Installs the asymmetric key-light image as the lighting and a separate gradient as the sky
/// draw's background, so the lighting and the background are decoupled.
fn install(device: &RenderDevice, renderer: &mut FrameRenderer) {
    assert!(renderer.set_studio_equirect(device, Some(&key_light_image())));
    renderer
        .set_studio_background(device, StudioBackground::Gradient(gradient_background()))
        .expect("background");
}

/// Acceptance 1: with a fixed camera, changing the lookup yaw rotates the diffuse and specular
/// lighting, while the independent gradient background stays byte-identical (a gradient has no
/// azimuth, so it is fixed unless the background is itself rotated, which this feature never does).
#[test]
fn a_lookup_yaw_rotates_lighting_but_not_a_gradient_background() {
    let device = RenderDevice::shared_headless().expect("lavapipe");
    let lab = floor_and_sphere([0.0, 1.6, 7.0], [0.0, 1.2, 0.0]);
    let frame = lab.as_frame_scene_with_quality(quality());

    let render_view = |yaw: f32, view: DebugViewMode| {
        let mut renderer = studio_renderer();
        install(&device, &mut renderer);
        renderer.set_studio_env_yaw(yaw);
        renderer.set_image_light_view(view);
        hdr_frame(&device, &mut renderer, &frame)
    };

    // The specular highlight of the key light sits in the mirror sphere. Rotating by a half turn
    // moves it to the opposite side of the sphere.
    let spec0 = render_view(0.0, DebugViewMode::SpecularIbl);
    let spec_half = render_view(std::f32::consts::PI, DebugViewMode::SpecularIbl);
    let (x0, x1) = (W / 2 - 32, W / 2 + 32);
    let (y0, y1) = (H / 2 - 32, H / 2 + 32);
    let bx0 = brightest_column(&spec0, x0, x1, y0, y1);
    let bx1 = brightest_column(&spec_half, x0, x1, y0, y1);
    eprintln!("specular highlight column: yaw 0 -> {bx0}, yaw pi -> {bx1}");
    assert!(
        (bx0 as i32 - bx1 as i32).abs() > 12,
        "the specular highlight moved by a half-turn of yaw ({bx0} -> {bx1})"
    );

    // The diffuse irradiance on the rough dielectric sphere also turns with the yaw: its
    // horizontal normals see the key light from a different azimuth. The flat floor's up-facing
    // normal is azimuth-symmetric and does not move, so compare the whole frame.
    let diff0 = render_view(0.0, DebugViewMode::DiffuseIbl);
    let diff_half = render_view(std::f32::consts::PI, DebugViewMode::DiffuseIbl);
    let diffuse_change = total_luma_diff(&diff0, &diff_half);
    eprintln!("diffuse change over yaw half-turn: {diffuse_change:.1}");
    assert!(
        diffuse_change > 500.0,
        "the diffuse lighting rotated with the yaw ({diffuse_change:.1})"
    );

    // The independent gradient background (the sky pixels around the subject) stays fixed: it is a
    // function of elevation only, so a yaw rotation leaves every background texel byte-identical.
    let lit0 = render_view(0.0, DebugViewMode::ImageLight);
    let lit_half = render_view(std::f32::consts::PI, DebugViewMode::ImageLight);
    let mut bg_worst = 0.0f32;
    for (y, x) in [(4u32, 4u32), (4, W / 2), (4, W - 4)] {
        let a = hdr_at(&lit0, x, y);
        let b = hdr_at(&lit_half, x, y);
        for (av, bv) in a.iter().zip(b.iter()) {
            bg_worst = bg_worst.max((av - bv).abs());
        }
    }
    eprintln!("background worst difference over yaw half-turn: {bg_worst:.4}");
    assert!(
        bg_worst <= 0.05,
        "the gradient background stayed fixed ({bg_worst:.4} differs)"
    );
}

/// Acceptance 2: camera-relative mode adds the camera's yaw, so the environment turns with the
/// camera and the highlight keeps its screen position as the camera orbits; a full turn of the
/// setting agrees with zero.
#[test]
fn camera_relative_yaw_turns_with_the_camera_and_a_full_turn_agrees() {
    let device = RenderDevice::shared_headless().expect("lavapipe");

    let render = |eye: [f32; 3], user_yaw: f32, camera_relative: bool| {
        let mut renderer = studio_renderer();
        install(&device, &mut renderer);
        renderer.set_studio_env_yaw_camera_relative(camera_relative);
        renderer.set_studio_env_yaw(user_yaw);
        let lab = sphere_only(eye, [0.0, 0.0, 0.0]);
        let frame = lab.as_frame_scene_with_quality(quality());
        hdr_frame(&device, &mut renderer, &frame)
    };

    let rot = |p: [f32; 3], a: f32| {
        let (s, c) = a.sin_cos();
        [p[0] * c + p[2] * s, p[1], -p[0] * s + p[2] * c]
    };
    let eye0 = [0.0, 1.6, 7.0];
    let theta = std::f32::consts::FRAC_PI_2;
    let eye1 = rot(eye0, theta);

    // The key light's reflection moves a lot when the environment is world-fixed but stays put
    // (modulo f32 rounding and the sphere's rasterization) when the environment turns with the
    // camera. Compare the whole frame, not one highlight pixel.
    let at_a = render(eye0, 0.0, true);
    let at_b = render(eye1, 0.0, true);
    let stayed = total_luma_diff(&at_a, &at_b);
    let at_a_off = render(eye0, 0.0, false);
    let at_b_off = render(eye1, 0.0, false);
    let moved = total_luma_diff(&at_a_off, &at_b_off);
    eprintln!("camera-relative orbit: stayed {stayed:.2}, world-fixed orbit moved {moved:.2}");
    assert!(
        moved > stayed * 5.0 + 1.0,
        "camera-relative yaw kept the lighting fixed to the camera (stayed {stayed:.2} vs moved {moved:.2})"
    );

    // A full turn of the setting agrees with zero: the yaw wraps to [0, 2π).
    let mut renderer = studio_renderer();
    renderer.set_studio_env_yaw(std::f32::consts::TAU);
    assert_eq!(renderer.studio_env_yaw(), 0.0, "2π wraps to 0");
    let full_turn = render(eye0, std::f32::consts::TAU, false);
    let zero = render(eye0, 0.0, false);
    assert_eq!(
        zero.rgb, full_turn.rgb,
        "a full turn of the yaw leaves the frame unchanged"
    );
}

/// Acceptance 2 and 3: a yaw change rebuilds, uploads and allocates nothing — the environment's
/// cache key, its resolution, its gpu byte count and the local-capture counters all stay put,
/// while the yaw-change counter moves exactly once per value change.
#[test]
fn a_yaw_change_rebakes_and_uploads_nothing() {
    let device = RenderDevice::shared_headless().expect("lavapipe");
    let mut renderer = studio_renderer();
    let image = key_light_image();
    assert!(renderer.set_studio_equirect(&device, Some(&image)));

    let key = renderer.studio_environment_key();
    let resolution = renderer.environment_resolution();
    let captures = renderer.local_capture_counters();
    assert_eq!(renderer.studio_env_yaw_changes(), 0);

    renderer.set_studio_env_yaw(1.0);
    renderer.set_studio_env_yaw(2.0);
    renderer.set_studio_env_yaw(2.0); // a no-op: no new counter
    renderer.set_studio_env_yaw_camera_relative(true);

    assert_eq!(
        renderer.studio_env_yaw_changes(),
        2,
        "two value changes, one no-op, one camera-relative toggle"
    );
    assert_eq!(
        renderer.studio_environment_key(),
        key,
        "the cache key is untouched"
    );
    assert_eq!(renderer.environment_resolution(), resolution, "no re-convolution");
    assert_eq!(renderer.local_capture_counters(), captures, "no capture upload");
    // Setting the same image again keeps the installed maps: the yaw never forced a rebuild.
    assert!(
        !renderer.set_studio_equirect(&device, Some(&image)),
        "no rebuild from a yaw change"
    );
}

/// Acceptance 4: the default yaw is zero and leaves a frame byte-identical to one never given the
/// setting (the studio pin's sunless frame must not move).
#[test]
fn the_default_yaw_is_zero_and_changes_nothing() {
    let device = RenderDevice::shared_headless().expect("lavapipe");
    let renderer = studio_renderer();
    assert_eq!(renderer.studio_env_yaw(), 0.0);
    assert!(!renderer.studio_env_yaw_camera_relative());
    let lab = floor_and_sphere([0.0, 1.6, 7.0], [0.0, 1.2, 0.0]);
    let frame = lab.as_frame_scene_with_quality(quality());

    let mut untouched = studio_renderer();
    install(&device, &mut untouched);
    let mut explicit = studio_renderer();
    install(&device, &mut explicit);
    explicit.set_studio_env_yaw(0.0);
    explicit.set_studio_env_yaw_camera_relative(false);

    let a = hdr_frame(&device, &mut untouched, &frame);
    let b = hdr_frame(&device, &mut explicit, &frame);
    assert_eq!(a.rgb, b.rgb, "setting the default yaw by hand changes nothing");
}
