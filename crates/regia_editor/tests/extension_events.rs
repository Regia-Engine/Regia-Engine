// SPDX-License-Identifier: MPL-2.0
//! Editor events, startup entries and the tool UI kit (ADR-13288): an extension's event handler
//! and an agent subscription both get every editor event once and in order; a startup entry runs
//! once the project is open; an example tool shows a cancellable progress row, asks a box a
//! headless editor answers with its default, and collects a typed form. One linked test
//! extension in a headless editor; no window, no GPU.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_agent::extension::AgentExtension;
use regia_agent::protocol::RpcError;
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::extension::events::{EditorEventKind, EditorEventRecord, EventHandlerDesc, StartupDesc};
use regia_editor::extension::ui_kit::{self, ConfirmRequest, ProgressTask};
use regia_editor::extension::{ActionDesc, EditorExtensionPlugin, ToolExtensionContext};
use regia_framework::extension::discover::MANIFEST_FILE;
use regia_framework::extension::{
    ExtensionContext, ExtensionError, ExtensionRegistry, ExtensionState, RegiaExtension,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[global_allocator]
static GLOBAL: regia_test_utils::alloc_counter::CountingAlloc =
    regia_test_utils::alloc_counter::CountingAlloc::new();

const ID: &str = "kit";

/// What the extension's event handler saw: `(seq, kind)` per event.
#[derive(Resource, Debug, Clone, Default)]
struct HandlerLog(Vec<(u64, String)>);

/// How often the startup entry ran.
#[derive(Resource, Debug, Clone, Copy, Default)]
struct Boots(u32);

/// The example tool's running task.
#[derive(Resource)]
struct Copying(ProgressTask);

/// The answers the example tool got.
#[derive(Resource, Debug, Clone, Default)]
struct ToolAnswers {
    confirm: Option<String>,
    form: Option<Option<CopyParams>>,
}

/// The example tool's parameter form.
#[derive(Reflect, Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
struct CopyParams {
    count: u32,
    name: String,
}

#[derive(Default)]
struct Kit;

fn run_tool(world: &mut World) -> Result<String, String> {
    let task = ui_kit::start_progress(world, "kit.copy", "Copying").map_err(|e| e.to_string())?;
    task.set_progress(0.25);
    world.insert_resource(Copying(task));
    ui_kit::confirm(
        world,
        ConfirmRequest::yes_no("kit.sure", "Copy", "Copy every file?", true),
        |world: &mut World, answer: &str| {
            world.get_resource_or_init::<ToolAnswers>().confirm = Some(answer.to_owned());
        },
    )
    .map_err(|e| e.to_string())?;
    ui_kit::form(
        world,
        "kit.params",
        "Copy settings",
        CopyParams {
            count: 3,
            name: "base".into(),
        },
        |world: &mut World, value: Option<CopyParams>| {
            world.get_resource_or_init::<ToolAnswers>().form = Some(value);
        },
    )
    .map_err(|e| e.to_string())?;
    Ok("started".into())
}

impl RegiaExtension for Kit {
    fn id(&self) -> &str {
        ID
    }

    fn build(&self, cx: &mut ExtensionContext<'_>) -> Result<(), ExtensionError> {
        let mut editor = ToolExtensionContext::new(cx)?;
        editor.register_event_handler(EventHandlerDesc::new(
            format!("{ID}.log"),
            Arc::new(
                |world: &mut World, record: &EditorEventRecord| -> Result<(), String> {
                    world
                        .get_resource_or_init::<HandlerLog>()
                        .0
                        .push((record.seq, record.event.kind().name().to_owned()));
                    Ok(())
                },
            ),
        ))?;
        // A handler that only takes saves, and one that fails: neither disturbs the others.
        editor.register_event_handler(EventHandlerDesc {
            kinds: vec![EditorEventKind::LevelSaved],
            ..EventHandlerDesc::new(
                format!("{ID}.saves"),
                Arc::new(|_: &mut World, _: &EditorEventRecord| -> Result<(), String> {
                    Err("saves are not watched today".into())
                }),
            )
        })?;
        editor.register_event_handler(EventHandlerDesc {
            kinds: vec![EditorEventKind::LevelSaved],
            ..EventHandlerDesc::new(
                format!("{ID}.panic"),
                Arc::new(|_: &mut World, _: &EditorEventRecord| -> Result<(), String> {
                    panic!("handler failure fixture")
                }),
            )
        })?;
        editor.register_startup(StartupDesc {
            id: format!("{ID}.boot"),
            title: "Boot".into(),
            run: Arc::new(|world: &mut World| -> Result<String, String> {
                let mut boots = world.get_resource_or_init::<Boots>();
                boots.0 += 1;
                Ok(format!("booted {}", boots.0))
            }),
        })?;
        editor.register_editor_action(ActionDesc::new(
            format!("{ID}.tool"),
            "Copy tool",
            Arc::new(run_tool),
        ))?;
        Ok(())
    }
}

struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, bytes).expect("write");
}

fn tiny_png() -> Vec<u8> {
    use image::ImageEncoder;
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(&[255u8, 0, 0, 255], 1, 1, image::ExtendedColorType::Rgba8)
        .expect("png encode");
    bytes
}

fn project(tag: &str) -> Project {
    let dir = regia_test_utils::unique_temp_dir(tag);
    write(
        &dir.join("Regia.toml"),
        b"[project]\nname = \"kit\"\n\n[extensions]\nenabled = [\"kit\"]\n\n[extensions.grants]\nkit = [\"editor_panel\"]\n",
    );
    write(
        &dir.join("extensions/kit").join(MANIFEST_FILE),
        b"format_version = 1\nid = \"kit\"\nname = \"Kit tools\"\nversion = \"0.1.0\"\ncapabilities = [\"editor_panel\"]\n\n[[code]]\ncrate = \"regia_ext_kit\"\naudience = [\"editor\"]\n",
    );
    write(&dir.join("assets/data/table.ron"), b"()\n");
    Project(dir)
}

/// A headless-style edit world with the extension active. The project is open when `open`.
fn editor(project: &Project, open: bool) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(EditorExtensionPlugin {
        project: Some(project.0.clone()),
        target_dir: Some(project.0.join("no-target")),
        engine_dir: None,
        linked: vec![Arc::new(Kit)],
    });
    let world = app.world_mut();
    world.init_resource::<regia_editor::anim::AnimEditor>();
    world.init_resource::<UndoStack>();
    world.init_resource::<regia_editor::selection::Selection>();
    regia_editor::agent_ext::install(world);
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: open.then(|| project.0.clone()),
    });
    app.update();
    assert_eq!(
        app.world().resource::<ExtensionRegistry>().state(ID),
        Some(ExtensionState::Active),
        "{}",
        app.world().resource::<ExtensionRegistry>().list_json(None)
    );
    app
}

fn call(app: &mut App, method: &str, params: Value) -> Result<Value, RpcError> {
    let extension = app.world().resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(app.world_mut(), &params)
}

fn code(result: Result<Value, RpcError>) -> String {
    match result {
        Ok(value) => panic!("expected an error, got {value}"),
        Err(error) => error.data.as_ref().expect("data")["code"]
            .as_str()
            .expect("code")
            .to_owned(),
    }
}

/// `(seq, kind)` of every event a poll answer lists.
fn kinds(poll: &Value) -> Vec<(u64, String)> {
    poll["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| {
            (
                e["seq"].as_u64().expect("seq"),
                e["kind"].as_str().expect("kind").to_owned(),
            )
        })
        .collect()
}

#[test]
fn ext01_handler_and_subscription_get_every_event_once_in_order() {
    let p = project("ext-events-order");
    let mut app = editor(&p, true);
    let sub = call(&mut app, "editor.events_subscribe", json!({})).expect("subscribe");
    let id = sub["subscription"].clone();
    assert_eq!(
        sub["kinds"].as_array().expect("kinds").len(),
        EditorEventKind::ALL.len()
    );
    // A narrower subscription gets only its kinds, same sequence numbers.
    let saves = call(
        &mut app,
        "editor.events_subscribe",
        json!({ "kinds": ["asset_moved"] }),
    )
    .expect("subscribe");
    assert_eq!(
        code(call(
            &mut app,
            "editor.events_subscribe",
            json!({ "kinds": ["level_eaten"] })
        )),
        "events_bad_kind"
    );

    // Level opened.
    let level = p.0.join("levels/main.level");
    app.world_mut()
        .insert_resource(regia_editor::level_io::OpenLevel {
            id: regia_scene::prelude::LevelId(regia_core::id::Guid::new_random()),
            path: Some(level.clone()),
        });
    app.update();
    // Selection changed.
    let entity = app.world_mut().spawn_empty().id();
    app.world_mut()
        .resource_mut::<regia_editor::selection::Selection>()
        .select_only(&[entity]);
    app.update();
    // Asset imported (the agent's synchronous import).
    let source = p.0.join("incoming.png");
    write(&source, &tiny_png());
    let imported = call(
        &mut app,
        "editor.import",
        json!({ "sources": [source.to_string_lossy()] }),
    )
    .expect("import");
    assert_eq!(imported["imported"], json!(["assets/incoming.png"]), "{imported}");
    // Asset moved, then deleted, through the agent methods the Content Browser shares.
    call(
        &mut app,
        "editor.move_asset",
        json!({ "from": "assets/incoming.png", "to": "assets/moved.png" }),
    )
    .expect("move");
    call(
        &mut app,
        "editor.delete_asset",
        json!({ "path": "assets/moved.png", "confirm": true }),
    )
    .expect("delete");
    app.update();
    // A document save uses the same hook as Save All and autosave-aware editors.
    let saved = p.0.join("assets/data/table.ron");
    app.world_mut()
        .get_resource_or_init::<regia_editor::doc_autosave::DocAutosaveRegistry>()
        .register_save(
            "kit",
            |_, key| {
                std::fs::write(key.original.as_ref().ok_or("missing path")?, b"(saved: true)\n")
                    .map_err(|error| error.to_string())
            },
            false,
        );
    regia_editor::doc_autosave::save_doc(
        app.world_mut(),
        &regia_editor::doc_autosave::DocKey::new("kit", Some(&saved)),
    )
    .expect("save asset document");
    assert_eq!(std::fs::read(&saved).expect("saved document"), b"(saved: true)\n");

    // Level saved, play started and stopped, level closed.
    regia_editor::extension::events::level_saved(app.world_mut(), &level);
    app.world_mut().insert_resource(regia_editor::pie::PieStatus {
        kind: Some(regia_editor::pie::PlayKind::Play),
        ..Default::default()
    });
    app.update();
    app.world_mut()
        .resource_mut::<regia_editor::pie::PieStatus>()
        .kind = None;
    app.update();
    app.world_mut()
        .remove_resource::<regia_editor::level_io::OpenLevel>();
    app.update();
    app.update();

    let expected = [
        "level_opened",
        "selection_changed",
        "asset_imported",
        "asset_moved",
        "asset_deleted",
        "asset_saved",
        "level_saved",
        "play_started",
        "play_stopped",
        "level_closed",
    ];
    let poll = call(&mut app, "editor.events_poll", json!({ "subscription": id })).expect("poll");
    let got = kinds(&poll);
    assert_eq!(
        got.iter().map(|(_, k)| k.as_str()).collect::<Vec<_>>(),
        expected,
        "{poll}"
    );
    assert!(
        got.windows(2).all(|w| w[0].0 < w[1].0),
        "strictly increasing seq: {poll}"
    );
    assert_eq!(poll["dropped"], 0);
    let handler = app.world().resource::<HandlerLog>().0.clone();
    assert_eq!(
        handler, got,
        "the handler saw the same events, once each, in the same order"
    );
    // Paths are project-relative.
    let events = poll["events"].as_array().expect("events");
    assert_eq!(events[0]["data"]["path"], "levels/main.level");
    assert_eq!(events[1]["data"]["entities"], json!([entity.to_bits()]));
    assert_eq!(events[2]["data"]["path"], "assets/incoming.png");
    assert_eq!(
        events[3]["data"],
        json!({ "from": "assets/incoming.png", "to": "assets/moved.png" })
    );
    assert_eq!(events[4]["data"]["path"], "assets/moved.png");
    assert_eq!(events[5]["data"]["path"], "assets/data/table.ron");
    assert_eq!(events[7]["data"]["kind"], "play");
    assert_eq!(events[9]["data"]["path"], "levels/main.level");

    // A second poll is empty: each event comes once.
    let again = call(&mut app, "editor.events_poll", json!({ "subscription": id })).expect("poll");
    assert_eq!(again["events"], json!([]));
    let moved = call(
        &mut app,
        "editor.events_poll",
        json!({ "subscription": saves["subscription"] }),
    )
    .expect("poll");
    assert_eq!(kinds(&moved), vec![got[3].clone()]);

    // The failing save handler is listed, the others ran.
    let info = call(&mut app, "editor.events_info", json!({})).expect("info");
    let failures = info["failures"].as_array().expect("failures");
    assert_eq!(failures.len(), 2, "{info}");
    assert_eq!(failures[0]["handler"], "kit.panic");
    assert_eq!(failures[0]["message"], "the handler panicked");
    assert_eq!(failures[1]["handler"], "kit.saves");
    assert_eq!(failures[1]["seq"], got[6].0);
    assert_eq!(failures[0]["seq"], got[6].0);
    let handlers: Vec<&str> = info["handlers"]
        .as_array()
        .expect("handlers")
        .iter()
        .filter_map(|h| h["id"].as_str())
        .collect();
    assert_eq!(handlers, ["kit.log", "kit.panic", "kit.saves"]);

    assert_eq!(
        call(
            &mut app,
            "editor.events_unsubscribe",
            json!({ "subscription": id })
        )
        .expect("unsubscribe")["removed"],
        true
    );
    assert_eq!(
        code(call(
            &mut app,
            "editor.events_poll",
            json!({ "subscription": id })
        )),
        "events_subscription_not_found"
    );
}

#[test]
fn ext01_startup_entry_runs_once_after_the_project_opens() {
    let p = project("ext-events-startup");
    let mut app = editor(&p, false);
    app.update();
    assert!(
        app.world().get_resource::<Boots>().is_none(),
        "no project open: the entry waits"
    );
    let info = call(&mut app, "editor.events_info", json!({})).expect("info");
    assert_eq!(info["startup"][0]["id"], "kit.boot");
    assert_eq!(info["startup"][0]["ran"], false, "{info}");

    app.world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(p.0.clone()),
        });
    app.update();
    app.update();
    assert_eq!(
        app.world().resource::<Boots>().0,
        1,
        "runs once per opened project"
    );
    let info = call(&mut app, "editor.events_info", json!({})).expect("info");
    assert_eq!(info["startup"][0]["ran"], true, "{info}");
    assert_eq!(info["startup"][0]["ok"], true, "{info}");
    assert_eq!(info["startup"][0]["message"], "booted 1", "{info}");
    assert_eq!(info["startup"][0]["owner"], ID, "{info}");
}

#[test]
fn ext02_example_tool_progress_confirm_and_form() {
    let p = project("ext-ui-kit");
    let mut app = editor(&p, true);
    let action = format!("{ID}.tool");
    let world = app.world_mut();
    let (owner, status) =
        regia_editor::extension::actions::run_action(world, &action).expect("the tool runs");
    assert_eq!((owner.as_str(), status.as_str()), (ID, "started"));
    app.update();

    // A progress row in background tasks, cancelled like any other task.
    let rows = app
        .world()
        .resource::<regia_editor::tasks::BackgroundTasks>()
        .rows()
        .to_vec();
    let row = rows
        .iter()
        .find(|r| r.id == "kit.copy")
        .expect("the progress row");
    assert_eq!(row.label, "Copying");
    assert_eq!(row.progress, Some(0.25));
    assert_eq!(
        call(&mut app, "editor.cancel_task", json!({ "id": "kit.copy" })).expect("cancel")["cancelled"],
        true
    );
    let task = app.world_mut().remove_resource::<Copying>().expect("task").0;
    assert!(task.is_cancelled(), "the tool sees the cancel");
    task.finish();
    app.update();
    assert!(
        !app.world()
            .resource::<regia_editor::tasks::BackgroundTasks>()
            .rows()
            .iter()
            .any(|r| r.id == "kit.copy"),
        "a finished task's row goes"
    );

    // Both dialogs are open and listed.
    let dialogs = call(&mut app, "editor.dialogs", json!({})).expect("dialogs");
    let ids: Vec<&str> = dialogs["dialogs"]
        .as_array()
        .expect("dialogs")
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    assert_eq!(ids, ["kit.sure", "kit.params"], "{dialogs}");
    assert_eq!(dialogs["dialogs"][0]["default"], "yes", "{dialogs}");
    assert_eq!(
        dialogs["dialogs"][1]["values"],
        json!({ "count": 3, "name": "base" }),
        "{dialogs}"
    );

    // Headless: the box takes its default answer; the form waits for one.
    app.world_mut()
        .insert_resource(regia_editor::headless::HeadlessEditor::default());
    app.update();
    let answers = app.world().resource::<ToolAnswers>().clone();
    assert_eq!(answers.confirm.as_deref(), Some("yes"));
    assert_eq!(answers.form, None, "a form is never answered for the user");
    assert!(ui_kit::dialog_open(app.world(), "kit.params"));

    // A value that does not fit the type is refused; a partial one merges.
    assert_eq!(
        code(call(
            &mut app,
            "editor.dialog_answer",
            json!({ "id": "kit.params", "values": { "count": "many" } })
        )),
        "dialog_bad_answer"
    );
    assert_eq!(
        code(call(
            &mut app,
            "editor.dialog_answer",
            json!({ "id": "kit.gone", "answer": "yes" })
        )),
        "dialog_not_found"
    );
    let out = call(
        &mut app,
        "editor.dialog_answer",
        json!({ "id": "kit.params", "values": { "count": 7 } }),
    )
    .expect("submit");
    assert_eq!(out["submitted"], true);
    assert_eq!(app.world().resource::<ToolAnswers>().form, None);
    assert_eq!(
        code(call(
            &mut app,
            "editor.dialog_answer",
            json!({ "id": "kit.params", "cancel": true })
        )),
        "dialog_not_found",
        "an already queued answer cannot be replaced before its callback runs"
    );
    app.update();
    assert_eq!(
        app.world().resource::<ToolAnswers>().form,
        Some(Some(CopyParams {
            count: 7,
            name: "base".into()
        }))
    );
    assert!(!ui_kit::dialog_open(app.world(), "kit.params"));

    // The shared asset picker answers its choices for a filter.
    let picker = call(&mut app, "editor.asset_picker", json!({ "filter": ".ron" })).expect("picker");
    assert_eq!(picker["filter"], ".ron");
    assert!(picker["choices"].is_array(), "{picker}");
}

#[test]
fn ext01_delete_preserves_a_nested_folder_named_assets() {
    let p = project("ext-events-nested-assets");
    let path = "assets/assets/nested.ron";
    write(&p.0.join(path), b"()\n");
    write(&p.0.join("assets/nested.ron"), b"(sentinel: true)\n");
    let mut app = editor(&p, true);
    let sub = call(
        &mut app,
        "editor.events_subscribe",
        json!({ "kinds": ["asset_deleted"] }),
    )
    .expect("subscribe");
    call(
        &mut app,
        "editor.delete_asset",
        json!({ "path": path, "confirm": true }),
    )
    .expect("delete nested asset");
    app.update();
    let poll = call(
        &mut app,
        "editor.events_poll",
        json!({ "subscription": sub["subscription"] }),
    )
    .expect("poll");
    assert_eq!(poll["events"].as_array().expect("events").len(), 1);
    assert_eq!(poll["events"][0]["data"]["path"], path, "{poll}");
    assert_eq!(app.world().resource::<HandlerLog>().0, kinds(&poll));
    assert!(!p.0.join(path).exists());
    assert_eq!(
        std::fs::read(p.0.join("assets/nested.ron")).expect("neighbor remains"),
        b"(sentinel: true)\n"
    );

    // A failed repeat delete records no additional event.
    assert!(
        call(
            &mut app,
            "editor.delete_asset",
            json!({ "path": path, "confirm": true })
        )
        .is_err()
    );
    app.update();
    let again = call(
        &mut app,
        "editor.events_poll",
        json!({ "subscription": sub["subscription"] }),
    )
    .expect("poll");
    assert_eq!(again["events"], json!([]));

    // The checked Content Browser path uses the same root-prefix rule.
    let checked = "assets/assets/checked.ron";
    write(&p.0.join(checked), b"()\n");
    write(&p.0.join("assets/checked.ron"), b"(sentinel: true)\n");
    regia_editor::content::delete_asset(&p.0, checked).expect("checked delete");
    assert!(!p.0.join(checked).exists());
    assert_eq!(
        std::fs::read(p.0.join("assets/checked.ron")).expect("checked neighbor remains"),
        b"(sentinel: true)\n"
    );
}

/// Delete unused removes several assets in one step; handler and subscription hear one
/// `asset_deleted` per asset, in the order the delete listed them.
#[test]
fn ext01_delete_unused_emits_one_event_per_asset() {
    let p = project("ext-events-delete-unused");
    let paths = ["assets/old/a.ron", "assets/old/b.ron"];
    for path in paths {
        write(&p.0.join(path), b"()\n");
    }
    let mut app = editor(&p, true);
    let sub = call(
        &mut app,
        "editor.events_subscribe",
        json!({ "kinds": ["asset_deleted"] }),
    )
    .expect("subscribe");
    let listed: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
    let deleted =
        regia_editor::content_unused::delete_unused(app.world_mut(), &listed).expect("delete unused");
    assert_eq!(deleted, listed);
    app.update();
    let poll = call(
        &mut app,
        "editor.events_poll",
        json!({ "subscription": sub["subscription"] }),
    )
    .expect("poll");
    let events = poll["events"].as_array().expect("events");
    assert_eq!(events.len(), 2, "{poll}");
    for (event, path) in events.iter().zip(paths) {
        assert_eq!(event["kind"], "asset_deleted", "{poll}");
        assert_eq!(event["data"]["path"], path, "{poll}");
    }
    assert_eq!(app.world().resource::<HandlerLog>().0, kinds(&poll));
    for path in paths {
        assert!(!p.0.join(path).exists());
    }
}

#[test]
fn ext01_handlers_deliver_a_burst_across_frame_budgets_without_loss() {
    let p = project("ext-events-burst");
    let mut app = editor(&p, true);
    let sub = call(&mut app, "editor.events_subscribe", json!({})).expect("subscribe");
    for index in 0..5000 {
        regia_editor::extension::events::emit(
            app.world_mut(),
            regia_editor::extension::events::EditorEvent::AssetSaved {
                path: format!("assets/{index}.ron"),
            },
        );
    }
    app.update();
    assert_eq!(
        app.world().resource::<HandlerLog>().0.len(),
        4096,
        "one frame respects the handler dispatch budget"
    );
    app.update();
    let records = &app.world().resource::<HandlerLog>().0;
    assert_eq!(
        records.len(),
        5000,
        "the next frame delivers the retained backlog"
    );
    for ((seq, kind), expected) in records.iter().zip(1_u64..=5000) {
        assert_eq!(*seq, expected);
        assert_eq!(kind, "asset_saved");
    }
    app.update();
    assert_eq!(app.world().resource::<HandlerLog>().0.len(), 5000);

    // A slow agent retains its bounded tail and is told exactly what it lost.
    let poll = call(
        &mut app,
        "editor.events_poll",
        json!({ "subscription": sub["subscription"] }),
    )
    .expect("poll");
    assert_eq!(poll["events"].as_array().expect("events").len(), 1024);
    assert_eq!(poll["dropped"], 3976);
    assert_eq!(poll["events"][0]["seq"], 3977);
    assert_eq!(poll["events"][1023]["seq"], 5000);
}

#[test]
fn ext01_observing_unchanged_editor_state_allocates_nothing() {
    let p = project("ext-events-idle");
    let mut app = editor(&p, true);
    app.world_mut()
        .insert_resource(regia_editor::level_io::OpenLevel {
            id: regia_scene::prelude::LevelId(regia_core::id::Guid::new_random()),
            path: Some(p.0.join("levels/stable.level")),
        });
    let entity = app.world_mut().spawn_empty().id();
    app.world_mut()
        .resource_mut::<regia_editor::selection::Selection>()
        .select_only(&[entity]);
    app.world_mut().insert_resource(regia_editor::pie::PieStatus {
        kind: Some(regia_editor::pie::PlayKind::Play),
        ..Default::default()
    });
    app.update();
    regia_editor::extension::events::observe(app.world_mut());
    let ((), stats) = regia_test_utils::alloc_counter::measure(|| {
        for _ in 0..32 {
            regia_editor::extension::events::observe(app.world_mut());
        }
    });
    assert_eq!(stats.allocs, 0, "stable event observation: {stats:?}");
    assert_eq!(stats.bytes, 0, "stable event observation: {stats:?}");
    app.world_mut().init_resource::<ui_kit::ToolUi>();
    regia_editor::extension::events::dispatch(app.world_mut());
    ui_kit::sync(app.world_mut());
    let ((), idle) = regia_test_utils::alloc_counter::measure(|| {
        for _ in 0..32 {
            regia_editor::extension::events::dispatch(app.world_mut());
            ui_kit::sync(app.world_mut());
        }
    });
    assert_eq!(idle.allocs, 0, "idle extension dispatch: {idle:?}");
    assert_eq!(idle.bytes, 0, "idle extension dispatch: {idle:?}");
    let info = call(&mut app, "editor.events_info", json!({})).expect("info");
    assert_eq!(info["last_seq"], 3, "observation adds no duplicate events");
}
