// SPDX-License-Identifier: MPL-2.0
//! The guided first-hour walk-through (`editor.first_hour`, ADR-13133,
//! `book/agents/first-hour-guide.md`). CPU only.
//!
//! - The step table builds a small level, and every highlight target is a registered action or a
//!   dock panel.
//! - start, next, back and skip move through the steps; next marks an unfinished step skipped.
//! - Each step's check passes after the edit it asks for, made through the editor's own methods,
//!   and the guide moves on by itself.
//! - Guide operations never touch the undo stack.
//! - Idle frames do not re-run the checks.
//! - The agent method answers status, refuses out-of-order operations with documented codes.

use std::path::Path;

use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::first_hour_guide::{
    self, FirstHourGuide, GuideEnd, GuideError, GuideSource, GuideTarget, STEPS, StepState,
};
use regia_editor::pie::{PieStatus, PlayMode};
use serde_json::{Value, json};

fn edit_app(root: Option<&Path>) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>();
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    app.world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: root.map(Path::to_path_buf),
        });
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = regia_editor::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .unwrap_or_else(|| panic!("{method} is installed"));
    handler(world, &params)
}

fn code(err: &regia_agent::protocol::RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn current_id(world: &World) -> Option<&'static str> {
    world
        .get_resource::<FirstHourGuide>()
        .and_then(FirstHourGuide::current_step)
        .map(|step| step.id)
}

fn create(world: &mut World, kind: &str) -> Value {
    let out = call(world, "editor.create_entity", json!({ "kind": kind })).expect("create");
    out["entity"].clone()
}

#[test]
fn walkthrough_steps_build_a_small_level_and_target_real_controls() {
    let ids: Vec<_> = STEPS.iter().map(|step| step.id).collect();
    assert_eq!(
        ids,
        [
            "new_level",
            "floor",
            "blocks",
            "move",
            "light",
            "player_start",
            "save",
            "play"
        ]
    );
    let actions: Vec<_> = regia_editor::agent_parity::ACTIONS
        .iter()
        .map(|action| action.id)
        .collect();
    for step in STEPS {
        match step.target {
            GuideTarget::Action(id) => assert!(actions.contains(&id), "{}: unknown action {id}", step.id),
            GuideTarget::Panel(id) => assert!(
                ["viewport", "inspector", "outliner", "content"].contains(&id),
                "{}: unknown panel {id}",
                step.id
            ),
        }
        assert!(
            step.title.key.starts_with("ed-first-hour-guide-")
                && step.body.key.starts_with("ed-first-hour-guide-")
        );
        assert!(!step.title.text().is_empty() && !step.body.text().is_empty());
    }
}

#[test]
fn start_next_back_and_skip_move_through_the_steps() {
    let mut app = edit_app(None);
    let world = app.world_mut();
    assert_eq!(first_hour_guide::next(world), Err(GuideError::NotRunning));
    assert_eq!(first_hour_guide::skip(world), Err(GuideError::NotRunning));

    first_hour_guide::start(world, GuideSource::HelpMenu);
    assert_eq!(current_id(world), Some("new_level"));
    assert_eq!(first_hour_guide::back(world), Err(GuideError::AtFirstStep));

    // next on an unfinished step marks it skipped.
    first_hour_guide::next(world).expect("next");
    assert_eq!(current_id(world), Some("floor"));
    let guide = world.resource::<FirstHourGuide>();
    assert_eq!(guide.states()[0], StepState::Skipped);
    assert_eq!(guide.states()[1], StepState::Current);
    assert_eq!(guide.highlight(), Some(GuideTarget::Action("create.shape")));
    assert_eq!(guide.source(), Some(GuideSource::HelpMenu));

    // back returns to the previous step and the one left goes back to pending.
    first_hour_guide::back(world).expect("back");
    assert_eq!(current_id(world), Some("new_level"));
    let guide = world.resource::<FirstHourGuide>();
    assert_eq!(guide.states()[0], StepState::Current);
    assert_eq!(guide.states()[1], StepState::Pending);

    // skip ends the walk-through; nothing is current any more.
    first_hour_guide::skip(world).expect("skip");
    let guide = world.resource::<FirstHourGuide>();
    assert!(!guide.active());
    assert_eq!(guide.ended(), Some(GuideEnd::Skipped));
    assert_eq!(guide.highlight(), None);
    assert_eq!(first_hour_guide::back(world), Err(GuideError::NotRunning));

    // A restart begins on the first step with every step pending again.
    first_hour_guide::start(world, GuideSource::Samples);
    let guide = world.resource::<FirstHourGuide>();
    assert_eq!(guide.current_index(), Some(0));
    assert_eq!(guide.ended(), None);
    assert_eq!(guide.source(), Some(GuideSource::Samples));
    assert_eq!(
        guide
            .states()
            .iter()
            .filter(|s| **s == StepState::Pending)
            .count(),
        STEPS.len() - 1
    );

    // next past the last step finishes the run.
    for _ in 0..STEPS.len() {
        first_hour_guide::next(world).expect("next");
    }
    let guide = world.resource::<FirstHourGuide>();
    assert!(!guide.active());
    assert_eq!(guide.ended(), Some(GuideEnd::Finished));
}

#[test]
fn each_step_completes_after_its_edit_and_the_guide_moves_on() {
    let root = regia_test_utils::unique_temp_dir("first-hour-guide");
    let mut app = edit_app(Some(&root));
    let world = app.world_mut();
    first_hour_guide::start(world, GuideSource::Agent);
    first_hour_guide::tick(world);
    assert_eq!(
        current_id(world),
        Some("new_level"),
        "the open level does not count as new"
    );

    call(
        world,
        "editor.new_level",
        json!({ "template": "empty", "discard": true }),
    )
    .expect("new level");
    first_hour_guide::tick(world);
    assert_eq!(current_id(world), Some("floor"));

    let floor = create(world, "plane");
    first_hour_guide::tick(world);
    assert_eq!(current_id(world), Some("blocks"));

    create(world, "cuboid");
    create(world, "cuboid");
    first_hour_guide::tick(world);
    assert_eq!(current_id(world), Some("blocks"), "two of three blocks");
    create(world, "cuboid");
    first_hour_guide::tick(world);
    assert_eq!(current_id(world), Some("move"));

    call(
        world,
        "editor.set_transform",
        json!({ "entity": floor, "translation": [0.0, -0.5, 2.0] }),
    )
    .expect("move");
    first_hour_guide::tick(world);
    assert_eq!(current_id(world), Some("light"));

    create(world, "point_light");
    first_hour_guide::tick(world);
    assert_eq!(current_id(world), Some("player_start"));

    create(world, "player_start");
    first_hour_guide::tick(world);
    assert_eq!(current_id(world), Some("save"));

    call(world, "editor.save_level", json!({ "path": "first.level.ron" })).expect("save");
    first_hour_guide::tick(world);
    assert_eq!(current_id(world), Some("play"));

    world.get_resource_or_insert_with(PieStatus::default).mode = Some(PlayMode::Playing);
    first_hour_guide::tick(world);
    let guide = world.resource::<FirstHourGuide>();
    assert!(!guide.active());
    assert_eq!(guide.ended(), Some(GuideEnd::Finished));
    assert!(
        guide.states().iter().all(|state| *state == StepState::Done),
        "{:?}",
        guide.states()
    );
}

#[test]
fn guide_operations_never_touch_the_undo_stack() {
    let mut app = edit_app(None);
    let world = app.world_mut();
    create(world, "cuboid");
    let before = {
        let undo = world.resource::<UndoStack>();
        (undo.revision(), undo.undo_depth(), undo.is_dirty())
    };
    first_hour_guide::start(world, GuideSource::HelpMenu);
    first_hour_guide::next(world).expect("next");
    first_hour_guide::next(world).expect("next");
    first_hour_guide::back(world).expect("back");
    first_hour_guide::tick(world);
    first_hour_guide::skip(world).expect("skip");
    for action in ["start", "status", "next", "back", "skip", "steps"] {
        let _ = call(world, "editor.first_hour", json!({ "action": action }));
    }
    let undo = world.resource::<UndoStack>();
    assert_eq!((undo.revision(), undo.undo_depth(), undo.is_dirty()), before);
}

#[test]
fn idle_frames_do_not_rerun_the_step_checks() {
    let mut app = edit_app(None);
    let world = app.world_mut();
    first_hour_guide::start(world, GuideSource::HelpMenu);
    first_hour_guide::tick(world);
    let after_first = world.resource::<FirstHourGuide>().checks_run();
    assert!(after_first >= 1);
    for _ in 0..200 {
        first_hour_guide::tick(world);
    }
    assert_eq!(world.resource::<FirstHourGuide>().checks_run(), after_first);
    // An edit changes the signature: one more check.
    create(world, "cuboid");
    first_hour_guide::tick(world);
    first_hour_guide::tick(world);
    assert_eq!(world.resource::<FirstHourGuide>().checks_run(), after_first + 1);
    // A stopped guide costs nothing.
    first_hour_guide::skip(world).expect("skip");
    create(world, "cuboid");
    first_hour_guide::tick(world);
    assert_eq!(world.resource::<FirstHourGuide>().checks_run(), after_first + 1);
}

#[test]
fn first_hour_agent_method_round_trip() {
    let mut app = edit_app(None);
    let world = app.world_mut();
    let listed = call(world, "editor.first_hour", json!({ "action": "steps" })).expect("steps");
    let steps = listed["steps"].as_array().expect("steps array");
    assert_eq!(steps.len(), STEPS.len());
    assert_eq!(steps[0]["id"], "new_level");
    assert_eq!(
        steps[0]["target"],
        json!({ "kind": "action", "id": "file.new_level" })
    );
    assert!(steps[0]["title"].as_str().is_some_and(|t| !t.is_empty()));

    let idle = call(world, "editor.first_hour", json!({ "action": "status" })).expect("status");
    assert_eq!(idle["active"], false);
    assert_eq!(idle["step"], Value::Null);
    assert_eq!(idle["total"], STEPS.len());

    for action in ["next", "back", "skip"] {
        let err = call(world, "editor.first_hour", json!({ "action": action })).expect_err(action);
        assert_eq!(code(&err), "guide_not_running", "{action}");
    }

    let started = call(
        world,
        "editor.first_hour",
        json!({ "action": "start", "from": "samples" }),
    )
    .expect("start");
    assert_eq!(started["active"], true);
    assert_eq!(started["step"], 0);
    assert_eq!(started["step_id"], "new_level");
    assert_eq!(started["source"], "samples");
    assert_eq!(
        started["highlight"],
        json!({ "kind": "action", "id": "file.new_level" })
    );
    assert_eq!(started["steps"][0]["state"], "current");
    let err = call(world, "editor.first_hour", json!({ "action": "back" })).expect_err("back");
    assert_eq!(code(&err), "guide_at_first_step");

    let moved = call(world, "editor.first_hour", json!({ "action": "next" })).expect("next");
    assert_eq!(moved["step_id"], "floor");
    assert_eq!(moved["skipped"], 1);
    assert_eq!(moved["steps"][0]["state"], "skipped");

    let ended = call(world, "editor.first_hour", json!({ "action": "skip" })).expect("skip");
    assert_eq!(ended["active"], false);
    assert_eq!(ended["ended"], "skipped");
    assert_eq!(ended["highlight"], Value::Null);

    for bad in [
        json!({}),
        json!({ "action": "jump" }),
        json!({ "action": 3 }),
        json!({ "action": "start", "from": "menu" }),
    ] {
        let err = call(world, "editor.first_hour", bad.clone()).expect_err("bad params");
        assert_eq!(code(&err), "F0002", "{bad}");
    }
    let default_source = call(world, "editor.first_hour", json!({ "action": "start" })).expect("start");
    assert_eq!(default_source["source"], "agent");
}

fn key_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

fn pointer_click(pos: egui::Pos2) -> Vec<egui::Event> {
    vec![
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]
}

fn ui_frame(
    ctx: &egui::Context,
    size: [f32; 2],
    events: Vec<egui::Event>,
    mut draw: impl FnMut(&mut egui::Ui),
) -> (Vec<egui::epaint::ClippedShape>, egui::accesskit::TreeUpdate) {
    ctx.enable_accesskit();
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(size[0], size[1]),
        )),
        events,
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| draw(ui));
    out.textures_delta.clear();
    let tree = out.platform_output.accesskit_update.expect("accesskit tree");
    (out.shapes, tree)
}

fn focused_name(update: &egui::accesskit::TreeUpdate) -> Option<String> {
    update
        .nodes
        .iter()
        .find(|(id, _)| *id == update.focus)
        .and_then(|(_, node)| node.label().map(str::to_string))
}

fn tab_to(
    ctx: &egui::Context,
    size: [f32; 2],
    needle: &str,
    limit: usize,
    mut draw: impl FnMut(&mut egui::Ui),
) -> egui::accesskit::TreeUpdate {
    let mut seen = Vec::new();
    for _ in 0..limit {
        ui_frame(
            ctx,
            size,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            &mut draw,
        );
        let (_, tree) = ui_frame(ctx, size, Vec::new(), &mut draw);
        let focused = focused_name(&tree);
        if focused.as_deref().is_some_and(|label| label.contains(needle)) {
            return tree;
        }
        seen.push(focused.unwrap_or_default());
    }
    panic!("Tab never reached `{needle}`; focus visited {seen:?}");
}

fn shell_app(project: &Path) -> (App, regia_editor::shell::EditorShell) {
    std::fs::create_dir_all(project.join("assets/levels")).expect("levels dir");
    std::fs::write(project.join("Regia.toml"), "[project]\nname = \"Guide\"\n").expect("manifest");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>()
        .init_resource::<regia_editor::selection::Selection>()
        .init_resource::<regia_editor::viewport::EditorCamera>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>();
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    app.world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(project.to_path_buf()),
        });
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    let shell = regia_editor::shell::EditorShell::new(None, Some(project.to_path_buf()));
    (app, shell)
}

fn highlight_stroke_rects(shapes: &[egui::epaint::ClippedShape], color: egui::Color32) -> Vec<egui::Rect> {
    fn collect(shape: &egui::epaint::Shape, color: egui::Color32, out: &mut Vec<egui::Rect>) {
        match shape {
            egui::epaint::Shape::Rect(rect) if rect.stroke.color == color && rect.stroke.width >= 2.0 => {
                out.push(rect.rect);
            }
            egui::epaint::Shape::Vec(list) => {
                for inner in list {
                    collect(inner, color, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in shapes {
        collect(&clipped.shape, color, &mut out);
    }
    out
}

#[test]
fn help_menu_lists_and_starts_guided_walkthrough() {
    assert!(
        regia_editor::agent_parity::ACTIONS
            .iter()
            .any(|action| action.id == regia_editor::agent_parity::HELP_FIRST_HOUR.id),
        "HELP_FIRST_HOUR is registered in ACTIONS"
    );
    let tree = regia_editor::menus::menu_tree();
    let item = tree
        .iter()
        .find(|item| item.action.id == "help.first_hour")
        .expect("Help > Guided walk-through is in the menu tree");
    assert_eq!(item.menu, "Help");
    assert_eq!(item.method, "editor.first_hour");

    let mut app = edit_app(None);
    // Start via the Help menu UI by Tab + Enter (keyboard reachability).
    let ctx = egui::Context::default();
    let size = [800.0, 600.0];
    let world = app.world_mut();
    ui_frame(&ctx, size, Vec::new(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::menus::help_menu(ui, world);
        });
    });
    tab_to(&ctx, size, "Guided walk-through", 16, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::menus::help_menu(ui, world);
        });
    });
    ui_frame(
        &ctx,
        size,
        vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                regia_editor::menus::help_menu(ui, world);
            });
        },
    );
    let guide = world.resource::<FirstHourGuide>();
    assert!(guide.active(), "Help menu item starts the walk-through");
    assert!(guide.panel_visible(), "starting opens the step panel");
    assert_eq!(guide.source(), Some(GuideSource::HelpMenu));
    assert_eq!(guide.current_index(), Some(0));

    // Also reachable via the command palette (`help.first_hour`).
    first_hour_guide::skip(world).expect("skip");
    let ran = call(
        world,
        "editor.command",
        json!({ "run": "help.first_hour", "limit": 1 }),
    )
    .expect("palette command");
    assert_eq!(ran["ran"]["id"], "help.first_hour");
    let guide = world.resource::<FirstHourGuide>();
    assert!(guide.active());
    assert_eq!(guide.source(), Some(GuideSource::HelpMenu));
}

#[test]
fn samples_browser_starts_guided_walkthrough_by_keyboard() {
    let mut app = edit_app(None);
    let world = app.world_mut();
    regia_editor::samples_browser::open_window(world, None);

    let ctx = egui::Context::default();
    let size = [1200.0, 800.0];
    ui_frame(&ctx, size, Vec::new(), |ui| {
        regia_editor::samples_browser::window(ui.ctx(), world);
    });
    tab_to(&ctx, size, "Start guided walk-through", 160, |ui| {
        regia_editor::samples_browser::window(ui.ctx(), world);
    });
    ui_frame(
        &ctx,
        size,
        vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
        |ui| {
            regia_editor::samples_browser::window(ui.ctx(), world);
        },
    );

    let guide = world.resource::<FirstHourGuide>();
    assert!(guide.active(), "samples browser button starts the walk-through");
    assert!(guide.panel_visible());
    assert_eq!(guide.source(), Some(GuideSource::Samples));
    assert_eq!(guide.current_index(), Some(0));
    assert!(
        !world
            .resource::<regia_editor::samples_browser::SamplesWindow>()
            .open,
        "samples browser closes once the walk-through starts"
    );
}

#[test]
fn step_panel_buttons_keyboard_and_a11y_at_two_scales() {
    for scale in [1.0, 1.75] {
        let mut app = edit_app(None);
        let world = app.world_mut();
        first_hour_guide::start(world, GuideSource::HelpMenu);

        let ctx = egui::Context::default();
        ctx.set_zoom_factor(scale);
        let size = [1280.0, 800.0];

        let (_, tree) = ui_frame(&ctx, size, Vec::new(), |ui| {
            first_hour_guide::show(ui.ctx(), world);
        });
        assert!(
            regia_editor::a11y_audit::unnamed_widgets(&tree).is_empty(),
            "scale {scale}: every guide panel control has an accessible name"
        );
        let names = regia_editor::a11y_audit::widget_names(&tree);
        for wanted in ["Back", "Next", "Skip"] {
            assert!(
                names.iter().any(|(_, label)| label.contains(wanted)),
                "scale {scale}: missing accessible button `{wanted}` in {names:?}"
            );
        }

        // Tab to Next and activate with Space -> moves from step 0 to step 1.
        tab_to(&ctx, size, "Next", 20, |ui| {
            first_hour_guide::show(ui.ctx(), world);
        });
        ui_frame(
            &ctx,
            size,
            vec![key_event(egui::Key::Space, egui::Modifiers::NONE)],
            |ui| {
                first_hour_guide::show(ui.ctx(), world);
            },
        );
        assert_eq!(current_id(world), Some("floor"));

        // Alt+N advances to blocks; Alt+B goes back to floor.
        ui_frame(
            &ctx,
            size,
            vec![key_event(egui::Key::N, egui::Modifiers::ALT)],
            |ui| {
                first_hour_guide::show(ui.ctx(), world);
            },
        );
        assert_eq!(current_id(world), Some("blocks"));
        ui_frame(
            &ctx,
            size,
            vec![key_event(egui::Key::B, egui::Modifiers::ALT)],
            |ui| {
                first_hour_guide::show(ui.ctx(), world);
            },
        );
        assert_eq!(current_id(world), Some("floor"));

        // While playing, Escape belongs to stopping Play, not skipping the guide.
        world.get_resource_or_insert_with(PieStatus::default).mode = Some(PlayMode::Playing);
        assert!(
            !first_hour_guide::wants_escape(world),
            "Escape stops Play before skipping the guide"
        );
        ui_frame(
            &ctx,
            size,
            vec![key_event(egui::Key::Escape, egui::Modifiers::NONE)],
            |ui| {
                first_hour_guide::show(ui.ctx(), world);
            },
        );
        assert!(
            world.resource::<FirstHourGuide>().active(),
            "Escape during Play does not skip the walk-through"
        );
        world.resource_mut::<PieStatus>().mode = None;

        // Outside Play, Escape skips the walk-through and leaves the ended banner visible.
        assert!(first_hour_guide::wants_escape(world));
        ui_frame(
            &ctx,
            size,
            vec![key_event(egui::Key::Escape, egui::Modifiers::NONE)],
            |ui| {
                first_hour_guide::show(ui.ctx(), world);
            },
        );
        {
            let guide = world.resource::<FirstHourGuide>();
            assert!(!guide.active());
            assert_eq!(guide.ended(), Some(GuideEnd::Skipped));
            assert!(guide.panel_visible(), "ended banner stays open until dismissed");
        }

        // Tab to Close and activate -> dismisses the ended banner.
        let (_, ended_tree) = ui_frame(&ctx, size, Vec::new(), |ui| {
            first_hour_guide::show(ui.ctx(), world);
        });
        assert!(
            regia_editor::a11y_audit::unnamed_widgets(&ended_tree).is_empty(),
            "scale {scale}: ended banner has no unnamed widgets"
        );
        tab_to(&ctx, size, "Close", 12, |ui| {
            first_hour_guide::show(ui.ctx(), world);
        });
        ui_frame(
            &ctx,
            size,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            |ui| {
                first_hour_guide::show(ui.ctx(), world);
            },
        );
        assert!(
            !world.resource::<FirstHourGuide>().panel_visible(),
            "Close dismisses the ended banner"
        );
        assert!(!first_hour_guide::wants_escape(world));

        // Nothing ever touched the undo stack.
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    }
}

#[test]
fn highlight_tracks_closed_menus_open_items_toolbar_and_viewport() {
    let dir = regia_test_utils::unique_temp_dir("first-hour-highlight");
    let (mut app, mut shell) = shell_app(&dir);
    let ctx = egui::Context::default();
    let size = [1600.0, 900.0];
    let pass = |shell: &mut regia_editor::shell::EditorShell, app: &mut App, events: Vec<egui::Event>| {
        ui_frame(&ctx, size, events, |ui| {
            shell.ui(ui, app.world_mut(), None);
        })
        .0
    };

    // Settle layout first; inactive guide draws no highlight.
    for _ in 0..3 {
        pass(&mut shell, &mut app, Vec::new());
    }
    let highlight_color = regia_editor::theme::ui_tokens(&ctx).accents.log_info;
    assert_eq!(
        app.world()
            .get_resource::<FirstHourGuide>()
            .and_then(FirstHourGuide::highlight_rect),
        None
    );

    // Step 0 (`new_level`): File menu closed -> highlights the File menu header in the top bar.
    first_hour_guide::start(app.world_mut(), GuideSource::HelpMenu);
    let shapes = pass(&mut shell, &mut app, Vec::new());
    let file_header = app
        .world()
        .resource::<FirstHourGuide>()
        .highlight_rect()
        .expect("File header highlighted");
    assert!(
        file_header.max.y < 50.0,
        "File menu header sits in the top menu bar: {file_header:?}"
    );
    assert!(
        !highlight_stroke_rects(&shapes, highlight_color).is_empty(),
        "highlight outline is painted with theme token accents.log_info"
    );

    // Click the File menu header to open it -> highlight moves down onto the New level… item.
    pass(&mut shell, &mut app, pointer_click(file_header.center()));
    pass(&mut shell, &mut app, Vec::new());
    let new_level_item = app
        .world()
        .resource::<FirstHourGuide>()
        .highlight_rect()
        .expect("New level item highlighted inside open File menu");
    assert!(
        new_level_item.min.y > file_header.min.y,
        "open File > New level… sits below the menu bar ({new_level_item:?} vs {file_header:?})"
    );

    // Step 1 (`floor`): Create menu closed -> highlights the Create menu header (to the right of File).
    first_hour_guide::next(app.world_mut()).expect("next");
    pass(&mut shell, &mut app, pointer_click(egui::pos2(800.0, 450.0)));
    pass(&mut shell, &mut app, Vec::new());
    let create_header = app
        .world()
        .resource::<FirstHourGuide>()
        .highlight_rect()
        .expect("Create header highlighted");
    assert!(create_header.max.y < 50.0, "{create_header:?}");
    assert!(
        create_header.min.x > file_header.min.x,
        "Create sits to the right of File ({create_header:?} vs {file_header:?})"
    );

    // Step 3 (`move`): Panel("viewport") -> highlights the viewport dock panel.
    first_hour_guide::next(app.world_mut()).expect("blocks");
    first_hour_guide::next(app.world_mut()).expect("move");
    pass(&mut shell, &mut app, Vec::new());
    let viewport_rect = app
        .world()
        .resource::<FirstHourGuide>()
        .highlight_rect()
        .expect("Viewport panel highlighted");
    assert!(
        viewport_rect.width() > 200.0 && viewport_rect.height() > 150.0,
        "viewport highlight covers the dock panel: {viewport_rect:?}"
    );

    // Step 7 (`play`): Action("play.play") -> highlights the Play toolbar button even with Play menu closed.
    for _ in 0..4 {
        first_hour_guide::next(app.world_mut()).expect("advance to play");
    }
    assert_eq!(current_id(app.world()), Some("play"));
    pass(&mut shell, &mut app, Vec::new());
    let play_btn = app
        .world()
        .resource::<FirstHourGuide>()
        .highlight_rect()
        .expect("Play toolbar button highlighted");
    assert!(
        play_btn.min.y >= 16.0 && play_btn.max.y < 140.0,
        "Play button sits in the toolbar below the menu bar: {play_btn:?}"
    );

    // Skipping clears the highlight.
    first_hour_guide::skip(app.world_mut()).expect("skip");
    pass(&mut shell, &mut app, Vec::new());
    assert_eq!(app.world().resource::<FirstHourGuide>().highlight_rect(), None);
}
