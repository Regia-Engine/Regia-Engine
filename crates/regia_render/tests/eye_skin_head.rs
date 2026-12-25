// SPDX-License-Identifier: MPL-2.0
//! Lab sample for the eye tear film and the screen-space skin path (ADR-15479).
//!
//! Two procedural UV spheres are the eyes. A procedural two-quad patch is the skin. No imported
//! mesh. The tear film is a second GGX lobe (water F0) on the cornea and the sclera; the meniscus
//! is a Gaussian band in UV v. Low keeps the pre-integrated falloff and does not run the blur.
//! Medium and above upload the Christensen-Burley skin row when the host turns the blur on.
//! Frame times are printed; nothing here asserts a wall-clock budget.

use std::time::Instant;

use regia_core::glam::{Mat4, Vec3};
use regia_render::shading_model::{EyeShading, MaterialShading, SkinShading};
use regia_render::{
    DirectionalLightUniform, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabLocalLight, LabMaterial,
    LabMesh, LabScene, LabTexture, LabVertex, PostSettings, QualityTier, RenderDevice, ShadowCast,
    SkinScatterPath, SubsurfaceFactors, SubsurfaceProfile,
};

const EYE_W: u32 = 220;
const EYE_H: u32 = 160;
const EYE_R: f32 = 0.012;
const EYE_X: f32 = 0.014;
const CAM_Z: f32 = 0.10;
const EYE_FOV: f32 = 0.52;
const EYE_KEY: u64 = 31;

const SKIN_W: u32 = 240;
const SKIN_H: u32 = 160;
const SKIN_EXTENT: f32 = 1.0;
const SKIN_DISTANCE: f32 = 0.1;
const SKIN_FOV: f32 = 0.5;

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> Option<RenderDevice> {
    match RenderDevice::headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skip eye-skin head: {err}");
            None
        }
    }
}

fn post() -> PostSettings {
    PostSettings {
        enabled: true,
        bloom: false,
        auto_exposure: false,
        taa: false,
        exposure_ev: 8.0,
        ..PostSettings::default()
    }
}

fn eye_quality() -> FrameQuality {
    FrameQuality {
        subsurface_scattering: false,
        specular_aa: false,
        ..FrameQuality::LAB
    }
}

fn skin_quality(scatter: bool) -> FrameQuality {
    FrameQuality {
        subsurface_scattering: scatter,
        specular_aa: false,
        ..FrameQuality::LAB
    }
}

/// Front hemisphere planar map: UV (0.5, 0.5) faces +z, v grows as world y falls.
fn front_mapped_sphere(radius: f32) -> (Vec<LabVertex>, Vec<u32>) {
    let (mut vertices, indices) = regia_render::primitives::uv_sphere(radius, 64, 48);
    for v in &mut vertices {
        let n = Vec3::from(v.normal);
        v.uv = [0.5 + 0.5 * n.x, 0.5 - 0.5 * n.y];
        let t = (Vec3::X - n * n.dot(Vec3::X)).normalize_or(Vec3::Z.cross(n).normalize_or(Vec3::Y));
        v.tangent = [t.x, t.y, t.z, -1.0];
    }
    (vertices, indices)
}

/// White sclera, a green-brown iris, a dark pupil. Iris UV radius 0.16.
fn eye_texture() -> LabTexture {
    let size = 128u32;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let u = (x as f32 + 0.5) / size as f32 - 0.5;
            let v = (y as f32 + 0.5) / size as f32 - 0.5;
            let r = (u * u + v * v).sqrt();
            let a = v.atan2(u);
            let c: [u8; 3] = if r < 0.055 {
                [12, 12, 14]
            } else if r < 0.16 {
                let fibre = 0.75 + 0.25 * (a * 24.0).sin();
                let t = (r - 0.055) / 0.105;
                [
                    ((70.0 + 90.0 * t) * fibre) as u8,
                    ((110.0 + 40.0 * t) * fibre) as u8,
                    ((60.0 - 20.0 * t) * fibre) as u8,
                ]
            } else {
                [235, 228, 222]
            };
            rgba.extend_from_slice(&[c[0], c[1], c[2], 255]);
        }
    }
    LabTexture {
        width: size,
        height: size,
        rgba,
    }
}

/// Image pixel of a world point. The camera sits on +z and looks at the origin; row 0 is up.
fn eye_pixel(world: [f32; 3]) -> (f32, f32) {
    let depth = CAM_Z - world[2];
    let t = (EYE_FOV * 0.5).tan();
    let aspect = EYE_W as f32 / EYE_H as f32;
    let ndc_x = world[0] / (depth * t * aspect);
    let ndc_y = world[1] / (depth * t);
    let sx = (ndc_x * 0.5 + 0.5) * EYE_W as f32;
    let sy = (0.5 - ndc_y * 0.5) * EYE_H as f32;
    (sx, sy)
}

fn disc_radius_px() -> f32 {
    EYE_R * (EYE_H as f32 * 0.5) / (CAM_Z * (EYE_FOV * 0.5).tan())
}

fn luma(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

fn hdr(device: &RenderDevice, renderer: &mut FrameRenderer, scene: &FrameScene<'_>) -> Vec<[f32; 3]> {
    renderer.request_hdr_capture();
    renderer.render_offscreen(device, scene).expect("offscreen frame");
    renderer
        .take_hdr_capture(device)
        .expect("hdr readback")
        .expect("the post stack ran, so the HDR copy exists")
        .rgb
}

struct EyeShot<'a> {
    geom: &'a (Vec<LabVertex>, Vec<u32>),
    material: &'a LabMaterial,
    lights: &'a [LabLocalLight],
    post: &'a PostSettings,
    sun: [f32; 3],
    sun_lux: f32,
    ambient: f32,
}

fn eye_scene<'a>(shot: &'a EyeShot<'a>) -> FrameScene<'a> {
    let mesh = |x: f32, object: u64| FrameMesh {
        is_static: false,
        mesh_key: 7,
        material_key: EYE_KEY,
        object_key: object,
        vertices: &shot.geom.0,
        indices: &shot.geom.1,
        material: shot.material,
        model: Mat4::from_translation(Vec3::new(x, 0.0, 0.0)).to_cols_array_2d(),
        joints: &[],
        receiver_layer: 0,
        shadow: ShadowCast::All,
        uv1: &[],
        lod_dither: 0.0,
    };
    FrameScene {
        width: EYE_W,
        height: EYE_H,
        eye: [0.0, 0.0, CAM_Z],
        target: [0.0, 0.0, 0.0],
        fov_y: EYE_FOV,
        near: 0.01,
        far: 2.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: shot.post.exposure_ev,
        ambient_lux: shot.ambient,
        double_sided: false,
        post: Some(shot.post),
        fog: regia_render::FogSettings::default(),
        directional: DirectionalLightUniform::new(shot.sun, [1.0; 3], shot.sun_lux),
        local_lights: shot.lights,
        quality: eye_quality(),
        meshes: vec![mesh(-EYE_X, 101), mesh(EYE_X, 102)],
    }
}

/// Normal estimated from a pixel's offset inside an eye disc. Image +y is world −y.
fn normal_at(px: f32, py: f32, center: (f32, f32), radius: f32) -> [f32; 2] {
    [(px - center.0) / radius, (center.1 - py) / radius]
}

fn region_max_delta(
    dry: &[[f32; 3]],
    wet: &[[f32; 3]],
    center: (f32, f32),
    radius: f32,
    keep: impl Fn([f32; 2]) -> bool,
) -> (f32, usize) {
    let mut best = 0.0f32;
    let mut count = 0usize;
    for y in 0..EYE_H {
        for x in 0..EYE_W {
            let n = normal_at(x as f32 + 0.5, y as f32 + 0.5, center, radius);
            if !keep(n) {
                continue;
            }
            count += 1;
            let i = (y * EYE_W + x) as usize;
            best = best.max(luma(wet[i]) - luma(dry[i]));
        }
    }
    (best, count)
}

fn band_mean(image: &[[f32; 3]], center: (f32, f32), radius: f32, v_center: f32) -> (f32, usize) {
    let mut sum = 0.0f32;
    let mut count = 0usize;
    for y in 0..EYE_H {
        for x in 0..EYE_W {
            let n = normal_at(x as f32 + 0.5, y as f32 + 0.5, center, radius);
            let hypot = n[0].hypot(n[1]);
            // Geometric UV v on the lab sphere: 0.5 − 0.5 n.y.
            let v = 0.5 - 0.5 * n[1];
            if (v - v_center).abs() > 0.03 || !(0.40..0.75).contains(&hypot) {
                continue;
            }
            count += 1;
            sum += luma(image[(y * EYE_W + x) as usize]);
        }
    }
    (sum / count.max(1) as f32, count)
}

fn skin_quad(x0: f32, x1: f32, normal_z: f32) -> LabMesh {
    let n = [0.0, 0.0, normal_z];
    let corner = |x: f32, y: f32| {
        let u = (x + SKIN_EXTENT) / (2.0 * SKIN_EXTENT);
        let v = (y + SKIN_EXTENT) / (2.0 * SKIN_EXTENT);
        LabVertex::from_pos_normal_uv([x, y, 0.0], n, [u, v])
    };
    LabMesh {
        vertices: vec![
            corner(x0, -SKIN_EXTENT),
            corner(x1, -SKIN_EXTENT),
            corner(x1, SKIN_EXTENT),
            corner(x0, SKIN_EXTENT),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
        material: 0,
        ..LabMesh::unskinned()
    }
}

fn skin_plate() -> LabScene {
    let material = LabMaterial {
        base_color: [0.80, 0.55, 0.45, 1.0],
        roughness: 1.0,
        ior: 1.001,
        subsurface: SubsurfaceFactors::new(SubsurfaceProfile::Skin),
        ..LabMaterial::default()
    };
    LabScene {
        width: SKIN_W,
        height: SKIN_H,
        eye: [0.0, 0.0, SKIN_DISTANCE],
        target: [0.0, 0.0, 0.0],
        fov_y: SKIN_FOV,
        near: 0.01,
        far: 10.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 8.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post()),
        directional: DirectionalLightUniform::new([0.0, 0.0, -1.0], [1.0; 3], 20_000.0),
        local_lights: Vec::new(),
        materials: vec![material],
        meshes: vec![
            skin_quad(-SKIN_EXTENT, 0.0, 1.0),
            skin_quad(0.0, SKIN_EXTENT, -1.0),
        ],
    }
}

fn skin_hdr(
    device: &RenderDevice,
    renderer: &mut FrameRenderer,
    lab: &LabScene,
    quality: FrameQuality,
) -> Vec<[f32; 3]> {
    let scene = lab.as_frame_scene_with_quality(quality);
    hdr(device, renderer, &scene)
}

fn mean_ms(render_one: impl FnMut()) -> f32 {
    let mut render_one = render_one;
    render_one();
    let started = Instant::now();
    for _ in 0..8 {
        render_one();
    }
    started.elapsed().as_secs_f32() * 1000.0 / 8.0
}

/// Two sphere eyes and a skin patch. The tear lobe lifts both an iris pixel and a sclera pixel.
/// The meniscus darkens the lower lid. Low draws no blur; the screen path does, and its skin row
/// is not the Gaussian row.
#[test]
fn the_lab_head_shows_the_tear_film_and_the_screen_skin_path() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let post = post();
    let geom = front_mapped_sphere(EYE_R);
    let material = LabMaterial {
        base_color: [1.0, 1.0, 1.0, 1.0],
        roughness: 0.4,
        albedo: Some(eye_texture()),
        ..LabMaterial::default()
    };
    // Punctual suns. A finite emitter spreads the 0.02 lobe until it matches the cornea coat
    // and the wet-minus-dry delta collapses. Head-on, the glint is the iris. A side sun
    // mirrors a sclera normal: the sun and the view bisect to (0.640, 0, 0.768), so sin 0.64,
    // inside the sclera ring the comparison reads.
    let no_lights: [LabLocalLight; 0] = [];
    let iris_shot = EyeShot {
        geom: &geom,
        material: &material,
        lights: &no_lights,
        post: &post,
        sun: [0.0, 0.0, -1.0],
        sun_lux: 12_000.0,
        ambient: 0.0,
    };
    let sclera_shot = EyeShot {
        geom: &geom,
        material: &material,
        lights: &no_lights,
        post: &post,
        sun: [-0.984, 0.0, -0.180],
        sun_lux: 12_000.0,
        ambient: 0.0,
    };
    let mut renderer = FrameRenderer::new();
    let dry_eye = EyeShading {
        tear_weight: 0.0,
        meniscus_strength: 0.0,
        ..EyeShading::default()
    };
    renderer.set_material_shading([(EYE_KEY, MaterialShading::eye(dry_eye))]);
    let iris_dry = hdr(&device, &mut renderer, &eye_scene(&iris_shot));
    renderer.set_material_shading([(EYE_KEY, MaterialShading::eye(EyeShading::default()))]);
    let iris_wet = hdr(&device, &mut renderer, &eye_scene(&iris_shot));
    renderer.set_material_shading([(EYE_KEY, MaterialShading::eye(dry_eye))]);
    let sclera_dry = hdr(&device, &mut renderer, &eye_scene(&sclera_shot));
    renderer.set_material_shading([(EYE_KEY, MaterialShading::eye(EyeShading::default()))]);
    let sclera_wet = hdr(&device, &mut renderer, &eye_scene(&sclera_shot));

    let radius = disc_radius_px();
    let left = eye_pixel([-EYE_X, 0.0, 0.0]);
    let right = eye_pixel([EYE_X, 0.0, 0.0]);
    let center_luma = luma(iris_dry[(left.1 as u32 * EYE_W + left.0 as u32) as usize]);
    assert!(
        center_luma > luma(iris_dry[0]) + 0.05,
        "the left eye's projected centre is not lit ({center_luma})"
    );
    let iris = |n: [f32; 2]| n[0].hypot(n[1]) < 0.26;
    let sclera = |n: [f32; 2]| {
        let h = n[0].hypot(n[1]);
        (0.42..0.78).contains(&h)
    };
    let (iris_l, iris_ln) = region_max_delta(&iris_dry, &iris_wet, left, radius, iris);
    let (iris_r, iris_rn) = region_max_delta(&iris_dry, &iris_wet, right, radius, iris);
    let (sclera_r, sclera_n) = region_max_delta(&sclera_dry, &sclera_wet, right, radius, sclera);
    eprintln!(
        "tear film: iris L {iris_l:.3} ({iris_ln} px), iris R {iris_r:.3} ({iris_rn} px), sclera R {sclera_r:.3} ({sclera_n} px)"
    );
    assert!(iris_ln > 8 && iris_rn > 8, "iris region is empty");
    assert!(sclera_n > 8, "sclera region is empty");
    assert!(
        iris_l > 0.5 && iris_r > 0.5,
        "the tear lobe missed the iris ({iris_l:.3}, {iris_r:.3})"
    );
    assert!(sclera_r > 0.5, "the tear lobe missed the sclera ({sclera_r:.3})");

    // Meniscus: no point lights, so the band is the albedo darkening and not a glint.
    let meniscus_shot = EyeShot {
        geom: &geom,
        material: &material,
        lights: &[],
        post: &post,
        sun: [0.0, 0.0, -1.0],
        sun_lux: 8_000.0,
        ambient: 1_500.0,
    };
    let bare = EyeShading {
        tear_weight: 0.0,
        meniscus_strength: 0.0,
        ..EyeShading::default()
    };
    let lined = EyeShading {
        tear_weight: 0.0,
        meniscus_strength: 0.9,
        ..EyeShading::default()
    };
    renderer.set_material_shading([(EYE_KEY, MaterialShading::eye(bare))]);
    let open = hdr(&device, &mut renderer, &eye_scene(&meniscus_shot));
    renderer.set_material_shading([(EYE_KEY, MaterialShading::eye(lined))]);
    let closed = hdr(&device, &mut renderer, &eye_scene(&meniscus_shot));
    let (lower_open, lower_n) = band_mean(&open, right, radius, 0.68);
    let (lower_closed, _) = band_mean(&closed, right, radius, 0.68);
    let (upper_open, upper_n) = band_mean(&open, right, radius, 0.32);
    let (upper_closed, _) = band_mean(&closed, right, radius, 0.32);
    let lower_ratio = lower_closed / lower_open.max(1e-4);
    let upper_ratio = upper_closed / upper_open.max(1e-4);
    eprintln!(
        "meniscus: lower {lower_closed:.3}/{lower_open:.3} = {lower_ratio:.3} ({lower_n} px), upper {upper_ratio:.3} ({upper_n} px)"
    );
    assert!(lower_n > 6 && upper_n > 6, "meniscus bands are empty");
    assert!(
        lower_ratio < 0.97 && lower_ratio < upper_ratio - 0.03,
        "the lower lid did not darken more than the upper (lower {lower_ratio:.3}, upper {upper_ratio:.3})"
    );

    // Skin patch: a hard light edge, so the two kernel rows cannot agree pixel for pixel.
    let plate = skin_plate();
    let skin_key = plate.as_frame_scene().meshes[0].material_key;
    renderer.set_material_shading([(
        skin_key,
        MaterialShading::skin(SkinShading {
            transmission: 0.0,
            ..SkinShading::default()
        }),
    )]);
    assert_eq!(QualityTier::Low.skin_scatter(), SkinScatterPath::PreIntegrated);
    assert_eq!(QualityTier::High.skin_scatter(), SkinScatterPath::Screen);
    renderer.set_skin_scatter(QualityTier::Low.skin_scatter());
    let _low = skin_hdr(&device, &mut renderer, &plate, skin_quality(false));
    let low_stats = renderer.subsurface_stats();
    assert_eq!(low_stats.drawn, 0, "Low ran the blur: {low_stats:?}");
    assert_eq!(low_stats.reason, Some("profile_off"));

    // Two frames per path: the first may still be building the blur pipelines.
    renderer.set_skin_scatter(SkinScatterPath::PreIntegrated);
    let _gaussian_warm = skin_hdr(&device, &mut renderer, &plate, skin_quality(true));
    let gaussian_row = skin_hdr(&device, &mut renderer, &plate, skin_quality(true));
    renderer.set_skin_scatter(QualityTier::High.skin_scatter());
    let _burley_warm = skin_hdr(&device, &mut renderer, &plate, skin_quality(true));
    let burley = skin_hdr(&device, &mut renderer, &plate, skin_quality(true));
    let screen_stats = renderer.subsurface_stats();
    assert!(
        screen_stats.drawn >= 1,
        "the screen path drew nothing: {screen_stats:?}"
    );
    assert_eq!(screen_stats.reason, None, "{screen_stats:?}");
    let mut differed = 0usize;
    let mut worst = 0.0f32;
    for (g, b) in gaussian_row.iter().zip(burley.iter()) {
        for ch in 0..3 {
            let d = (g[ch] - b[ch]).abs();
            worst = worst.max(d);
            if d > 1e-3 {
                differed += 1;
            }
        }
    }
    eprintln!(
        "skin kernels: {differed} channel samples differ, worst {worst:.4}, drawn {}",
        screen_stats.drawn
    );
    assert!(
        differed > 20,
        "the Burley skin row matched the Gaussian row ({differed} samples, worst {worst})"
    );

    let low_ms = mean_ms(|| {
        renderer.set_skin_scatter(QualityTier::Low.skin_scatter());
        let _frame = skin_hdr(&device, &mut renderer, &plate, skin_quality(false));
    });
    let screen_ms = mean_ms(|| {
        renderer.set_skin_scatter(QualityTier::High.skin_scatter());
        let _frame = skin_hdr(&device, &mut renderer, &plate, skin_quality(true));
    });
    eprintln!(
        "eye-skin frame: adapter {:?}, low path {low_ms:.2} ms/frame over 8, screen path {screen_ms:.2} ms/frame over 8, {SKIN_W}x{SKIN_H}",
        device.adapter_selection()
    );
}
