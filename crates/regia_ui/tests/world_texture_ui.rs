// SPDX-License-Identifier: MPL-2.0
//! Fit-audit proof and gap tests for Area 3: rendering `regia_ui` into a texture, sampling it on
//! a 3D world material, and mapping a world-space ray hit into UI coordinates.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Mutex;

use regia_app::prelude::*;
use regia_core::glam::{Affine3A, Vec3};
use regia_render::{
    Camera, DirectionalLightUniform, DynamicTexture, FrameRenderer, LabMaterial, LabMesh, LabScene,
    LabVertex, MaterialImage, MaterialImages, PostSettings, RenderDevice, RenderTarget, TextureViewSettings,
};
use regia_ui::prelude::*;
use regia_ui::render::{SharedUiRenderer, UiRenderer};
use regia_ui::world_target::{
    CameraTargetPass, PanelParams, WorldPanel, click_panel, hit_test_root, ray_panel,
};
use regia_ui::{BackgroundKind, OffscreenTarget};

static SERIAL_GPU: Mutex<()> = Mutex::new(());

const VIEW_W: u32 = 64;
const VIEW_H: u32 = 64;
const UI_W: u32 = 64;
const UI_H: u32 = 64;

const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

fn ui_app() -> App {
    let mut app = App::new();
    app.add_plugins(UiPlugin::code_only());
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    app
}

fn color(rgba: [f32; 4]) -> Background {
    Background {
        kind: BackgroundKind::Color(UiColor(rgba)),
    }
}

fn device() -> RenderDevice {
    RenderDevice::shared_headless()
        .unwrap_or_else(|err| panic!("no headless GPU (install Mesa lavapipe): {err}"))
}

/// Builds a 3D scene with one unlit 2 m x 2 m screen quad at z = 0 sampling `texture` as its
/// albedo, viewed straight-on from z = 2.5.
fn screen_scene(texture: DynamicTexture) -> LabScene {
    let screen = LabMesh {
        vertices: vec![
            LabVertex::from_pos_normal_uv([-1.0, -1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0]),
            LabVertex::from_pos_normal_uv([1.0, -1.0, 0.0], [0.0, 0.0, 1.0], [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([1.0, 1.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([-1.0, 1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
        ..LabMesh::unskinned()
    };
    LabScene {
        width: VIEW_W,
        height: VIEW_H,
        eye: [0.0, 0.0, 2.5],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 20.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings::default()),
        directional: DirectionalLightUniform::new([0.0, 0.0, -1.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [1.0, 1.0, 1.0, 1.0],
            unlit: true,
            images: MaterialImages {
                albedo: Some(MaterialImage::Dynamic(texture)),
                ..MaterialImages::EMPTY
            },
            ..LabMaterial::default()
        }],
        meshes: vec![screen],
    }
}

fn empty_backdrop_scene() -> LabScene {
    LabScene {
        width: UI_W,
        height: UI_H,
        eye: [0.0, 0.0, 2.5],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 20.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.0, 0.0, -1.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    }
}

fn pixel(pixels: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * w + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

/// Spawns a two-button UI (`ok` green left half, `cancel` blue right half) under `target`.
fn spawn_two_button_ui(app: &mut App, target: UiRoot) -> (Entity, Entity, Entity) {
    let world = app.world_mut();
    let root = world
        .spawn((
            target,
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                direction: regia_ui::style::FlexDirection::Row,
                ..Default::default()
            }),
        ))
        .id();
    let ok = world
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Percent(50.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
            Interactable::default(),
            regia_ui::NodeName("ok".into()),
            color(GREEN),
        ))
        .id();
    let cancel = world
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Percent(50.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
            Interactable::default(),
            regia_ui::NodeName("cancel".into()),
            color(BLUE),
        ))
        .id();
    world.entity_mut(root).add_children(&[ok, cancel]);
    for _ in 0..3 {
        app.update();
    }
    (root, ok, cancel)
}

/// Proves the zero-CPU-readback GPU path: `UiTarget::Camera` + `TextureViewSettings::with_texture`
/// draws `regia_ui` into a camera texture, GPU-copies it into a `DynamicTexture`, samples that
/// texture on a 3D world material in the main camera view, and maps a world-space ray hit on the
/// screen quad to UI coordinates for `hit_test_root`.
#[test]
fn camera_ui_texture_samples_on_world_material_and_maps_ray_to_ui() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut app = ui_app();

    let settings = TextureViewSettings::with_texture([UI_W, UI_H]);
    let dynamic_tex = settings.texture.clone().expect("dynamic texture");
    let cam = app
        .world_mut()
        .spawn((
            Camera {
                target: RenderTarget::Texture { asset_id: 42 },
                ..Camera::default()
            },
            settings.clone(),
        ))
        .id();
    let (ui_root, ok, cancel) = spawn_two_button_ui(&mut app, UiRoot::camera(cam));

    let handle = app.world().resource::<SharedUiRenderer>().0.clone();
    let mut renderer = FrameRenderer::new();
    renderer
        .register_pass(Box::new(CameraTargetPass::new(handle, device.clone())))
        .expect("camera pass");

    // Step 1: render the texture view with CameraTargetPass (GPU-copies UI texture to dynamic_tex).
    renderer
        .render_texture_view(&device, 42, empty_backdrop_scene().as_frame_scene(), &settings)
        .expect("render texture view");

    // Step 2: render the main 3D scene whose screen quad samples `dynamic_tex` on its material.
    let main_scene = screen_scene(dynamic_tex);
    let frame = renderer
        .render_offscreen(&device, &main_scene.as_frame_scene())
        .expect("main frame");

    // Left half of the 3D screen quad must show green, right half must show blue.
    let left = pixel(&frame.pixels, VIEW_W, VIEW_W / 4, VIEW_H / 2);
    let right = pixel(&frame.pixels, VIEW_W, (VIEW_W * 3) / 4, VIEW_H / 2);
    assert!(
        left[1] > 180 && left[0] < 100 && left[2] < 100,
        "left half of world screen material should be green (under AgX post), got {left:?}"
    );
    assert!(
        right[2] > 180 && right[0] < 100 && right[1] < 100,
        "right half of world screen material should be blue (under AgX post), got {right:?}"
    );

    // Step 3: map world-space rays hitting the 2 m x 2 m screen quad at z = 0 into UI pixels.
    let panel = PanelParams {
        transform: Affine3A::IDENTITY,
        size_m: [2.0, 2.0],
        settings: WorldPanel::default(),
    };
    let unit_to_world = panel.unit_to_world(Vec3::new(0.0, 0.0, 2.5));

    let left_hit = ray_panel(Vec3::new(-0.5, 0.0, 2.5), Vec3::NEG_Z, &unit_to_world).expect("left hit");
    let left_px = [left_hit.uv[0] * UI_W as f32, left_hit.uv[1] * UI_H as f32];
    assert_eq!(hit_test_root(app.world_mut(), ui_root, left_px), Some(ok));

    let right_hit = ray_panel(Vec3::new(0.5, 0.0, 2.5), Vec3::NEG_Z, &unit_to_world).expect("right hit");
    let right_px = [right_hit.uv[0] * UI_W as f32, right_hit.uv[1] * UI_H as f32];
    assert_eq!(hit_test_root(app.world_mut(), ui_root, right_px), Some(cancel));
}

/// Proves the `OffscreenTarget` path works onto a world material without a 3D camera, at the cost
/// of a synchronous GPU readback (`OffscreenTarget::read`) and CPU upload (`DynamicTexture::write`).
#[test]
fn offscreen_target_renders_ui_to_world_material_via_cpu_readback() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();

    let mut ui = UiRenderer::default();
    ui.set_quads(vec![
        regia_ui::UiQuad::fill([0.0, 0.0], [32.0, 64.0], UiColor(GREEN)),
        regia_ui::UiQuad::fill([32.0, 0.0], [32.0, 64.0], UiColor(BLUE)),
    ]);

    let offscreen = OffscreenTarget::new(&device, UI_W, UI_H);
    offscreen.clear(&device, [0.0, 0.0, 0.0, 1.0]);
    offscreen.draw_ui(&device, &mut ui);
    let rgba = offscreen.read(&device).expect("offscreen readback");

    let dynamic_tex = DynamicTexture::new(UI_W, UI_H, true);
    dynamic_tex.write(&rgba).expect("write dynamic texture");

    let mut renderer = FrameRenderer::new();
    let main_scene = screen_scene(dynamic_tex);
    let frame = renderer
        .render_offscreen(&device, &main_scene.as_frame_scene())
        .expect("main frame");

    let left = pixel(&frame.pixels, VIEW_W, VIEW_W / 4, VIEW_H / 2);
    let right = pixel(&frame.pixels, VIEW_W, (VIEW_W * 3) / 4, VIEW_H / 2);
    assert!(
        left[1] > 180 && left[0] < 100 && left[2] < 100,
        "left half should be green (under AgX post), got {left:?}"
    );
    assert!(
        right[2] > 180 && right[0] < 100 && right[1] < 100,
        "right half should be blue (under AgX post), got {right:?}"
    );
}

/// Concrete gap (Area 3): `click_panel` refuses `UiTarget::Camera` roots (even though they render
/// onto in-world screens via `RenderTarget::Texture` + `DynamicTexture`) and `world_target` has
/// no hover/press/drag/scroll pointer pipeline for off-window UI roots.
///
/// Run with `-- --ignored` to observe the failure.
#[test]
#[ignore = "gap(Area 3): click_panel refuses UiTarget::Camera roots"]
fn gap_click_panel_refuses_camera_texture_ui_root() {
    let mut app = ui_app();
    let cam = app
        .world_mut()
        .spawn((
            Camera {
                target: RenderTarget::Texture { asset_id: 99 },
                ..Camera::default()
            },
            TextureViewSettings::with_texture([UI_W, UI_H]),
        ))
        .id();
    let (ui_root, ok, _) = spawn_two_button_ui(&mut app, UiRoot::camera(cam));

    let click = click_panel(app.world_mut(), ui_root, [0.25, 0.5], Some(2.5));
    assert_eq!(
        click.and_then(|c| c.node),
        Some(ok),
        "click_panel should support UiTarget::Camera texture screens as well as UiTarget::WorldSpace"
    );
}
