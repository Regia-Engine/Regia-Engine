// SPDX-License-Identifier: MPL-2.0
//! The water samples the planar reflection (ADR-14835) end to end on the GPU (lavapipe): the
//! frame renderer draws the mirrored view (ADR-14607), hands it to the water layer for the main
//! view with the same camera, and the water shader reads it where the surface lies on the
//! reflector, falling back to its screen-space trace elsewhere.
//!
//! - A calm pond seen steeply from above reflects an emissive red cube that is behind the camera:
//!   the screen-space trace cannot see it, the planar image can.
//! - A wavy body with no planar reflection for its surface (none drawn, turned off after drawing,
//!   or drawn for another plane) draws byte for byte as without one.
//!
//! No golden image: every check compares frames of the same run.
//! `REGIA_WATER_FRAME_DUMP=<dir>` writes the frames as PNGs (evidence; not compared).

use regia_core::glam::{Mat3, Mat4, Quat, Vec3};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene,
    PlanarReflectionSettings, PostSettings, ReflectionPlane, RenderDevice,
};
use regia_terrain::water_body::WaterFrameStats;
use regia_terrain::{Swell, WaterBody, WaterClock, WaterLook, WaterRenderer, WaterTier};

const W: u32 = 192;
const H: u32 = 128;
/// The water level.
const LEVEL: f32 = 0.0;
/// The eye, 3 m over the water.
const EYE: [f32; 3] = [0.0, 3.0, 0.0];
/// 45 degrees down.
const TARGET: [f32; 3] = [0.0, 0.0, -3.0];
const FOV_Y: f32 = 1.4;
const NEAR: f32 = 0.1;
const FAR: f32 = 400.0;
/// High up and forward of the eye, but every corner behind its image plane (y + z > 3 + 2 *
/// [`HALF`] for the 45 degree view): its mirror image under the water projects near the bottom
/// middle of the frame.
const CUBE: [f32; 3] = [0.0, 8.5, -3.0];
const HALF: f32 = 0.8;

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// Sky and a red emissive cube at [`CUBE`]; the water is the only other surface.
fn lab() -> LabScene {
    let (cube, cube_i) = regia_render::box_mesh([HALF; 3]);
    LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: TARGET,
        fov_y: FOV_Y,
        near: NEAR,
        far: FAR,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 14.0,
        ambient_lux: 15_000.0,
        double_sided: false,
        post: Some(PostSettings {
            enabled: true,
            exposure_ev: 14.0,
            auto_exposure: false,
            bloom: false,
            fxaa: false,
            taa: false,
            ..PostSettings::default()
        }),
        directional: DirectionalLightUniform::new([0.35, -0.65, -0.55], [1.0, 0.96, 0.9], 90_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.9, 0.02, 0.02, 1.0],
            roughness: 0.8,
            emissive: [1.0, 0.0, 0.0],
            emissive_intensity: 400_000.0,
            ..LabMaterial::default()
        }],
        meshes: vec![LabMesh {
            vertices: regia_render::translate_mesh(&cube, CUBE),
            indices: cube_i,
            material: 0,
            ..LabMesh::unskinned()
        }],
    }
}

fn settings() -> PlanarReflectionSettings {
    PlanarReflectionSettings {
        resolution_scale: 0.5,
        max_distance: 200.0,
        clip_plane_bias: 0.05,
        ..PlanarReflectionSettings::default()
    }
}

/// A calm 80 m pond: lake optics with the ripples turned almost flat.
fn pond() -> WaterBody {
    let mut look = WaterLook::lake();
    look.normal_strength = 0.05;
    WaterBody::plane([0.0, LEVEL, 0.0], [40.0, 40.0], look)
}

/// The pond with a running swell on it.
fn wavy() -> WaterBody {
    let mut body = WaterBody::plane([0.0, LEVEL, 0.0], [40.0, 40.0], WaterLook::ocean());
    body.swell = Some(Swell::open_sea([1.0, 0.35], 0.3, 5.0, 8));
    body
}

/// What happens to the planar reflection before the main frame.
#[derive(Clone, Copy, Debug)]
enum Planar {
    /// None is drawn.
    None,
    /// Drawn for the plane at this height.
    At(f32),
    /// Drawn for the water's plane, then turned off before the main frame.
    Cleared,
}

/// One frame of `body` from [`EYE`]: a fresh renderer and water layer, the planar reflection as
/// `planar` says, then the main frame.
fn render(device: &RenderDevice, body: &WaterBody, planar: Planar) -> (Vec<u8>, WaterFrameStats) {
    let lab = lab();
    let scene = lab.as_frame_scene_with_quality(FrameQuality::LAB);
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_enabled(Some(false));
    let water = WaterRenderer::new(device);
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock {
        tick: 120,
        ..WaterClock::default()
    });
    water.set_bodies(&[body]);
    water.set_ambient_lux(15_000.0);
    renderer.set_translucent_layers(vec![water.layer()]);
    let height = match planar {
        Planar::None => None,
        Planar::At(height) => Some(height),
        Planar::Cleared => Some(LEVEL),
    };
    if let Some(height) = height {
        renderer
            .render_planar_reflection(
                device,
                0,
                lab.as_frame_scene_with_quality(FrameQuality::LAB),
                ReflectionPlane::horizontal(height),
                &settings(),
            )
            .unwrap_or_else(|err| panic!("planar reflection: {err}"));
    }
    if matches!(planar, Planar::Cleared) {
        renderer.clear_planar_reflections();
    }
    let pixels = renderer
        .render_offscreen(device, &scene)
        .unwrap_or_else(|err| panic!("main frame: {err}"))
        .pixels;
    (pixels, water.stats())
}

fn main_clip_from_world() -> Mat4 {
    let view =
        regia_render::view_math::look_at_view(Vec3::from_array(EYE), Vec3::from_array(TARGET), Vec3::Y);
    regia_core::glam::camera::rh::proj::directx::perspective(FOV_Y, W as f32 / H as f32, NEAR, FAR) * view
}

/// The main view's pixel box around the cube's mirror image under the water.
fn mirrored_cube_box() -> (f32, f32, f32, f32) {
    let main = main_clip_from_world();
    let plane = ReflectionPlane::horizontal(LEVEL);
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for corner in 0..8 {
        let sign = |bit: u32| if corner & bit == 0 { -HALF } else { HALF };
        let point = plane.mirror_point(Vec3::from_array(CUBE) + Vec3::new(sign(1), sign(2), sign(4)));
        let clip = main * point.extend(1.0);
        assert!(clip.w > 0.0, "the mirror image is in front of the eye");
        let x = (clip.x / clip.w * 0.5 + 0.5) * W as f32;
        let y = (0.5 - clip.y / clip.w * 0.5) * H as f32;
        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
    }
    (x0, y0, x1, y1)
}

fn dump(label: &str, pixels: &[u8]) {
    let Ok(dir) = regia_core::brand::env_var("REGIA_WATER_FRAME_DUMP") else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = std::path::Path::new(&dir).join(format!("{label}.png"));
    let Ok(file) = std::fs::File::create(&path) else {
        return;
    };
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), W, H);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    if let Ok(mut writer) = encoder.write_header() {
        let _ = writer.write_image_data(pixels);
    }
}

fn differing(a: &[u8], b: &[u8]) -> usize {
    a.as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .filter(|(p, q)| p != q)
        .count()
}

/// The acceptance check: the cube is behind the camera (not on screen, no screen-space data), and
/// its reflection shows on the calm pond where its mirror image projects, red over the frame the
/// water draws without the planar reflection.
#[test]
fn calm_pond_reflects_a_cube_behind_the_camera() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    // Behind the camera: every corner is behind the eye's image plane.
    let forward = (Vec3::from_array(TARGET) - Vec3::from_array(EYE)).normalize();
    for corner in 0..8 {
        let sign = |bit: u32| if corner & bit == 0 { -HALF } else { HALF };
        let point = Vec3::from_array(CUBE) + Vec3::new(sign(1), sign(2), sign(4));
        assert!(
            (point - Vec3::from_array(EYE)).dot(forward) < 0.0,
            "corner {point} is in front of the camera"
        );
    }
    let body = pond();
    let (screen_space, _) = render(&device, &body, Planar::None);
    let (planar, _) = render(&device, &body, Planar::At(LEVEL));
    dump("planar_pond_screen_space", &screen_space);
    dump("planar_pond_planar", &planar);

    let (x0, y0, x1, y1) = mirrored_cube_box();
    assert!(
        x0 >= 0.0 && y0 >= 0.0 && x1 <= W as f32 && y1 <= H as f32,
        "the mirror image is on screen: ({x0}, {y0}) .. ({x1}, {y1})"
    );
    let (mut inside, mut red) = (0_usize, 0_usize);
    for (index, (p, q)) in screen_space
        .as_chunks::<4>()
        .0
        .iter()
        .zip(planar.as_chunks::<4>().0)
        .enumerate()
    {
        let (x, y) = ((index as u32 % W) as f32 + 0.5, (index as u32 / W) as f32 + 0.5);
        if !(x0..x1).contains(&x) || !(y0..y1).contains(&y) {
            continue;
        }
        inside += 1;
        let [r0, b0] = [p[0], p[2]].map(i32::from);
        let [r1, g1, b1] = [q[0], q[1], q[2]].map(i32::from);
        // Redder than the screen-space frame, and red over green and blue.
        if r1 - b1 > r0 - b0 + 8 && r1 > g1 && r1 > b1 {
            red += 1;
        }
    }
    assert!(
        red * 4 >= inside && red >= 6,
        "the pond shows the cube: {red} of {inside} pixels in its mirror image's box turned red"
    );
    // Away from the mirror image, the planar sky reads close to the sky the trace falls back
    // to: no pixel jumps.
    let far = screen_space
        .as_chunks::<4>()
        .0
        .iter()
        .zip(planar.as_chunks::<4>().0)
        .filter(|(p, q)| p.iter().zip(q.iter()).any(|(a, b)| a.abs_diff(*b) > 64))
        .count();
    assert!(
        far <= inside,
        "{far} pixels changed by more than a quarter of the range"
    );
}

/// The planar path leaves a wavy body that has no planar reflection of its own byte for byte as
/// it was: none drawn, one drawn and turned off, one drawn for another plane. With one drawn for
/// its own plane, the same frame changes (the binding is live).
#[test]
fn wavy_body_without_its_planar_reflection_is_unchanged() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let body = wavy();
    let (none, none_stats) = render(&device, &body, Planar::None);
    assert!(!none_stats.planar_reflection, "no reflection drawn, none bound");

    let (cleared, cleared_stats) = render(&device, &body, Planar::Cleared);
    assert!(
        !cleared_stats.planar_reflection,
        "a cleared reflection is not bound"
    );
    assert_eq!(
        differing(&none, &cleared),
        0,
        "turned off: the frame is the frame without it"
    );

    let (other, other_stats) = render(&device, &body, Planar::At(LEVEL - 20.0));
    assert!(
        other_stats.planar_reflection,
        "another plane's reflection is bound for this camera"
    );
    assert_eq!(
        differing(&none, &other),
        0,
        "a reflection of another plane leaves the body as it was"
    );

    let (own, own_stats) = render(&device, &body, Planar::At(LEVEL));
    assert!(own_stats.planar_reflection);
    dump("planar_wavy_none", &none);
    dump("planar_wavy_own", &own);
    assert!(
        differing(&none, &own) > (W * H / 50) as usize,
        "the body's own planar reflection changes it"
    );
}

/// A tilted mirror, beside the calm pond. The off-screen cube's image lands on the mirror,
/// disjoint from the pond's image of [`CUBE`].
const MIRROR_CENTER: [f32; 3] = [1.745, 1.4, -2.0];
const MIRROR_NORMAL: [f32; 3] = [-0.5631124, 0.51621133, 0.64531416];
const OFFSCREEN: [f32; 3] = [-0.698, 3.64, 0.8];
const OFF_HALF: f32 = 0.45;

fn quat_y_to(normal: Vec3) -> Quat {
    let dot = Vec3::Y.dot(normal).clamp(-1.0, 1.0);
    if dot > 0.9999 {
        Quat::IDENTITY
    } else if dot < -0.9999 {
        Quat::from_rotation_x(std::f32::consts::PI)
    } else {
        Quat::from_axis_angle(Vec3::Y.cross(normal).normalize(), dot.acos())
    }
}

fn orient_mesh(
    vertices: &[regia_render::LabVertex],
    rotation: Quat,
    origin: Vec3,
) -> Vec<regia_render::LabVertex> {
    let linear = Mat3::from_quat(rotation);
    vertices
        .iter()
        .map(|vertex| {
            let position = linear * Vec3::from_array(vertex.position) + origin;
            let normal = (linear * Vec3::from_array(vertex.normal)).normalize_or_zero();
            let tangent = linear * Vec3::new(vertex.tangent[0], vertex.tangent[1], vertex.tangent[2]);
            regia_render::LabVertex {
                position: position.to_array(),
                normal: normal.to_array(),
                tangent: [tangent.x, tangent.y, tangent.z, vertex.tangent[3]],
                ..*vertex
            }
        })
        .collect()
}

fn axis_corners(center: Vec3, half: f32) -> [Vec3; 8] {
    let mut corners = [Vec3::ZERO; 8];
    for corner in 0..8_u32 {
        let sign = |bit: u32| if corner & bit == 0 { -half } else { half };
        corners[corner as usize] = center + Vec3::new(sign(1), sign(2), sign(4));
    }
    corners
}

fn mirror_corners() -> [Vec3; 8] {
    let rotation = quat_y_to(Vec3::from_array(MIRROR_NORMAL).normalize());
    let linear = Mat3::from_quat(rotation);
    let half = Vec3::new(0.7, 0.015, 0.55);
    let mut corners = [Vec3::ZERO; 8];
    for corner in 0..8_u32 {
        let sign = |bit: u32| if corner & bit == 0 { -1.0 } else { 1.0 };
        let local = Vec3::new(sign(1) * half.x, sign(2) * half.y, sign(4) * half.z);
        corners[corner as usize] = linear * local + Vec3::from_array(MIRROR_CENTER);
    }
    corners
}

/// Screen box of points that are in front of the eye. Returns whether every point is in front.
fn screen_box(points: &[Vec3]) -> (f32, f32, f32, f32, bool) {
    let main = main_clip_from_world();
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    let mut front = true;
    for point in points {
        let clip = main * point.extend(1.0);
        if clip.w <= 0.0 {
            front = false;
        }
        let x = (clip.x / clip.w * 0.5 + 0.5) * W as f32;
        let y = (0.5 - clip.y / clip.w * 0.5) * H as f32;
        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
    }
    (x0, y0, x1, y1, front)
}

fn boxes_disjoint(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> bool {
    a.2 <= b.0 || b.2 <= a.0 || a.3 <= b.1 || b.3 <= a.1
}

fn box_inside(inner: (f32, f32, f32, f32), outer: (f32, f32, f32, f32)) -> bool {
    inner.0 >= outer.0 && inner.1 >= outer.1 && inner.2 <= outer.2 && inner.3 <= outer.3
}

/// Pixels in `region` that became redder than the screen-space frame.
fn redder(before: &[u8], after: &[u8], region: (f32, f32, f32, f32)) -> (usize, usize) {
    let (x0, y0, x1, y1) = region;
    let (mut inside, mut red) = (0_usize, 0_usize);
    for (index, (p, q)) in before
        .as_chunks::<4>()
        .0
        .iter()
        .zip(after.as_chunks::<4>().0)
        .enumerate()
    {
        let (x, y) = ((index as u32 % W) as f32 + 0.5, (index as u32 / W) as f32 + 0.5);
        if !(x0..x1).contains(&x) || !(y0..y1).contains(&y) {
            continue;
        }
        inside += 1;
        let [r0, b0] = [p[0], p[2]].map(i32::from);
        let [r1, g1, b1] = [q[0], q[1], q[2]].map(i32::from);
        if r1 - b1 > r0 - b0 + 8 && r1 > g1 && r1 > b1 {
            red += 1;
        }
    }
    (inside, red)
}

/// The pond, a tilted mirror, the high cube and a second red cube that the main view cannot see.
fn mirror_lab() -> LabScene {
    let mut scene = lab();
    let (off, off_i) = regia_render::box_mesh([OFF_HALF; 3]);
    scene.meshes.push(LabMesh {
        vertices: regia_render::translate_mesh(&off, OFFSCREEN),
        indices: off_i,
        material: 0,
        ..LabMesh::unskinned()
    });
    scene.materials.push(LabMaterial {
        base_color: [0.02, 0.02, 0.03, 1.0],
        metallic: 1.0,
        roughness: 0.0,
        emissive: [0.0, 0.0, 0.0],
        emissive_intensity: 0.0,
        ..LabMaterial::default()
    });
    let (mirror, mirror_i) = regia_render::box_mesh([0.7, 0.015, 0.55]);
    let normal = Vec3::from_array(MIRROR_NORMAL).normalize();
    scene.meshes.push(LabMesh {
        vertices: orient_mesh(&mirror, quat_y_to(normal), Vec3::from_array(MIRROR_CENTER)),
        indices: mirror_i,
        material: 1,
        ..LabMesh::unskinned()
    });
    scene
}

fn render_planes(device: &RenderDevice, lab: &LabScene, planes: &[ReflectionPlane]) -> Vec<u8> {
    let scene = lab.as_frame_scene_with_quality(FrameQuality::LAB);
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_enabled(Some(false));
    let water = WaterRenderer::new(device);
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock {
        tick: 120,
        ..WaterClock::default()
    });
    water.set_bodies(&[&pond()]);
    water.set_ambient_lux(15_000.0);
    renderer.set_translucent_layers(vec![water.layer()]);
    for (slot, plane) in planes.iter().copied().enumerate() {
        renderer
            .render_planar_reflection(
                device,
                slot as u32,
                lab.as_frame_scene_with_quality(FrameQuality::LAB),
                plane,
                &settings(),
            )
            .unwrap_or_else(|err| panic!("planar reflection: {err}"));
    }
    renderer
        .render_offscreen(device, &scene)
        .unwrap_or_else(|err| panic!("main frame: {err}"))
        .pixels
}

/// A flat mirror and a calm pond both show a red cube the main camera cannot see, so a
/// screen-space reflection has nothing to trace. No golden: the check is the rise in red
/// against the same scene drawn without the planar views.
#[test]
fn a_mirror_and_calm_water_show_an_offscreen_cube() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let main = main_clip_from_world();
    for corner in axis_corners(Vec3::from_array(OFFSCREEN), OFF_HALF) {
        let clip = main * corner.extend(1.0);
        assert!(clip.w <= 0.0, "the second cube is on screen: {clip}");
    }
    let water_box = mirrored_cube_box();
    let mirror_plane =
        ReflectionPlane::through(Vec3::from_array(MIRROR_CENTER), Vec3::from_array(MIRROR_NORMAL))
            .unwrap_or_else(|| panic!("the mirror plane is finite"));
    let image: Vec<Vec3> = axis_corners(Vec3::from_array(OFFSCREEN), OFF_HALF)
        .into_iter()
        .map(|point| mirror_plane.mirror_point(point))
        .collect();
    let (ix0, iy0, ix1, iy1, image_front) = screen_box(&image);
    assert!(image_front, "the mirror image is behind the eye");
    let image_box = (ix0, iy0, ix1, iy1);
    let (mx0, my0, mx1, my1, mirror_front) = screen_box(&mirror_corners());
    assert!(mirror_front, "the mirror is behind the eye");
    let mirror_box = (mx0, my0, mx1, my1);
    assert!(
        box_inside(image_box, mirror_box),
        "the image ({image_box:?}) is outside the mirror ({mirror_box:?})"
    );
    assert!(
        boxes_disjoint(image_box, water_box),
        "the mirror image overlaps the pond's image"
    );
    let scene = mirror_lab();
    let screen_space = render_planes(&device, &scene, &[]);
    let planar = render_planes(
        &device,
        &scene,
        &[ReflectionPlane::horizontal(LEVEL), mirror_plane],
    );
    dump("mirror_and_pond_screen_space", &screen_space);
    dump("mirror_and_pond_planar", &planar);
    let (water_inside, water_red) = redder(&screen_space, &planar, water_box);
    assert!(
        water_red * 4 >= water_inside && water_red >= 6,
        "the pond shows the high cube: {water_red} of {water_inside}"
    );
    let (mirror_inside, mirror_red) = redder(&screen_space, &planar, image_box);
    assert!(
        mirror_red * 4 >= mirror_inside && mirror_red >= 6,
        "the mirror shows the off-screen cube: {mirror_red} of {mirror_inside}"
    );
}
