// SPDX-License-Identifier: MPL-2.0
//! The 2D pane zoom readout, presets and framing, Go to position and the transform resets
//! (ADR-12771; `book/agents/editor-2d.md` "2D zoom and framing", `book/agents/viewport-tools.md`
//! "Go to position" and "Reset transform"). The viewport panel is drawn through a headless egui
//! context with synthetic key input; no GPU. Every check goes through the agent dispatcher, the
//! palette (`editor.command`) or the drawn panel.

use std::sync::Arc;

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_editor::command::{UndoStack, undo_world};
use regia_editor::level_io;
use regia_editor::selection::{SelectMode, Selection};
use regia_editor::viewport::{EditorCamera, ViewportPanelState};
use regia_editor::views::{ViewKind, ViewportLayout};
use regia_render::{CpuMesh, LabMaterial, MeshRenderer};
use regia_scene::GlobalTransform;
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

fn edit_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>()
        .init_resource::<Selection>()
        .init_resource::<EditorCamera>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>();
    let open = level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

/// Calls an editor agent method by name (the dispatcher's table); the error's `code` on failure.
fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, &params).map_err(|e| {
        e.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .map_or_else(|| e.message.clone(), str::to_owned)
    })
}

/// Runs a palette command through `editor.command`; its status line.
fn command(world: &mut World, id: &str) -> String {
    let out = call(world, "editor.command", json!({ "run": id, "limit": 1 })).expect("command");
    assert_eq!(out["ran"]["id"], id, "{out}");
    out["ran"]["message"].as_str().unwrap_or_default().to_owned()
}

fn spawn_box(world: &mut World, transform: Transform) -> Entity {
    let (vertices, indices) = regia_render::box_mesh([0.5, 0.5, 0.5]);
    world
        .spawn((
            transform,
            GlobalTransform(transform.compute_affine()),
            MeshRenderer::new(
                Arc::new(CpuMesh { vertices, indices }),
                Arc::new(LabMaterial::default()),
            ),
        ))
        .id()
}

fn select_all(world: &mut World, entities: &[Entity]) {
    let mut selection = Selection::default();
    for entity in entities {
        selection.select(*entity, SelectMode::Add);
    }
    world.insert_resource(selection);
}

fn undo_depth(world: &World) -> usize {
    world.resource::<UndoStack>().undo_depth()
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-3 * b.abs().max(1.0)
}

fn number(out: &Value, key: &str) -> f64 {
    out[key].as_f64().unwrap_or_else(|| panic!("{key} in {out}"))
}

/// Two panes side by side, the right one looking to the front, and it active.
fn front_layout(world: &mut World) {
    call(
        world,
        "editor.viewport_layout",
        json!({ "preset": "side_by_side", "kinds": [null, "front"] }),
    )
    .expect("layout");
    let mut layout = world.resource::<ViewportLayout>().clone();
    assert_eq!(layout.panes[1].kind, ViewKind::Front);
    layout.active = 1;
    world.insert_resource(layout);
}

/// Draws the main viewport panel (no toolbar, no GPU) with synthetic key input.
struct Driver {
    ctx: egui::Context,
    rect: egui::Rect,
    state: ViewportPanelState,
}

impl Driver {
    fn new() -> Self {
        let mut state = ViewportPanelState::default();
        state.toolbar = false;
        Self {
            ctx: egui::Context::default(),
            rect: egui::Rect::NOTHING,
            state,
        }
    }

    fn frame(&mut self, world: &mut World, events: Vec<egui::Event>) {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            time: Some(self.ctx.input(|i| i.time) + 1.0 / 60.0),
            predicted_dt: 1.0 / 60.0,
            events,
            ..Default::default()
        };
        let mut rect = egui::Rect::NOTHING;
        let state = &mut self.state;
        let mut output = self.ctx.run_ui(raw, |ui| {
            rect = ui.available_rect_before_wrap();
            regia_editor::viewport::viewport_panel(ui, world, None, state);
        });
        output.textures_delta.clear();
        self.rect = rect;
    }

    fn tap(&mut self, world: &mut World, key: egui::Key) {
        let event = |pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        self.frame(world, vec![event(true), event(false)]);
        self.frame(world, Vec::new());
    }
}

/// NAV-13: with the 2D mode on, the front pane draws its zoom readout (which records the pane's
/// size in physical pixels) and the bare digit keys 1-9 pick the zoom presets, view state only.
#[test]
fn nav13_the_front_2d_pane_draws_its_readout_and_digit_keys_pick_zoom_presets() {
    let mut app = edit_app();
    let world = app.world_mut();
    front_layout(world);
    call(world, "editor.mode2d_set", json!({ "active": true })).expect("2D mode");
    let mut d = Driver::new();
    d.frame(world, Vec::new());
    let right = egui::pos2(d.rect.right() - 40.0, d.rect.center().y);
    d.frame(world, vec![egui::Event::PointerMoved(right)]);
    let out = call(world, "editor.view2d_zoom", json!({})).expect("read");
    let pane = out["pane_px"].as_array().expect("pane_px").clone();
    let (w, h) = (pane[0].as_f64().expect("w"), pane[1].as_f64().expect("h"));
    // The readout ran over the right half of the 1280 × 800 panel, not the 1280 × 720 fallback.
    assert!(w > 400.0 && w < 700.0 && h > 600.0, "{out}");
    let before = undo_depth(world);
    for (key, want) in [
        (egui::Key::Num3, 4.0),
        (egui::Key::Num6, 0.5),
        (egui::Key::Num1, 1.0),
        (egui::Key::Num5, 16.0),
    ] {
        d.tap(world, key);
        let out = call(world, "editor.view2d_zoom", json!({})).expect("read");
        assert!(close(number(&out, "zoom"), want), "{key:?}: {out}");
    }
    // The pane kept its front view: the digit was not the navigation preset's view key.
    assert_eq!(world.resource::<ViewportLayout>().panes[1].kind, ViewKind::Front);
    assert_eq!(undo_depth(world), before, "the zoom is not an edit");
}

/// NAV-13: steps, the 100 % reset, integer-only stops, center on selection (keeps the zoom)
/// and fit selection, through the agent methods and the palette commands.
#[test]
fn nav13_zoom_steps_integer_stops_and_both_framings_through_agent_and_palette() {
    let mut app = edit_app();
    let world = app.world_mut();
    front_layout(world);
    let out = call(world, "editor.view2d_zoom", json!({ "zoom": 1.0 })).expect("zoom");
    assert_eq!(out["label"], "100", "{out}");
    let out = call(world, "editor.view2d_zoom", json!({ "step": 2 })).expect("step");
    assert!(close(number(&out, "zoom"), 2.0), "{out}");
    command(world, "view2d.zoom_out");
    command(world, "view2d.zoom_out");
    command(world, "view2d.zoom_out");
    let out = call(world, "editor.view2d_zoom", json!({})).expect("read");
    assert!(
        close(number(&out, "zoom"), std::f64::consts::FRAC_1_SQRT_2),
        "{out}"
    );
    command(world, "view2d.zoom_reset");
    let out = call(world, "editor.view2d_zoom", json!({})).expect("read");
    assert!(close(number(&out, "zoom"), 1.0), "{out}");
    // Integer-only: 100 % → 200 % → 300 %, and back down through 100 % to 50 %.
    command(world, "view2d.toggle_integer_zoom");
    let out = call(world, "editor.view2d_zoom", json!({})).expect("read");
    assert_eq!(out["integer_only"], true, "{out}");
    command(world, "view2d.zoom_in");
    command(world, "view2d.zoom_in");
    let out = call(world, "editor.view2d_zoom", json!({})).expect("read");
    assert!(close(number(&out, "zoom"), 3.0), "{out}");
    let out = call(world, "editor.view2d_zoom", json!({ "step": -3 })).expect("step");
    assert!(close(number(&out, "zoom"), 0.5), "{out}");
    let out = call(
        world,
        "editor.view2d_zoom",
        json!({ "integer_only": false, "preset": 2 }),
    )
    .expect("preset");
    assert!(close(number(&out, "zoom"), 2.0), "{out}");
    for (params, code) in [
        (json!({ "step": 1.5 }), "bad_step"),
        (json!({ "zoom": -1.0 }), "bad_zoom"),
        (json!({ "preset": 0 }), "bad_preset"),
        (json!({ "integer_only": "yes" }), "bad_integer_only"),
        (json!({ "zoom": 2.0, "preset": 1 }), "bad_params"),
    ] {
        assert_eq!(
            call(world, "editor.view2d_zoom", params.clone()).expect_err("refused"),
            code,
            "{params}"
        );
    }

    // Framing: nothing selected, then a 10 × 6 box at (100, 50).
    assert_eq!(
        call(world, "editor.view2d_frame", json!({})).expect_err("nothing"),
        "nothing_selected"
    );
    let boxed = spawn_box(
        world,
        Transform {
            translation: Vec3::new(100.0, 50.0, 0.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::new(10.0, 6.0, 1.0),
        },
    );
    select_all(world, &[boxed]);
    let before = undo_depth(world);
    let message = command(world, "view2d.center_selection");
    assert!(!message.is_empty());
    let out = call(world, "editor.view2d_zoom", json!({})).expect("read");
    assert!(
        close(number(&out, "zoom"), 2.0),
        "centering keeps the zoom: {out}"
    );
    let target = out["target"].as_array().expect("target").clone();
    assert!(
        close(target[0].as_f64().expect("x"), 100.0) && close(target[1].as_f64().expect("y"), 50.0),
        "{out}"
    );
    // Fit: the 10 × 6 box with a 10 % margin in the recorded pane size; the tighter axis wins.
    let out = call(world, "editor.view2d_frame", json!({ "fit": true })).expect("fit");
    let pane = out["pane_px"].as_array().expect("pane_px").clone();
    let (w, h) = (pane[0].as_f64().expect("w"), pane[1].as_f64().expect("h"));
    let want = (w / (10.0 * 1.1)).min(h / (6.0 * 1.1));
    assert!(close(number(&out, "zoom"), want), "{out}");
    // Fit with integer-only lands on a whole factor at or below the fit.
    call(world, "editor.view2d_zoom", json!({ "integer_only": true })).expect("integer");
    command(world, "view2d.fit_selection");
    let out = call(world, "editor.view2d_zoom", json!({})).expect("read");
    let zoom = number(&out, "zoom");
    assert!(close(zoom, zoom.round()) && zoom <= want + 1e-3, "{out}");
    assert_eq!(undo_depth(world), before, "framing is not an edit");
    assert_eq!(
        call(world, "editor.view2d_frame", json!({ "fit": 1 })).expect_err("bad fit"),
        "bad_fit"
    );

    // No front pane: the commands name it.
    let mut layout = world.resource::<ViewportLayout>().clone();
    for pane in &mut layout.panes {
        if pane.kind == ViewKind::Front {
            pane.kind = ViewKind::Top;
        }
    }
    world.insert_resource(layout);
    assert_eq!(
        call(world, "editor.view2d_zoom", json!({ "step": 1 })).expect_err("no front pane"),
        "no_front_pane"
    );
}

/// NAV-14: Go to position moves the active pane's camera (or a named pane's) to the typed
/// position, at the typed distance when given; the palette command opens the form.
#[test]
fn nav14_go_to_position_moves_the_focused_pane_camera() {
    let mut app = edit_app();
    let world = app.world_mut();
    front_layout(world);
    assert_eq!(command(world, "view.go_to_position"), "Go to position…");
    let before = undo_depth(world);
    let out = call(
        world,
        "editor.go_to_position",
        json!({ "position": [5.0, -6.0, 7.0], "distance": 3.0 }),
    )
    .expect("go");
    assert_eq!(out["pane"], 1, "{out}");
    assert_eq!(out["view"], "front", "{out}");
    let camera = world.resource::<ViewportLayout>().panes[1].camera.clone();
    assert!((camera.target - Vec3::new(5.0, -6.0, 7.0)).length() < 1e-5);
    assert!((camera.distance - 3.0).abs() < 1e-5);
    // Pane 0 is the perspective pane: the world's camera moves, the distance stays.
    let distance = world.resource::<EditorCamera>().distance;
    let out = call(
        world,
        "editor.go_to_position",
        json!({ "position": [-1.0, 2.0, 30.0], "pane": 0 }),
    )
    .expect("go");
    assert_eq!(out["view"], "perspective", "{out}");
    let camera = world.resource::<EditorCamera>().clone();
    assert!((camera.target - Vec3::new(-1.0, 2.0, 30.0)).length() < 1e-5);
    assert!((camera.distance - distance).abs() < 1e-5);
    assert_eq!(undo_depth(world), before, "a camera move is not an edit");
    for (params, code) in [
        (json!({ "position": [1.0, 2.0] }), "bad_position"),
        (json!({ "position": [1.0, "y", 2.0] }), "bad_position"),
        (
            json!({ "position": [1.0, 2.0, 3.0], "distance": -1.0 }),
            "bad_distance",
        ),
        (json!({ "position": [1.0, 2.0, 3.0], "pane": 9 }), "bad_pane"),
    ] {
        assert_eq!(
            call(world, "editor.go_to_position", params.clone()).expect_err("refused"),
            code,
            "{params}"
        );
    }
}

/// GIZ-03: each reset writes one part of every top-level selected entity (in its parent's
/// space), skips a child selected with its parent, and is one undo step.
#[test]
fn giz03_each_reset_is_one_undo_step_over_every_top_level_member() {
    let mut app = edit_app();
    let world = app.world_mut();
    let pose = Transform {
        translation: Vec3::new(1.0, 2.0, 3.0),
        rotation: Quat::from_rotation_z(0.7),
        scale: Vec3::splat(3.0),
    };
    let parent = spawn_box(world, pose);
    let other = spawn_box(world, pose);
    let child = spawn_box(world, pose);
    world.entity_mut(child).insert(ChildOf(parent));
    select_all(world, &[parent, child, other]);
    assert_eq!(
        call(world, "editor.reset_transform", json!({ "part": "pivot" })).expect_err("bad part"),
        "bad_part"
    );
    let before = undo_depth(world);
    let out = call(world, "editor.reset_transform", json!({ "part": "position" })).expect("reset");
    assert_eq!(out["undoable"], true, "{out}");
    let mut written: Vec<u64> = out["entities"]
        .as_array()
        .expect("entities")
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    written.sort_unstable();
    let mut want = vec![parent.to_bits(), other.to_bits()];
    want.sort_unstable();
    assert_eq!(written, want, "the child follows its parent");
    assert_eq!(undo_depth(world), before + 1);
    for entity in [parent, other] {
        let t = *world.get::<Transform>(entity).expect("transform");
        assert_eq!(
            (t.translation, t.rotation, t.scale),
            (Vec3::ZERO, pose.rotation, pose.scale)
        );
    }
    assert_eq!(*world.get::<Transform>(child).expect("child"), pose);
    // The palette commands: one step each, never merged with the step before.
    assert!(!command(world, "transform.reset_rotation").is_empty());
    assert!(!command(world, "transform.reset_scale").is_empty());
    assert_eq!(undo_depth(world), before + 3);
    for entity in [parent, other] {
        assert_eq!(
            *world.get::<Transform>(entity).expect("transform"),
            Transform::IDENTITY
        );
    }
    // Three undos bring the whole selection back, one part at a time.
    assert!(undo_world(world));
    let t = *world.get::<Transform>(other).expect("transform");
    assert_eq!(t.scale, pose.scale);
    assert_eq!(t.rotation, Quat::IDENTITY);
    assert!(undo_world(world));
    assert!(undo_world(world));
    for entity in [parent, other] {
        assert_eq!(*world.get::<Transform>(entity).expect("transform"), pose);
    }
    // Nothing selected.
    world.insert_resource(Selection::default());
    assert_eq!(
        call(world, "editor.reset_transform", json!({ "part": "scale" })).expect_err("empty"),
        "nothing_selected"
    );
}
