// SPDX-License-Identifier: MPL-2.0
//! Cross-platform UI, preferences, command palette, keyboard reachability, and accessibility tests
//! for launched-game IDE code watching (COD-01, PIE-01, spec 20 § 7.1, ADR-14453, ADR-14892).

use crossbeam_channel::Sender;
use egui::accesskit::TreeUpdate;
use regia_agent::protocol::{PERMISSION_DENIED, Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::a11y_audit;
use regia_editor::agent_parity::{self, ActionPath};
use regia_editor::command::UndoStack;
use regia_editor::command_palette;
use regia_editor::editor_prefs::{
    self, EditorConfigPaths, EditorPreferences, PrefDefault, PrefKind, PrefTier,
};
use regia_editor::launch;
use regia_editor::launch_code_watch::{self, LaunchCodeWatch};
use regia_editor::level_io;
use serde_json::{Value, json};

fn raw(size: [f32; 2], events: Vec<egui::Event>) -> egui::RawInput {
    egui::RawInput {
        events,
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(size[0], size[1]),
        )),
        ..Default::default()
    }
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

fn focused_name(update: &TreeUpdate) -> Option<String> {
    update
        .nodes
        .iter()
        .find(|(id, _)| *id == update.focus)
        .and_then(|(_, node)| node.label().map(str::to_string))
}

fn run_frame(
    ctx: &egui::Context,
    size: [f32; 2],
    events: Vec<egui::Event>,
    mut draw: impl FnMut(&mut egui::Ui),
) -> TreeUpdate {
    ctx.enable_accesskit();
    let mut out = ctx.run_ui(raw(size, events), |ui| {
        egui::CentralPanel::default().show(ui, |ui| draw(ui));
    });
    out.textures_delta.clear();
    out.platform_output
        .accesskit_update
        .expect("accesskit is enabled")
}

fn tab_to(
    ctx: &egui::Context,
    size: [f32; 2],
    name: &str,
    limit: usize,
    mut draw: impl FnMut(&mut egui::Ui),
) -> TreeUpdate {
    let mut seen = Vec::new();
    for _ in 0..limit {
        run_frame(
            ctx,
            size,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            &mut draw,
        );
        let update = run_frame(ctx, size, vec![], &mut draw);
        let focused = focused_name(&update);
        if focused.as_deref() == Some(name) {
            return update;
        }
        seen.push(focused.unwrap_or_default());
    }
    panic!("Tab never reached `{name}`; focus went through {seen:?}");
}

struct Agent {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
}

impl Agent {
    fn new(project: &std::path::Path) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.to_path_buf()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.init_resource::<UndoStack>()
            .init_resource::<EditorPreferences>()
            .init_resource::<regia_editor::selection::Selection>()
            .init_resource::<regia_editor::viewport::EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<regia_editor::viewport::ViewportSettings>();
        app.insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(project.to_path_buf()),
        });
        let open = level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
        regia_editor::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        Self {
            app,
            inbox,
            next_id: 0,
        }
    }

    fn grant_build(&mut self) {
        self.app
            .world_mut()
            .resource_mut::<regia_agent::AgentPermissions>()
            .config
            .permissions
            .insert("build".to_owned());
    }

    fn try_call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(self.next_id)),
            method: method.into(),
            params,
        };
        self.inbox.send(Inbound { request, reply }).expect("inbox open");
        self.app.update();
        let response = answer
            .try_recv()
            .expect("the dispatcher answers within the frame");
        match (response.result, response.error) {
            (_, Some(error)) => Err(error),
            (Some(value), None) => Ok(value),
            (None, None) => panic!("{method}: empty response"),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        match self.try_call(method, params.clone()) {
            Ok(value) => value,
            Err(err) => panic!("{method} {params}: {err:?}"),
        }
    }
}

fn error_code(err: &RpcError) -> &str {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// Editor preferences `launch.auto_reload_code` and `launch.code_reload_debounce_ms` exist,
/// validate bounds, sync into `LaunchCodeWatch`, persist across sessions, and stay off UndoStack.
#[test]
fn cod01_prefs_sync_into_launch_code_watch_and_stay_off_undo_stack() {
    let auto_def = editor_prefs::find_pref(launch_code_watch::AUTO_RELOAD_PREF)
        .expect("launch.auto_reload_code preference registered");
    assert_eq!(auto_def.kind, PrefKind::Bool);
    assert_eq!(auto_def.default, PrefDefault::Bool(false));
    assert_eq!(auto_def.tier, PrefTier::Basic);

    let debounce_def = editor_prefs::find_pref(launch_code_watch::DEBOUNCE_MS_PREF)
        .expect("launch.code_reload_debounce_ms preference registered");
    assert_eq!(
        debounce_def.kind,
        PrefKind::Int {
            min: 0,
            max: launch_code_watch::MAX_DEBOUNCE_MS as i64,
        }
    );
    assert_eq!(
        debounce_def.default,
        PrefDefault::Int(launch_code_watch::DEFAULT_DEBOUNCE_MS as i64)
    );
    assert_eq!(debounce_def.tier, PrefTier::Advanced);

    let config_dir = regia_test_utils::unique_temp_dir("cod01-prefs-sync");
    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    world.insert_resource(EditorConfigPaths::at(&config_dir));
    editor_prefs::load_prefs(&mut world);
    assert!(editor_prefs::apply_prefs(None, &mut world).is_empty());

    let mut prefs = world.resource_mut::<EditorPreferences>();
    assert_eq!(
        prefs
            .set(
                launch_code_watch::DEBOUNCE_MS_PREF,
                &editor_prefs::PrefValue::Int(30_001),
            )
            .expect_err("debounce above max refused")
            .code(),
        "bad_pref_value"
    );
    prefs
        .set(
            launch_code_watch::AUTO_RELOAD_PREF,
            &editor_prefs::PrefValue::Bool(true),
        )
        .expect("enable auto reload pref");
    prefs
        .set(
            launch_code_watch::DEBOUNCE_MS_PREF,
            &editor_prefs::PrefValue::Int(1250),
        )
        .expect("set debounce pref");

    let applied = editor_prefs::apply_prefs(None, &mut world);
    assert!(applied.contains(&launch_code_watch::AUTO_RELOAD_PREF));
    assert!(applied.contains(&launch_code_watch::DEBOUNCE_MS_PREF));
    let watch = world
        .get_resource::<LaunchCodeWatch>()
        .expect("LaunchCodeWatch created by apply_prefs");
    assert!(watch.config().enabled);
    assert_eq!(watch.config().debounce_ms, 1250);
    assert!(!world.resource::<UndoStack>().is_dirty());
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    assert!(editor_prefs::persist_prefs(&mut world));

    // A fresh editor session loads the saved values and applies them into LaunchCodeWatch.
    let mut next = World::new();
    next.insert_resource(EditorConfigPaths::at(&config_dir));
    editor_prefs::load_prefs(&mut next);
    editor_prefs::apply_prefs(None, &mut next);
    let next_watch = next
        .get_resource::<LaunchCodeWatch>()
        .expect("LaunchCodeWatch restored in next session");
    assert!(next_watch.config().enabled);
    assert_eq!(next_watch.config().debounce_ms, 1250);

    let _ = std::fs::remove_dir_all(&config_dir);
}

/// The launch bar's Auto-reload code toggle is registered in `agent_parity::ACTIONS`, reachable
/// by keyboard (Tab + Space), accessible (no unnamed interactive widgets even under ui_scale 1.5),
/// syncs `LaunchCodeWatch` and `EditorPreferences`, and never touches `UndoStack`.
#[test]
fn cod01_launch_bar_auto_reload_toggle_is_keyboard_reachable_accessible_and_syncs_pref() {
    let action = agent_parity::ACTIONS
        .iter()
        .find(|a| a.id == "launch.auto_reload_code")
        .expect("LAUNCH_AUTO_RELOAD_CODE action registered");
    assert_eq!(action.path, ActionPath::Method("editor.launch_code_watch"));

    let ctx = egui::Context::default();
    ctx.set_zoom_factor(1.5);
    let size = [1600.0, 200.0];
    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    world.insert_resource(EditorPreferences::default());

    let mut draw = |ui: &mut egui::Ui| {
        launch::launch_bar(ui, &mut world);
    };

    let initial = run_frame(&ctx, size, vec![], &mut draw);
    let unnamed = a11y_audit::unnamed_widgets(&initial);
    assert!(
        unnamed.is_empty(),
        "launch bar must have no unnamed interactive widgets: {unnamed:?}"
    );

    tab_to(&ctx, size, "Auto-reload code", 24, &mut draw);
    run_frame(
        &ctx,
        size,
        vec![key_event(egui::Key::Space, egui::Modifiers::NONE)],
        &mut draw,
    );
    drop(draw);

    assert!(
        world
            .get_resource::<LaunchCodeWatch>()
            .is_some_and(|w| w.config().enabled),
        "Space on Auto-reload code must enable LaunchCodeWatch"
    );
    assert!(
        world
            .resource::<EditorPreferences>()
            .bool(launch_code_watch::AUTO_RELOAD_PREF),
        "toggling Auto-reload code must update the saved preference"
    );
    assert!(!world.resource::<UndoStack>().is_dirty());

    // Toggle back off with Space.
    let mut draw = |ui: &mut egui::Ui| {
        launch::launch_bar(ui, &mut world);
    };
    run_frame(
        &ctx,
        size,
        vec![key_event(egui::Key::Space, egui::Modifiers::NONE)],
        &mut draw,
    );
    drop(draw);

    assert!(
        !world
            .get_resource::<LaunchCodeWatch>()
            .is_some_and(|w| w.config().enabled),
        "second Space press must disable LaunchCodeWatch"
    );
    assert!(
        !world
            .resource::<EditorPreferences>()
            .bool(launch_code_watch::AUTO_RELOAD_PREF)
    );
}

/// Palette command `launch.toggle_auto_reload_code` is listed under Launch, forwards agent calls
/// through `editor.launch_code_watch` (preserving `Permission::Build` and `ToolScope`), and
/// toggles both `LaunchCodeWatch` and `EditorPreferences`.
#[test]
fn cod01_palette_toggle_auto_reload_command_preserves_build_permission_and_tool_scope() {
    let def = command_palette::find(command_palette::TOGGLE_AUTO_RELOAD_CODE_COMMAND_ID)
        .expect("launch.toggle_auto_reload_code command registered");
    assert_eq!(def.category, "Launch");

    let dir = regia_test_utils::unique_temp_dir("cod01-palette-toggle");
    std::fs::create_dir_all(dir.join("assets")).expect("assets");
    let mut agent = Agent::new(&dir);

    // Without build permission: refused with F0012.
    let err = agent
        .try_call(
            "editor.command",
            json!({ "run": command_palette::TOGGLE_AUTO_RELOAD_CODE_COMMAND_ID, "limit": 1 }),
        )
        .expect_err("build permission required");
    assert_eq!(err.code, PERMISSION_DENIED, "{err:?}");
    assert_eq!(error_code(&err), "F0012", "{err:?}");

    // With build permission, but a tool scope allowing only editor.command: refused.
    agent.grant_build();
    let scope = regia_agent::scope::ToolScope::new(
        "watch-probe",
        [regia_agent::schema::Permission::EditScene],
        vec!["editor.command".to_owned()],
    );
    agent
        .app
        .world_mut()
        .insert_resource(regia_agent::scope::AgentCaller(std::sync::Arc::new(scope)));
    let reply = regia_agent::call_local(
        agent.app.world_mut(),
        "editor.command",
        json!({ "run": command_palette::TOGGLE_AUTO_RELOAD_CODE_COMMAND_ID, "limit": 1 }),
        None,
    );
    let regia_agent::LocalReply::Done(Err(scoped_err)) = reply else {
        panic!("scoped alias must not bypass editor.launch_code_watch");
    };
    assert_eq!(scoped_err.code, PERMISSION_DENIED, "{scoped_err:?}");
    assert_eq!(
        error_code(&scoped_err),
        regia_agent::scope::TOOL_SCOPE_DENIED,
        "{scoped_err:?}"
    );
    agent
        .app
        .world_mut()
        .remove_resource::<regia_agent::scope::AgentCaller>();

    // With build permission and full scope: toggles on, then off.
    let on = agent.call(
        "editor.command",
        json!({ "run": command_palette::TOGGLE_AUTO_RELOAD_CODE_COMMAND_ID, "limit": 1 }),
    );
    assert_eq!(
        on["ran"]["id"],
        command_palette::TOGGLE_AUTO_RELOAD_CODE_COMMAND_ID
    );
    assert!(
        agent
            .app
            .world()
            .get_resource::<LaunchCodeWatch>()
            .is_some_and(|w| w.config().enabled)
    );
    assert!(
        agent
            .app
            .world()
            .resource::<EditorPreferences>()
            .bool(launch_code_watch::AUTO_RELOAD_PREF)
    );

    let off = agent.call(
        "editor.command",
        json!({ "run": command_palette::TOGGLE_AUTO_RELOAD_CODE_COMMAND_ID, "limit": 1 }),
    );
    assert_eq!(
        off["ran"]["id"],
        command_palette::TOGGLE_AUTO_RELOAD_CODE_COMMAND_ID
    );
    assert!(
        !agent
            .app
            .world()
            .get_resource::<LaunchCodeWatch>()
            .is_some_and(|w| w.config().enabled)
    );
    assert!(
        !agent
            .app
            .world()
            .resource::<EditorPreferences>()
            .bool(launch_code_watch::AUTO_RELOAD_PREF)
    );

    let _ = std::fs::remove_dir_all(&dir);
}
