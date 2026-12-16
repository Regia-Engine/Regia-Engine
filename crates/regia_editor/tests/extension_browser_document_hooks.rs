// SPDX-License-Identifier: MPL-2.0
//! Content Browser extension points and document lifecycle hooks (ADR-14939). One linked test
//! extension in a headless editor registers a list column, a tile badge, a column that panics, a
//! drop handler for its own file kind and a document hook with a pending edit. No window, no GPU,
//! no clock.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use regia_agent::extension::AgentExtension;
use regia_agent::protocol::RpcError;
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::content::{ContentBrowserState, content_browser_panel};
use regia_editor::extension::browser::{
    BadgeTint, BrowserBadge, BrowserBadgeDesc, BrowserCell, BrowserColumnDesc, BrowserDropHandlerDesc,
    BrowserExtensionState, BrowserSourceRootDesc, FAILURE_LIMIT,
};
use regia_editor::extension::document_hooks::{self, DocumentHookDesc};
use regia_editor::extension::{EditorExtensionPlugin, ToolExtensionContext};
use regia_editor::level_io::OpenLevel;
use regia_framework::extension::discover::MANIFEST_FILE;
use regia_framework::extension::{
    ExtensionContext, ExtensionError, ExtensionRegistry, ExtensionState, RegiaExtension, RegistrationKind,
};
use serde_json::{Value, json};

const ID: &str = "notes";
const BADGE: &str = "\u{270e}";

/// What the journal hook saw, in order.
#[derive(Default)]
struct Journal {
    /// The edit not yet moved into the level.
    pending: Option<String>,
    /// `flush`, `save_state` and `restore_state` calls in order, with what each saw.
    log: Vec<String>,
    /// The level file the next save writes; the flush records whether it existed yet.
    level: Option<PathBuf>,
    /// A separate hook's unsaved sentence (only an `unsaved` callback: no `flush`).
    watch: Option<String>,
}

struct Notes {
    journal: Arc<Mutex<Journal>>,
    root: PathBuf,
}

impl RegiaExtension for Notes {
    fn id(&self) -> &str {
        ID
    }

    fn build(&self, cx: &mut ExtensionContext<'_>) -> Result<(), ExtensionError> {
        let mut editor = ToolExtensionContext::new(cx)?;
        // A column: the asset name's length, or "draft" for drafts.
        editor.register_browser_column(BrowserColumnDesc {
            id: format!("{ID}.size"),
            title: "Note size".into(),
            width: 0.0,
            value: Arc::new(|rel: &str| {
                if rel.contains("draft") {
                    BrowserCell::Text("draft".into())
                } else {
                    BrowserCell::Number(rel.len() as f64)
                }
            }),
        })?;
        editor.register_browser_badge(BrowserBadgeDesc {
            id: format!("{ID}.reviewed"),
            title: "Has review notes".into(),
            badge: Arc::new(|rel: &str| {
                rel.contains("hero").then(|| BrowserBadge {
                    icon: BADGE.into(),
                    tint: BadgeTint::Accent,
                    tooltip: "Review notes attached".into(),
                })
            }),
        })?;
        editor.register_browser_column(BrowserColumnDesc {
            id: format!("{ID}.broken"),
            title: "Broken".into(),
            width: 60.0,
            value: Arc::new(|rel: &str| panic!("cannot read notes for {rel}")),
        })?;
        editor.register_browser_drop_handler(BrowserDropHandlerDesc {
            id: format!("{ID}.dialogue"),
            title: "Dialogue scripts".into(),
            suffixes: vec![".DLG".into()],
            drop: Arc::new(|files: &[PathBuf], folder: &Path| {
                let mut made = Vec::new();
                for file in files {
                    let text = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
                    let stem = file.file_stem().and_then(|s| s.to_str()).ok_or("no file name")?;
                    let out = folder.join(format!("{stem}.dialogue.txt"));
                    std::fs::write(&out, text.to_uppercase()).map_err(|e| e.to_string())?;
                    let name = out.file_name().and_then(|s| s.to_str()).unwrap_or_default();
                    let folder_name = folder.file_name().and_then(|s| s.to_str()).unwrap_or_default();
                    made.push(format!("assets/{folder_name}/{name}"));
                }
                Ok(made)
            }),
        })?;
        editor.register_browser_source_root(BrowserSourceRootDesc {
            id: format!("{ID}.library"),
            title: "Note library".into(),
            path: self.root.join("library"),
        })?;
        let flush_journal = Arc::clone(&self.journal);
        let unsaved_journal = Arc::clone(&self.journal);
        let save_journal = Arc::clone(&self.journal);
        let restore_journal = Arc::clone(&self.journal);
        editor.register_document_hook(DocumentHookDesc {
            id: format!("{ID}.journal"),
            title: "Journal".into(),
            flush: Some(Arc::new(move |_: &mut World| {
                let mut journal = flush_journal.lock().expect("journal");
                let written = journal.level.as_ref().is_some_and(|p| p.exists());
                let pending = journal.pending.take().unwrap_or_default();
                journal
                    .log
                    .push(format!("flush {pending} (level written: {written})"));
                Ok(())
            })),
            unsaved: Some(Arc::new(move |_: &World| {
                let journal = unsaved_journal.lock().expect("journal");
                journal.pending.as_ref().map(|_| "1 pending note".to_owned())
            })),
            save_state: Some(Arc::new(move |_: &World| {
                let mut journal = save_journal.lock().expect("journal");
                journal.log.push("save_state".into());
                Some(b"page 3".to_vec())
            })),
            restore_state: Some(Arc::new(move |_: &mut World, bytes: &[u8]| {
                let mut journal = restore_journal.lock().expect("journal");
                journal
                    .log
                    .push(format!("restore_state {}", String::from_utf8_lossy(bytes)));
                Ok(())
            })),
        })?;
        // A second hook with only an `unsaved` report (no `flush`): `editor.extension_flush` must
        // not claim it flushed, even though it appears in the unsaved list.
        let watch_journal = Arc::clone(&self.journal);
        editor.register_document_hook(DocumentHookDesc {
            id: format!("{ID}.watch"),
            title: "Notes watch".into(),
            flush: None,
            unsaved: Some(Arc::new(move |_: &World| {
                let journal = watch_journal.lock().expect("journal");
                journal.watch.as_deref().map(str::to_owned)
            })),
            save_state: None,
            restore_state: None,
        })?;
        Ok(())
    }
}

struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, text).expect("write");
}

fn project(tag: &str) -> Project {
    let dir = regia_test_utils::unique_temp_dir(tag);
    write(
        &dir.join("Regia.toml"),
        "[project]\nname = \"notes\"\n\n[extensions]\nenabled = [\"notes\"]\n\n[extensions.grants]\nnotes = [\"editor_panel\", \"asset_importer\"]\n",
    );
    write(
        &dir.join("extensions/notes").join(MANIFEST_FILE),
        "format_version = 1\nid = \"notes\"\nname = \"Note tools\"\nversion = \"0.1.0\"\ncapabilities = [\"editor_panel\", \"asset_importer\"]\n\n[[code]]\ncrate = \"regia_ext_notes\"\naudience = [\"editor\"]\n",
    );
    for name in ["hero", "draft_hero", "plain", "other"] {
        write(
            &dir.join(format!("assets/{name}.material.ron")),
            "(format_version: 1)",
        );
    }
    Project(dir)
}

/// A headless editor on `project` with the notes extension linked and a new level open.
fn editor(project: &Project, journal: &Arc<Mutex<Journal>>) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.add_plugins(EditorExtensionPlugin {
        project: Some(project.0.clone()),
        target_dir: Some(project.0.join("no-target")),
        engine_dir: None,
        linked: vec![Arc::new(Notes {
            journal: Arc::clone(journal),
            root: project.0.clone(),
        })],
    });
    let world = app.world_mut();
    world.init_resource::<regia_editor::anim::AnimEditor>();
    world.init_resource::<UndoStack>();
    regia_editor::agent_ext::install(world);
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(project.0.clone()),
    });
    app.update();
    let world = app.world_mut();
    let open = regia_editor::level_io::new_level(world);
    world.insert_resource(open);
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

fn ok(app: &mut App, method: &str, params: Value) -> Value {
    call(app, method, params).unwrap_or_else(|error| panic!("{method}: {error:?}"))
}

fn code(result: Result<Value, RpcError>) -> String {
    match result {
        Ok(value) => panic!("expected an error, got {value}"),
        Err(error) => error.data.as_ref().expect("data")["reason"]
            .as_str()
            .expect("reason")
            .to_owned(),
    }
}

/// The texts one frame of the Content Browser paints, one per line.
fn browser_text(app: &mut App, state: &mut ContentBrowserState) -> String {
    fn walk(shape: &egui::Shape, out: &mut String) {
        match shape {
            egui::Shape::Text(text) => {
                out.push_str(text.galley.text());
                out.push('\n');
            }
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let world = app.world_mut();
    let mut open = world.remove_resource::<OpenLevel>().expect("open level");
    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 900.0),
        )),
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| content_browser_panel(ui, world, state, &mut open));
    });
    world.insert_resource(open);
    output.textures_delta.clear();
    let mut out = String::new();
    for clipped in &output.shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

fn browser_state(project: &Project) -> ContentBrowserState {
    ContentBrowserState {
        project_root: Some(project.0.clone()),
        ..Default::default()
    }
}

fn has_line(text: &str, line: &str) -> bool {
    text.lines().any(|l| l.trim() == line)
}

/// EXT-07: the example extension's column and badge show in the list view and on the tiles;
/// releasing them removes both, with no cached answer left behind.
#[test]
fn ext07_example_extension_column_and_badge_show_in_list_view() {
    let p = project("ext-browser-column");
    let journal = Arc::new(Mutex::new(Journal::default()));
    let mut app = editor(&p, &journal);
    let mut state = browser_state(&p);

    let text = browser_text(&mut app, &mut state);
    assert!(has_line(&text, "Note size"), "the column header shows\n{text}");
    assert!(has_line(&text, "draft"), "a text cell shows\n{text}");
    // `assets/hero.material.ron` is 24 bytes long.
    assert!(
        has_line(&text, "24"),
        "a number cell shows without decimals\n{text}"
    );
    assert!(has_line(&text, BADGE), "the badge shows on the hero rows\n{text}");
    assert_eq!(
        text.lines().filter(|l| l.trim() == BADGE).count(),
        2,
        "only the two hero assets carry the badge\n{text}"
    );

    // The tiles carry the badge too.
    app.world_mut()
        .insert_resource(regia_editor::content::ContentView {
            grid: true,
            tile: 96.0,
        });
    let tiles = browser_text(&mut app, &mut state);
    assert!(has_line(&tiles, BADGE), "the badge shows on the tiles\n{tiles}");
    app.world_mut()
        .insert_resource(regia_editor::content::ContentView::default());

    // A column the user hides from the header menu leaves the list; the agent shows it again.
    let hidden = ok(
        &mut app,
        "editor.content_extension_columns",
        json!({ "hide": ["notes.size"] }),
    );
    assert_eq!(hidden["shown"], json!(["notes.broken"]), "{hidden}");
    let text = browser_text(&mut app, &mut state);
    assert!(!has_line(&text, "Note size"), "{text}");
    ok(
        &mut app,
        "editor.content_extension_columns",
        json!({ "show": ["notes.size"] }),
    );
    assert_eq!(
        code(call(
            &mut app,
            "editor.content_extension_columns",
            json!({ "hide": ["notes.nope"] })
        )),
        "content_extension_unknown_column"
    );

    // Removing the registrations removes the column and the badge, and the cache with them.
    {
        let mut registry = app.world_mut().resource_mut::<ExtensionRegistry>();
        for (kind, name) in [
            (RegistrationKind::BrowserColumn, "notes.size"),
            (RegistrationKind::BrowserColumn, "notes.broken"),
            (RegistrationKind::BrowserBadge, "notes.reviewed"),
        ] {
            registry.release(ID, kind, name);
        }
    }
    let text = browser_text(&mut app, &mut state);
    assert!(!has_line(&text, "Note size"), "{text}");
    assert!(!has_line(&text, "draft"), "{text}");
    assert!(!has_line(&text, BADGE), "{text}");
    assert!(
        has_line(&text, "hero.material.ron") || text.contains("hero.material.ron"),
        "{text}"
    );
    assert_eq!(
        app.world().resource::<BrowserExtensionState>().cached(),
        0,
        "no stale cell or badge stays cached"
    );
}

/// EXT-07: a column that panics shows "!" and is off after three failures; the browser keeps
/// drawing and the other column keeps its values.
#[test]
fn ext07_panicking_column_is_disabled_after_three_failures() {
    let p = project("ext-browser-panic");
    let journal = Arc::new(Mutex::new(Journal::default()));
    let mut app = editor(&p, &journal);
    let mut state = browser_state(&p);

    let text = browser_text(&mut app, &mut state);
    assert!(has_line(&text, "Broken"), "{text}");
    assert!(has_line(&text, "!"), "a failed cell shows the error mark\n{text}");
    assert!(has_line(&text, "draft"), "the other column still draws\n{text}");
    let browser = app.world().resource::<BrowserExtensionState>();
    let (failures, error) = browser.failures("notes.broken").expect("failures").clone();
    assert_eq!(failures, FAILURE_LIMIT, "four rows, three calls before it is off");
    assert!(error.contains("cannot read notes"), "{error}");
    assert!(browser.disabled("notes.broken"));
    let calls = browser.calls;

    // The next frames run no failed callback again.
    let again = browser_text(&mut app, &mut state);
    assert!(has_line(&again, "!"), "{again}");
    regia_editor::content_index::invalidate(app.world_mut());
    let _ = browser_text(&mut app, &mut state);
    let browser = app.world().resource::<BrowserExtensionState>();
    assert_eq!(
        browser.failures("notes.broken").expect("failures").0,
        FAILURE_LIMIT
    );
    assert!(
        browser.calls > calls,
        "a new index generation asks the working callbacks again"
    );

    // The agent reads the same state.
    let listed = ok(
        &mut app,
        "editor.content_extensions",
        json!({ "paths": ["assets/hero.material.ron"] }),
    );
    let broken = listed["columns"]
        .as_array()
        .expect("columns")
        .iter()
        .find(|c| c["id"] == "notes.broken")
        .expect("broken column")
        .clone();
    assert_eq!(broken["disabled"], true, "{listed}");
    assert_eq!(broken["failures"], FAILURE_LIMIT, "{listed}");
}

/// EXT-07: a drop handler imports a file kind the editor does not know, dropped from the OS into
/// a folder, through the same path an OS drop takes.
#[test]
fn ext07_drop_handler_imports_a_custom_file_kind() {
    let p = project("ext-browser-drop");
    let journal = Arc::new(Mutex::new(Journal::default()));
    let mut app = editor(&p, &journal);
    let outside = regia_test_utils::unique_temp_dir("ext-browser-drop-src");
    let source = outside.join("intro.dlg");
    write(&source, "hello there\n");

    let types = regia_editor::extension::host::import_file_types(app.world());
    assert!(types.iter().any(|t| t == "dlg"), "{types:?}");

    let outcome = ok(
        &mut app,
        "editor.import_files",
        json!({ "paths": [source.display().to_string()], "folder": "dialogue" }),
    );
    assert_eq!(
        outcome["imported"],
        json!(["assets/dialogue/intro.dialogue.txt"]),
        "{outcome}"
    );
    assert_eq!(
        std::fs::read_to_string(p.0.join("assets/dialogue/intro.dialogue.txt")).expect("made"),
        "HELLO THERE\n"
    );

    let listed = ok(&mut app, "editor.content_extensions", json!({}));
    assert_eq!(listed["drop_handlers"][0]["id"], "notes.dialogue", "{listed}");
    assert_eq!(listed["drop_handlers"][0]["suffixes"], json!(["dlg"]), "{listed}");
    assert_eq!(listed["source_roots"][0]["id"], "notes.library", "{listed}");
    let _ = std::fs::remove_dir_all(&outside);
}

/// EXT-07 agent surface: the rows the agent reads match what the list draws.
#[test]
fn ext07_agent_reads_extension_cells_and_badges() {
    let p = project("ext-browser-agent");
    let journal = Arc::new(Mutex::new(Journal::default()));
    let mut app = editor(&p, &journal);
    let listed = ok(
        &mut app,
        "editor.content_extensions",
        json!({ "paths": ["assets/hero.material.ron", "assets/draft_hero.material.ron"] }),
    );
    assert_eq!(listed["columns"][0]["id"], "notes.size", "{listed}");
    assert_eq!(listed["columns"][0]["extension"], "Note tools", "{listed}");
    let rows = listed["rows"].as_array().expect("rows");
    assert_eq!(rows[0]["cells"]["notes.size"]["text"], "24", "{listed}");
    assert_eq!(rows[1]["cells"]["notes.size"]["text"], "draft", "{listed}");
    assert_eq!(rows[0]["badges"][0]["icon"], BADGE, "{listed}");
    assert_eq!(rows[0]["badges"][0]["tint"], "accent", "{listed}");
    assert_eq!(
        code(call(
            &mut app,
            "editor.content_extensions",
            json!({ "paths": "assets/hero.material.ron" })
        )),
        "content_extension_bad_params"
    );
}

/// EXT-11: an extension with a pending edit is flushed before the level file is written, is
/// listed when the editor closes and in Save All, and gets its per-level state back on open.
#[test]
fn ext11_pending_edit_flushed_before_save_and_asked_on_close() {
    let p = project("ext-document-hooks");
    let journal = Arc::new(Mutex::new(Journal::default()));
    let mut app = editor(&p, &journal);
    let level = p.0.join("assets/room.level.ron");
    {
        let mut journal = journal.lock().expect("journal");
        journal.pending = Some("note 1".into());
        journal.level = Some(level.clone());
    }

    // Asked on close: the shell lists the extension's document, and Save All offers a row.
    let shell = regia_editor::shell::EditorShell::new(None, Some(p.0.clone()));
    let unsaved = shell.unsaved_documents(app.world());
    assert!(
        unsaved.iter().any(|d| d == "Journal (1 pending note)"),
        "{unsaved:?}"
    );
    let rows = regia_editor::save_all_dialog::dirty_documents(app.world());
    let row = rows
        .iter()
        .find(|r| r.id == "ext:notes.journal")
        .unwrap_or_else(|| panic!("{rows:?}"));
    assert_eq!(row.kind, "extension");
    assert!(row.can_save, "{row:?}");
    let hooks = ok(&mut app, "editor.extension_document_hooks", json!({}));
    assert_eq!(hooks["hooks"][0]["unsaved"], true, "{hooks}");

    // Save writes the level after the flush, then the extension's state for the level.
    ok(
        &mut app,
        "editor.save_level",
        json!({ "path": "assets/room.level.ron" }),
    );
    assert!(level.exists());
    assert_eq!(
        journal.lock().expect("journal").log,
        vec![
            "flush note 1 (level written: false)".to_owned(),
            "save_state".to_owned()
        ]
    );
    let state_file = document_hooks::state_path(&p.0, &level, "notes.journal");
    assert_eq!(std::fs::read(&state_file).expect("state"), b"page 3");
    assert!(shell.unsaved_documents(app.world()).is_empty());

    // Opening the level hands the state back.
    let opened = regia_editor::level_io::open_level_file(app.world_mut(), &level).expect("open");
    app.world_mut().insert_resource(opened);
    assert_eq!(
        journal.lock().expect("journal").log.last().map(String::as_str),
        Some("restore_state page 3")
    );

    // The agent flushes one hook on request; an unknown hook is an error.
    journal.lock().expect("journal").pending = Some("note 2".into());
    let flushed = ok(
        &mut app,
        "editor.extension_flush",
        json!({ "id": "notes.journal" }),
    );
    assert_eq!(flushed["flushed"], json!(["notes.journal"]), "{flushed}");
    assert_eq!(flushed["unsaved"], json!([]), "{flushed}");
    assert_eq!(
        code(call(
            &mut app,
            "editor.extension_flush",
            json!({ "id": "notes.nope" })
        )),
        "document_hook_unknown"
    );
}

/// EXT-11: a hook that reports unsaved edits but has no `flush` callback is never reported as
/// `flushed` by `editor.extension_flush` (an agent must not treat its buffer as written), but
/// stays listed under `unsaved`.
#[test]
fn ext11_no_flush_hook_is_not_reported_flushed() {
    let p = project("ext-no-flush-hook");
    let journal = Arc::new(Mutex::new(Journal::default()));
    journal.lock().expect("journal").watch = Some("a watch note".into());
    let mut app = editor(&p, &journal);

    let hooks = ok(&mut app, "editor.extension_document_hooks", json!({}));
    assert_eq!(hooks["hooks"].as_array().expect("hooks").len(), 2, "{hooks}");
    let watch = hooks["hooks"]
        .as_array()
        .expect("hooks")
        .iter()
        .find(|row| row["id"] == "notes.watch")
        .expect("a notes.watch row");
    assert_eq!(watch["flush"], false, "{watch}");
    assert_eq!(watch["reports_unsaved"], true, "{watch}");
    assert_eq!(watch["unsaved"], true, "{watch}");

    // Flush every hook. The no-flush watch reports unsaved but cannot be written into the level,
    // so it must appear in `unsaved` and not in `flushed`.
    let flushed = ok(&mut app, "editor.extension_flush", json!({}));
    assert_eq!(flushed["unsaved"], json!(["notes.watch"]), "{flushed}");
    assert!(
        !flushed["flushed"]
            .as_array()
            .expect("flushed")
            .iter()
            .any(|id| id == "notes.watch"),
        "{flushed}"
    );
}
