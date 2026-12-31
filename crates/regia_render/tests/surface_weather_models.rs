// SPDX-License-Identifier: MPL-2.0
//! Surface weather on model shapes (spec 99 § 6.3): rigid, skinned and instanced meshes, through the
//! forward and the visibility path.
//!
//! - Snow follows the shading normal. A 16-sided cylinder with smooth vertex normals takes the
//!   cover of a 256-sided one at the same points; the flat normal of each side would step from full
//!   cover to none across one edge. A normal map tilts the cover on a slope, and does not hold
//!   snow on a vertical wall.
//! - The occlusion view covers skinned and instanced meshes where they are drawn, not where they
//!   were bound, and a skinned roof that turns inside its bound redraws the view. A roof of
//!   persistent instances redraws it when the set comes and when it goes.
//!
//! No goldens: every check compares two renders made here.

use std::f32::consts::TAU;
use std::sync::Arc;

use regia_asset_pipeline::meshlet::{MeshletAttributes, MeshletSettings, build_meshlet_mesh_with_attributes};
use regia_core::glam::{Mat4, Vec3, Vec4};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, JointMatrix, LabMaterial, LabMesh, LabScene,
    LabTexture, LabVertex, MeshletBuilder, PostSettings, RenderDevice, ShadowCast, SurfaceWeatherFrame,
    visbuffer::VisInstanceSet,
};
use regia_test_utils::serial_gpu::{SerialGpu, serial_device};

const W: u32 = 320;
const H: u32 = 240;
const EYE: [f32; 3] = [0.0, 9.0, 9.0];
const FOV_Y: f32 = 0.8;
/// The cylinder's radius (m); its axis is X through the origin.
const RADIUS: f32 = 3.0;
/// Sides of the coarse cylinder: 22.5° each, one edge at 45°.
const COARSE: usize = 16;
/// Sides of the reference: 1.4° each.
const FINE: usize = 256;
/// The largest difference in cover between the coarse and the fine cylinder.
const COVER_TOLERANCE: f32 = 0.15;

const SNOW: SurfaceWeatherFrame = SurfaceWeatherFrame {
    snow_cover: 1.0,
    ..SurfaceWeatherFrame::DRY
};
const WET: SurfaceWeatherFrame = SurfaceWeatherFrame {
    wetness: 1.0,
    ..SurfaceWeatherFrame::DRY
};

fn device() -> SerialGpu {
    match serial_device() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// Near-black, so a frame's luminance under snow is the cover, not the material.
fn dark() -> LabMaterial {
    LabMaterial {
        base_color: [0.02, 0.02, 0.02, 1.0],
        roughness: 0.9,
        ..LabMaterial::default()
    }
}

/// Mid grey, porous: what a wetness check reads.
fn grey() -> LabMaterial {
    LabMaterial {
        base_color: [0.5, 0.5, 0.5, 1.0],
        roughness: 0.9,
        ..LabMaterial::default()
    }
}

/// A quad facing the side its corners wind around, `n` its vertex normal, tangent +X.
fn quad(corners: [[f32; 3]; 4], n: [f32; 3], material: usize) -> LabMesh {
    LabMesh {
        vertices: corners
            .into_iter()
            .zip([[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]])
            .map(|(p, uv)| LabVertex::from_pos_normal_uv(p, n, uv))
            .collect(),
        indices: vec![0, 2, 1, 0, 3, 2],
        material,
        ..LabMesh::unskinned()
    }
}

/// A horizontal square of half size `half` at `center`.
fn slab(center: [f32; 3], half: [f32; 2], material: usize) -> LabMesh {
    let [x, y, z] = center;
    quad(
        [
            [x - half[0], y, z - half[1]],
            [x + half[0], y, z - half[1]],
            [x + half[0], y, z + half[1]],
            [x - half[0], y, z + half[1]],
        ],
        [0.0, 1.0, 0.0],
        material,
    )
}

/// An open cylinder about X, `half` long each way, with smooth vertex normals.
fn cylinder(sides: usize, half: f32) -> LabMesh {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for i in 0..=sides {
        let (s, c) = (TAU * i as f32 / sides as f32).sin_cos();
        for x in [-half, half] {
            vertices.push(LabVertex::from_pos_normal_uv(
                [x, RADIUS * c, RADIUS * s],
                [0.0, c, s],
                [0.0, 0.0],
            ));
        }
    }
    for i in 0..sides as u32 {
        let (a, b, c, d) = (2 * i, 2 * i + 1, 2 * i + 3, 2 * i + 2);
        indices.extend([a, c, b, a, d, c]);
    }
    LabMesh {
        vertices,
        indices,
        ..LabMesh::unskinned()
    }
}

/// `mesh` with every vertex shared by two joints of one pose. A mesh that follows a single joint is
/// drawn as a rigid one and would not reach the skinning.
fn skinned(mut mesh: LabMesh, joint: Mat4) -> LabMesh {
    for v in &mut mesh.vertices {
        v.joints = [0, 1, 0, 0];
        v.weights = [0.5, 0.5, 0.0, 0.0];
    }
    mesh.joints = vec![JointMatrix::from_mat4(joint); 2];
    mesh
}

fn lab(materials: Vec<LabMaterial>, meshes: Vec<LabMesh>) -> LabScene {
    LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: [0.0; 3],
        fov_y: FOV_Y,
        near: 0.1,
        far: 60.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 14.0,
        ambient_lux: 20_000.0,
        double_sided: true,
        post: Some(PostSettings {
            exposure_ev: 14.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials,
        meshes,
    }
}

fn builder() -> MeshletBuilder {
    Arc::new(|vertices: &[LabVertex], indices: &[u32]| {
        let positions: Vec<[f32; 3]> = vertices.iter().map(|v| v.position).collect();
        let normals: Vec<[f32; 3]> = vertices.iter().map(|v| v.normal).collect();
        let uvs: Vec<[f32; 2]> = vertices.iter().map(|v| v.uv).collect();
        let attributes = Some(MeshletAttributes {
            normals: &normals,
            uvs: &uvs,
        });
        build_meshlet_mesh_with_attributes(&positions, attributes, indices, &MeshletSettings::default()).ok()
    })
}

/// The last of three identical frames (the occlusion view is drawn in the frame that plans it).
/// `shared` gives every mesh one mesh and material key, so they draw as instances.
fn settle(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    lab: &LabScene,
    shared: bool,
    visibility: bool,
) -> Vec<u8> {
    let mut scene = lab.as_frame_scene_with_quality(FrameQuality {
        visibility_buffer: visibility,
        ..FrameQuality::LAB
    });
    for (i, mesh) in scene.meshes.iter_mut().enumerate() {
        mesh.object_key = 0x99_2000 + i as u64;
        if shared {
            mesh.mesh_key = 0x99_0001;
            mesh.material_key = 0x99_1000;
        }
    }
    let mut pixels = Vec::new();
    for _ in 0..3 {
        pixels = match renderer.render_offscreen(device, &scene) {
            Ok(frame) => frame.pixels,
            Err(err) => panic!("frame: {err}"),
        };
    }
    pixels
}

/// A fresh renderer's frame of `lab` under `weather`, with the occlusion view when `view`.
fn render(
    device: &RenderDevice,
    lab: &LabScene,
    weather: SurfaceWeatherFrame,
    view: bool,
    shared: bool,
) -> Vec<u8> {
    let mut renderer = FrameRenderer::new();
    renderer.set_surface_weather(weather);
    if view {
        renderer.set_precipitation_occlusion_budget(Some((512, 32.0)), 16_384);
    }
    settle(&mut renderer, device, lab, shared, false)
}

fn project(p: Vec3) -> (usize, usize) {
    let view = regia_render::view_math::look_at_view(Vec3::from_array(EYE), Vec3::ZERO, Vec3::Y);
    let proj =
        regia_core::glam::camera::rh::proj::directx::perspective(FOV_Y, W as f32 / H as f32, 0.1, 60.0);
    let clip: Vec4 = proj * view * p.extend(1.0);
    let ndc = clip / clip.w;
    (
        ((ndc.x * 0.5 + 0.5) * W as f32) as usize,
        ((0.5 - ndc.y * 0.5) * H as f32) as usize,
    )
}

fn srgb_to_linear(c: u8) -> f32 {
    let c = f32::from(c) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Mean linear green of a 3×3 window around a world point.
fn light(pixels: &[u8], p: Vec3) -> f32 {
    let (x, y) = project(p);
    let mut sum = 0.0;
    for j in y - 1..=y + 1 {
        for i in x - 1..=x + 1 {
            sum += srgb_to_linear(pixels[(j * W as usize + i) * 4 + 1]);
        }
    }
    sum / 9.0
}

/// The cylinder's surface point at `degrees` from the top toward the camera.
fn on_cylinder(x: f32, degrees: f32) -> Vec3 {
    let (s, c) = degrees.to_radians().sin_cos();
    Vec3::new(x, RADIUS * c, RADIUS * s)
}

/// Compares the snow of the coarse frame with the fine frame's from the top to the side at `x`, as
/// fractions of the fine cylinder's fully covered top.
fn assert_same_cover(coarse: &[u8], fine: &[u8], x: f32, what: &str) {
    let full = light(fine, on_cylinder(x, 0.0));
    let bare = light(fine, on_cylinder(x, 85.0));
    assert!(full > 5.0 * bare, "{what}: top {full}, side {bare}");
    for degrees in [5.0, 15.0, 28.0, 38.0, 42.0, 48.0, 52.0, 62.0, 75.0] {
        let p = on_cylinder(x, degrees);
        let (a, b) = (light(coarse, p) / full, light(fine, p) / full);
        assert!(
            (a - b).abs() < COVER_TOLERANCE,
            "{what} at {degrees} degrees: the coarse cylinder shows {a} of full snow, the fine one {b}"
        );
    }
}

#[test]
fn snow_follows_the_smooth_shape_of_a_coarse_mesh() {
    let device = device();
    let coarse = lab(vec![dark()], vec![cylinder(COARSE, 4.0)]);
    let fine = lab(vec![dark()], vec![cylinder(FINE, 4.0)]);
    let reference = render(&device, &fine, SNOW, false, false);
    assert_same_cover(
        &render(&device, &coarse, SNOW, false, false),
        &reference,
        0.4,
        "forward",
    );
    let mut renderer = FrameRenderer::new();
    renderer.set_surface_weather(SNOW);
    renderer.set_meshlet_builder(Some(builder()));
    let visible = settle(&mut renderer, &device, &coarse, false, true);
    let stats = renderer.visbuffer_stats();
    assert!(
        stats.instances >= 1,
        "the visibility path drew the mesh: {stats:?}"
    );
    assert_same_cover(&visible, &reference, 0.4, "visibility");
}

/// The bind pose lies three eighths of a turn from the drawn pose, plus half a side: neither the
/// bind normals nor the flat sides give the reference's cover.
#[test]
fn snow_follows_the_posed_normals_of_a_skinned_mesh() {
    let device = device();
    let turn = Mat4::from_rotation_x(135.0_f32.to_radians());
    let coarse = lab(vec![dark()], vec![skinned(cylinder(COARSE, 4.0), turn)]);
    let fine = lab(vec![dark()], vec![cylinder(FINE, 4.0)]);
    assert_same_cover(
        &render(&device, &coarse, SNOW, false, false),
        &render(&device, &fine, SNOW, false, false),
        0.4,
        "skinned",
    );
}

/// Three instances of one mesh, each turned by its own model matrix.
#[test]
fn snow_follows_the_smooth_shape_of_every_instance() {
    let device = device();
    let row = |sides: usize| {
        let mesh = cylinder(sides, 1.0);
        let meshes = [(-2.4, 0.0), (0.0, 90.0_f32), (2.4, 225.0)]
            .map(|(x, turn)| LabMesh {
                model: (Mat4::from_translation(Vec3::new(x, 0.0, 0.0))
                    * Mat4::from_rotation_x(turn.to_radians()))
                .to_cols_array_2d(),
                ..mesh.clone()
            })
            .to_vec();
        lab(vec![dark()], meshes)
    };
    let coarse = render(&device, &row(COARSE), SNOW, false, true);
    let fine = render(&device, &row(FINE), SNOW, false, true);
    for x in [-2.4, 0.0, 2.4] {
        assert_same_cover(&coarse, &fine, x, "instance");
    }
}

/// A constant tangent-space normal tilted by `degrees` along the bitangent.
fn tilted_map(degrees: f32) -> LabTexture {
    let (s, c) = degrees.to_radians().sin_cos();
    let byte = |v: f32| ((v * 0.5 + 0.5) * 255.0).round() as u8;
    let px = [byte(0.0), byte(s), byte(c), 255];
    LabTexture {
        width: 4,
        height: 4,
        rgba: px.iter().copied().cycle().take(4 * 4 * 4).collect(),
    }
}

/// A square in the plane that contains X and leans `degrees` from the horizontal, facing the camera.
fn leaning(degrees: f32, map: f32) -> LabScene {
    let (s, c) = degrees.to_radians().sin_cos();
    let along = Vec3::new(0.0, -s, c) * 2.0;
    let across = Vec3::X * 2.0;
    let material = LabMaterial {
        normal_map: (map != 0.0).then(|| tilted_map(map)),
        normal_scale: 1.0,
        ..dark()
    };
    lab(
        vec![material],
        vec![quad(
            [-across - along, across - along, across + along, -across + along].map(|v| v.to_array()),
            [0.0, c, s],
            0,
        )],
    )
}

/// On a 45° slope the bare geometry holds some of the snow. Bumps that face up hold more and bumps
/// that face out hold less. The sign of the map's bitangent is not this test's subject, so it takes
/// the two tilts and asks for one of each.
#[test]
fn a_normal_map_grades_the_snow_on_a_slope() {
    let device = device();
    let at = |degrees, map| {
        let dry = light(
            &render(
                &device,
                &leaning(degrees, map),
                SurfaceWeatherFrame::DRY,
                false,
                false,
            ),
            Vec3::ZERO,
        );
        light(
            &render(&device, &leaning(degrees, map), SNOW, false, false),
            Vec3::ZERO,
        ) - dry
    };
    let full = at(0.0, 0.0);
    let plain = at(45.0, 0.0) / full;
    let (a, b) = (at(45.0, 22.0) / full, at(45.0, -22.0) / full);
    let (up, out) = (a.max(b), a.min(b));
    assert!(
        up > plain + 0.2 && out < plain - 0.08,
        "bumps facing up {up}, flat {plain}, bumps facing out {out}"
    );
    // A vertical wall stays bare however its map tilts: a bump is not a ledge.
    for map in [40.0, -40.0] {
        let wall = at(88.0, map) / full;
        assert!(wall < 0.02, "a wall with a {map} degree map took {wall}");
    }
}

/// Two meshes in the open and two under a roof, each pair one skinned or two instances. The skinned
/// ones are bound on the other side of the roof's edge.
#[test]
fn the_occlusion_view_covers_skinned_and_instanced_meshes_where_they_are_drawn() {
    let device = device();
    let open = Vec3::new(2.5, 0.0, 0.0);
    // Seen past the roof's edge: the roof is 1.2 m up and ends at z = 0.8.
    let roofed = Vec3::new(-2.5, 0.0, 0.3);
    let roof = slab([-2.5, 1.2, -1.0], [1.6, 1.8], 0);
    let flip = Mat4::from_translation(Vec3::new(5.0, 0.0, -0.3));
    let back = flip.inverse();
    let plate = |at: Vec3| slab(at.to_array(), [1.0, 1.0], 0);
    let skins = lab(
        vec![grey()],
        vec![
            roof.clone(),
            skinned(plate(roofed), flip),
            skinned(plate(open), back),
        ],
    );
    let instances = {
        // The roof is an instance too: one mesh, one key.
        let unit = slab([0.0; 3], [1.0, 1.0], 0);
        let place = |at: Vec3, scale: Vec3| LabMesh {
            model: (Mat4::from_translation(at) * Mat4::from_scale(scale)).to_cols_array_2d(),
            ..unit.clone()
        };
        lab(
            vec![grey()],
            vec![
                place(Vec3::new(-2.5, 1.2, -1.0), Vec3::new(1.6, 1.0, 1.8)),
                place(roofed, Vec3::ONE),
                place(open, Vec3::ONE),
            ],
        )
    };
    for (what, scene, shared) in [("skinned", &skins, false), ("instanced", &instances, true)] {
        let dry = render(&device, scene, SurfaceWeatherFrame::DRY, true, shared);
        for (weather, name) in [(WET, "wetness"), (SNOW, "snow")] {
            let frame = render(&device, scene, weather, true, shared);
            let moved = |p: Vec3| (light(&frame, p) / light(&dry, p) - 1.0).abs();
            assert!(
                moved(open) > 0.25,
                "{what}, {name} in the open moved {}",
                moved(open)
            );
            assert!(
                moved(roofed) < 0.03,
                "{what}, {name} under the roof moved {}",
                moved(roofed)
            );
        }
    }
}

/// A skinned roof: a long card on a joint whose bind box is square, so a quarter turn about the
/// vertical moves the card and not the bound. The turn is exact: a rounded sine would move the bound
/// by a few bits, which redraws the view whatever the pose does.
fn turning_roof(turned: bool) -> LabScene {
    let mut card = slab([0.0, 1.2, 0.0], [2.4, 0.4], 0);
    for (x, z) in [(-2.4, -2.4), (2.4, -2.4), (2.4, 2.4), (-2.4, 2.4)] {
        card.vertices.push(LabVertex::from_pos_normal_uv(
            [x, 1.2, z],
            [0.0, 1.0, 0.0],
            [0.0; 2],
        ));
    }
    let turn = if turned {
        Mat4::from_cols(Vec4::NEG_Z, Vec4::Y, Vec4::X, Vec4::W)
    } else {
        Mat4::IDENTITY
    };
    lab(
        vec![grey()],
        vec![slab([0.0; 3], [6.0, 6.0], 0), skinned(card, turn)],
    )
}

#[test]
fn a_skinned_roof_that_turns_inside_its_bound_redraws_the_view() {
    let device = device();
    let mut warm = FrameRenderer::new();
    warm.set_surface_weather(WET);
    warm.set_precipitation_occlusion_budget(Some((512, 32.0)), 16_384);
    let _ = settle(&mut warm, &device, &turning_roof(false), false, false);
    let redraws =
        |renderer: &FrameRenderer| renderer.precipitation_occlusion().map_or(0, |info| info.redraws);
    let held = redraws(&warm);
    let _ = settle(&mut warm, &device, &turning_roof(false), false, false);
    assert_eq!(redraws(&warm), held, "a held pose keeps the view");
    // Past the settle window of a caster that stopped moving.
    let mut turned = Vec::new();
    for _ in 0..14 {
        turned = settle(&mut warm, &device, &turning_roof(true), false, false);
    }
    let fresh = render(&device, &turning_roof(true), WET, true, false);
    // The first is under the roof's old place only, the second under its new place only.
    for p in [Vec3::new(1.6, 0.0, 0.0), Vec3::new(0.0, 0.0, 1.9)] {
        let (a, b) = (light(&turned, p), light(&fresh, p));
        assert!(
            (a - b).abs() < 0.03 * b,
            "at {p} the turned roof leaves {a}, a fresh frame {b}"
        );
    }
    assert!(
        redraws(&warm) <= held + 2,
        "{} redraws for one change of pose",
        redraws(&warm) - held
    );
}

/// A roof of persistent instances (`set_instance_set`) that comes and goes without a change in the
/// mesh list: no caster stands for it in the view's key, and the view follows it all the same.
#[test]
fn a_roof_of_persistent_instances_that_comes_and_goes_redraws_the_view() {
    let device = device();
    let scene = lab(vec![grey()], vec![slab([0.0; 3], [6.0, 6.0], 0)]);
    let unit = slab([0.0; 3], [1.0, 1.0], 0);
    let material = grey();
    let models = [-2.5, 0.0].map(|x| {
        (Mat4::from_translation(Vec3::new(x, 1.2, -1.0)) * Mat4::from_scale(Vec3::new(1.2, 1.0, 1.8)))
            .to_cols_array_2d()
    });
    let install = |renderer: &mut FrameRenderer| {
        renderer.set_instance_set(
            0x99_3000,
            &VisInstanceSet {
                mesh_key: 0x99_3001,
                vertices: &unit.vertices,
                indices: &unit.indices,
                material_key: 0x99_3002,
                material: &material,
                models: &models,
                shadow: ShadowCast::All,
                instance_shadows: &[],
            },
        )
    };
    let start = || {
        let mut renderer = FrameRenderer::new();
        renderer.set_meshlet_builder(Some(builder()));
        renderer.set_surface_weather(WET);
        renderer.set_precipitation_occlusion_budget(Some((512, 32.0)), 16_384);
        renderer
    };
    let redraws =
        |renderer: &FrameRenderer| renderer.precipitation_occlusion().map_or(0, |info| info.redraws);
    // Seen past the roof's edge: the roof is 1.2 m up and ends at z = 0.8.
    let roofed = Vec3::new(-2.5, 0.0, 0.3);
    let mut fresh = start();
    assert!(install(&mut fresh), "the path takes the roof");
    let sheltered = light(&settle(&mut fresh, &device, &scene, false, true), roofed);
    let mut warm = start();
    let open = light(&settle(&mut warm, &device, &scene, false, true), roofed);
    assert!(
        (open / sheltered - 1.0).abs() > 0.25,
        "the roof keeps the ground dry: {sheltered} under it, {open} in the open"
    );
    let before = redraws(&warm);
    assert!(install(&mut warm), "the path takes the roof");
    let covered = light(&settle(&mut warm, &device, &scene, false, true), roofed);
    assert!(
        (covered - sheltered).abs() < 0.03 * sheltered,
        "the ground under the new roof is {covered}, a fresh frame's {sheltered}"
    );
    let with_roof = redraws(&warm);
    let _ = settle(&mut warm, &device, &scene, false, true);
    assert_eq!(redraws(&warm), with_roof, "a held set keeps the view");
    assert!(warm.remove_instance_set(0x99_3000));
    let cleared = light(&settle(&mut warm, &device, &scene, false, true), roofed);
    assert!(
        (cleared - open).abs() < 0.03 * open,
        "the ground without the roof is {cleared}, before it {open}"
    );
    assert!(redraws(&warm) > with_roof && with_roof > before);
}
