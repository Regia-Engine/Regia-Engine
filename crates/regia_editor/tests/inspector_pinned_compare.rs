// SPDX-License-Identifier: MPL-2.0
//! Comparing two pinned Inspector windows with aligned rows and highlighted differences
//! (INS-15, ADR-13690) through the headless shell, `editor.inspector_compare`, and egui's
//! multi-viewport and single-window outputs.

use std::path::{Path, PathBuf};

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_editor::editor_prefs::EditorConfigPaths;
use regia_editor::inspector::pinned;
use regia_editor::os_windows::OsWindowSupport;
use regia_editor::shell::EditorShell;
use regia_render::{MeshSource, PointLight};
use regia_scene::prelude::{Name, Transform};
use serde_json::{Value, json};

fn unique_dir(label: &str) -> PathBuf {
    regia_test_utils::unique_temp_dir(&format!("pinned-compare-{label}"))
}

fn temp_project(label: &str) -> PathBuf {
    let dir = unique_dir(label);
    std::fs::create_dir_all(dir.join("assets/levels")).expect("assets");
    std::fs::write(
        dir.join("Regia.toml"),
        "[project]\nname = \"C\"\nid = \"com.example.c\"\n",
    )
    .expect("manifest");
    std::fs::write(
        dir.join("assets/levels/main.level.ron"),
        "( format_version: 1, entities: [] )",
    )
    .expect("level");
    dir
}

fn edit_app(config: &Path, root: &Path, mode: &str) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.register_type::<PointLight>()
        .register_type::<MeshSource>()
        .init_resource::<regia_editor::command::UndoStack>()
        .init_resource::<regia_editor::selection::Selection>()
        .init_resource::<regia_editor::viewport::EditorCamera>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>();
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    regia_editor::agent_ext::install(app.world_mut());
    app.world_mut().insert_resource(EditorConfigPaths::at(config));
    app.world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
    app.update();
    call(
        app.world_mut(),
        "editor.prefs_set",
        json!({ "values": { "ui.floating_windows": mode } }),
    )
    .expect("floating window mode");
    app.update();
    app
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, &params).map_err(|e| {
        e.data
            .as_ref()
            .and_then(|d| d.get("reason").or_else(|| d.get("code")))
            .and_then(Value::as_str)
            .map_or_else(|| e.message.clone(), str::to_owned)
    })
}

const MAIN: egui::Rect = egui::Rect {
    min: egui::pos2(100.0, 50.0),
    max: egui::pos2(1380.0, 850.0),
};

struct Frame {
    root: egui::FullOutput,
    windows: Vec<(egui::ViewportId, egui::FullOutput)>,
}

impl Frame {
    fn pass(&self, id: egui::ViewportId) -> Option<&egui::FullOutput> {
        self.windows.iter().find(|(v, _)| *v == id).map(|(_, out)| out)
    }
}

fn frame(shell: &mut EditorShell, ctx: &egui::Context, world: &mut World, n: u32) -> Frame {
    let mut root_raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, MAIN.size())),
        time: Some(f64::from(n) / 60.0),
        predicted_dt: 1.0 / 60.0,
        ..Default::default()
    };
    root_raw.viewports.insert(
        egui::ViewportId::ROOT,
        egui::ViewportInfo {
            inner_rect: Some(MAIN),
            ..Default::default()
        },
    );
    let mut root = ctx.run_ui(root_raw, |ui| shell.ui(ui, world, None));
    shell.frame_effects(ctx, world);
    root.textures_delta.clear();
    let children: Vec<egui::ViewportId> = root
        .viewport_output
        .keys()
        .copied()
        .filter(|id| *id != egui::ViewportId::ROOT)
        .collect();
    let mut windows = Vec::new();
    for id in children {
        let size = egui::vec2(420.0, 900.0);
        let mut raw = egui::RawInput {
            viewport_id: id,
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            time: Some(f64::from(n) / 60.0),
            predicted_dt: 1.0 / 60.0,
            ..Default::default()
        };
        raw.viewports.insert(
            id,
            egui::ViewportInfo {
                parent: Some(egui::ViewportId::ROOT),
                inner_rect: Some(egui::Rect::from_min_size(egui::pos2(1500.0, 120.0), size)),
                ..Default::default()
            },
        );
        let mut out = ctx.run_ui(raw, |ui| shell.os_window_ui(ui, id, world, None));
        out.textures_delta.clear();
        windows.push((id, out));
    }
    Frame { root, windows }
}

static FRAME: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn next_frame() -> u32 {
    FRAME.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn frames(shell: &mut EditorShell, ctx: &egui::Context, world: &mut World, count: u32) -> Frame {
    let mut last = frame(shell, ctx, world, next_frame());
    for _ in 1..count {
        last = frame(shell, ctx, world, next_frame());
    }
    last
}

fn text_center(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<egui::Pos2> {
    fn walk(shape: &egui::Shape, needle: &str) -> Option<egui::Pos2> {
        match shape {
            egui::Shape::Text(text) if text.galley.text() == needle => {
                Some(text.pos + text.galley.size() * 0.5)
            }
            egui::Shape::Vec(shapes) => shapes.iter().find_map(|s| walk(s, needle)),
            _ => None,
        }
    }
    shapes.iter().find_map(|clipped| walk(&clipped.shape, needle))
}

fn frame_with_child_events(
    shell: &mut EditorShell,
    ctx: &egui::Context,
    world: &mut World,
    n: u32,
    target: egui::ViewportId,
    events: Vec<egui::Event>,
) -> Frame {
    let mut root_raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, MAIN.size())),
        time: Some(f64::from(n) / 60.0),
        predicted_dt: 1.0 / 60.0,
        ..Default::default()
    };
    root_raw.viewports.insert(
        egui::ViewportId::ROOT,
        egui::ViewportInfo {
            inner_rect: Some(MAIN),
            ..Default::default()
        },
    );
    let mut root = ctx.run_ui(root_raw, |ui| shell.ui(ui, world, None));
    shell.frame_effects(ctx, world);
    root.textures_delta.clear();
    let children: Vec<egui::ViewportId> = root
        .viewport_output
        .keys()
        .copied()
        .filter(|id| *id != egui::ViewportId::ROOT)
        .collect();
    let mut windows = Vec::new();
    for id in children {
        let size = egui::vec2(420.0, 900.0);
        let mut raw = egui::RawInput {
            viewport_id: id,
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            time: Some(f64::from(n) / 60.0),
            predicted_dt: 1.0 / 60.0,
            events: if id == target { events.clone() } else { Vec::new() },
            ..Default::default()
        };
        raw.viewports.insert(
            id,
            egui::ViewportInfo {
                parent: Some(egui::ViewportId::ROOT),
                inner_rect: Some(egui::Rect::from_min_size(egui::pos2(1500.0, 120.0), size)),
                ..Default::default()
            },
        );
        let mut out = ctx.run_ui(raw, |ui| shell.os_window_ui(ui, id, world, None));
        out.textures_delta.clear();
        windows.push((id, out));
    }
    Frame { root, windows }
}

fn click_in_child(
    shell: &mut EditorShell,
    ctx: &egui::Context,
    world: &mut World,
    target: egui::ViewportId,
    pos: egui::Pos2,
) {
    let press = vec![
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
    ];
    let release = vec![
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ];
    frame_with_child_events(shell, ctx, world, next_frame(), target, press);
    frame_with_child_events(shell, ctx, world, next_frame(), target, release);
}

fn text_y(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<f32> {
    fn walk(shape: &egui::Shape, needle: &str) -> Option<f32> {
        match shape {
            egui::Shape::Text(text) if text.galley.text() == needle => Some(text.pos.y),
            egui::Shape::Vec(shapes) => shapes.iter().find_map(|s| walk(s, needle)),
            _ => None,
        }
    }
    shapes.iter().find_map(|clipped| walk(&clipped.shape, needle))
}

fn has_text(shapes: &[egui::epaint::ClippedShape], needle: &str) -> bool {
    text_y(shapes, needle).is_some()
}

fn has_text_containing(shapes: &[egui::epaint::ClippedShape], needle: &str) -> bool {
    fn walk(shape: &egui::Shape, needle: &str) -> bool {
        match shape {
            egui::Shape::Text(text) => text.galley.text().contains(needle),
            egui::Shape::Vec(shapes) => shapes.iter().any(|s| walk(s, needle)),
            _ => false,
        }
    }
    shapes.iter().any(|clipped| walk(&clipped.shape, needle))
}

/// Counts filled highlight rectangles painted with `color` (ignoring transparent/invisible rects).
fn count_rects_with_fill(shapes: &[egui::epaint::ClippedShape], color: egui::Color32) -> usize {
    fn walk(shape: &egui::Shape, color: egui::Color32) -> usize {
        match shape {
            egui::Shape::Rect(rect) if rect.fill == color && rect.rect.area() > 0.0 => 1,
            egui::Shape::Vec(shapes) => shapes.iter().map(|s| walk(s, color)).sum(),
            _ => 0,
        }
    }
    shapes.iter().map(|clipped| walk(&clipped.shape, color)).sum()
}

fn setup(label: &str, mode: &str) -> (App, EditorShell, egui::Context, PathBuf, PathBuf) {
    let config = unique_dir(&format!("{label}-config"));
    let root = temp_project(label);
    let mut app = edit_app(&config, &root, mode);
    app.world_mut().insert_resource(OsWindowSupport::default());
    let ctx = egui::Context::default();
    ctx.set_embed_viewports(false);
    let shell = EditorShell::new(None, Some(root.clone()));
    (app, shell, ctx, config, root)
}

fn cleanup(config: &Path, root: &Path) {
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
}

/// INS-15: toggling compare on two pinned Inspector OS windows aligns matching rows vertically
/// even when one entity has an extra component before them, highlights differing values using
/// theme tokens, supports filtering to differences only, and stays off the undo stack.
#[test]
fn compare_toggle_on_pinned_os_windows_aligns_rows_and_highlights_differences() {
    let (mut app, mut shell, ctx, config, root) = setup("os-align", "os");
    let world = app.world_mut();
    let left = world
        .spawn((
            Name::new("Lamp A"),
            Transform::from_translation(Vec3::new(1.0, 2.0, 3.0)),
            PointLight {
                intensity: 800.0,
                radius: 10.0,
                ..PointLight::default()
            },
            MeshSource {
                mesh: "builtin:cube".into(),
                material: String::new(),
            },
        ))
        .id();
    let right = world
        .spawn((
            Name::new("Lamp B"),
            Transform::from_translation(Vec3::new(5.0, 2.0, 3.0)),
            PointLight {
                intensity: 1600.0,
                radius: 10.0,
                ..PointLight::default()
            },
        ))
        .id();

    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": left.to_bits() }),
    )
    .expect("open left");
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": right.to_bits() }),
    )
    .expect("open right");
    let before = frames(&mut shell, &ctx, world, 3);
    let left_before = before.pass(pinned::viewport_id(left)).expect("left pass");
    assert!(
        has_text(&left_before.shapes, "Compare"),
        "pinned window shows the Compare toggle"
    );

    let compared = call(world, "editor.inspector_compare", json!({ "on": true })).expect("compare on");
    assert_eq!(compared["comparing"], true, "{compared}");
    assert_eq!(compared["left"], left.to_bits(), "{compared}");
    assert_eq!(compared["right"], right.to_bits(), "{compared}");
    assert!(
        compared["difference_count"].as_u64().unwrap_or(0) >= 3,
        "MeshSource fields + PointLight.intensity + Transform.translation differ: {compared}"
    );

    // Three frames let measured row heights settle across both passes.
    let out = frames(&mut shell, &ctx, world, 4);
    let left_pass = out.pass(pinned::viewport_id(left)).expect("left pass");
    let right_pass = out.pass(pinned::viewport_id(right)).expect("right pass");

    // Both windows render MeshSource (B gets aligned placeholders), PointLight, and Transform.
    assert!(
        has_text_containing(&right_pass.shapes, "MeshSource"),
        "right window shows aligned placeholder section for missing MeshSource"
    );
    assert!(
        has_text(&right_pass.shapes, "—"),
        "right window marks absent fields with placeholder dash"
    );

    // Matching fields AFTER the asymmetric MeshSource section line up at the exact same Y!
    for field in ["intensity", "radius", "translation", "scale"] {
        let ly =
            text_y(&left_pass.shapes, field).unwrap_or_else(|| panic!("left pass missing field `{field}`"));
        let ry =
            text_y(&right_pass.shapes, field).unwrap_or_else(|| panic!("right pass missing field `{field}`"));
        assert!(
            (ly - ry).abs() <= 0.5,
            "field `{field}` must align vertically: left y={ly}, right y={ry}"
        );
    }

    // Differing values stand out with the theme's accent highlight bar on both sides.
    let tokens = regia_editor::theme::ui_tokens(&ctx);
    let diff_bar = tokens.accents.unsaved;
    assert!(
        count_rects_with_fill(&left_pass.shapes, diff_bar) >= 2,
        "left window highlights differing rows with theme accent"
    );
    assert!(
        count_rects_with_fill(&right_pass.shapes, diff_bar) >= 2,
        "right window highlights differing rows with theme accent"
    );
    assert!(
        has_text(&left_pass.shapes, "≠"),
        "non-color diff marker present for accessibility"
    );

    // Differences-only hides identical fields (`radius`, `scale`) and keeps differing ones.
    let filtered =
        call(world, "editor.inspector_compare", json!({ "diffs_only": true })).expect("diffs_only");
    assert_eq!(filtered["diffs_only"], true, "{filtered}");
    let out = frames(&mut shell, &ctx, world, 3);
    let left_filtered = out.pass(pinned::viewport_id(left)).expect("left filtered");
    let right_filtered = out.pass(pinned::viewport_id(right)).expect("right filtered");
    assert!(has_text(&left_filtered.shapes, "intensity"));
    assert!(has_text(&right_filtered.shapes, "intensity"));
    assert!(
        !has_text(&left_filtered.shapes, "radius"),
        "identical field `radius` hidden when diffs_only is on"
    );
    assert!(
        !has_text(&right_filtered.shapes, "scale"),
        "identical field `scale` hidden when diffs_only is on"
    );

    // Turning compare off leaves the undo stack untouched (view state only).
    let off = call(world, "editor.inspector_compare", json!({ "on": false })).expect("compare off");
    assert_eq!(off["comparing"], false, "{off}");
    assert_eq!(
        world.resource::<regia_editor::command::UndoStack>().undo_depth(),
        0,
        "compare toggle is view state and never touches the undo stack"
    );
    cleanup(&config, &root);
}

/// INS-15 in single-window mode: both pinned Inspectors float inside the editor window, show
/// Compare, and closing one pinned window or despawning an entity cleanly ends compare.
#[test]
fn compare_in_single_window_mode_and_closing_or_despawning_ends_compare() {
    let (mut app, mut shell, ctx, config, root) = setup("single", "in_window");
    let world = app.world_mut();
    let a = world
        .spawn((
            Name::new("Alpha"),
            Transform::from_translation(Vec3::X),
            PointLight {
                intensity: 100.0,
                ..PointLight::default()
            },
        ))
        .id();
    let b = world
        .spawn((
            Name::new("Beta"),
            Transform::from_translation(Vec3::Y),
            PointLight {
                intensity: 200.0,
                ..PointLight::default()
            },
        ))
        .id();

    let reply = call(
        world,
        "editor.inspector_compare",
        json!({ "left": a.to_bits(), "right": b.to_bits() }),
    )
    .expect("compare");
    assert_eq!(reply["comparing"], true, "{reply}");
    let out = frames(&mut shell, &ctx, world, 3);
    assert!(has_text(&out.root.shapes, "Inspector: Alpha"));
    assert!(has_text(&out.root.shapes, "Inspector: Beta"));
    assert!(
        has_text(&out.root.shapes, "Differences only"),
        "single-window pinned Inspectors show compare controls"
    );

    // Closing one pinned window ends compare cleanly.
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": b.to_bits(), "close": true }),
    )
    .expect("close b");
    let status = call(world, "editor.inspector_compare", json!({})).expect("status");
    assert_eq!(
        status["comparing"], false,
        "closing a window ends compare: {status}"
    );

    // Re-open, compare again, then despawn `a`: compare ends cleanly.
    call(
        world,
        "editor.inspector_compare",
        json!({ "left": a.to_bits(), "right": b.to_bits() }),
    )
    .expect("re-compare");
    world.despawn(a);
    let status = call(world, "editor.inspector_compare", json!({})).expect("status after despawn");
    assert_eq!(
        status["comparing"], false,
        "despawning a compared entity ends compare: {status}"
    );
    cleanup(&config, &root);
}

/// INS-15 agent surface: `editor.inspector_compare` validates parameters, reports aligned
/// sections/rows, and reflects live edits and single-stack undo.
#[test]
fn compare_agent_method_reports_aligned_sections_and_validates_params() {
    let (mut app, _shell, _ctx, config, root) = setup("agent", "in_window");
    let world = app.world_mut();
    let a = world
        .spawn((
            Name::new("One"),
            Transform::default(),
            PointLight {
                intensity: 500.0,
                radius: 12.0,
                ..PointLight::default()
            },
        ))
        .id();
    let b = world
        .spawn((
            Name::new("Two"),
            Transform::default(),
            PointLight {
                intensity: 900.0,
                radius: 12.0,
                ..PointLight::default()
            },
        ))
        .id();

    // Initially off.
    let idle = call(world, "editor.inspector_compare", json!({})).expect("idle");
    assert_eq!(idle["comparing"], false, "{idle}");

    // Refusals: fewer than two pinned windows, same entity, unknown entity, bad params.
    assert_eq!(
        call(world, "editor.inspector_compare", json!({ "on": true })).expect_err("need two"),
        "need_two_pinned"
    );
    assert_eq!(
        call(
            world,
            "editor.inspector_compare",
            json!({ "left": a.to_bits(), "right": a.to_bits() }),
        )
        .expect_err("same"),
        "same_entity"
    );
    assert_eq!(
        call(
            world,
            "editor.inspector_compare",
            json!({ "left": 999_999_999_u64, "right": b.to_bits() }),
        )
        .expect_err("gone"),
        "entity_gone"
    );
    assert_eq!(
        call(world, "editor.inspector_compare", json!({ "on": "yes" })).expect_err("bad on"),
        "bad_param"
    );

    // Compare `a` and `b`.
    let report = call(
        world,
        "editor.inspector_compare",
        json!({ "left": a.to_bits(), "right": b.to_bits() }),
    )
    .expect("compare");
    assert_eq!(report["comparing"], true, "{report}");
    let sections = report["sections"].as_array().expect("sections");
    let light = sections
        .iter()
        .find(|s| s["name"] == "PointLight")
        .expect("PointLight section");
    assert_eq!(light["presence"], "both");
    assert_eq!(light["has_differences"], true);
    let rows = light["rows"].as_array().expect("rows");
    let intensity = rows
        .iter()
        .find(|r| r["path"] == "intensity")
        .expect("intensity row");
    assert_eq!(intensity["status"], "different");
    assert_eq!(intensity["differs"], true);
    let radius = rows.iter().find(|r| r["path"] == "radius").expect("radius row");
    assert_eq!(radius["status"], "same");
    assert_eq!(radius["differs"], false);

    // Editing `b`'s intensity to match `a` via the editor's single undo stack clears the diff;
    // undoing brings the diff back.
    call(
        world,
        "editor.set_property",
        json!({ "entity": b.to_bits(), "component": "PointLight", "path": "intensity", "value": 500.0 }),
    )
    .expect("set intensity");
    let after_edit = call(world, "editor.inspector_compare", json!({})).expect("after edit");
    let light = after_edit["sections"]
        .as_array()
        .expect("sections array")
        .iter()
        .find(|s| s["name"] == "PointLight")
        .expect("PointLight section");
    assert_eq!(
        light["has_differences"], false,
        "PointLight now identical: {light}"
    );

    call(world, "editor.undo", json!({})).expect("undo");
    let after_undo = call(world, "editor.inspector_compare", json!({})).expect("after undo");
    let light = after_undo["sections"]
        .as_array()
        .expect("sections array")
        .iter()
        .find(|s| s["name"] == "PointLight")
        .expect("PointLight section");
    assert_eq!(
        light["has_differences"], true,
        "undo restores the difference: {light}"
    );

    cleanup(&config, &root);
}

/// Clicking the Compare button directly in a pinned Inspector window toggles aligned comparison
/// on and off, and collapsing a component header in one window collapses it in both.
#[test]
fn clicking_compare_toggle_and_section_header_syncs_both_pinned_windows() {
    let (mut app, mut shell, ctx, config, root) = setup("click-toggle", "os");
    let world = app.world_mut();
    let left = world
        .spawn((
            Name::new("LeftLamp"),
            Transform::default(),
            PointLight {
                intensity: 300.0,
                ..PointLight::default()
            },
        ))
        .id();
    let right = world
        .spawn((
            Name::new("RightLamp"),
            Transform::default(),
            PointLight {
                intensity: 900.0,
                ..PointLight::default()
            },
        ))
        .id();

    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": left.to_bits() }),
    )
    .expect("open left");
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": right.to_bits() }),
    )
    .expect("open right");
    let out = frames(&mut shell, &ctx, world, 3);
    let left_id = pinned::viewport_id(left);
    let right_id = pinned::viewport_id(right);
    let compare_pos =
        text_center(&out.pass(left_id).expect("left").shapes, "Compare").expect("Compare toggle position");

    // Click Compare in the left pinned window.
    click_in_child(&mut shell, &ctx, world, left_id, compare_pos);
    let out = frames(&mut shell, &ctx, world, 3);
    let status = call(world, "editor.inspector_compare", json!({})).expect("status");
    assert_eq!(
        status["comparing"], true,
        "clicking Compare activates compare: {status}"
    );
    assert!(
        has_text(&out.pass(left_id).expect("left").shapes, "intensity"),
        "PointLight starts expanded in compare mode"
    );
    assert!(
        has_text(&out.pass(right_id).expect("right").shapes, "intensity"),
        "PointLight starts expanded on right side too"
    );

    // Click the PointLight header in the left window: both windows collapse it in lockstep.
    let pl_pos =
        text_center(&out.pass(left_id).expect("left").shapes, "PointLight").expect("PointLight header");
    click_in_child(&mut shell, &ctx, world, left_id, pl_pos);
    let out = frames(&mut shell, &ctx, world, 3);
    assert!(
        !has_text(&out.pass(left_id).expect("left").shapes, "intensity"),
        "left collapsed PointLight"
    );
    assert!(
        !has_text(&out.pass(right_id).expect("right").shapes, "intensity"),
        "right collapsed PointLight in lockstep"
    );

    // Click Compare again in the right window to turn compare off.
    let compare_right_pos =
        text_center(&out.pass(right_id).expect("right").shapes, "Compare").expect("Compare toggle on right");
    click_in_child(&mut shell, &ctx, world, right_id, compare_right_pos);
    let _ = frames(&mut shell, &ctx, world, 2);
    let status = call(world, "editor.inspector_compare", json!({})).expect("status off");
    assert_eq!(
        status["comparing"], false,
        "clicking Compare turns compare off: {status}"
    );
    cleanup(&config, &root);
}
