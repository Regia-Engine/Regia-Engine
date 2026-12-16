// SPDX-License-Identifier: MPL-2.0
//! CMD-10 (radial menu hold-key/mouse-button, favorite commands, bindings and accessibility)
//! and INS-06 (drag-down editing across stacked number fields: nested structs, upward/downward
//! drags, non-numeric label safety, multi-entity selection and visual drag highlight).

use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::command_palette::{HOLD_COMMANDS, find};
use regia_editor::selection::{SelectMode, Selection};
use regia_editor::viewport::ViewportSettings;
use regia_scene::prelude::{Name, Transform};
use serde_json::{Value, json};

struct Rig {
    app: App,
    inbox: crossbeam_channel::Sender<Inbound>,
    root: std::path::PathBuf,
    next: u64,
}

impl Rig {
    fn new() -> Self {
        let root = regia_test_utils::unique_temp_dir("radial-drag-numbers");
        std::fs::create_dir_all(&root).expect("project dir");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.register_type::<regia_render::PointLight>();
        app.register_type::<FilterBand>();
        app.register_type::<StackedMixer>();
        app.init_resource::<UndoStack>();
        app.init_resource::<Selection>();
        app.init_resource::<ViewportSettings>();
        app.insert_resource(regia_editor::editor_prefs::EditorConfigPaths::at(
            root.join("config"),
        ));
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root.clone()),
        });
        app.insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        regia_editor::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        Self {
            app,
            inbox,
            root,
            next: 0,
        }
    }

    fn send(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(self.next)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("inbox");
        self.app.update();
        let response = answer.try_recv().expect("response");
        match response.error {
            Some(err) => Err(err),
            None => Ok(response.result.expect("result")),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.send(method, params)
            .unwrap_or_else(|err| panic!("{method}: {err:?}"))
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let app = std::mem::take(&mut self.app);
        drop(app);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[derive(Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Default)]
struct FilterBand {
    cutoff: f32,
    resonance: f32,
    #[reflect(@regia_ecs::attrs::Range(0.0..=10.0))]
    drive: f32,
    #[reflect(@regia_ecs::attrs::ReadOnly)]
    locked_trim: f32,
}

#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
struct StackedMixer {
    bypass: bool,
    gain: f32,
    limit: f32,
    headroom: f32,
    filter: FilterBand,
}

fn key_event(key: egui::Key, pressed: bool, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers,
    }
}

fn pointer_button(
    pos: egui::Pos2,
    button: egui::PointerButton,
    pressed: bool,
    modifiers: egui::Modifiers,
) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button,
        pressed,
        modifiers,
    }
}

fn wheel_frame(
    ctx: &egui::Context,
    rig: &mut Rig,
    events: Vec<egui::Event>,
    modifiers: egui::Modifiers,
) -> egui::FullOutput {
    ctx.enable_accesskit();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let mut full_events = vec![egui::Event::ModifiersChanged(modifiers)];
    full_events.extend(events);
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 700.0),
        )),
        events: full_events,
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        regia_editor::radial_menu::frame(ui.ctx(), rig.app.world_mut());
        let ring = regia_editor::focus_visible::paint(ui.ctx());
        regia_editor::focus_visible::publish(rig.app.world_mut(), ring);
    });
    output.textures_delta.clear();
    output
}

fn component_frame(
    ctx: &egui::Context,
    world: &mut World,
    entity: Entity,
    component: &str,
    events: Vec<egui::Event>,
    modifiers: egui::Modifiers,
) -> egui::FullOutput {
    ctx.enable_accesskit();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let mut full_events = vec![egui::Event::ModifiersChanged(modifiers)];
    full_events.extend(events);
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 2400.0),
        )),
        events: full_events,
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        let _ = regia_editor::inspector::component_ui(ui, world, entity, component, &[]);
    });
    output.textures_delta.clear();
    output
}

fn node_center(output: &egui::FullOutput, label: &str) -> egui::Pos2 {
    let update = output
        .platform_output
        .accesskit_update
        .as_ref()
        .expect("accesskit tree");
    update
        .nodes
        .iter()
        .find_map(|(_, node)| {
            if node.label() != Some(label) {
                return None;
            }
            let b = node.bounds()?;
            Some(egui::pos2(
                ((b.x0 + b.x1) * 0.5) as f32,
                ((b.y0 + b.y1) * 0.5) as f32,
            ))
        })
        .unwrap_or_else(|| panic!("no AccessKit node labeled {label:?}"))
}

#[test]
fn cmd10_hold_key_opens_points_and_releases_to_invoke_and_rebinds() {
    assert!(
        find("view.radial_menu").is_some(),
        "view.radial_menu must be registered in command_palette::COMMANDS"
    );
    assert!(
        HOLD_COMMANDS.contains(&"view.radial_menu"),
        "view.radial_menu must be a hold command in HOLD_COMMANDS"
    );

    let mut rig = Rig::new();
    let entity = rig
        .app
        .world_mut()
        .spawn(regia_render::PointLight {
            intensity: 8.0,
            radius: 2.0,
            ..Default::default()
        })
        .id();
    rig.call(
        "editor.field_fill_down",
        json!({"entity": entity.to_bits(), "component": "PointLight", "source": "intensity", "targets": ["radius"]}),
    );
    assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 1);

    // Rebind the hold key through the keymap protocol (stays off undo stack).
    rig.call(
        "editor.keymap_bind",
        json!({ "bindings": { "view.radial_menu": "G" } }),
    );
    assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 1);

    let ctx = egui::Context::default();
    let origin = egui::pos2(450.0, 350.0);
    // Press and hold G -> opens wheel in hold mode at pointer.
    wheel_frame(
        &ctx,
        &mut rig,
        vec![
            egui::Event::PointerMoved(origin),
            key_event(egui::Key::G, true, egui::Modifiers::NONE),
        ],
        egui::Modifiers::NONE,
    );
    let state = rig.call("editor.radial_menu", json!({}));
    assert_eq!(state["open"], true, "holding bound key opens radial menu");
    assert_eq!(state["mode"], "hold");

    // Move pointer upward to sector 0 (Undo), then release G -> confirms Undo and closes.
    let up = egui::pos2(450.0, 250.0);
    wheel_frame(
        &ctx,
        &mut rig,
        vec![egui::Event::PointerMoved(up)],
        egui::Modifiers::NONE,
    );
    assert_eq!(rig.call("editor.radial_menu", json!({}))["selected"], 0);
    wheel_frame(
        &ctx,
        &mut rig,
        vec![key_event(egui::Key::G, false, egui::Modifiers::NONE)],
        egui::Modifiers::NONE,
    );
    assert_eq!(rig.call("editor.radial_menu", json!({}))["open"], false);
    assert_eq!(
        rig.app
            .world()
            .get::<regia_render::PointLight>(entity)
            .expect("light")
            .radius,
        2.0,
        "releasing held key invokes highlighted Undo command"
    );

    // Holding again and pressing Escape cancels and stays closed until the key is released.
    wheel_frame(
        &ctx,
        &mut rig,
        vec![
            egui::Event::PointerMoved(origin),
            key_event(egui::Key::G, true, egui::Modifiers::NONE),
        ],
        egui::Modifiers::NONE,
    );
    assert_eq!(rig.call("editor.radial_menu", json!({}))["open"], true);
    wheel_frame(
        &ctx,
        &mut rig,
        vec![key_event(egui::Key::Escape, true, egui::Modifiers::NONE)],
        egui::Modifiers::NONE,
    );
    assert_eq!(rig.call("editor.radial_menu", json!({}))["open"], false);
    // Still held next frame -> stays closed.
    wheel_frame(&ctx, &mut rig, Vec::new(), egui::Modifiers::NONE);
    assert_eq!(rig.call("editor.radial_menu", json!({}))["open"], false);
    // Release key -> clears suppression.
    wheel_frame(
        &ctx,
        &mut rig,
        vec![key_event(egui::Key::G, false, egui::Modifiers::NONE)],
        egui::Modifiers::NONE,
    );
    assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 0);
}

#[test]
fn cmd10_hold_mouse_button_opens_and_releases_to_confirm() {
    let mut rig = Rig::new();
    rig.call(
        "editor.prefs_set",
        json!({ "values": { "radial_menu.mouse_button": "extra1" } }),
    );
    assert_eq!(
        rig.app.world().resource::<UndoStack>().undo_depth(),
        0,
        "preference change stays off undo stack"
    );

    // Customize favorites so sector 0 toggles the viewport grid (always enabled).
    rig.call(
        "editor.radial_menu",
        json!({ "op": "set_favorites", "favorites": ["view.toggle_grid", "edit.undo", "view.frame_selection"] }),
    );
    let before = rig.app.world().resource::<ViewportSettings>().grid;

    let ctx = egui::Context::default();
    let origin = egui::pos2(450.0, 350.0);
    wheel_frame(
        &ctx,
        &mut rig,
        vec![
            egui::Event::PointerMoved(origin),
            pointer_button(origin, egui::PointerButton::Extra1, true, egui::Modifiers::NONE),
        ],
        egui::Modifiers::NONE,
    );
    let state = rig.call("editor.radial_menu", json!({}));
    assert_eq!(state["open"], true, "holding configured mouse button opens wheel");
    assert_eq!(state["mode"], "hold");

    let up = egui::pos2(450.0, 240.0);
    wheel_frame(
        &ctx,
        &mut rig,
        vec![
            egui::Event::PointerMoved(up),
            pointer_button(up, egui::PointerButton::Extra1, false, egui::Modifiers::NONE),
        ],
        egui::Modifiers::NONE,
    );
    assert_eq!(rig.call("editor.radial_menu", json!({}))["open"], false);
    assert_eq!(
        rig.app.world().resource::<ViewportSettings>().grid,
        !before,
        "releasing held mouse button invokes sector 0 command"
    );

    // Agent hold_start + point + hold_release mirrors the same flow.
    let started = rig.call(
        "editor.radial_menu",
        json!({ "op": "hold_start", "trigger": "mouse" }),
    );
    assert_eq!(started["open"], true);
    assert_eq!(started["mode"], "hold");
    rig.call("editor.radial_menu", json!({ "op": "point", "x": 0.0, "y": 1.0 }));
    let released = rig.call("editor.radial_menu", json!({ "op": "hold_release" }));
    assert_eq!(released["open"], false);
    assert_eq!(rig.app.world().resource::<ViewportSettings>().grid, before);
}

#[test]
fn cmd10_favorite_commands_customize_validate_and_reset_off_undo() {
    let mut rig = Rig::new();
    let set = rig.call(
        "editor.radial_menu",
        json!({
            "op": "set_favorites",
            "favorites": ["view.toggle_grid", "view.toggle_labels", "view.frame_selection"]
        }),
    );
    assert_eq!(set["entries"].as_array().map(Vec::len), Some(3));
    assert_eq!(
        set["favorites"],
        json!(["view.toggle_grid", "view.toggle_labels", "view.frame_selection"])
    );
    assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 0);

    // Invalid favorite lists are refused atomically without changing the saved favorites.
    for bad in [
        json!([]),
        json!(["view.toggle_grid"]),
        json!(["view.toggle_grid", "view.toggle_grid"]),
        json!(["view.toggle_grid", "no.such.command"]),
        json!(["view.toggle_grid", "view.radial_menu"]),
    ] {
        let err = rig
            .send(
                "editor.radial_menu",
                json!({ "op": "set_favorites", "favorites": bad }),
            )
            .expect_err("invalid favorites");
        assert_eq!(err.data.expect("data")["reason"], "radial_menu_invalid");
    }
    let still = rig.call("editor.radial_menu", json!({}));
    assert_eq!(still["entries"].as_array().map(Vec::len), Some(3));

    let reset = rig.call("editor.radial_menu", json!({ "op": "reset_favorites" }));
    assert_eq!(reset["entries"].as_array().map(Vec::len), Some(6));
    assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 0);
}

#[test]
fn cmd10_accessibility_focus_ring_names_and_ui_scale() {
    let mut rig = Rig::new();
    let before = rig.app.world().resource::<ViewportSettings>().grid;
    rig.call(
        "editor.radial_menu",
        json!({ "op": "set_favorites", "favorites": ["view.toggle_grid", "view.toggle_labels"] }),
    );
    for ui_scale in [1.0_f64, 1.5_f64] {
        rig.call(
            "editor.prefs_set",
            json!({ "values": { "appearance.ui_scale": ui_scale } }),
        );
        // Open via Command Palette command (keyboard/toggle path).
        rig.call("editor.command", json!({ "run": "view.radial_menu" }));
        assert_eq!(rig.call("editor.radial_menu", json!({}))["open"], true);

        let ctx = egui::Context::default();
        ctx.set_zoom_factor(ui_scale as f32);
        let _ = wheel_frame(&ctx, &mut rig, Vec::new(), egui::Modifiers::NONE);
        let stepped = wheel_frame(
            &ctx,
            &mut rig,
            vec![key_event(egui::Key::ArrowDown, true, egui::Modifiers::NONE)],
            egui::Modifiers::NONE,
        );
        // After stepping with ArrowDown, paint once more so focus_visible observes the requested focus.
        let focused = wheel_frame(&ctx, &mut rig, Vec::new(), egui::Modifiers::NONE);
        let update = focused
            .platform_output
            .accesskit_update
            .as_ref()
            .or(stepped.platform_output.accesskit_update.as_ref())
            .expect("accesskit tree");
        let named_buttons: Vec<String> = update
            .nodes
            .iter()
            .filter_map(|(_, n)| {
                (n.role() == egui::accesskit::Role::Button)
                    .then(|| n.label().map(str::to_owned))
                    .flatten()
            })
            .collect();
        assert!(
            named_buttons.len() >= 2,
            "every radial sector exposes an accessible button name at ui_scale {ui_scale}: {named_buttons:?}"
        );
        let ring = rig
            .app
            .world()
            .resource::<regia_editor::focus_visible::FocusRing>();
        assert!(
            ring.visible && ring.focused.is_some(),
            "keyboard stepping focuses the highlighted sector for screen readers and focus_visible at ui_scale {ui_scale}"
        );
        let _ = wheel_frame(
            &ctx,
            &mut rig,
            vec![key_event(egui::Key::Space, true, egui::Modifiers::NONE)],
            egui::Modifiers::NONE,
        );
        assert_eq!(rig.call("editor.radial_menu", json!({}))["open"], false);
    }
    assert_eq!(
        rig.app.world().resource::<ViewportSettings>().grid,
        before,
        "toggled twice across 1.0x and 1.5x ui_scale"
    );
}

#[test]
fn ins06_nested_struct_upward_drag_and_non_numeric_safety() {
    let mut rig = Rig::new();
    let entity = rig
        .app
        .world_mut()
        .spawn((
            Name::new("Mixer"),
            Transform::default(),
            StackedMixer {
                bypass: false,
                gain: 1.0,
                limit: 2.0,
                headroom: 6.5,
                filter: FilterBand {
                    cutoff: 4.5,
                    resonance: 0.5,
                    drive: 1.0,
                    locked_trim: 9.0,
                },
            },
        ))
        .id();

    // Nested struct numeric fill-down through the agent protocol, one global undo step.
    let nested = rig.call(
        "editor.field_fill_down",
        json!({
            "entity": entity.to_bits(),
            "component": "StackedMixer",
            "source": "filter.cutoff",
            "targets": ["filter.resonance", "filter.drive"]
        }),
    );
    assert_eq!(nested["undo_depth"], 1);
    let m = rig.app.world().get::<StackedMixer>(entity).expect("mixer");
    assert_eq!(
        (m.filter.cutoff, m.filter.resonance, m.filter.drive),
        (4.5, 4.5, 4.5)
    );

    // Protected nested field refuses atomically.
    let err = rig
        .send(
            "editor.field_fill_down",
            json!({
                "entity": entity.to_bits(),
                "component": "StackedMixer",
                "source": "filter.cutoff",
                "targets": ["filter.resonance", "filter.locked_trim"]
            }),
        )
        .expect_err("read-only nested field refused");
    assert_eq!(err.data.expect("data")["reason"], "fill_down_invalid");
    assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 1);

    rig.call("editor.undo", json!({}));
    let m = rig.app.world().get::<StackedMixer>(entity).expect("mixer");
    assert_eq!((m.filter.resonance, m.filter.drive), (0.5, 1.0));

    // Upward Shift-drag across stacked numeric labels (headroom -> gain) fills headroom, limit, gain in one undo step.
    {
        let mut selection = Selection::default();
        selection.select(entity, SelectMode::Replace);
        rig.app.world_mut().insert_resource(selection);
    }
    let ctx = egui::Context::default();
    let world = rig.app.world_mut();
    let _ = component_frame(
        &ctx,
        world,
        entity,
        "StackedMixer",
        Vec::new(),
        egui::Modifiers::NONE,
    );
    let tree = component_frame(
        &ctx,
        world,
        entity,
        "StackedMixer",
        Vec::new(),
        egui::Modifiers::NONE,
    );
    let source = node_center(&tree, "headroom");
    let target = node_center(&tree, "gain");
    let _ = component_frame(
        &ctx,
        world,
        entity,
        "StackedMixer",
        vec![
            egui::Event::PointerMoved(source),
            pointer_button(source, egui::PointerButton::Primary, true, egui::Modifiers::SHIFT),
        ],
        egui::Modifiers::SHIFT,
    );
    let _ = component_frame(
        &ctx,
        world,
        entity,
        "StackedMixer",
        vec![egui::Event::PointerMoved(source - egui::vec2(0.0, 8.0))],
        egui::Modifiers::SHIFT,
    );
    let _ = component_frame(
        &ctx,
        world,
        entity,
        "StackedMixer",
        vec![egui::Event::PointerMoved(target)],
        egui::Modifiers::NONE,
    );
    let _ = component_frame(
        &ctx,
        world,
        entity,
        "StackedMixer",
        vec![pointer_button(
            target,
            egui::PointerButton::Primary,
            false,
            egui::Modifiers::NONE,
        )],
        egui::Modifiers::NONE,
    );
    let m = world.get::<StackedMixer>(entity).expect("mixer");
    assert_eq!(
        (m.gain, m.limit, m.headroom),
        (6.5, 6.5, 6.5),
        "upward Shift-drag fills stacked numeric fields"
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    assert!(regia_editor::command::undo_world(world));
    let m = world.get::<StackedMixer>(entity).expect("mixer");
    assert_eq!((m.gain, m.limit, m.headroom), (1.0, 2.0, 6.5));

    // Shift-dragging a non-numeric field label (bypass: bool) must NOT trigger a fill-down drag.
    let bypass = node_center(&tree, "bypass");
    let _ = component_frame(
        &ctx,
        world,
        entity,
        "StackedMixer",
        vec![
            egui::Event::PointerMoved(bypass),
            pointer_button(bypass, egui::PointerButton::Primary, true, egui::Modifiers::SHIFT),
        ],
        egui::Modifiers::SHIFT,
    );
    let _ = component_frame(
        &ctx,
        world,
        entity,
        "StackedMixer",
        vec![egui::Event::PointerMoved(target)],
        egui::Modifiers::SHIFT,
    );
    let _ = component_frame(
        &ctx,
        world,
        entity,
        "StackedMixer",
        vec![pointer_button(
            target,
            egui::PointerButton::Primary,
            false,
            egui::Modifiers::NONE,
        )],
        egui::Modifiers::NONE,
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
}

#[test]
fn ins06_multi_entity_fill_down_commits_as_one_undo_step() {
    let mut rig = Rig::new();
    let a = rig
        .app
        .world_mut()
        .spawn((
            Name::new("Lamp A"),
            Transform::default(),
            regia_render::PointLight {
                intensity: 9.0,
                radius: 1.5,
                ..Default::default()
            },
        ))
        .id();
    let b = rig
        .app
        .world_mut()
        .spawn((
            Name::new("Lamp B"),
            Transform::default(),
            regia_render::PointLight {
                intensity: 9.0,
                radius: 3.5,
                ..Default::default()
            },
        ))
        .id();

    let out = rig.call(
        "editor.field_fill_down",
        json!({
            "entities": [a.to_bits(), b.to_bits()],
            "component": "PointLight",
            "source": "intensity",
            "targets": ["radius"]
        }),
    );
    assert_eq!(out["undo_depth"], 1);
    assert_eq!(
        rig.app
            .world()
            .get::<regia_render::PointLight>(a)
            .expect("a")
            .radius,
        9.0
    );
    assert_eq!(
        rig.app
            .world()
            .get::<regia_render::PointLight>(b)
            .expect("b")
            .radius,
        9.0
    );

    rig.call("editor.undo", json!({}));
    assert_eq!(
        rig.app
            .world()
            .get::<regia_render::PointLight>(a)
            .expect("a")
            .radius,
        1.5
    );
    assert_eq!(
        rig.app
            .world()
            .get::<regia_render::PointLight>(b)
            .expect("b")
            .radius,
        3.5
    );
}

#[test]
fn cmd10_hold_key_ignores_ctrl_and_alt_chords_on_the_same_key() {
    // The default hold key is a bare backtick; Ctrl+backtick steps the gizmo reference space.
    let mut rig = Rig::new();
    let ctx = egui::Context::default();
    let origin = egui::pos2(450.0, 350.0);
    for modifiers in [egui::Modifiers::COMMAND, egui::Modifiers::ALT] {
        wheel_frame(
            &ctx,
            &mut rig,
            vec![
                egui::Event::PointerMoved(origin),
                key_event(egui::Key::Backtick, true, modifiers),
            ],
            modifiers,
        );
        assert_eq!(
            rig.call("editor.radial_menu", json!({}))["open"],
            false,
            "{modifiers:?} with the hold key must not open the radial menu"
        );
        wheel_frame(
            &ctx,
            &mut rig,
            vec![key_event(egui::Key::Backtick, false, modifiers)],
            egui::Modifiers::NONE,
        );
    }
    wheel_frame(
        &ctx,
        &mut rig,
        vec![key_event(egui::Key::Backtick, true, egui::Modifiers::NONE)],
        egui::Modifiers::NONE,
    );
    assert_eq!(
        rig.call("editor.radial_menu", json!({}))["open"],
        true,
        "the bare hold key opens the radial menu"
    );
}

#[test]
fn cmd10_hold_key_follows_the_physical_keys_preference() {
    let mut rig = Rig::new();
    rig.call(
        "editor.keymap_bind",
        json!({ "bindings": { "view.radial_menu": "G" } }),
    );
    rig.call(
        "editor.prefs_set",
        json!({ "values": { "keymap.physical_keys": true } }),
    );
    // A layout that types Z on the key at the US G position.
    let ctx = egui::Context::default();
    wheel_frame(
        &ctx,
        &mut rig,
        vec![
            egui::Event::PointerMoved(egui::pos2(450.0, 350.0)),
            egui::Event::Key {
                key: egui::Key::Z,
                physical_key: Some(egui::Key::G),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        egui::Modifiers::NONE,
    );
    assert_eq!(
        rig.call("editor.radial_menu", json!({}))["open"],
        true,
        "with physical keys on, the key at the bound position holds the radial menu"
    );
}

fn multi_frame(
    ctx: &egui::Context,
    world: &mut World,
    entities: &[Entity],
    primary: Entity,
    events: Vec<egui::Event>,
    modifiers: egui::Modifiers,
) -> egui::FullOutput {
    ctx.enable_accesskit();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let mut full_events = vec![egui::Event::ModifiersChanged(modifiers)];
    full_events.extend(events);
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 2400.0),
        )),
        events: full_events,
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        let _ = regia_editor::inspector::component_ui_multi(
            ui,
            world,
            entities,
            Some(primary),
            "StackedMixer",
            Vec::new().into(),
        );
    });
    output.textures_delta.clear();
    output
}

#[test]
fn ins06_multi_entity_shift_drag_copies_the_displayed_primary_value() {
    let mut rig = Rig::new();
    let mixer = |gain: f32, limit: f32| StackedMixer {
        gain,
        limit,
        headroom: 3.0,
        ..Default::default()
    };
    let world = rig.app.world_mut();
    let a = world
        .spawn((Name::new("Mixer A"), Transform::default(), mixer(1.0, 2.0)))
        .id();
    let b = world
        .spawn((Name::new("Mixer B"), Transform::default(), mixer(5.0, 7.0)))
        .id();
    let entities = [a, b];
    // The Inspector shows the primary entity (b); dragging its gain label onto limit copies b's gain.
    let ctx = egui::Context::default();
    let none = egui::Modifiers::NONE;
    let shift = egui::Modifiers::SHIFT;
    let _ = multi_frame(&ctx, world, &entities, b, Vec::new(), none);
    let tree = multi_frame(&ctx, world, &entities, b, Vec::new(), none);
    let source = node_center(&tree, "gain");
    let target = node_center(&tree, "limit");
    let _ = multi_frame(
        &ctx,
        world,
        &entities,
        b,
        vec![
            egui::Event::PointerMoved(source),
            pointer_button(source, egui::PointerButton::Primary, true, shift),
        ],
        shift,
    );
    let _ = multi_frame(
        &ctx,
        world,
        &entities,
        b,
        vec![egui::Event::PointerMoved(source + egui::vec2(0.0, 8.0))],
        shift,
    );
    let _ = multi_frame(
        &ctx,
        world,
        &entities,
        b,
        vec![egui::Event::PointerMoved(target)],
        none,
    );
    let _ = multi_frame(
        &ctx,
        world,
        &entities,
        b,
        vec![pointer_button(target, egui::PointerButton::Primary, false, none)],
        none,
    );
    let limit = |e: Entity| world.get::<StackedMixer>(e).expect("mixer").limit;
    assert_eq!(
        (limit(a), limit(b)),
        (5.0, 5.0),
        "the fill copies the primary entity's displayed gain to every holder"
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
}
