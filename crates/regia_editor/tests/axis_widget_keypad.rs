// SPDX-License-Identifier: MPL-2.0
//! The axis orientation widget and the keypad camera steps (`book/agents/viewport-axis-widget.md`):
//! a click on an axis end turns the pane to that view and a second click to the opposite one, the
//! center toggles the projection, a drag orbits, the widget answers the keyboard, the step
//! commands orbit by the fixed angle, turn around and toggle the projection from the palette, the
//! keypad digits and the number row (with its preference), and the agent reads and sets the pane
//! view. The viewport panel is drawn through a headless egui context with synthetic input; no GPU.

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_editor::axis_widget::Geometry;
use regia_editor::camera_nav::KeypadDigits;
use regia_editor::command::UndoStack;
use regia_editor::editor_prefs::PrefValue;
use regia_editor::level_io;
use regia_editor::pane_view::{AxisEnd, ORBIT_STEP_DEGREES};
use regia_editor::selection::Selection;
use regia_editor::viewport::{EditorCamera, ViewportPanelState};
use regia_editor::views::{ViewCamera, ViewKind, ViewportLayout};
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
    app.insert_resource(regia_editor::os_input::TrackpadSetting(
        regia_editor::os_input::TrackpadScroll::Zoom,
    ));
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

/// A camera looking along -Z at the origin from z = 12.
fn front_camera() -> EditorCamera {
    EditorCamera {
        target: Vec3::ZERO,
        distance: 12.0,
        yaw: 0.0,
        pitch: 0.0,
        ..EditorCamera::default()
    }
}

fn camera(world: &World) -> EditorCamera {
    world.resource::<EditorCamera>().clone()
}

fn pane0(world: &World) -> ViewKind {
    world
        .get_resource::<ViewportLayout>()
        .map_or(ViewKind::Perspective, |l| l.panes[0].kind)
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}

/// Draws the viewport panel (no toolbar, no GPU) with synthetic input and AccessKit on, so the
/// widget is found by its spoken name.
struct Driver {
    ctx: egui::Context,
    mods: egui::Modifiers,
    state: ViewportPanelState,
}

impl Driver {
    fn new() -> Self {
        let mut state = ViewportPanelState::default();
        state.toolbar = false;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        Self {
            ctx,
            mods: egui::Modifiers::NONE,
            state,
        }
    }

    fn frame(&mut self, world: &mut World, mut events: Vec<egui::Event>) -> egui::accesskit::TreeUpdate {
        events.insert(0, egui::Event::ModifiersChanged(self.mods));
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
        let state = &mut self.state;
        let mut output = self.ctx.run_ui(raw, |ui| {
            regia_editor::viewport::viewport_panel(ui, world, None, state);
        });
        output.textures_delta.clear();
        output.platform_output.accesskit_update.expect("accesskit is on")
    }

    fn key(&self, key: egui::Key, pressed: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: self.mods,
        }
    }

    /// Presses and releases `key` in one frame.
    fn tap(&mut self, world: &mut World, key: egui::Key) -> egui::accesskit::TreeUpdate {
        let (down, up) = (self.key(key, true), self.key(key, false));
        self.frame(world, vec![down, up])
    }

    /// Moves to `at`, presses and releases the primary button over three frames.
    fn click(&mut self, world: &mut World, at: egui::Pos2) {
        self.frame(world, vec![egui::Event::PointerMoved(at)]);
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        self.frame(world, vec![button(true)]);
        self.frame(world, vec![button(false)]);
        self.frame(world, Vec::new());
    }
}

/// The spoken name and the bounds' center of pane `pane` (0-indexed)'s widget.
fn widget_for(update: &egui::accesskit::TreeUpdate, pane: usize) -> Option<(String, egui::Pos2)> {
    let prefix = format!("Axis widget, pane {}", pane + 1);
    update.nodes.iter().find_map(|(_, node)| {
        let label = node.label()?;
        label.starts_with(&prefix).then(|| {
            let b = node.bounds().expect("bounds");
            (
                label.to_owned(),
                egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32),
            )
        })
    })
}

/// The spoken name and the bounds' center of the first pane's widget.
fn widget(update: &egui::accesskit::TreeUpdate) -> Option<(String, egui::Pos2)> {
    widget_for(update, 0)
}

/// The label of the focused node.
fn focused_label(update: &egui::accesskit::TreeUpdate) -> Option<String> {
    update
        .nodes
        .iter()
        .find(|(id, _)| *id == update.focus)
        .and_then(|(_, node)| node.label().map(str::to_owned))
}

/// Where `end` is drawn by the widget centered at `center` in a pane showing `kind` through `cam`.
fn end_at(center: egui::Pos2, kind: ViewKind, cam: &EditorCamera, end: AxisEnd) -> egui::Pos2 {
    let geo = Geometry::default();
    let ends = regia_editor::pane_view::project_ends(&ViewCamera::of(kind, cam));
    let e = ends
        .iter()
        .find(|e| e.end == end)
        .expect("every end is projected");
    let at = e.offset * geo.axis_length();
    center + egui::vec2(at.x, at.y)
}

/// The pane's camera as the widget sees it (the perspective camera or the pane's own).
fn pane_camera(world: &World) -> (ViewKind, EditorCamera) {
    let layout = world
        .get_resource::<ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    regia_editor::pane_view::pane_camera(&layout, &camera(world), 0)
}

// ---------------------------------------------------------------------------------------------
// NAV-01: the axis orientation widget

#[test]
fn clicking_an_axis_end_snaps_the_pane_and_clicking_it_again_gives_the_opposite_view() {
    let mut app = edit_app();
    let world = app.world_mut();
    world.insert_resource(front_camera());
    let mut d = Driver::new();
    d.frame(world, Vec::new());
    let (_, center) = widget(&d.frame(world, Vec::new())).expect("the pane draws the widget");

    // +X from the front perspective view: the pane turns to the side view (looking along -X).
    let (kind, cam) = pane_camera(world);
    d.click(world, end_at(center, kind, &cam, AxisEnd::PosX));
    assert_eq!(pane0(world), ViewKind::Side, "the +X end gives the side view");
    // Now +X faces the viewer: it is clicked on the ring around the center.
    let geo = Geometry::default();
    let ring = center + egui::vec2(0.0, (geo.center_radius + geo.facing_radius()) * 0.5);
    d.click(world, ring);
    assert_eq!(
        pane0(world),
        ViewKind::OppositeSide,
        "the same end again gives the opposite view"
    );

    // Every other end turns the pane to the view it faces.
    for (end, want) in [
        (AxisEnd::PosY, ViewKind::Top),
        (AxisEnd::NegY, ViewKind::Bottom),
        (AxisEnd::PosZ, ViewKind::Front),
        (AxisEnd::NegZ, ViewKind::Back),
        (AxisEnd::NegX, ViewKind::OppositeSide),
    ] {
        // Start each from the perspective view, where every end is off the center.
        call(world, "editor.pane_view", json!({ "projection": "perspective" })).expect("reset");
        world.insert_resource(EditorCamera {
            yaw: 0.6,
            pitch: 0.4,
            ..front_camera()
        });
        d.frame(world, Vec::new());
        let (kind, cam) = pane_camera(world);
        assert_eq!(kind, ViewKind::Perspective);
        d.click(world, end_at(center, kind, &cam, end));
        assert_eq!(pane0(world), want, "{end:?}");
    }
}

#[test]
fn the_center_toggles_the_projection_and_a_drag_on_the_disc_orbits() {
    let mut app = edit_app();
    let world = app.world_mut();
    world.insert_resource(front_camera());
    let mut d = Driver::new();
    d.frame(world, Vec::new());
    let (_, center) = widget(&d.frame(world, Vec::new())).expect("the pane draws the widget");

    d.click(world, center);
    assert_eq!(
        pane0(world),
        ViewKind::Front,
        "the front perspective view goes orthographic along the same direction"
    );
    d.click(world, center);
    assert_eq!(pane0(world), ViewKind::Perspective, "and back");

    // A drag that starts on the disc's background orbits the camera, as a drag in the pane does.
    let before = camera(world);
    let from = center + egui::vec2(-20.0, 20.0);
    d.frame(world, vec![egui::Event::PointerMoved(from)]);
    let press = egui::Event::PointerButton {
        pos: from,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    };
    d.frame(world, vec![press]);
    for step in 1..=5 {
        let at = from + egui::vec2(8.0 * step as f32, 0.0);
        d.frame(world, vec![egui::Event::PointerMoved(at)]);
    }
    let to = from + egui::vec2(40.0, 0.0);
    let release = egui::Event::PointerButton {
        pos: to,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    };
    d.frame(world, vec![release]);
    d.frame(world, Vec::new());
    let after = camera(world);
    // A rightward drag turns the camera as a rightward orbit drag in the pane does, by at most
    // 0.01 rad per point (egui starts the drag after a few points).
    let turned = before.yaw - after.yaw;
    assert!(
        turned > 0.2 && turned <= 40.0 * 0.01 + 1e-4,
        "a 40-point drag turns the camera: {} -> {}",
        before.yaw,
        after.yaw
    );
    assert!(close(after.pitch, before.pitch), "a level drag keeps the pitch");
    assert_eq!(after.target, before.target, "the drag orbits, it does not pan");
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        0,
        "view changes leave no undo entry"
    );
}

#[test]
fn the_widget_answers_the_keyboard_with_a_spoken_name_for_each_part() {
    let mut app = edit_app();
    let world = app.world_mut();
    world.insert_resource(front_camera());
    let mut d = Driver::new();
    d.frame(world, Vec::new());
    let mut reached = None;
    for _ in 0..12 {
        let update = d.tap(world, egui::Key::Tab);
        let update = if focused_label(&update).is_some() {
            update
        } else {
            d.frame(world, Vec::new())
        };
        if let Some(label) = focused_label(&update).filter(|l| l.starts_with("Axis widget")) {
            reached = Some(label);
            break;
        }
    }
    let label = reached.expect("Tab reaches the axis widget");
    assert_eq!(label, "Axis widget, pane 1: center: switch to orthographic");

    let update = d.tap(world, egui::Key::ArrowRight);
    let update = if widget(&update).is_some() {
        update
    } else {
        d.frame(world, Vec::new())
    };
    assert_eq!(
        widget(&update).map(|w| w.0).as_deref(),
        Some("Axis widget, pane 1: +X axis: side view"),
        "the arrows move the highlight within the widget"
    );
    d.tap(world, egui::Key::Enter);
    d.frame(world, Vec::new());
    assert_eq!(pane0(world), ViewKind::Side, "Enter clicks the highlighted end");
    d.tap(world, egui::Key::Space);
    d.frame(world, Vec::new());
    assert_eq!(pane0(world), ViewKind::OppositeSide, "again: the opposite view");

    // Back to the center: the projection toggle by keyboard.
    d.tap(world, egui::Key::Home);
    d.tap(world, egui::Key::Enter);
    d.frame(world, Vec::new());
    assert_eq!(pane0(world), ViewKind::Perspective);
    assert!(
        camera(world).forward().x > 0.99,
        "the perspective view keeps the opposite side's direction: {:?}",
        camera(world).forward()
    );

    // Every part is reachable: seven steps from the center visit every end and come back.
    let mut seen = Vec::new();
    for _ in 0..7 {
        d.tap(world, egui::Key::ArrowLeft);
        let update = d.frame(world, Vec::new());
        seen.push(widget(&update).expect("the widget").0);
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 7, "{seen:?}");
}

// ---------------------------------------------------------------------------------------------
// NAV-06: keypad camera steps

#[test]
fn the_step_commands_orbit_by_the_fixed_angle_turn_around_and_toggle_the_projection() {
    let mut app = edit_app();
    let world = app.world_mut();
    world.insert_resource(front_camera());
    let run = |world: &mut World, id: &str| {
        regia_editor::command_palette::run(world, id).unwrap_or_else(|| panic!("{id}"))
    };
    let step = ORBIT_STEP_DEGREES.to_radians();
    run(world, "view.orbit_left");
    assert!(close(camera(world).yaw, -step), "{}", camera(world).yaw);
    run(world, "view.orbit_right");
    run(world, "view.orbit_right");
    assert!(close(camera(world).yaw, step));
    run(world, "view.orbit_up");
    assert!(close(camera(world).pitch, step));
    run(world, "view.orbit_down");
    assert!(close(camera(world).pitch, 0.0));
    let forward = camera(world).forward();
    run(world, "view.turn_around");
    assert!(
        camera(world).forward().dot(forward) < -0.999,
        "turned 180 degrees"
    );
    assert_eq!(camera(world).target, Vec3::ZERO, "around the same target");
    // The projection toggle snaps the perspective view to the nearest orthographic view.
    world.insert_resource(front_camera());
    let said = run(world, "view.toggle_projection");
    assert!(said.contains("front"), "{said}");
    assert_eq!(pane0(world), ViewKind::Front);
    run(world, "view.turn_around");
    assert_eq!(
        pane0(world),
        ViewKind::Back,
        "turning an orthographic pane gives the opposite view"
    );
    run(world, "view.toggle_projection");
    assert_eq!(pane0(world), ViewKind::Perspective);
    assert!(camera(world).forward().z > 0.999, "{:?}", camera(world).forward());
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0, "no undo entries");
}

#[test]
fn keypad_digits_step_the_camera_and_the_number_row_does_with_its_preference() {
    let mut app = edit_app();
    let world = app.world_mut();
    world.insert_resource(front_camera());
    let mut d = Driver::new();
    d.frame(world, Vec::new());
    // The pointer over the pane's middle, clear of the widget: the pane takes the keys.
    d.frame(world, vec![egui::Event::PointerMoved(egui::pos2(500.0, 450.0))]);
    let step = ORBIT_STEP_DEGREES.to_radians();

    // Without the preference the number row's 7 is not a step key.
    d.tap(world, egui::Key::Num7);
    d.frame(world, Vec::new());
    assert!(close(camera(world).pitch, 0.0), "the bare 7 does not orbit");

    // A 7 the physical keypad sent follows the keypad layout: orbit up.
    let mut keypad = KeypadDigits::default();
    keypad.press(7);
    world.insert_resource(keypad);
    d.tap(world, egui::Key::Num7);
    world.insert_resource(KeypadDigits::default());
    d.frame(world, Vec::new());
    assert!(
        close(camera(world).pitch, step),
        "keypad 7 orbits up: {}",
        camera(world).pitch
    );

    // With the preference the number row acts as the keypad.
    assert!(regia_editor::camera_nav::apply_pref(
        world,
        "camera.top_row_as_keypad",
        &PrefValue::Bool(true)
    ));
    d.tap(world, egui::Key::Num9);
    d.frame(world, Vec::new());
    assert!(close(camera(world).pitch, 0.0), "9 orbits down");
    d.tap(world, egui::Key::Num1);
    d.frame(world, Vec::new());
    assert!(
        close(camera(world).yaw, -step),
        "1 orbits left: {}",
        camera(world).yaw
    );
    d.tap(world, egui::Key::Num3);
    d.tap(world, egui::Key::Num3);
    d.frame(world, Vec::new());
    assert!(close(camera(world).yaw, step), "3 orbits right");
    d.mods = egui::Modifiers::ALT;
    let forward = camera(world).forward();
    d.tap(world, egui::Key::Num1);
    d.frame(world, Vec::new());
    assert!(
        camera(world).forward().dot(forward) < -0.999,
        "Alt+1 turns around"
    );
    d.tap(world, egui::Key::Num0);
    d.frame(world, Vec::new());
    assert!(pane0(world).is_ortho(), "Alt+0 toggles the projection");
    d.mods = egui::Modifiers::NONE;
    // The keypad layout's view keys come with it: 5 is the front view.
    d.tap(world, egui::Key::Num5);
    d.frame(world, Vec::new());
    assert_eq!(pane0(world), ViewKind::Front);
}

// ---------------------------------------------------------------------------------------------
// The agent surface

#[test]
fn the_agent_reads_and_sets_the_pane_view_and_runs_the_steps() {
    let mut app = edit_app();
    let world = app.world_mut();
    world.insert_resource(front_camera());
    let read = call(world, "editor.pane_view", json!({})).expect("read");
    assert_eq!(read["pane"], json!(0));
    assert_eq!(read["view"], json!("perspective"));
    assert_eq!(read["projection"], json!("perspective"));
    assert_eq!(read["axes"].as_array().map(Vec::len), Some(6));

    let set = call(world, "editor.pane_view", json!({ "end": "+x" })).expect("end");
    assert_eq!(set["view"], json!("side"));
    let set = call(world, "editor.pane_view", json!({ "end": "+x" })).expect("end again");
    assert_eq!(set["view"], json!("opposite_side"));
    let set = call(world, "editor.pane_view", json!({ "view": "top" })).expect("view");
    assert_eq!(set["projection"], json!("orthographic"));
    assert_eq!(pane0(world), ViewKind::Top);
    let set = call(world, "editor.pane_view", json!({ "projection": "toggle" })).expect("toggle");
    assert_eq!(set["projection"], json!("perspective"));
    let set = call(world, "editor.pane_view", json!({ "orbit": [90.0, 0.0] })).expect("orbit");
    assert!(set["yaw"].is_number());

    let stepped = call(world, "editor.camera_step", json!({ "step": "turn_around" })).expect("step");
    assert_eq!(stepped["step"], json!("turn_around"));

    for (params, code) in [
        (json!({ "view": "sideways" }), "bad_view"),
        (json!({ "end": "+w" }), "bad_end"),
        (json!({ "projection": "fisheye" }), "bad_projection"),
        (json!({ "orbit": [1.0] }), "bad_orbit"),
        (json!({ "pane": 7 }), "bad_pane"),
        (json!({ "view": "top", "end": "+x" }), "conflicting_params"),
    ] {
        assert_eq!(
            call(world, "editor.pane_view", params.clone()).err().as_deref(),
            Some(code),
            "{params}"
        );
    }
    assert_eq!(
        call(world, "editor.camera_step", json!({ "step": "spin" }))
            .err()
            .as_deref(),
        Some("bad_step")
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0, "no undo entries");
}

#[test]
fn multi_pane_widgets_and_agent_move_only_their_own_pane_camera() {
    let mut app = edit_app();
    let world = app.world_mut();
    let pane0_start = EditorCamera {
        target: Vec3::new(3.0, 4.0, 5.0),
        distance: 11.0,
        yaw: 0.4,
        pitch: 0.2,
        ..EditorCamera::default()
    };
    world.insert_resource(pane0_start.clone());
    call(world, "editor.viewport_layout", json!({ "preset": "quad" })).expect("quad");
    {
        let mut layout = world.resource_mut::<ViewportLayout>();
        layout.panes[1].camera.target = Vec3::new(-7.0, 1.0, 2.0);
        layout.panes[1].camera.distance = 22.0;
    }

    let mut d = Driver::new();
    d.frame(world, Vec::new());
    let update = d.frame(world, Vec::new());
    for pane in 0..4 {
        assert!(
            widget_for(&update, pane).is_some(),
            "pane {pane} draws its own axis widget"
        );
    }
    let (_, pane1_center) = widget_for(&update, 1).expect("pane 1 widget");

    // Clicking pane 1's center toggles pane 1 from Top to Perspective without touching pane 0.
    d.click(world, pane1_center);
    assert_eq!(
        world.resource::<ViewportLayout>().panes[1].kind,
        ViewKind::Perspective
    );
    assert_eq!(
        camera(world),
        pane0_start,
        "toggling pane 1 must not clobber pane 0's camera"
    );
    let pane1_after_toggle = world.resource::<ViewportLayout>().panes[1].camera.clone();
    assert_eq!(pane1_after_toggle.target, Vec3::new(-7.0, 1.0, 2.0));
    assert_eq!(pane1_after_toggle.distance, 22.0);
    assert!(
        pane1_after_toggle.pitch > 1.4,
        "pane 1 keeps the top view's downward pitch: {}",
        pane1_after_toggle.pitch
    );

    // Dragging pane 1's widget disc orbits pane 1's camera and leaves pane 0 untouched.
    let from = pane1_center + egui::vec2(-18.0, 18.0);
    d.frame(world, vec![egui::Event::PointerMoved(from)]);
    d.frame(
        world,
        vec![egui::Event::PointerButton {
            pos: from,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    for step in 1..=5 {
        d.frame(
            world,
            vec![egui::Event::PointerMoved(
                from + egui::vec2(8.0 * step as f32, 0.0),
            )],
        );
    }
    d.frame(
        world,
        vec![egui::Event::PointerButton {
            pos: from + egui::vec2(40.0, 0.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    d.frame(world, Vec::new());
    let pane1_after_drag = world.resource::<ViewportLayout>().panes[1].camera.clone();
    assert!(
        (pane1_after_toggle.yaw - pane1_after_drag.yaw).abs() > 0.2,
        "dragging pane 1's widget orbits pane 1: {} -> {}",
        pane1_after_toggle.yaw,
        pane1_after_drag.yaw
    );
    assert_eq!(
        camera(world),
        pane0_start,
        "dragging pane 1 must not move pane 0's camera"
    );

    // `editor.pane_view` and `editor.camera_step` on pane 1 read and move pane 1, not pane 0.
    let read1 = call(world, "editor.pane_view", json!({ "pane": 1 })).expect("read pane 1");
    assert_eq!(read1["target"], json!([-7.0, 1.0, 2.0]));
    assert_eq!(read1["distance"], json!(22.0));
    assert!(
        close(read1["yaw"].as_f64().expect("yaw") as f32, pane1_after_drag.yaw),
        "agent reports pane 1's own yaw: {read1}"
    );
    call(
        world,
        "editor.camera_step",
        json!({ "pane": 1, "step": "orbit_left" }),
    )
    .expect("step pane 1");
    assert_eq!(
        camera(world),
        pane0_start,
        "stepping pane 1 must not move pane 0's camera"
    );
    assert!(
        (world.resource::<ViewportLayout>().panes[1].camera.yaw - pane1_after_drag.yaw).abs() > 0.2,
        "stepping pane 1 rotates pane 1's camera"
    );

    // Toggling pane 1 back to orthographic preserves pane 1's own target and distance.
    d.click(world, pane1_center);
    assert!(world.resource::<ViewportLayout>().panes[1].kind.is_ortho());
    assert_eq!(
        world.resource::<ViewportLayout>().panes[1].camera.target,
        Vec3::new(-7.0, 1.0, 2.0)
    );
    assert_eq!(world.resource::<ViewportLayout>().panes[1].camera.distance, 22.0);
    assert_eq!(camera(world), pane0_start);

    // Changing pane 1 must not cancel a running eased move on pane 0 (`MAIN_CAMERA`).
    let mut eases = regia_editor::viewport_ops::CameraEases::default();
    eases.start(
        regia_editor::viewport_ops::MAIN_CAMERA,
        pane0_start.clone(),
        front_camera(),
    );
    world.insert_resource(eases);
    call(world, "editor.pane_view", json!({ "pane": 1, "view": "front" })).expect("pane 1 front");
    assert!(
        world
            .resource::<regia_editor::viewport_ops::CameraEases>()
            .moves
            .contains_key(&regia_editor::viewport_ops::MAIN_CAMERA),
        "pane 1 change keeps pane 0's ease running"
    );
    call(world, "editor.pane_view", json!({ "pane": 0, "view": "front" })).expect("pane 0 front");
    assert!(
        !world
            .resource::<regia_editor::viewport_ops::CameraEases>()
            .moves
            .contains_key(&regia_editor::viewport_ops::MAIN_CAMERA),
        "pane 0 change stops pane 0's ease"
    );
}

#[test]
fn ortho_disc_drag_game_view_and_widget_click_no_pick() {
    let mut app = edit_app();
    let world = app.world_mut();
    world.insert_resource(front_camera());
    let entity = world.spawn(regia_scene::prelude::Transform::default()).id();
    let mut sel = Selection::default();
    sel.select(entity, regia_editor::selection::SelectMode::Replace);
    world.insert_resource(sel);

    let mut d = Driver::new();
    d.frame(world, Vec::new());
    let (_, center) = widget(&d.frame(world, Vec::new())).expect("widget");

    // Clicking the widget snaps the view without clearing the viewport selection.
    let (kind, cam) = pane_camera(world);
    d.click(world, end_at(center, kind, &cam, AxisEnd::PosY));
    assert_eq!(pane0(world), ViewKind::Top);
    assert_eq!(
        world.resource::<Selection>().entities(),
        &[entity],
        "clicking the axis widget must not pick/clear the selection"
    );

    // Dragging the disc in an orthographic pane switches to perspective first and orbits.
    let from = center + egui::vec2(-18.0, 18.0);
    d.frame(world, vec![egui::Event::PointerMoved(from)]);
    d.frame(
        world,
        vec![egui::Event::PointerButton {
            pos: from,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    for step in 1..=5 {
        d.frame(
            world,
            vec![egui::Event::PointerMoved(
                from + egui::vec2(8.0 * step as f32, 0.0),
            )],
        );
    }
    d.frame(
        world,
        vec![egui::Event::PointerButton {
            pos: from + egui::vec2(40.0, 0.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    d.frame(world, Vec::new());
    assert_eq!(
        pane0(world),
        ViewKind::Perspective,
        "dragging in an orthographic pane turns perspective first"
    );

    // Game view hides the axis widget.
    world.resource_mut::<ViewportLayout>().game_view = true;
    d.frame(world, Vec::new());
    let update = d.frame(world, Vec::new());
    assert!(widget(&update).is_none(), "game view hides the axis widget");
}

#[test]
fn numpad_preset_palette_discovery_prefs_and_conflicting_pane_view_params() {
    let mut app = edit_app();
    let world = app.world_mut();
    world.insert_resource(front_camera());

    // All six camera step commands are registered in the Command Palette.
    for id in regia_editor::pane_view::COMMAND_IDS {
        assert!(
            regia_editor::command_palette::find(id).is_some(),
            "{id} must be listed in the Command Palette"
        );
    }

    // Conflicting params must fail even when `projection` is a no-op for the current pane kind.
    for params in [
        json!({ "view": "top", "projection": "perspective" }),
        json!({ "end": "+y", "projection": "perspective" }),
        json!({ "orbit": [15.0, 0.0], "projection": "perspective" }),
    ] {
        assert_eq!(
            call(world, "editor.pane_view", params.clone()).err().as_deref(),
            Some("conflicting_params"),
            "{params}"
        );
    }
    call(world, "editor.pane_view", json!({ "view": "top" })).expect("top");
    assert_eq!(
        call(
            world,
            "editor.pane_view",
            json!({ "view": "perspective", "projection": "orthographic" })
        )
        .err()
        .as_deref(),
        Some("conflicting_params")
    );
    assert_eq!(
        call(world, "editor.pane_view", json!({ "orbit": [1e300, 0.0] }))
            .err()
            .as_deref(),
        Some("bad_orbit"),
        "f32 overflow in orbit degrees must be rejected"
    );
    call(world, "editor.pane_view", json!({ "view": "perspective" })).expect("reset");
    world.insert_resource(front_camera());

    // Numpad preset enables the keypad steps on the number row without `top_row_as_keypad`.
    call(
        world,
        "editor.set_viewport",
        json!({ "navigation_preset": "numpad" }),
    )
    .expect("numpad");
    let mut d = Driver::new();
    d.frame(world, Vec::new());
    d.frame(world, vec![egui::Event::PointerMoved(egui::pos2(500.0, 450.0))]);
    let step = ORBIT_STEP_DEGREES.to_radians();
    d.tap(world, egui::Key::Num1);
    d.frame(world, Vec::new());
    assert!(close(camera(world).yaw, -step), "numpad preset: 1 orbits left");
    d.mods = egui::Modifiers::ALT;
    let forward = camera(world).forward();
    d.tap(world, egui::Key::Num3);
    d.frame(world, Vec::new());
    assert!(
        camera(world).forward().dot(forward) < -0.999,
        "numpad preset: Alt+3 turns around"
    );
    d.mods = egui::Modifiers::NONE;

    // Back to default preset: `camera.top_row_as_keypad` through `EditorPreferences` + `apply_prefs`.
    call(
        world,
        "editor.set_viewport",
        json!({ "navigation_preset": "regia_default" }),
    )
    .expect("default");
    assert!(regia_editor::editor_prefs::find_pref("camera.top_row_as_keypad").is_some());
    let mut prefs = regia_editor::editor_prefs::EditorPreferences::default();
    prefs
        .set("camera.top_row_as_keypad", &PrefValue::Bool(true))
        .expect("set pref");
    world.insert_resource(prefs);
    regia_editor::editor_prefs::apply_prefs(None, world);
    d.tap(world, egui::Key::Num7);
    d.frame(world, Vec::new());
    assert!(
        close(camera(world).pitch, step),
        "pref via EditorPreferences: 7 orbits up"
    );
}
