// SPDX-License-Identifier: MPL-2.0
//! The combined transform tool (GIZ-10, ADR-14914): move, rotate and scale handles at once.
//!
//! The tool is picked from the viewport Tools menu or run as the `gizmo.combined` command. The
//! command ships without a default chord so it never takes the select tool's key.

use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::command_palette;
use regia_editor::selection::Selection;
use regia_editor::viewport::{EditorCamera, GizmoMode, GizmoState};
use serde_json::{Value, json};
use transform_gizmo_egui::GizmoMode as Handle;

fn edit_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>()
        .init_resource::<Selection>()
        .init_resource::<GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>()
        .init_resource::<EditorCamera>();
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let (_, handler) = world
        .resource::<regia_agent::extension::AgentExtension>()
        .method(method)
        .ok_or_else(|| format!("method `{method}` is not registered"))?;
    handler(world, &params).map_err(|err| {
        err.data
            .as_ref()
            .and_then(|d| d.get("code").or_else(|| d.get("reason")))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or(err.message)
    })
}

#[test]
fn giz_10_combined_gizmo_is_a_bindable_command_that_keeps_q_on_select() {
    let combined = command_palette::find("gizmo.combined").expect("gizmo.combined is registered");
    assert_eq!(combined.category, "Gizmo");
    assert_eq!(
        combined.shortcut, "",
        "the combined tool ships unbound so it never takes a tool key"
    );
    assert_eq!(
        command_palette::find("gizmo.select").map(|c| c.shortcut),
        Some("Q"),
        "the select tool keeps Q"
    );

    let mut app = edit_app();
    let world = app.world_mut();
    let message = command_palette::run(world, "gizmo.combined");
    assert!(message.is_some(), "the command runs");
    assert_eq!(world.resource::<GizmoState>().mode, GizmoMode::Combined);

    // All three handle families draw together. The view-axis ring is left out: the gizmo hides
    // the uniform-scale handle whenever that ring is present, and the combined tool keeps it.
    let modes = GizmoMode::Combined.handle_modes();
    let rotate_axes = Handle::RotateX | Handle::RotateY | Handle::RotateZ;
    for family in [Handle::all_translate(), rotate_axes, Handle::all_scale()] {
        assert!(modes.is_superset(family), "{modes:?} misses {family:?}");
    }
    assert!(!modes.contains(Handle::RotateView), "{modes:?}");
    assert_eq!(GizmoMode::Translate.handle_modes(), Handle::all_translate());
    assert_eq!(GizmoMode::Rotate.handle_modes(), Handle::all_rotate());
    assert_eq!(GizmoMode::Scale.handle_modes(), Handle::all_scale());
    assert_eq!(GizmoMode::from_name("combined"), Some(GizmoMode::Combined));
    assert!(GizmoMode::ALL.contains(&GizmoMode::Combined));

    // The agent surface reaches the same tool.
    command_palette::run(world, "gizmo.select");
    let set = call(world, "editor.set_tool", json!({ "tool": "combined" })).expect("set_tool");
    assert_eq!(set["tool"], "combined");
    assert_eq!(set["gizmo"], true);
    assert_eq!(world.resource::<GizmoState>().mode, GizmoMode::Combined);
    let cycled = call(world, "editor.set_tool", json!({ "cycle": true })).expect("cycle");
    assert_eq!(
        cycled["tool"], "translate",
        "Space leaves the combined tool for move"
    );
    call(world, "editor.set_gizmo", json!({ "mode": "combined" })).expect("set_gizmo");
    assert_eq!(world.resource::<GizmoState>().mode, GizmoMode::Combined);
}

/// Paints the capture overlays of one selected entity at the origin with the given tool.
fn capture_gizmo(mode: GizmoMode) -> Vec<egui::Color32> {
    use regia_editor::overlays::paint_capture_overlays_for;
    use regia_editor::render::{PaneFrame, PaneInfo};
    use regia_editor::selection::SelectMode;
    use regia_editor::views::{ViewCamera, ViewKind, ViewportLayout};

    let mut app = edit_app();
    let world = app.world_mut();
    let entity = world
        .spawn((
            regia_scene::prelude::Transform::default(),
            regia_scene::GlobalTransform::IDENTITY,
        ))
        .id();
    world
        .resource_mut::<Selection>()
        .select(entity, SelectMode::Replace);
    world.resource_mut::<GizmoState>().mode = mode;
    let view = ViewCamera::of(ViewKind::Perspective, &EditorCamera::default());
    let mut frame = PaneFrame {
        image: egui::ColorImage::filled([320, 240], egui::Color32::TRANSPARENT),
        view,
        ids: None,
        info: PaneInfo::default(),
    };
    let mut layout = ViewportLayout::default();
    layout.active_display_mut().show.grid = false;
    paint_capture_overlays_for(&mut frame, world, ViewKind::Perspective, &layout, false);
    frame.image.pixels
}

#[test]
fn giz_10_combined_capture_draws_the_rotate_ring_and_the_axes() {
    let painted = |pixels: &[egui::Color32]| -> Vec<usize> {
        (0..pixels.len())
            .filter(|&i| pixels[i] != egui::Color32::TRANSPARENT)
            .collect()
    };
    let combined = capture_gizmo(GizmoMode::Combined);
    let rotate = capture_gizmo(GizmoMode::Rotate);
    let translate = capture_gizmo(GizmoMode::Translate);
    assert!(!painted(&rotate).is_empty(), "the rotate tool draws its ring");
    assert!(!painted(&translate).is_empty(), "the move tool draws its axes");
    for (family, pixels) in [("rotate ring", &rotate), ("axis lines", &translate)] {
        let missing = painted(pixels)
            .into_iter()
            .filter(|&i| combined[i] == egui::Color32::TRANSPARENT)
            .count();
        assert_eq!(
            missing, 0,
            "the combined capture misses {missing} px of the {family}"
        );
    }
}
