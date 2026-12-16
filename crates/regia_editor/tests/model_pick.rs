// SPDX-License-Identifier: MPL-2.0
//! Picking a loaded model on the off-screen orbit stage.
//!
//! A pixel of the stage image maps to the ray through its center with the stage's own camera
//! (`OrbitCamera::framing`, the image aspect, the near and far planes) and its own part matrices
//! (turntable × placement). The nearest placed part wins; the hit names the part by its slice
//! index (so two parts with one name stay apart), the triangle, the world hit point, the
//! geometric world normal and the distance from the eye. No entity world holds the geometry.

use std::sync::{Arc, Mutex};

use glam::{Mat3, Mat4, Quat, Vec2, Vec3};
use regia_agent::extension::AgentExtension;
use regia_app::prelude::World;
use regia_editor::asset_viewer::{
    OrbitCamera, PlacedPart, placed_part_object_key, render_placed_part_overrides,
    render_placed_part_overrides_with,
};
use regia_editor::mesh_source::ModelPart;
use regia_editor::model_pick::{FacePolicy, ModelPickError, ModelPickHit, ModelStage};
use regia_editor::preview_scene::{PreviewContext, PreviewSpin};
use regia_render::{
    CpuMesh, FrameQuality, FrameRenderer, LabMaterial, LabVertex, RenderDevice, RenderOverride,
};
use serde_json::{Value, json};

const BOUNDS: (Vec3, Vec3) = (Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 1.0, 1.0));
const SIZE: [u32; 2] = [96, 64];

fn mesh(triangles: &[[Vec3; 3]]) -> Arc<CpuMesh> {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for tri in triangles {
        let normal = (tri[1] - tri[0]).cross(tri[2] - tri[0]).normalize_or_zero();
        for corner in tri {
            indices.push(vertices.len() as u32);
            vertices.push(LabVertex::from_pos_normal_uv(
                corner.to_array(),
                normal.to_array(),
                [0.0, 0.0],
            ));
        }
    }
    Arc::new(CpuMesh { vertices, indices })
}

/// A `2 * half` square in the XY plane at `z`, wound counter-clockwise seen from +Z.
fn quad(half: f32, z: f32) -> Arc<CpuMesh> {
    let (a, b, c, d) = (
        Vec3::new(-half, -half, z),
        Vec3::new(half, -half, z),
        Vec3::new(half, half, z),
        Vec3::new(-half, half, z),
    );
    mesh(&[[a, b, c], [a, c, d]])
}

fn part(mesh: &Arc<CpuMesh>, double_sided: bool) -> ModelPart {
    ModelPart {
        mesh: mesh.clone(),
        material: Arc::new(LabMaterial {
            base_color: [0.6, 0.6, 0.6, 1.0],
            roughness: 0.8,
            double_sided,
            ..LabMaterial::default()
        }),
        material_name: "shared".into(),
    }
}

fn stage(yaw: f32, pitch: f32, size: [u32; 2]) -> ModelStage {
    ModelStage::new(BOUNDS, yaw, pitch, size, &PreviewContext::default()).expect("a stage")
}

fn center_pixel(size: [u32; 2]) -> [u32; 2] {
    [size[0] / 2, size[1] / 2]
}

fn near(a: Vec3, b: Vec3, tolerance: f32) -> bool {
    (a - b).length() <= tolerance
}

fn pick(
    stage: &ModelStage,
    parts: &[PlacedPart<'_>],
    pixel: [u32; 2],
    faces: FacePolicy,
) -> Option<ModelPickHit> {
    stage.pick(parts, pixel, faces).expect("pixel inside the image")
}

/// The hit lands back inside the pixel it was picked from, by the stage's own camera and by the
/// shared view camera.
fn assert_projects_into(stage: &ModelStage, hit: &ModelPickHit, pixel: [u32; 2]) {
    let size = stage.image_size();
    let fsize = [size[0] as f32, size[1] as f32];
    let center = Vec2::new(pixel[0] as f32 + 0.5, pixel[1] as f32 + 0.5);
    let orbit = stage
        .camera()
        .project(hit.position, fsize)
        .expect("in front of the eye");
    assert!(
        (Vec2::from_array(orbit) - center).length() < 0.02,
        "orbit projection {orbit:?} vs pixel center {center:?}"
    );
    let view = stage
        .view_camera()
        .project(hit.position, Vec2::from_array(fsize))
        .expect("in front of the eye");
    assert!(
        (view - center).length() < 0.02,
        "view projection {view:?} vs pixel center {center:?}"
    );
}

#[test]
fn the_stage_matches_the_renderers_camera() {
    // The renderer widens the vertical field of view only on a horizontal-plus profile; the
    // stage draws with the editor profile and the plain vertical field of view.
    const { assert!(!FrameQuality::EDITOR.horizontal_plus) };
    let stage = stage(0.6, 0.35, [200, 120]);
    assert_eq!(stage.camera(), OrbitCamera::framing(BOUNDS, 0.6, 0.35));
    let view = stage.view_camera();
    assert_eq!(
        (view.eye, view.target, view.fov_y, view.near, view.far, view.ortho),
        (
            stage.camera().eye,
            stage.camera().target,
            stage.camera().fov_y,
            stage.camera().near,
            stage.camera().far,
            false
        )
    );
    // The same size clamp as the off-screen render: at least 16 pixels a side.
    assert_eq!(stage.image_size(), [200, 120]);
    let narrow =
        ModelStage::new(BOUNDS, 0.0, 0.0, [4, 300], &PreviewContext::default()).expect("a narrow pane");
    assert_eq!(narrow.image_size(), [16, 300]);
}

#[test]
fn overlapping_parts_return_the_nearest_part_with_full_hit_data() {
    let front = part(&quad(0.5, 0.3), false);
    let back = part(&quad(0.8, -0.2), false);
    let stage = stage(0.0, 0.0, SIZE);
    // The far part comes first in the slice: the nearest wins, not the first or the last.
    let parts = [
        PlacedPart::new(&back, Mat4::IDENTITY),
        PlacedPart::new(&front, Mat4::IDENTITY),
    ];
    let pixel = center_pixel(SIZE);
    let hit = pick(&stage, &parts, pixel, FacePolicy::Drawn).expect("a hit");
    assert_eq!(hit.part, 1);
    assert_eq!(hit.object_key, placed_part_object_key(1));
    assert!(hit.triangle < 2, "triangle {}", hit.triangle);
    assert!((hit.position.z - 0.3).abs() < 1e-4, "{:?}", hit.position);
    assert!(near(hit.normal, Vec3::Z, 1e-5), "{:?}", hit.normal);
    assert!(hit.front_face);
    let eye = stage.camera().eye;
    assert!(
        (hit.distance - (hit.position - eye).length()).abs() < 1e-4,
        "distance from the eye"
    );
    assert!(
        (hit.depth - (hit.position - eye).dot((stage.camera().target - eye).normalize())).abs() < 1e-4,
        "depth along the view axis"
    );
    assert!((hit.barycentric.element_sum() - 1.0).abs() < 1e-5);
    assert_projects_into(&stage, &hit, pixel);

    // A pixel the front part does not cover falls through to the back part.
    let camera = stage.camera();
    let edge = camera
        .project(Vec3::new(0.65, 0.0, -0.2), [SIZE[0] as f32, SIZE[1] as f32])
        .expect("visible");
    let pixel = [edge[0] as u32, edge[1] as u32];
    let hit = pick(&stage, &parts, pixel, FacePolicy::Drawn).expect("the back part");
    assert_eq!(hit.part, 0);
    assert!((hit.position.z + 0.2).abs() < 1e-4);
    assert_projects_into(&stage, &hit, pixel);
}

#[test]
fn every_hit_projects_back_into_its_pixel_at_any_aspect_and_orbit() {
    let slab = part(&quad(0.9, 0.0), true);
    let turned = Mat4::from_rotation_y(0.3) * Mat4::from_rotation_x(-0.2);
    for size in [[200, 100], [100, 200], [17, 300], [16, 16]] {
        for (yaw, pitch) in [(0.0, 0.0), (0.6, 0.35), (-1.1, -0.5), (2.5, 1.2)] {
            let stage = stage(yaw, pitch, size);
            let toward_eye = (stage.camera().eye - stage.camera().target).normalize();
            // A fixed tilt, and a slab turned to face the eye so it covers the image center at
            // every orbit.
            let facing = Mat4::from_quat(Quat::from_rotation_arc(Vec3::Z, toward_eye));
            for (placement, label) in [(turned, "turned"), (facing, "facing")] {
                let parts = [PlacedPart::new(&slab, placement)];
                let mut hits = 0;
                for y in 0..size[1] {
                    for x in 0..size[0] {
                        if let Some(hit) = pick(&stage, &parts, [x, y], FacePolicy::Both) {
                            hits += 1;
                            assert_projects_into(&stage, &hit, [x, y]);
                            // The hit lies on the placed plane.
                            let local = placement.inverse().transform_point3(hit.position);
                            assert!(
                                local.z.abs() < 1e-4,
                                "{label} {local:?} at {size:?} {yaw} {pitch}"
                            );
                        }
                    }
                }
                // Seen nearly edge-on the slab is thinner than a pixel and may cover no pixel
                // center; at any steeper angle it must be hit.
                let normal = placement.transform_vector3(Vec3::Z).normalize();
                if normal.dot(toward_eye).abs() > 0.2 {
                    assert!(hits > 0, "the {label} slab is in view at {size:?} {yaw} {pitch}");
                }
            }
        }
    }
}

#[test]
fn translated_rotated_and_nonuniformly_scaled_parts_hit_where_they_are_drawn() {
    // A ramp tilted 45° about Y, so a nonuniform scale bends its normal the inverse-transpose way.
    let ramp = mesh(&[[
        Vec3::new(-0.3, -0.3, 0.3),
        Vec3::new(0.3, -0.3, -0.3),
        Vec3::new(0.0, 0.4, 0.0),
    ]]);
    let ramp_part = part(&ramp, true);
    let object_normal = (Vec3::new(0.6, 0.0, -0.6))
        .cross(Vec3::new(0.3, 0.7, -0.3))
        .normalize();
    let stage = stage(0.4, 0.2, [160, 120]);
    for model in [
        Mat4::from_translation(Vec3::new(0.3, -0.2, 0.1)),
        Mat4::from_rotation_translation(Quat::from_rotation_y(0.7), Vec3::new(-0.1, 0.0, 0.2)),
        Mat4::from_scale_rotation_translation(
            Vec3::new(2.0, 0.7, 1.0),
            Quat::from_rotation_z(0.25),
            Vec3::new(0.0, 0.1, 0.0),
        ),
    ] {
        let parts = [PlacedPart::new(&ramp_part, model)];
        let centroid = model.transform_point3(Vec3::new(0.0, -0.0667, 0.0));
        let at = stage.camera().project(centroid, [160.0, 120.0]).expect("visible");
        let pixel = [at[0] as u32, at[1] as u32];
        let hit = pick(&stage, &parts, pixel, FacePolicy::Both).expect("the ramp");
        assert_projects_into(&stage, &hit, pixel);
        let normal_matrix = Mat3::from_mat4(model).inverse().transpose();
        let want = (normal_matrix * object_normal).normalize();
        assert!(
            near(hit.normal, want, 1e-4),
            "{model:?}: {:?} vs {want:?}",
            hit.normal
        );
        let local = model.inverse().transform_point3(hit.position);
        assert!(
            (local - Vec3::new(-0.3, -0.3, 0.3)).dot(object_normal).abs() < 1e-4,
            "on the ramp's plane: {local:?}"
        );
    }
    // The scaled case really does differ from transforming the normal by the model matrix.
    let scaled = Mat3::from_diagonal(Vec3::new(2.0, 0.7, 1.0));
    assert!(!near(
        (scaled * object_normal).normalize(),
        (scaled.inverse().transpose() * object_normal).normalize(),
        1e-2
    ));
}

#[test]
fn a_mirrored_placement_is_picked_as_the_stage_culls_it() {
    // Mirroring X turns the quad's counter-clockwise winding clockwise on screen. The stage does
    // not flip the cull for a mirroring matrix, so the drawn policy misses the quad's former
    // front, and "both" reports the hit on its back with the drawn winding's normal.
    let single = part(&quad(0.5, 0.0), false);
    let mirror = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    let stage = stage(0.0, 0.0, SIZE);
    let parts = [PlacedPart::new(&single, mirror)];
    let pixel = center_pixel(SIZE);
    assert!(pick(&stage, &parts, pixel, FacePolicy::Drawn).is_none());
    let hit = pick(&stage, &parts, pixel, FacePolicy::Both).expect("both faces");
    assert!(!hit.front_face);
    assert!(near(hit.normal, Vec3::NEG_Z, 1e-5), "{:?}", hit.normal);
    assert!(
        near(hit.smooth_normal, Vec3::NEG_Z, 1e-5),
        "{:?}",
        hit.smooth_normal
    );
    // A mirrored part seen from behind shows its drawn front.
    let behind = ModelStage::new(
        BOUNDS,
        std::f32::consts::PI,
        0.0,
        SIZE,
        &PreviewContext::default(),
    )
    .expect("stage");
    let hit = pick(&behind, &parts, pixel, FacePolicy::Drawn).expect("drawn front from behind");
    assert!(hit.front_face);
    assert!(near(hit.normal, Vec3::NEG_Z, 1e-5));
    // A double-sided material is drawn from both sides, so the drawn policy hits it.
    let two_sided = part(&quad(0.5, 0.0), true);
    let parts = [PlacedPart::new(&two_sided, mirror)];
    assert!(pick(&stage, &parts, pixel, FacePolicy::Drawn).is_some());
}

#[test]
fn back_faces_follow_the_face_policy() {
    // Wound clockwise seen from the eye (+Z): a back face.
    let away = mesh(&[[
        Vec3::new(-0.5, -0.5, 0.0),
        Vec3::new(0.0, 0.5, 0.0),
        Vec3::new(0.5, -0.5, 0.0),
    ]]);
    let one_sided = part(&away, false);
    let two_sided = part(&away, true);
    let stage = stage(0.0, 0.0, SIZE);
    let pixel = center_pixel(SIZE);
    let single = [PlacedPart::new(&one_sided, Mat4::IDENTITY)];
    assert!(pick(&stage, &single, pixel, FacePolicy::Drawn).is_none());
    assert!(pick(&stage, &single, pixel, FacePolicy::Front).is_none());
    let hit = pick(&stage, &single, pixel, FacePolicy::Both).expect("both");
    assert!(!hit.front_face);
    assert!(near(hit.normal, Vec3::NEG_Z, 1e-5));
    let double = [PlacedPart::new(&two_sided, Mat4::IDENTITY)];
    assert!(pick(&stage, &double, pixel, FacePolicy::Drawn).is_some());
    assert!(pick(&stage, &double, pixel, FacePolicy::Front).is_none());

    for (name, policy) in [
        ("drawn", FacePolicy::Drawn),
        ("front", FacePolicy::Front),
        ("both", FacePolicy::Both),
    ] {
        assert_eq!(FacePolicy::from_name(name), Some(policy));
        assert_eq!(policy.as_str(), name);
    }
    assert_eq!(FacePolicy::from_name("back"), None);
    assert_eq!(FacePolicy::default(), FacePolicy::Drawn);
}

#[test]
fn misses_empty_panes_and_outside_pixels() {
    let small = part(&quad(0.1, 0.0), false);
    let stage = stage(0.0, 0.0, SIZE);
    let parts = [PlacedPart::new(&small, Mat4::IDENTITY)];
    assert!(
        pick(&stage, &parts, [0, 0], FacePolicy::Both).is_none(),
        "a corner misses"
    );
    assert!(
        pick(&stage, &[], center_pixel(SIZE), FacePolicy::Both).is_none(),
        "no parts"
    );

    for size in [[0, 64], [64, 0], [0, 0]] {
        let error = ModelStage::new(BOUNDS, 0.0, 0.0, size, &PreviewContext::default())
            .expect_err("an empty pane has no pixels");
        assert_eq!(error, ModelPickError::EmptyPane);
        assert_eq!(error.reason(), "empty_pane");
    }
    for pixel in [[SIZE[0], 0], [0, SIZE[1]], [u32::MAX, u32::MAX]] {
        let error = stage
            .pick(&parts, pixel, FacePolicy::Both)
            .expect_err("outside the image");
        assert!(matches!(error, ModelPickError::OutsideImage { .. }), "{error:?}");
        assert_eq!(error.reason(), "outside_image");
    }
    for bounds in [
        (Vec3::splat(f32::NAN), Vec3::ONE),
        (Vec3::ZERO, Vec3::splat(f32::INFINITY)),
    ] {
        let error = ModelStage::new(bounds, 0.0, 0.0, SIZE, &PreviewContext::default())
            .expect_err("no camera frames non-finite bounds");
        assert_eq!(error.reason(), "view_invalid");
    }
    let error = ModelStage::new(BOUNDS, f32::NAN, 0.0, SIZE, &PreviewContext::default())
        .expect_err("a non-finite orbit");
    assert_eq!(error.reason(), "view_invalid");
}

#[test]
fn degenerate_triangles_and_singular_placements_are_skipped() {
    // A zero-area sliver in front of a real triangle: the ray passes through to the real one.
    let sliver_then_real = mesh(&[
        [
            Vec3::new(-0.5, 0.0, 0.5),
            Vec3::new(0.0, 0.0, 0.5),
            Vec3::new(0.5, 0.0, 0.5),
        ],
        [
            Vec3::new(-0.5, -0.5, 0.0),
            Vec3::new(0.5, -0.5, 0.0),
            Vec3::new(0.0, 0.5, 0.0),
        ],
    ]);
    let real = part(&sliver_then_real, false);
    let flat = part(&quad(0.5, 0.4), false);
    let stage = stage(0.0, 0.0, SIZE);
    // A part flattened to zero width (a singular matrix) draws nothing and picks nothing.
    let parts = [
        PlacedPart::new(&flat, Mat4::from_scale(Vec3::new(0.0, 1.0, 1.0))),
        PlacedPart::new(&real, Mat4::IDENTITY),
    ];
    let hit = pick(&stage, &parts, center_pixel(SIZE), FacePolicy::Both).expect("the real triangle");
    assert_eq!((hit.part, hit.triangle), (1, 1));
    assert_eq!(hit.indices, [3, 4, 5]);
}

#[test]
fn duplicate_parts_are_told_apart_by_index() {
    // One mesh, one material name, two placements: the index is the identity.
    let shared = quad(0.3, 0.0);
    let (left, right) = (part(&shared, false), part(&shared, false));
    let stage = stage(0.0, 0.0, SIZE);
    let (at_left, at_right) = (Vec3::new(-0.5, 0.0, 0.0), Vec3::new(0.5, 0.0, 0.0));
    let parts = [
        PlacedPart::new(&left, Mat4::from_translation(at_left)),
        PlacedPart::new(&right, Mat4::from_translation(at_right)),
    ];
    for (index, point) in [(0, at_left), (1, at_right)] {
        let at = stage
            .camera()
            .project(point, [SIZE[0] as f32, SIZE[1] as f32])
            .expect("visible");
        let hit = pick(&stage, &parts, [at[0] as u32, at[1] as u32], FacePolicy::Drawn).expect("hit");
        assert_eq!(hit.part, index);
        assert_eq!(hit.object_key, placed_part_object_key(index));
    }
}

#[test]
fn the_turntable_turns_the_picked_geometry() {
    let off_center = part(&quad(0.25, 0.0), true);
    let mut scene = PreviewContext::default();
    scene.settings.auto_rotate = true;
    scene.spin = PreviewSpin::default();
    scene.spin.angle = std::f32::consts::FRAC_PI_2;
    let turned = ModelStage::new(BOUNDS, 0.0, 0.0, SIZE, &scene).expect("stage");
    let place = Mat4::from_translation(Vec3::new(0.6, 0.0, 0.0));
    assert!(
        near(
            turned
                .part_model(&PlacedPart::new(&off_center, place))
                .transform_point3(Vec3::ZERO),
            Vec3::new(0.0, 0.0, -0.6),
            1e-5
        ),
        "a quarter turn about the bounds' vertical axis"
    );
    let parts = [PlacedPart::new(&off_center, place)];
    let still = stage(0.0, 0.0, SIZE);
    let size = [SIZE[0] as f32, SIZE[1] as f32];
    let where_still = still
        .camera()
        .project(Vec3::new(0.6, 0.0, 0.0), size)
        .expect("visible");
    assert!(
        pick(
            &still,
            &parts,
            [where_still[0] as u32, where_still[1] as u32],
            FacePolicy::Both
        )
        .is_some()
    );
    // Turned a quarter, the part stands edge-on at the center, so its old pixel is empty.
    assert!(
        pick(
            &turned,
            &parts,
            [where_still[0] as u32, where_still[1] as u32],
            FacePolicy::Both
        )
        .is_none()
    );
}

#[test]
fn a_custom_ray_picks_without_a_pixel() {
    let front = part(&quad(0.5, 0.3), false);
    let stage = stage(0.0, 0.0, SIZE);
    let parts = [PlacedPart::new(&front, Mat4::IDENTITY)];
    let (origin, direction) = stage.pixel_ray(Vec2::new(SIZE[0] as f32 * 0.5, SIZE[1] as f32 * 0.5));
    assert!(near(direction, Vec3::NEG_Z, 1e-5), "{direction:?}");
    // The ray starts on the near plane, so geometry between the eye and the near plane is clipped.
    let eye = stage.camera().eye;
    assert!(((origin - eye).length() - stage.camera().near).abs() < 1e-3);
    let hit = stage
        .pick_ray(&parts, origin, direction, FacePolicy::Drawn)
        .expect("the quad");
    assert!((hit.position.z - 0.3).abs() < 1e-4);
}

// --- GPU: the pick agrees with the drawn image --------------------------------------------------

static GPU_STAGE: Mutex<()> = Mutex::new(());

fn gpu() -> Option<RenderDevice> {
    match RenderDevice::shared_headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skipped: no headless GPU adapter ({err})");
            None
        }
    }
}

fn rgb(image: &egui::ColorImage, x: u32, y: u32) -> [i32; 3] {
    let c = image.pixels[(y as usize) * image.width() + x as usize];
    [i32::from(c.r()), i32::from(c.g()), i32::from(c.b())]
}

#[test]
fn picks_agree_with_the_pixels_a_tint_changes() {
    let _guard = GPU_STAGE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = gpu() else { return };
    let size = [128u32, 96];
    let (vertices, indices) = regia_render::box_mesh([0.35, 0.35, 0.35]);
    let cube = Arc::new(CpuMesh { vertices, indices });
    let a = part(&cube, false);
    let b = part(&cube, false);
    let c = part(&quad(0.4, 0.0), false);
    let placements = [
        Mat4::from_translation(Vec3::new(-0.45, 0.1, 0.0)),
        Mat4::from_scale_rotation_translation(
            Vec3::new(1.4, 0.6, 1.0),
            Quat::from_rotation_y(0.5),
            Vec3::new(0.45, -0.1, 0.2),
        ),
        // Mirrored: the quad's drawn side faces away from the camera, so nothing is drawn.
        Mat4::from_scale_rotation_translation(
            Vec3::new(-1.0, 1.0, 1.0),
            Quat::IDENTITY,
            Vec3::new(0.0, 0.55, 0.5),
        ),
    ];
    let models = [&a, &b, &c];
    let plain: Vec<PlacedPart<'_>> = models
        .iter()
        .zip(placements)
        .map(|(part, model)| PlacedPart::new(part, model))
        .collect();
    let stage = ModelStage::new(BOUNDS, 0.3, 0.25, size, &PreviewContext::default()).expect("stage");
    let mut renderer = FrameRenderer::new();
    let render = |renderer: &mut FrameRenderer, parts: &[PlacedPart<'_>]| {
        render_placed_part_overrides_with(
            renderer,
            &device,
            parts,
            BOUNDS,
            0.3,
            0.25,
            size,
            &PreviewContext::default(),
        )
        .expect("off-screen render")
    };
    let base = render(&mut renderer, &plain);
    let picks: Vec<Option<usize>> = (0..size[1])
        .flat_map(|y| (0..size[0]).map(move |x| [x, y]))
        .map(|pixel| {
            stage
                .pick(&plain, pixel, FacePolicy::Drawn)
                .expect("inside")
                .map(|hit| hit.part)
        })
        .collect();
    let at = |x: u32, y: u32| picks[(y * size[0] + x) as usize];
    let mut checked = [0usize; 3];
    let mut empty_checked = 0usize;
    for (index, counted) in checked.iter_mut().enumerate() {
        let mut tinted = plain.clone();
        tinted[index] = tinted[index].with_override(RenderOverride::tinted([1.0, 0.0, 0.0, 1.0]));
        let image = render(&mut renderer, &tinted);
        for y in 2..size[1] - 2 {
            for x in 2..size[0] - 2 {
                let here = at(x, y);
                // Edge pixels (anti-aliasing, the sub-pixel jitter) are left out: the 5×5
                // neighbourhood must agree.
                let interior = (y - 2..=y + 2).all(|ny| (x - 2..=x + 2).all(|nx| at(nx, ny) == here));
                if !interior {
                    continue;
                }
                let delta: i32 = rgb(&image, x, y)
                    .iter()
                    .zip(rgb(&base, x, y))
                    .map(|(p, q)| (p - q).abs())
                    .sum();
                if here == Some(index) {
                    assert!(
                        delta > 12,
                        "part {index} picked at ({x},{y}) but the tint left it ({delta})"
                    );
                    *counted += 1;
                } else {
                    assert!(
                        delta <= 12,
                        "part {index} tinted ({x},{y}), picked {here:?} ({delta})"
                    );
                    if here.is_none() {
                        empty_checked += 1;
                    }
                }
            }
        }
    }
    assert!(
        checked[0] > 50 && checked[1] > 50,
        "both cubes picked: {checked:?}"
    );
    assert_eq!(checked[2], 0, "the mirrored quad is culled and not picked");
    assert!(empty_checked > 100, "background pixels checked: {empty_checked}");
}

// --- Agent: editor.model_pick ---------------------------------------------------------------------

fn glb(json: &Value, bin: &[u8]) -> Vec<u8> {
    let mut json_bytes = serde_json::to_vec(json).expect("fixture json");
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut out = Vec::with_capacity(total);
    out.extend(b"glTF");
    out.extend(2u32.to_le_bytes());
    out.extend((total as u32).to_le_bytes());
    out.extend((json_bytes.len() as u32).to_le_bytes());
    out.extend(b"JSON");
    out.extend(&json_bytes);
    out.extend((bin.len() as u32).to_le_bytes());
    out.extend(b"BIN\0");
    out.extend(bin);
    out
}

/// Three nodes of one quad mesh: two named "Wheel" (left and right), one mirrored "Hood" on top
/// whose baked winding the loader flips back so its front still faces +Z.
fn wheels_glb() -> Vec<u8> {
    let quad: [f32; 18] = [
        -0.4, -0.4, 0.0, 0.4, -0.4, 0.0, 0.4, 0.4, 0.0, -0.4, -0.4, 0.0, 0.4, 0.4, 0.0, -0.4, 0.4, 0.0,
    ];
    let bin: Vec<u8> = quad.iter().flat_map(|v| v.to_le_bytes()).collect();
    let json = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0, 1, 2] }],
        "nodes": [
            { "name": "Wheel", "mesh": 0, "translation": [-0.6, -0.5, 0.0] },
            { "name": "Wheel", "mesh": 0, "translation": [0.6, -0.5, 0.0] },
            { "name": "Hood", "mesh": 0, "translation": [0.0, 0.5, 0.2], "scale": [-1.0, 1.0, 1.0] }
        ],
        "materials": [{ "name": "Paint" }],
        "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 }, "material": 0 }] }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": bin.len() }],
        "accessors": [{
            "bufferView": 0, "componentType": 5126, "count": 6, "type": "VEC3",
            "min": [-0.4, -0.4, 0.0], "max": [0.4, 0.4, 0.0]
        }]
    });
    glb(&json, &bin)
}

fn call(world: &mut World, params: Value) -> Result<Value, (String, String)> {
    let extension = world.resource::<AgentExtension>().clone();
    let Some((_, handler)) = extension.method("editor.model_pick") else {
        return Err(("not_registered".into(), String::new()));
    };
    handler(world, &params).map_err(|e| {
        let data = e.data.as_ref();
        let text = |key: &str| {
            data.and_then(|d| d.get(key))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        (text("reason"), e.message.clone())
    })
}

fn vec3(value: &Value) -> Vec3 {
    let list: Vec<f32> = value
        .as_array()
        .expect("a list")
        .iter()
        .filter_map(Value::as_f64)
        .map(|n| n as f32)
        .collect();
    assert_eq!(list.len(), 3, "{value}");
    Vec3::new(list[0], list[1], list[2])
}

#[test]
fn model_pick_selects_a_node_part_through_the_agent_protocol() {
    let root = regia_test_utils::unique_temp_dir("model-pick-agent");
    std::fs::create_dir_all(root.join("assets")).expect("assets dir");
    std::fs::write(root.join("Regia.toml"), "[project]\nname = \"g\"\n").expect("manifest");
    let file = root.join("assets/wheels.glb");
    let tmp = root.join("assets/wheels.glb.tmp");
    std::fs::write(&tmp, wheels_glb()).expect("glb");
    std::fs::rename(&tmp, &file).expect("glb rename");

    // No render device and no entity for the geometry: picking is CPU only.
    let mut world = World::new();
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.clone()),
    });
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    regia_editor::agent_ext::install(&mut world);
    let entities = world.iter_entities().count();

    let (width, height) = (160u32, 120u32);
    let base =
        json!({ "path": "assets/wheels.glb", "width": width, "height": height, "yaw": 0.0, "pitch": 0.0 });
    let at = |x: u32, y: u32| {
        let mut params = base.clone();
        params["x"] = json!(x);
        params["y"] = json!(y);
        params
    };
    // Where each node's center lands, by the same framing the preview uses.
    let bounds = (Vec3::new(-1.0, -0.9, 0.0), Vec3::new(1.0, 0.9, 0.2));
    let camera = OrbitCamera::framing(bounds, 0.0, 0.0);
    let screen = |p: Vec3| {
        let s = camera.project(p, [width as f32, height as f32]).expect("visible");
        (s[0] as u32, s[1] as u32)
    };

    let mut keys = Vec::new();
    for (node, center) in [
        (0u64, Vec3::new(-0.6, -0.5, 0.0)),
        (1, Vec3::new(0.6, -0.5, 0.0)),
        (2, Vec3::new(0.0, 0.5, 0.2)),
    ] {
        let (x, y) = screen(center);
        let got = call(&mut world, at(x, y)).expect("pick");
        assert_eq!(got["hit"], json!(true), "node {node}: {got}");
        assert_eq!(got["node"].as_u64(), Some(node), "{got}");
        assert_eq!(got["part"].as_u64(), Some(0));
        assert_eq!(got["pixel"], json!([x, y]));
        assert_eq!(
            (got["width"].as_u64(), got["height"].as_u64()),
            (Some(160), Some(120))
        );
        keys.push(got["object_key"].as_u64().expect("object key"));
        let position = vec3(&got["position"]);
        assert!((position.z - center.z).abs() < 1e-4, "{got}");
        // The mirrored node's front still faces the camera: its winding was flipped at load.
        assert!(near(vec3(&got["normal"]), Vec3::Z, 1e-4), "node {node}: {got}");
        assert_eq!(got["front_face"], json!(true));
        assert!(got["distance"].as_f64().is_some_and(|d| d > 0.0));
        assert!(got["triangle"].as_u64().is_some_and(|t| t < 2));
        let name = if node == 2 { "Hood" } else { "Wheel" };
        assert_eq!(got["node_name"], json!(name));
    }
    assert_eq!(
        keys,
        [0, 1, 2].map(placed_part_object_key),
        "the same keys model_preview draws"
    );

    let miss = call(&mut world, at(1, 1)).expect("a miss is not an error");
    assert_eq!(miss["hit"], json!(false), "{miss}");
    assert!(miss.get("node").is_none_or(Value::is_null));

    // A placement moves what is picked exactly as model_preview moves what is drawn.
    let (x, y) = screen(Vec3::new(-0.6, -0.5, 0.0));
    let mut moved = at(x, y);
    moved["placements"] = json!([{ "node": 0, "translate": [0.0, 0.0, -5.0] }]);
    let got = call(&mut world, moved).expect("pick");
    assert_eq!(
        got["hit"],
        json!(false),
        "the left wheel moved out of the pixel: {got}"
    );

    for (params, reason) in [
        (
            json!({ "path": "assets/wheels.glb", "x": 0, "y": 0, "width": 0 }),
            "empty_pane",
        ),
        (
            json!({ "path": "assets/wheels.glb", "x": 400, "y": 0 }),
            "outside_image",
        ),
        (json!({ "path": "assets/wheels.glb", "x": 1 }), "pixel_invalid"),
        (
            json!({ "path": "assets/wheels.glb", "x": -1, "y": 0 }),
            "pixel_invalid",
        ),
        (
            json!({ "path": "assets/wheels.glb", "x": 0, "y": 0, "faces": "back" }),
            "faces_invalid",
        ),
        (
            json!({ "path": "assets/wheels.glb", "x": 0, "y": 0, "joints": [] }),
            "skinned_pose_unsupported",
        ),
        (
            json!({ "path": "assets/wheels.glb", "x": 0, "y": 0, "placements": [{ "node": 9 }] }),
            "node_not_in_scene",
        ),
        (
            json!({ "path": "assets/missing.glb", "x": 0, "y": 0 }),
            "model_load_failed",
        ),
    ] {
        let (got, message) = call(&mut world, params.clone()).expect_err("refused");
        assert_eq!(got, reason, "{params}: {message}");
    }
    assert_eq!(
        world.iter_entities().count(),
        entities,
        "picking spawned no entity"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Three roots of one quad, each with its own flat color: red on the left, green in the middle,
/// blue on the right. The loader lists parts in bake order, which is not node order, so a preview
/// that paired drawn nodes with parts by list position would paint a node in another's color.
fn colored_roots_glb() -> Vec<u8> {
    let quad: [f32; 18] = [
        -0.3, -0.3, 0.0, 0.3, -0.3, 0.0, 0.3, 0.3, 0.0, -0.3, -0.3, 0.0, 0.3, 0.3, 0.0, -0.3, 0.3, 0.0,
    ];
    let bin: Vec<u8> = quad.iter().flat_map(|v| v.to_le_bytes()).collect();
    let material = |name: &str, color: [f32; 3]| {
        json!({
            "name": name,
            "pbrMetallicRoughness": {
                "baseColorFactor": [color[0], color[1], color[2], 1.0],
                "metallicFactor": 0.0
            }
        })
    };
    let json = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0, 1, 2] }],
        "nodes": [
            { "name": "Left", "mesh": 0, "translation": [-0.8, 0.0, 0.0] },
            { "name": "Middle", "mesh": 1, "translation": [0.0, 0.0, 0.0] },
            { "name": "Right", "mesh": 2, "translation": [0.8, 0.0, 0.0] }
        ],
        "materials": [
            material("Red", [0.9, 0.05, 0.05]),
            material("Green", [0.05, 0.9, 0.05]),
            material("Blue", [0.05, 0.05, 0.9])
        ],
        "meshes": [
            { "primitives": [{ "attributes": { "POSITION": 0 }, "material": 0 }] },
            { "primitives": [{ "attributes": { "POSITION": 0 }, "material": 1 }] },
            { "primitives": [{ "attributes": { "POSITION": 0 }, "material": 2 }] }
        ],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": bin.len() }],
        "accessors": [{
            "bufferView": 0, "componentType": 5126, "count": 6, "type": "VEC3",
            "min": [-0.3, -0.3, 0.0], "max": [0.3, 0.3, 0.0]
        }]
    });
    glb(&json, &bin)
}

/// Decodes RFC 4648 § 4 base64 (with padding) and the PNG inside it: `(width, height, RGBA8)`.
fn decode_png_base64(text: &str) -> Option<(u32, u32, Vec<u8>)> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => u32::from(c - b'A'),
            b'a'..=b'z' => u32::from(c - b'a') + 26,
            b'0'..=b'9' => u32::from(c - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let mut bytes = Vec::with_capacity(text.len() / 4 * 3);
    let (chunks, rest) = text.as_bytes().as_chunks::<4>();
    if !rest.is_empty() {
        return None;
    }
    for chunk in chunks {
        let pad = chunk.iter().rev().take_while(|c| **c == b'=').count();
        let mut word = 0_u32;
        for &c in &chunk[..4 - pad] {
            word = (word << 6) | value(c)?;
        }
        word <<= 6 * pad as u32;
        let three = [(word >> 16) as u8, (word >> 8) as u8, word as u8];
        bytes.extend_from_slice(&three[..3 - pad]);
    }
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().ok()?;
    let mut pixels = vec![0_u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut pixels).ok()?;
    pixels.truncate(info.buffer_size());
    Some((info.width, info.height, pixels))
}

#[test]
fn model_preview_draws_each_node_in_the_material_model_pick_finds_there() {
    let _guard = GPU_STAGE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = gpu() else { return };
    let root = regia_test_utils::unique_temp_dir("model-pick-preview-colors");
    std::fs::create_dir_all(root.join("assets")).expect("assets dir");
    std::fs::write(root.join("Regia.toml"), "[project]\nname = \"g\"\n").expect("manifest");
    let file = root.join("assets/colors.glb");
    let tmp = root.join("assets/colors.glb.tmp");
    std::fs::write(&tmp, colored_roots_glb()).expect("glb");
    std::fs::rename(&tmp, &file).expect("glb rename");

    let mut world = World::new();
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.clone()),
    });
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    world.insert_resource(device);
    regia_editor::agent_ext::install(&mut world);

    let (width, height) = (160u32, 120u32);
    let extension = world.resource::<AgentExtension>().clone();
    let (_, preview) = extension
        .method("editor.model_preview")
        .expect("editor.model_preview is registered");
    let bounds = (Vec3::new(-1.3, -0.5, -0.2), Vec3::new(1.3, 0.5, 0.2));
    let camera = OrbitCamera::framing(bounds, 0.0, 0.0);
    let nodes = [
        (Vec3::new(-0.8, 0.0, 0.0), 0u64, "Red", 0usize),
        (Vec3::ZERO, 1, "Green", 1),
        (Vec3::new(0.8, 0.0, 0.0), 2, "Blue", 2),
    ];
    // Node transforms are baked into each part's geometry, so with no placement any pairing of
    // drawn entries with parts draws the same image; moving one node shows which geometry its
    // entry holds. Both methods take the same placements and must agree on every node.
    for moved in [None, Some(0u64)] {
        let mut base = json!({
            "path": "assets/colors.glb", "width": width, "height": height,
            "yaw": 0.0, "pitch": 0.0, "pad": 0.2
        });
        if let Some(node) = moved {
            base["placements"] = json!([{ "node": node, "translate": [0.0, 3.0, 0.0] }]);
        }
        let image = preview(&mut world, &base).expect("preview");
        let (w, h, rgba) =
            decode_png_base64(image["png_base64"].as_str().expect("png_base64")).expect("a PNG");
        assert_eq!((w, h), (width, height));
        let pixel = |x: u32, y: u32| {
            let at = ((y * w + x) * 4) as usize;
            [rgba[at], rgba[at + 1], rgba[at + 2]].map(i32::from)
        };
        // How far `channel` stands above the other two channels at a pixel.
        let lead = |color: [i32; 3], channel: usize| {
            color[channel]
                - (0..3)
                    .filter(|c| *c != channel)
                    .map(|c| color[c])
                    .max()
                    .unwrap_or(0)
        };
        let mut seen = Vec::new();
        for (center, node, material, channel) in nodes {
            let s = camera
                .project(center, [width as f32, height as f32])
                .expect("visible");
            let (x, y) = (s[0] as u32, s[1] as u32);
            let mut params = base.clone();
            params["x"] = json!(x);
            params["y"] = json!(y);
            let got = call(&mut world, params).expect("pick");
            let color = pixel(x, y);
            if moved == Some(node) {
                assert_eq!(
                    got["hit"],
                    json!(false),
                    "node {node} moved out of the pixel: {got}"
                );
                assert!(
                    lead(color, channel) <= 30,
                    "node {node} ({material}) moved away but the preview still drew {color:?} at ({x},{y})"
                );
                continue;
            }
            assert_eq!(got["hit"], json!(true), "moved {moved:?}: {got}");
            assert_eq!(got["node"].as_u64(), Some(node), "{got}");
            assert_eq!(got["material"], json!(material), "{got}");
            assert!(
                lead(color, channel) > 30,
                "moved {moved:?}: node {node} ({material}) is picked at ({x},{y}) but the preview drew {color:?} there"
            );
            seen.push((json!(node), got["object_key"].clone()));
        }
        let objects = image["objects"].as_array().expect("objects");
        let drawn: Vec<(Value, Value)> = objects
            .iter()
            .map(|o| (o["node"].clone(), o["object_key"].clone()))
            .collect();
        for entry in &seen {
            assert!(
                drawn.contains(entry),
                "the pick's (node, object key) {entry:?} is the preview's: {drawn:?}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn reloaded_models_do_not_collide_on_reused_heap_addresses_in_the_shared_stage() {
    let _guard = GPU_STAGE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = gpu() else { return };
    let size = [128u32, 96];
    let bounds = (Vec3::new(-1.2, -0.6, -0.2), Vec3::new(1.2, 0.6, 0.2));
    let camera = OrbitCamera::framing(bounds, 0.0, 0.0);
    let project = |x: f32| {
        let p = camera
            .project(Vec3::new(x, 0.0, 0.0), [size[0] as f32, size[1] as f32])
            .expect("visible");
        (p[0] as u32, p[1] as u32)
    };
    let left_px = project(-0.6);
    let right_px = project(0.6);
    let lead = |color: [i32; 3], channel: usize| {
        color[channel]
            - (0..3)
                .filter(|c| *c != channel)
                .map(|c| color[c])
                .max()
                .unwrap_or(0)
    };
    let shifted_quad = |cx: f32| {
        let (a, b, c, d) = (
            Vec3::new(cx - 0.35, -0.35, 0.0),
            Vec3::new(cx + 0.35, -0.35, 0.0),
            Vec3::new(cx + 0.35, 0.35, 0.0),
            Vec3::new(cx - 0.35, 0.35, 0.0),
        );
        Arc::into_inner(mesh(&[[a, b, c], [a, c, d]])).expect("a new mesh has one owner")
    };
    let addresses = |model: &ModelPart| {
        (
            Arc::as_ptr(&model.mesh) as usize,
            Arc::as_ptr(&model.material) as usize,
        )
    };

    // Each round's mesh and material contents are built first. The previous round's part is
    // then dropped and the new `Arc`s are allocated straight after, with no allocation in
    // between. A heap that hands a freed block back first (glibc's per-thread cache does) puts
    // them at the freed addresses, where an address-keyed cache still holds the other side's
    // geometry. The renderer's `mesh_key`/`material_key` registry keeps a weak handle on each
    // keyed allocation, so the old block stays reserved and the keys stay apart. Reuse is up to
    // the allocator, so the test runs enough rounds that an address-keyed stage meets one.
    const ROUNDS: usize = 24;
    let mut previous: Option<ModelPart> = None;
    // Every address a part has been drawn from, with the side its geometry sat on.
    let mut drawn_at: std::collections::HashMap<usize, bool> = std::collections::HashMap::new();
    let mut reused = [0usize; 2];
    for round in 0..ROUNDS {
        let left = round.is_multiple_of(2);
        let (active_x, color, channel, active_px, empty_px) = if left {
            (-0.6, [0.9, 0.05, 0.05, 1.0], 0usize, left_px, right_px)
        } else {
            (0.6, [0.05, 0.9, 0.05, 1.0], 1usize, right_px, left_px)
        };
        let geometry = shifted_quad(active_x);
        let material = LabMaterial {
            base_color: color,
            roughness: 0.8,
            ..LabMaterial::default()
        };
        let freed = previous.as_ref().map(addresses);
        drop(previous.take());
        let model = ModelPart {
            mesh: Arc::new(geometry),
            material: Arc::new(material),
            material_name: "p".into(),
        };
        let (mesh_at, material_at) = addresses(&model);
        if let Some((mesh_was, material_was)) = freed {
            reused[0] += usize::from(mesh_was == mesh_at);
            reused[1] += usize::from(material_was == material_at);
        }
        // The mesh sits where an earlier part drew the other side's quad.
        let other_side_at_address = drawn_at.insert(mesh_at, left) == Some(!left);
        let placed = [PlacedPart::new(&model, Mat4::IDENTITY)];
        let image = render_placed_part_overrides(
            &device,
            &placed,
            bounds,
            0.0,
            0.0,
            size,
            &PreviewContext::default(),
        )
        .expect("off-screen render");
        let hit_rgb = rgb(&image, active_px.0, active_px.1);
        let empty_rgb = rgb(&image, empty_px.0, empty_px.1);
        assert!(
            lead(hit_rgb, channel) > 30,
            "round {round}: expected channel {channel} at {active_px:?}, got {hit_rgb:?} \
             (mesh at an address that drew the other side: {other_side_at_address})"
        );
        assert!(
            lead(empty_rgb, 1 - channel) <= 30,
            "round {round}: stale geometry or material at {empty_px:?}, got {empty_rgb:?} \
             (mesh at an address that drew the other side: {other_side_at_address})"
        );
        previous = Some(model);
    }
    eprintln!(
        "rounds that reused the freed address (of {}): mesh {}, material {}",
        ROUNDS - 1,
        reused[0],
        reused[1]
    );
}
