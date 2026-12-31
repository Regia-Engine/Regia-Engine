// SPDX-License-Identifier: MPL-2.0
//! View-model overlay (ADR-16445). No golden image.
//!
//! A box inside a wall is hidden on the world path and fully visible as a view model.
//! A narrower vertical field of view covers more pixels than a wider one. With temporal
//! AA on, a camera turn leaves the view model's motion in the view-model range: the wall
//! behind it is not what the resolve follows.

use std::sync::{Arc, OnceLock};

use regia_core::glam::{Mat4, Vec3};
use regia_render::{
    CpuMesh, DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene,
    MotionField, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, ViewModelDraw,
    ViewModelSettings, box_mesh, clip_to_pixel, overlay_matrices, project_model_point, translate_mesh,
    view_math::look_at_view,
};

const W: u32 = 160;
const H: u32 = 96;

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU: {err}"),
    })
}

fn solid(rgb: [f32; 3]) -> LabMaterial {
    LabMaterial {
        base_color: [rgb[0], rgb[1], rgb[2], 1.0],
        emissive: rgb,
        emissive_intensity: 1.0,
        unlit: true,
        roughness: 1.0,
        metallic: 0.0,
        ..LabMaterial::default()
    }
}

fn scene(
    eye: [f32; 3],
    target: [f32; 3],
    fov_y: f32,
    meshes: Vec<LabMesh>,
    materials: Vec<LabMaterial>,
) -> LabScene {
    LabScene {
        width: W,
        height: H,
        eye,
        target,
        fov_y,
        near: 0.1,
        far: 80.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 0.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings::golden_deterministic()),
        directional: DirectionalLightUniform::new([0.2, -1.0, 0.3], [1.0, 1.0, 1.0], 20_000.0),
        local_lights: Vec::new(),
        materials,
        meshes,
    }
}

fn wall_mesh(half: [f32; 3], at: [f32; 3]) -> LabMesh {
    let (vertices, indices) = box_mesh(half);
    LabMesh {
        vertices: translate_mesh(&vertices, at),
        indices,
        ..LabMesh::unskinned()
    }
}

fn render(renderer: &mut FrameRenderer, lab: &LabScene, quality: FrameQuality) -> Vec<u8> {
    let frame = lab.as_frame_scene_with_quality(quality);
    match renderer.render_offscreen(device(), &frame) {
        Ok(result) => {
            assert_eq!((result.width, result.height), (W, H));
            result.pixels
        }
        Err(err) => panic!("offscreen render: {err}"),
    }
}

fn texel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
    let i = ((y * W + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

fn red_dominant(p: [u8; 4]) -> bool {
    p[0] > p[1].saturating_add(15) && p[0] > p[2].saturating_add(15)
}

fn blue_dominant(p: [u8; 4]) -> bool {
    p[2] > p[0].saturating_add(15) && p[2] > p[1].saturating_add(15)
}

fn red_span(pixels: &[u8]) -> u32 {
    let y = H / 2;
    let mut n = 0;
    for x in 0..W {
        if red_dominant(texel(pixels, x, y)) {
            n += 1;
        }
    }
    n
}

fn vm_settings(fov_deg: f32) -> ViewModelSettings {
    ViewModelSettings {
        fov_y: fov_deg.to_radians(),
        near: 0.05,
        enabled_layers: 1,
    }
}

fn draw(
    mesh: &Arc<CpuMesh>,
    material: &Arc<LabMaterial>,
    model: [[f32; 4]; 4],
    prev: [[f32; 4]; 4],
) -> ViewModelDraw {
    ViewModelDraw {
        entity_bits: 7,
        mesh: Arc::clone(mesh),
        material: Arc::clone(material),
        model,
        prev_model: prev,
    }
}

#[test]
fn a_view_model_inside_a_wall_stays_fully_visible() {
    let eye = [0.0, 0.0, 0.0];
    let target = [0.0, 0.0, -1.0];
    let fov = 60.0_f32.to_radians();
    let blue = solid([0.05, 0.05, 1.0]);
    let red = solid([1.0, 0.05, 0.05]);
    let wall = wall_mesh([4.0, 4.0, 1.0], [0.0, 0.0, -2.0]);
    let (box_v, box_i) = box_mesh([0.25, 0.25, 0.25]);
    let mut hidden = LabMesh {
        vertices: translate_mesh(&box_v, [0.0, 0.0, -2.0]),
        indices: box_i,
        ..LabMesh::unskinned()
    };
    hidden.material = 1;
    let control = scene(
        eye,
        target,
        fov,
        vec![wall.clone(), hidden],
        vec![blue.clone(), red.clone()],
    );
    let control_px = render(&mut FrameRenderer::new(), &control, FrameQuality::LAB);
    let center = texel(&control_px, W / 2, H / 2);
    assert!(
        blue_dominant(center),
        "world depth hides the box inside the wall, center {center:?}"
    );

    let (box_vertices, box_indices) = box_mesh([0.25, 0.25, 0.25]);
    let mesh = Arc::new(CpuMesh {
        vertices: box_vertices,
        indices: box_indices,
    });
    let material = Arc::new(red);
    let model = Mat4::from_translation(Vec3::new(0.0, 0.0, -2.0)).to_cols_array_2d();
    let mut renderer = FrameRenderer::new();
    renderer.set_view_model_frame(vm_settings(50.0), vec![draw(&mesh, &material, model, model)]);
    let overlay = scene(eye, target, fov, vec![wall], vec![blue]);
    let pixels = render(&mut renderer, &overlay, FrameQuality::LAB);
    for dy in -4i32..=4 {
        for dx in -4i32..=4 {
            let x = (W as i32 / 2 + dx) as u32;
            let y = (H as i32 / 2 + dy) as u32;
            let p = texel(&pixels, x, y);
            assert!(red_dominant(p), "view model pixel ({x},{y}) is {p:?}");
        }
    }
    let corner = texel(&pixels, 2, 2);
    assert!(
        blue_dominant(corner),
        "the wall remains outside the box, corner {corner:?}"
    );
}

#[test]
fn a_narrower_view_model_fov_covers_more_of_the_row() {
    let eye = [0.0, 0.0, 0.0];
    let target = [0.0, 0.0, -1.0];
    let (vertices, indices) = box_mesh([0.2, 0.2, 0.2]);
    let mesh = Arc::new(CpuMesh { vertices, indices });
    let material = Arc::new(solid([1.0, 0.05, 0.05]));
    let model = Mat4::from_translation(Vec3::new(0.0, 0.0, -2.0)).to_cols_array_2d();
    let wall = wall_mesh([6.0, 6.0, 0.1], [0.0, 0.0, -8.0]);
    let lab = scene(
        eye,
        target,
        60.0_f32.to_radians(),
        vec![wall],
        vec![solid([0.05, 0.05, 1.0])],
    );
    let span = |fov_deg: f32| {
        let mut renderer = FrameRenderer::new();
        renderer.set_view_model_frame(vm_settings(fov_deg), vec![draw(&mesh, &material, model, model)]);
        red_span(&render(&mut renderer, &lab, FrameQuality::LAB))
    };
    let narrow = span(30.0);
    let wide = span(90.0);
    assert!(narrow > wide, "30° spans {narrow} px, 90° spans {wide} px");
}

fn parent_model(yaw: f32, slide: f32) -> [[f32; 4]; 4] {
    let view = look_at_view(Vec3::ZERO, Vec3::new(yaw.sin(), 0.0, -yaw.cos()), Vec3::Y);
    let local = Mat4::from_translation(Vec3::new(slide, 0.0, -1.2));
    (view.inverse() * local).to_cols_array_2d()
}

fn predicted_pixel(yaw: f32, slide: f32) -> [u32; 2] {
    let view = look_at_view(Vec3::ZERO, Vec3::new(yaw.sin(), 0.0, -yaw.cos()), Vec3::Y);
    let model = Mat4::from_cols_array_2d(&parent_model(yaw, slide));
    let mats = overlay_matrices(
        view,
        90.0_f32.to_radians(),
        0.05,
        80.0,
        W as f32 / H as f32,
        [0.0, 0.0],
        None,
    );
    let clip = project_model_point(
        Mat4::from_cols_array_2d(&mats.unjittered_view_proj),
        model,
        Vec3::ZERO,
    );
    let px = clip_to_pixel(clip, W as f32, H as f32).expect("box in front of the camera");
    [
        (px[0].round() as u32).clamp(0, W - 1),
        (px[1].round() as u32).clamp(0, H - 1),
    ]
}

fn motion_at(field: &MotionField, x: u32, y: u32) -> [f32; 2] {
    field.motion[(y * field.width + x) as usize]
}

#[test]
fn a_camera_turn_does_not_ghost_the_view_model_along_the_wall() {
    check_camera_turn(false);
}

#[test]
fn skipped_overlay_mesh_keeps_following_velocity_slot_in_bounds() {
    check_camera_turn(true);
}

fn check_camera_turn(skip_first: bool) {
    let (vertices, indices) = box_mesh([0.05, 0.05, 0.05]);
    let mesh = Arc::new(CpuMesh { vertices, indices });
    let material = Arc::new(solid([1.0, 0.05, 0.05]));
    let wall = wall_mesh([3.0, 3.0, 0.05], [0.0, 0.0, -1.0]);
    let mut quality = FrameQuality::LAB;
    quality.taau = true;
    let mut renderer = FrameRenderer::new();
    for frame in 0..8 {
        let yaw = frame as f32 * 0.25;
        let slide = frame as f32 * 0.12;
        let model = parent_model(yaw, slide);
        let prev = if frame == 0 {
            model
        } else {
            parent_model(yaw - 0.25, slide - 0.12)
        };
        let mut draws = Vec::new();
        if skip_first {
            let empty = Arc::new(CpuMesh {
                vertices: mesh.vertices.clone(),
                indices: Vec::new(),
            });
            let mut skipped = draw(&empty, &material, model, prev);
            skipped.entity_bits = u64::MAX;
            draws.push(skipped);
        }
        draws.push(draw(&mesh, &material, model, prev));
        renderer.set_view_model_frame(vm_settings(90.0), draws);
        let lab = scene(
            [0.0, 0.0, 0.0],
            [yaw.sin(), 0.0, -yaw.cos()],
            60.0_f32.to_radians(),
            vec![wall.clone()],
            vec![solid([0.05, 0.05, 1.0])],
        );
        let pixels = render(&mut renderer, &lab, quality);
        if frame < 2 {
            continue;
        }
        let [x, y] = predicted_pixel(yaw, slide);
        let color = texel(&pixels, x, y);
        assert!(red_dominant(color), "frame {frame} pixel ({x},{y}) is {color:?}");
        let motion = match renderer.read_motion(device()) {
            Ok(Some(field)) => {
                assert_eq!((field.width, field.height), (W, H));
                motion_at(&field, x, y)
            }
            other => panic!("frame {frame} motion: {other:?}"),
        };
        let mag = (motion[0] * motion[0] + motion[1] * motion[1]).sqrt();
        assert!(
            mag > 0.005 && mag < 0.08,
            "frame {frame} motion {motion:?} magnitude {mag} at ({x},{y})"
        );
    }
}

#[test]
fn a_view_model_is_lit_by_the_world_sun_and_receives_world_shadows() {
    let eye = [0.0, 0.0, 0.0];
    let target = [0.0, 0.0, -1.0];
    let fov = 60.0_f32.to_radians();
    let diffuse_white = LabMaterial {
        base_color: [0.9, 0.9, 0.9, 1.0],
        emissive: [0.0, 0.0, 0.0],
        emissive_intensity: 0.0,
        unlit: false,
        roughness: 0.9,
        metallic: 0.0,
        ..LabMaterial::default()
    };
    let (box_vertices, box_indices) = box_mesh([0.25, 0.25, 0.25]);
    let vm_mesh = Arc::new(CpuMesh {
        vertices: box_vertices,
        indices: box_indices,
    });
    let vm_mat = Arc::new(diffuse_white.clone());
    let model = Mat4::from_translation(Vec3::new(0.0, 0.0, -2.0)).to_cols_array_2d();
    let backdrop = wall_mesh([6.0, 6.0, 0.1], [0.0, 0.0, -8.0]);
    let blocker = wall_mesh([2.0, 0.2, 2.0], [0.0, 1.2, -0.85]);

    let make_scene = |meshes: Vec<LabMesh>| {
        let mut s = scene(eye, target, fov, meshes, vec![diffuse_white.clone()]);
        s.directional_shadows = true;
        s.directional = DirectionalLightUniform::new([0.0, -0.8, -0.6], [1.0, 1.0, 1.0], 80_000.0);
        s
    };

    let mut lit_renderer = FrameRenderer::new();
    lit_renderer.set_view_model_frame(vm_settings(50.0), vec![draw(&vm_mesh, &vm_mat, model, model)]);
    let lit_px = render(
        &mut lit_renderer,
        &make_scene(vec![backdrop.clone()]),
        FrameQuality::LAB,
    );
    let lit_center = texel(&lit_px, W / 2, H / 2);

    let mut shadowed_renderer = FrameRenderer::new();
    shadowed_renderer.set_view_model_frame(vm_settings(50.0), vec![draw(&vm_mesh, &vm_mat, model, model)]);
    let shadowed_px = render(
        &mut shadowed_renderer,
        &make_scene(vec![backdrop, blocker]),
        FrameQuality::LAB,
    );
    let shadowed_center = texel(&shadowed_px, W / 2, H / 2);

    assert!(
        lit_center[0] > 40,
        "sunlit view model should be lit by the world sun, got {lit_center:?}"
    );
    assert!(
        lit_center[0] > shadowed_center[0].saturating_add(20),
        "world shadow should darken the view model: lit {lit_center:?} vs shadowed {shadowed_center:?}"
    );
}

#[test]
fn mobile_forward_draws_the_view_model_inside_a_wall() {
    let eye = [0.0, 0.0, 0.0];
    let target = [0.0, 0.0, -1.0];
    let fov = 60.0_f32.to_radians();
    let blue = solid([0.05, 0.05, 1.0]);
    let red = solid([1.0, 0.05, 0.05]);
    let wall = wall_mesh([4.0, 4.0, 1.0], [0.0, 0.0, -2.0]);
    let (box_vertices, box_indices) = box_mesh([0.25, 0.25, 0.25]);
    let mesh = Arc::new(CpuMesh {
        vertices: box_vertices,
        indices: box_indices,
    });
    let material = Arc::new(red);
    let model = Mat4::from_translation(Vec3::new(0.0, 0.0, -2.0)).to_cols_array_2d();
    let mut quality = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::MobileLow));
    quality.msaa_samples = 1;
    let mut renderer = FrameRenderer::new();
    renderer.set_view_model_frame(vm_settings(50.0), vec![draw(&mesh, &material, model, model)]);
    let overlay = scene(eye, target, fov, vec![wall], vec![blue]);
    let pixels = render(&mut renderer, &overlay, quality);
    let center = texel(&pixels, W / 2, H / 2);
    assert!(
        red_dominant(center),
        "mobile forward view model center is {center:?}"
    );
}
