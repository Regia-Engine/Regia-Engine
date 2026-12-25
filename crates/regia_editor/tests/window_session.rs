// SPDX-License-Identifier: MPL-2.0
//! Window identity, crash-safe document restore and window preferences through editor methods.

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_editor::command::{EditorCommand, SetTransform, UndoStack};
use regia_editor::editor_prefs::EditorConfigPaths;
use regia_editor::window_state::{ReopenQueue, WindowRecord};
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Value {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("missing {method}"));
    handler(world, &params).unwrap_or_else(|error| panic!("{method}: {error:?}"))
}

fn world(root: &std::path::Path) -> World {
    let mut world = World::new();
    regia_editor::agent_ext::install(&mut world);
    world.insert_resource(EditorConfigPaths::at(root.join("config")));
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.to_owned()),
    });
    world.init_resource::<UndoStack>();
    world
}

#[test]
fn lay01_title_tracks_level_switch_unsaved_edit_and_save() {
    let root = regia_test_utils::unique_temp_dir("window-title");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::write(root.join("Regia.toml"), "[project]\nname = \"Cedar\"\n").expect("manifest");
    let mut world = world(&root);
    world.insert_resource(regia_editor::level_io::OpenLevel {
        path: Some(root.join("assets/grove.level.ron")),
        id: regia_scene::level::LevelId(regia_core::id::Guid::from_u128(1)),
    });
    let state = call(&mut world, "editor.window_state", json!({}));
    assert!(state["title"].as_str().expect("title").contains("Cedar"));
    assert!(
        state["title"]
            .as_str()
            .expect("title")
            .contains("grove.level.ron")
    );
    assert_eq!(state["unsaved"], false);
    assert!(state["size"].is_null());
    assert!(state["scale"].is_null());
    assert!(state["monitor"].is_null());
    world.insert_resource(regia_editor::window_state::WindowMetrics {
        scale: 2.0,
        logical_size: (1440, 900),
    });
    world.insert_resource(regia_editor::window_state::ObservedWindow {
        monitor: Some("Built-in".into()),
        position: Some((0, 0)),
        size: (2880, 1800),
        fullscreen: false,
        maximized: false,
    });
    let measured = call(&mut world, "editor.window_state", json!({}));
    assert_eq!(measured["size"], json!([1440, 900]));
    assert_eq!(measured["scale"], 2.0);
    assert_eq!(measured["monitor"], "Built-in");
    let entity = world.spawn(regia_scene::Transform::default()).id();
    let mut command = SetTransform::capture(
        &world,
        entity,
        regia_scene::Transform::from_translation(regia_core::math::Vec3::X),
    );
    command.apply(&mut world);
    world.resource_mut::<UndoStack>().push(Box::new(command));
    let dirty = call(&mut world, "editor.window_state", json!({}));
    assert_eq!(dirty["unsaved"], true);
    assert!(dirty["title"].as_str().expect("title").contains('*'));
    world.resource_mut::<UndoStack>().mark_saved();
    let saved = call(&mut world, "editor.window_state", json!({}));
    assert_eq!(saved["title"], state["title"]);
    world.resource_mut::<regia_editor::level_io::OpenLevel>().path =
        Some(root.join("assets/river.level.ron"));
    let switched = call(&mut world, "editor.window_state", json!({}));
    assert_ne!(switched["title"], saved["title"]);
    assert!(
        switched["title"]
            .as_str()
            .expect("title")
            .contains("river.level.ron")
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn lay04_unclean_run_offers_documents_without_automatic_reopen() {
    let root = regia_test_utils::unique_temp_dir("session-restore");
    let config = root.join("config");
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    std::fs::write(root.join("assets/example.material.ron"), "").expect("document");
    regia_editor::window_state::save_for_project(
        &config,
        &root,
        WindowRecord {
            monitor: None,
            position: None,
            size: (1280, 720),
            fullscreen: false,
            maximized: false,
            level: None,
            asset_tabs: vec!["assets/example.material.ron".into()],
        },
    )
    .expect("saved session");
    let (attempt, _) = regia_editor::safe_mode::StartupAttempt::begin(&config).expect("start");
    drop(attempt);
    let (attempt, _) = regia_editor::safe_mode::StartupAttempt::begin(&config).expect("restart");
    let mut world = world(&root);
    world.insert_resource(attempt);
    regia_editor::window_state::reopen_documents(&mut world, &config, &root);
    assert!(
        world
            .get_resource::<ReopenQueue>()
            .is_none_or(|queue| queue.pending.is_empty())
    );
    let state = call(&mut world, "editor.reopen_session", json!({}));
    assert_eq!(state["offered"], true);
    assert_eq!(state["asset_tabs"], json!(["assets/example.material.ron"]));
    let accepted = call(&mut world, "editor.reopen_session", json!({"choice": "reopen"}));
    assert_eq!(accepted["offered"], false);
    assert_eq!(
        world.resource::<ReopenQueue>().pending,
        vec![root.join("assets/example.material.ron")]
    );
    world
        .remove_resource::<regia_editor::safe_mode::StartupAttempt>()
        .expect("attempt")
        .finish_cleanly()
        .expect("clean");
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn lay12_window_preferences_apply_at_start_and_next_dialog() {
    let root = regia_test_utils::unique_temp_dir("window-preferences");
    let mut world = world(&root);
    call(
        &mut world,
        "editor.prefs_set",
        json!({"values": {
            "window.start_monitor": "primary", "window.fixed_monitor": "Display B",
            "ui.dialog_button_order": "accept_last"
        }}),
    );
    let state = call(&mut world, "editor.window_state", json!({}));
    assert_eq!(state["start_monitor"], "primary");
    assert_eq!(state["fixed_monitor"], "Display B");
    assert_eq!(state["dialog_button_order"], "accept_last");
    call(
        &mut world,
        "editor.prefs_set",
        json!({"values": {"ui.dialog_button_order": "accept_first"}}),
    );
    let state = call(&mut world, "editor.window_state", json!({}));
    assert_eq!(state["dialog_button_order"], "accept_first");
    assert!(regia_editor::editor_prefs::persist_prefs(&mut world));
    let mut restarted = self::world(&root);
    regia_editor::editor_prefs::load_prefs(&mut restarted);
    let state = call(&mut restarted, "editor.window_state", json!({}));
    assert_eq!(state["start_monitor"], "primary");
    assert_eq!(state["fixed_monitor"], "Display B");
    assert_eq!(state["dialog_button_order"], "accept_first");
    let monitors = [
        regia_editor::window_state::MonitorInfo {
            name: Some("Display A".into()),
            position: (0, 0),
            size: (1920, 1080),
            primary: false,
        },
        regia_editor::window_state::MonitorInfo {
            name: Some("Display B".into()),
            position: (1920, 0),
            size: (1920, 1080),
            primary: true,
        },
    ];
    let saved = WindowRecord {
        monitor: Some("Display A".into()),
        position: Some((80, 40)),
        size: (1280, 720),
        fullscreen: false,
        maximized: false,
        level: None,
        asset_tabs: Vec::new(),
    };
    assert_eq!(
        regia_editor::window_session::preferred_placement(&restarted, &saved, &monitors).monitor,
        Some(1)
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn unclean_project_start_suppresses_the_configured_startup_level_and_publishes_the_offer() {
    let root = regia_test_utils::unique_temp_dir("unclean-project-start")
        .canonicalize()
        .expect("canonical project");
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    std::fs::write(
        root.join("Regia.toml"),
        "[project]\nname = \"Cedar\"\nstartup_level = \"saved.level.ron\"\n",
    )
    .expect("manifest");
    std::fs::write(
        root.join("assets/saved.level.ron"),
        regia_scene::prelude::SceneFile::new()
            .to_ron_string()
            .expect("scene"),
    )
    .expect("level");
    let config = root.join("config");
    regia_editor::project::set_recent_file_for_tests(root.join("recents.txt"));
    regia_editor::window_state::save_for_project(
        &config,
        &root,
        WindowRecord {
            monitor: None,
            position: None,
            size: (1280, 720),
            fullscreen: false,
            maximized: false,
            level: Some("assets/saved.level.ron".into()),
            asset_tabs: Vec::new(),
        },
    )
    .expect("session");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    regia_editor::agent_ext::install(app.world_mut());
    app.insert_resource(EditorConfigPaths::at(&config));
    app.insert_resource(regia_editor::window_session::PreviousSession { unclean: true });
    regia_editor::project::set_recent_file_for_tests(root.join("recents.txt"));
    let opened = regia_editor::project::open_project(app.world_mut(), &root).expect("project opens");
    assert!(opened.warning.is_none(), "the startup document was not opened");
    assert!(
        app.world()
            .resource::<regia_editor::level_io::OpenLevel>()
            .path
            .is_none()
    );
    assert_eq!(
        call(app.world_mut(), "editor.reopen_session", json!({}))["offered"],
        true
    );
    call(
        app.world_mut(),
        "editor.reopen_session",
        json!({"choice": "skip"}),
    );
    regia_editor::window_state::reopen_documents(app.world_mut(), &config, &root);
    assert_eq!(
        call(app.world_mut(), "editor.reopen_session", json!({}))["offered"],
        false,
        "a later shell restore does not repeat a resolved offer"
    );
    drop(app);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn title_includes_dirty_asset_documents_and_floating_panel_project_identity() {
    use regia_editor::doc_autosave::{DocAutosaveRegistry, DocKey, DocProvider};
    let root = regia_test_utils::unique_temp_dir("window-asset-title");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::write(root.join("Regia.toml"), "[project]\nname = \"Cedar\"\n").expect("manifest");
    let mut world = world(&root);
    let mut registry = DocAutosaveRegistry::default();
    registry.register(DocProvider {
        kind: "window_test",
        dirty: |_| vec![DocKey::new("window_test", None)],
        snapshot: |_| Vec::new(),
        restore: |_, _, _| Ok(()),
    });
    world.insert_resource(registry);
    world.insert_resource(regia_editor::os_windows::OsWindowStatus {
        supported: true,
        os_mode: true,
        windows: vec![regia_editor::os_windows::FloatedWindow {
            serial: 12,
            tabs: vec![regia_editor::shell::Panel::Inspector],
            os_window: true,
        }],
    });
    let state = call(&mut world, "editor.window_state", json!({}));
    assert_eq!(state["unsaved"], true);
    let floating = state["floating_windows"][0]["title"]
        .as_str()
        .expect("floating title");
    assert!(floating.contains("Inspector") && floating.contains("Cedar"));
    world.remove_resource::<DocAutosaveRegistry>();
    assert_eq!(
        call(&mut world, "editor.window_state", json!({}))["unsaved"],
        false
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn clean_previous_run_reopens_saved_documents_without_an_offer() {
    let root = regia_test_utils::unique_temp_dir("clean-session-restore");
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    std::fs::write(root.join("assets/example.material.ron"), "").expect("document");
    let config = root.join("config");
    regia_editor::window_state::save_for_project(
        &config,
        &root,
        WindowRecord {
            monitor: None,
            position: None,
            size: (1280, 720),
            fullscreen: false,
            maximized: false,
            level: None,
            asset_tabs: vec!["assets/example.material.ron".into()],
        },
    )
    .expect("session");
    let (attempt, _) = regia_editor::safe_mode::StartupAttempt::begin(&config).expect("start");
    attempt.finish_cleanly().expect("clean exit");
    let (attempt, _) = regia_editor::safe_mode::StartupAttempt::begin(&config).expect("restart");
    let mut world = world(&root);
    world.insert_resource(attempt);
    regia_editor::window_state::reopen_documents(&mut world, &config, &root);
    assert_eq!(
        world.resource::<ReopenQueue>().pending,
        vec![root.join("assets/example.material.ron")]
    );
    assert_eq!(
        call(&mut world, "editor.reopen_session", json!({}))["offered"],
        false
    );
    world
        .remove_resource::<regia_editor::safe_mode::StartupAttempt>()
        .expect("attempt")
        .finish_cleanly()
        .expect("clean");
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn cached_project_identity_updates_after_manifest_save() {
    let root = regia_test_utils::unique_temp_dir("saved-project-title");
    std::fs::create_dir_all(&root).expect("project");
    std::fs::write(
        root.join("Regia.toml"),
        "[project]\nname = \"Cedar\"\nid = \"com.example.cedar\"\n",
    )
    .expect("manifest");
    let mut world = world(&root);
    assert!(
        call(&mut world, "editor.window_state", json!({}))["title"]
            .as_str()
            .expect("title")
            .contains("Cedar")
    );
    let mut settings = regia_editor::project_settings::ProjectSettingsState::default();
    settings.load(&root).expect("settings");
    settings
        .manifest_mut()
        .expect("table")
        .get_mut("project")
        .and_then(toml::Value::as_table_mut)
        .expect("project table")
        .insert("name".into(), toml::Value::String("Juniper".into()));
    settings.save(&root).expect("save");
    assert!(
        call(&mut world, "editor.window_state", json!({}))["title"]
            .as_str()
            .expect("title")
            .contains("Juniper")
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn fixed_display_pref_centers_a_window_without_saved_placement() {
    use regia_editor::editor_prefs::{EditorPreferences, PrefValue};
    use regia_editor::window_state::MonitorInfo;
    let mut world = World::new();
    let mut prefs = EditorPreferences::default();
    prefs
        .set("window.start_monitor", &PrefValue::Text("fixed".into()))
        .expect("display policy");
    prefs
        .set("window.fixed_monitor", &PrefValue::Text("Right".into()))
        .expect("display name");
    world.insert_resource(prefs);
    let monitors = [
        MonitorInfo {
            name: Some("Left".into()),
            position: (0, 0),
            size: (1920, 1080),
            primary: true,
        },
        MonitorInfo {
            name: Some("Right".into()),
            position: (1920, 0),
            size: (1920, 1080),
            primary: false,
        },
    ];
    for (monitor, position) in [(None, None), (Some("Left".into()), Some((1700, 40)))] {
        let record = WindowRecord {
            monitor,
            position,
            size: (1280, 720),
            fullscreen: false,
            maximized: false,
            level: None,
            asset_tabs: Vec::new(),
        };
        let placement = regia_editor::window_session::preferred_placement(&world, &record, &monitors);
        assert_eq!(placement.monitor, Some(1));
        assert_eq!(placement.position, Some((2240, 180)));
    }
}
