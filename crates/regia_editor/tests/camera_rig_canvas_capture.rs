// SPDX-License-Identifier: MPL-2.0
//! Offscreen evidence of the shared camera canvas without a golden baseline.

use regia_agent::extension::AgentExtension;
use regia_ecs::prelude::*;
use regia_editor::camera_panel::{CameraPanel, CameraTab};
use regia_framework::camera::director::CameraHooks;
use regia_framework::camera::driver::CameraAssets;
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Value {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension.method(method).expect("method");
    handler(world, &params).unwrap_or_else(|error| panic!("{method}: {error:?}"))
}

#[test]
fn log_15_camera_canvas_capture_has_measured_cards_at_two_ui_scales() {
    let device = regia_render::RenderDevice::shared_headless().expect("headless graphics device");
    let mut world = World::new();
    let mut assets = CameraAssets::default();
    assets.insert(
        regia_editor::camera_panel::edit::new_asset("canvas"),
        None,
        &CameraHooks::default(),
    );
    world.insert_resource(assets);
    world.insert_resource(CameraHooks::default());
    world.insert_resource(device.clone());
    let (vertices, indices) = regia_render::box_mesh([0.5, 0.5, 0.5]);
    let transform = regia_scene::Transform::default();
    let target = world
        .spawn((
            regia_scene::prelude::Name::new("PreviewTarget"),
            transform,
            regia_scene::GlobalTransform(transform.compute_affine()),
            regia_render::MeshRenderer::new(
                std::sync::Arc::new(regia_render::CpuMesh { vertices, indices }),
                std::sync::Arc::new(regia_render::LabMaterial::default()),
            ),
        ))
        .id();
    let mut selection = regia_editor::selection::Selection::default();
    selection.select(target, regia_editor::selection::SelectMode::Replace);
    world.insert_resource(selection);
    world.spawn(regia_render::DirectionalLight::default());
    let mut panel = CameraPanel::default();
    panel.selected_asset = Some("canvas".into());
    panel.tab = CameraTab::Graph;
    world.insert_resource(panel);
    regia_editor::agent_ext::install(&mut world);
    let initial = call(&mut world, "editor.camera_canvas_get", json!({}));
    call(
        &mut world,
        "editor.camera_canvas_preview",
        json!({"session":initial["session"], "revision":initial["revision"], "op":"reset", "seed":42}),
    );
    let dir = regia_test_utils::unique_temp_dir("camera-canvas-evidence");
    std::fs::create_dir_all(&dir).expect("evidence directory");
    for (name, scale) in [("normal", 1.0), ("large", 1.5)] {
        let _ = regia_editor::ui_capture::render_ui_offscreen(&device, [1500, 1800], scale, 3, |ui| {
            regia_editor::camera_panel::camera_panel(ui, &mut world)
        })
        .expect("offscreen canvas");
        let before_step = call(&mut world, "editor.camera_canvas_get", json!({}));
        if before_step["preview"]["tick"] == 0 {
            call(
                &mut world,
                "editor.camera_canvas_preview",
                json!({"session":before_step["session"], "revision":before_step["revision"], "op":"step", "steps":60}),
            );
        }
        let image = regia_editor::ui_capture::render_ui_offscreen(&device, [1500, 1800], scale, 3, |ui| {
            regia_editor::camera_panel::camera_panel(ui, &mut world)
        })
        .expect("evaluated camera view");
        let snapshot = call(&mut world, "editor.camera_canvas_get", json!({}));
        assert_eq!(snapshot["view"]["ready"], true);
        assert_eq!(snapshot["view"]["pixels_per_point"], scale);
        assert!(
            snapshot["nodes"]
                .as_array()
                .expect("cards")
                .iter()
                .all(|node| node["rect"].is_array())
        );
        let bytes = regia_editor::ui_capture::png_bytes(&image).expect("png");
        regia_test_utils::write_atomic(&dir.join(format!("canvas-{name}.png")), &bytes).expect("capture");
        regia_test_utils::write_atomic(
            &dir.join(format!("canvas-{name}.json")),
            &serde_json::to_vec_pretty(&snapshot).expect("snapshot"),
        )
        .expect("evidence");
    }
    println!("Camera canvas evidence: {}", dir.display());
}
