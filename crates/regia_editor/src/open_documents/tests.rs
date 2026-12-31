// SPDX-License-Identifier: MPL-2.0
//! Tests of the open documents as agent resources (ADR-16904).

use regia_app::prelude::App;

use super::*;
use crate::command::{EditorCommand as _, SpawnEntities, UndoStack};
use crate::doc_autosave::{DocProvider, DocSnapshot, OpenDoc, OpenProvider};

/// A test editor kind with tabs: each has a session number, a file and text.
#[derive(Resource, Default)]
struct FakeTabs(Vec<FakeTab>);

#[derive(Clone)]
struct FakeTab {
    session: u64,
    path: Option<PathBuf>,
    text: Vec<u8>,
    dirty: bool,
}

impl FakeTab {
    fn key(&self) -> DocKey {
        DocKey::new("fake", self.path.as_deref())
    }
}

fn tabs(world: &World) -> &[FakeTab] {
    &world.resource::<FakeTabs>().0
}

fn fake_dirty(world: &World) -> Vec<DocKey> {
    tabs(world).iter().filter(|t| t.dirty).map(FakeTab::key).collect()
}

fn fake_snapshot(world: &World) -> Vec<DocSnapshot> {
    tabs(world)
        .iter()
        .filter(|t| t.dirty)
        .map(|t| DocSnapshot {
            key: t.key(),
            bytes: t.text.clone(),
        })
        .collect()
}

fn fake_restore(_: &mut World, _: &DocKey, _: &[u8]) -> Result<(), String> {
    Err("not used here".to_owned())
}

fn fake_open(world: &World) -> Vec<OpenDoc> {
    tabs(world)
        .iter()
        .map(|t| OpenDoc {
            key: t.key(),
            session: Some(t.session),
        })
        .collect()
}

/// An app with a project, an untitled level, and the test editor with `open` tabs.
fn app(label: &str, open: Vec<FakeTab>) -> (App, PathBuf) {
    let root = regia_test_utils::unique_temp_dir(&format!("open-documents-{label}"));
    std::fs::create_dir_all(root.join("assets")).expect("dir");
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let world = app.world_mut();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    let level = crate::level_io::new_level(world);
    world.insert_resource(level);
    world.insert_resource(UndoStack::new());
    world.insert_resource(PrefabEditMode::default());
    doc_autosave::install(world);
    let mut registry = world.resource_mut::<DocAutosaveRegistry>();
    registry.register(DocProvider {
        kind: "fake",
        dirty: fake_dirty,
        snapshot: fake_snapshot,
        restore: fake_restore,
    });
    registry.register_open(OpenProvider {
        kind: "fake",
        open: fake_open,
        file_text: None,
    });
    let open = open
        .into_iter()
        .map(|mut tab| {
            tab.path = tab.path.map(|path| root.join(path));
            tab
        })
        .collect();
    world.insert_resource(FakeTabs(open));
    (app, root)
}

fn tab(session: u64, path: Option<&str>, text: &str, dirty: bool) -> FakeTab {
    FakeTab {
        session,
        path: path.map(PathBuf::from),
        text: text.as_bytes().to_vec(),
        dirty,
    }
}

/// Calls through the editor's method table, as an agent does.
fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    let (_, handler) = crate::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .unwrap_or_else(|| panic!("{method} is registered"));
    handler(world, &params)
}

fn listed(world: &mut World, kind: &str) -> Vec<Value> {
    let out = call(world, "editor.documents", json!({})).expect("list");
    let rows = out["documents"].as_array().expect("rows").clone();
    assert_eq!(out["count"], json!(rows.len()));
    rows.into_iter().filter(|row| row["kind"] == kind).collect()
}

fn read(world: &mut World, id: &Value) -> Value {
    call(world, "editor.document_read", json!({ "id": id })).expect("read")
}

fn refused(world: &mut World, id: &Value) -> String {
    call(world, "editor.document_read", json!({ "id": id }))
        .expect_err("refused")
        .data
        .and_then(|data| data["code"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn add_entity(world: &mut World, name: &str) {
    let mut spawn = SpawnEntities::new_entity(
        world,
        regia_core::id::Guid::new_random(),
        name,
        regia_scene::prelude::Transform::default(),
    )
    .expect("spawn");
    spawn.apply(world);
    world.resource_mut::<UndoStack>().push(Box::new(spawn));
}

/// Acceptance: the open documents are listed, an id stays with its document through edits, a Save As
/// and closing others, and a closed document's id is not given away.
#[test]
fn open_documents_are_listed_with_ids_that_stay() {
    let (mut app, root) = app(
        "ids",
        vec![tab(1, Some("assets/a.fake"), "a", false), tab(2, None, "b", true)],
    );
    let world = app.world_mut();
    let level = listed(world, "level");
    assert_eq!(level.len(), 1);
    assert_eq!(level[0]["label"], "untitled level");
    assert_eq!(level[0]["path"], Value::Null);
    let first = listed(world, "fake");
    assert_eq!(first.len(), 2, "clean and edited: {first:?}");
    assert_eq!(first[0]["label"], "a.fake");
    assert_eq!(first[0]["path"], "assets/a.fake");
    assert_eq!(first[0]["dirty"], false);
    assert_eq!(first[1]["path"], Value::Null);
    assert_eq!(first[1]["dirty"], true);
    let (a, b) = (first[0]["id"].clone(), first[1]["id"].clone());
    assert_ne!(a, b);
    assert_eq!(listed(world, "fake"), first, "listing again changes nothing");

    // Tab 1 is edited, tab 2 is saved to a file.
    let mut tabs = world.resource_mut::<FakeTabs>();
    tabs.0[0].dirty = true;
    tabs.0[1].path = Some(root.join("assets/b.fake"));
    tabs.0[1].dirty = false;
    let saved = listed(world, "fake");
    assert_eq!((&saved[0]["id"], &saved[0]["dirty"]), (&a, &json!(true)));
    assert_eq!(
        (&saved[1]["id"], &saved[1]["path"]),
        (&b, &json!("assets/b.fake"))
    );

    // Tab 1 closes and a new one opens: the new one has an id of its own.
    let mut tabs = world.resource_mut::<FakeTabs>();
    tabs.0.remove(0);
    tabs.0.push(tab(3, None, "c", true));
    let later = listed(world, "fake");
    assert_eq!(later[0]["id"], b);
    assert_ne!(later[1]["id"], a);
    assert_ne!(later[1]["id"], b);
    assert_eq!(refused(world, &a), OPEN_DOCUMENT_UNKNOWN);
    assert_eq!(listed(world, "level"), level);
    let _ = std::fs::remove_dir_all(&root);
}

/// Acceptance: reading a document returns its content: the file while there are no unsaved edits,
/// the edited text otherwise, and reading saves nothing.
#[test]
fn reading_a_document_returns_its_content() {
    let (mut app, root) = app("read", vec![tab(1, Some("assets/a.fake"), "edited", false)]);
    let file = root.join("assets/a.fake");
    std::fs::write(&file, "on disk").expect("file");
    let world = app.world_mut();
    let id = listed(world, "fake")[0]["id"].clone();
    let clean = read(world, &id);
    assert_eq!(clean["text"], "on disk");
    assert_eq!(clean["source"], "file");
    assert_eq!(clean["bytes"], 7);

    world.resource_mut::<FakeTabs>().0[0].dirty = true;
    let edited = read(world, &id);
    assert_eq!(edited["text"], "edited");
    assert_eq!(edited["source"], "editor");
    assert_eq!(edited["id"], id);
    assert_eq!(edited["dirty"], true);
    assert_eq!(std::fs::read_to_string(&file).expect("file"), "on disk");
    assert_eq!(listed(world, "fake")[0]["dirty"], true, "still unsaved");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_document_that_cannot_be_returned_says_why() {
    let mut huge = tab(1, None, "", true);
    huge.text = vec![b'x'; MAX_DOCUMENT_BYTES + 1];
    let mut binary = tab(2, Some("assets/b.fake"), "", true);
    binary.text = vec![0xff, 0xfe];
    // Never saved and not edited: the editor has nothing to give.
    let empty = tab(3, Some("assets/gone.fake"), "", false);
    let (mut app, root) = app("refused", vec![huge, binary, empty]);
    let world = app.world_mut();
    let rows = listed(world, "fake");
    assert_eq!(refused(world, &rows[0]["id"]), OPEN_DOCUMENT_TOO_LARGE);
    assert_eq!(refused(world, &rows[1]["id"]), OPEN_DOCUMENT_UNREADABLE);
    assert_eq!(refused(world, &rows[2]["id"]), OPEN_DOCUMENT_UNREADABLE);
    assert_eq!(refused(world, &json!("d999")), OPEN_DOCUMENT_UNKNOWN);
    let err = call(world, "editor.document_read", json!({})).expect_err("no id");
    assert_eq!(err.code, regia_agent::protocol::INVALID_PARAMS);

    // A file past the limit is refused as well.
    let path = root.join("assets/gone.fake");
    let file = std::fs::File::create(&path).expect("file");
    file.set_len(MAX_DOCUMENT_BYTES as u64 + 1).expect("size");
    drop(file);
    assert_eq!(refused(world, &rows[2]["id"]), OPEN_DOCUMENT_TOO_LARGE);
    let _ = std::fs::remove_dir_all(&root);
}

/// A level reads as its save writes it, and the read leaves the level and its undo history alone.
#[test]
fn an_edited_level_is_read_without_saving_it() {
    let (mut app, root) = app("level", vec![]);
    let world = app.world_mut();
    add_entity(world, "Rock");
    let depth = world.resource::<UndoStack>().undo_depth();
    let row = listed(world, "level").remove(0);
    assert_eq!(row["dirty"], true);
    let out = read(world, &row["id"]);
    let text = out["text"].as_str().expect("text");
    assert!(text.contains("Rock"), "{text}");
    assert_eq!(out["source"], "editor");
    assert_eq!(read(world, &row["id"]), out, "a read changes nothing");
    assert!(world.resource::<UndoStack>().is_dirty());
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);

    // The text is the level file: saved, the document reads the same from disk.
    let path = root.join("assets/start.level.ron");
    let open = world.resource::<crate::level_io::OpenLevel>().clone();
    crate::level_io::save_level_file(world, &open, &path).expect("save");
    world.resource_mut::<crate::level_io::OpenLevel>().path = Some(path.clone());
    world.resource_mut::<UndoStack>().mark_saved();
    let saved = read(world, &row["id"]);
    assert_eq!(saved["id"], row["id"], "Save As keeps the id");
    assert_eq!(saved["path"], "assets/start.level.ron");
    assert_eq!(saved["source"], "file");
    assert_eq!(
        saved["text"],
        std::fs::read_to_string(&path).expect("file").as_str()
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// While a prefab is edited the person's level stays listed under its id and reads as it was set
/// aside, and the prefab is a document of its own.
#[test]
fn prefab_editing_lists_the_level_set_aside_and_the_prefab() {
    let (mut app, root) = app("prefab", vec![]);
    let path = root.join("assets/crate.prefab.ron");
    let text = r#"( format_version: 1, entities: [
        ( guid: "8b6f2a11-0000-4000-8000-000000000001", name: "Root",
          components: { "regia_scene::transform::Transform": () } ),
    ] )"#;
    std::fs::write(&path, text).expect("prefab");
    let world = app.world_mut();
    add_entity(world, "LevelRock");
    let before = listed(world, "level").remove(0);

    crate::prefab_edit::enter_prefab_edit(world, &path).expect("enter");
    let during = listed(world, "level");
    assert_eq!(during.len(), 1, "not the scratch level: {during:?}");
    assert_eq!(during[0]["id"], before["id"]);
    assert_eq!(during[0]["dirty"], true);
    let level = read(world, &before["id"]);
    let level = level["text"].as_str().expect("text");
    assert!(level.contains("LevelRock") && !level.contains("Root"), "{level}");
    let prefab = listed(world, crate::prefab_autosave::KIND);
    assert_eq!(prefab.len(), 1);
    assert_eq!(prefab[0]["path"], "assets/crate.prefab.ron");
    assert_eq!(read(world, &prefab[0]["id"])["text"], text);

    crate::prefab_edit::exit_prefab_edit(world, false).expect("exit");
    assert_eq!(listed(world, "level"), vec![before]);
    assert_eq!(refused(world, &prefab[0]["id"]), OPEN_DOCUMENT_UNKNOWN, "closed");
    let _ = std::fs::remove_dir_all(&root);
}

/// Every asset editor that autosaves its documents lists the open ones as well, so an editor added
/// later cannot be left out.
#[test]
fn every_document_editor_lists_its_open_documents() {
    let mut world = World::new();
    doc_autosave::install(&mut world);
    let registry = world.resource::<DocAutosaveRegistry>();
    let missing: Vec<&str> = registry
        .kinds()
        .into_iter()
        .filter(|kind| registry.open_provider(kind).is_none())
        .collect();
    assert!(missing.is_empty(), "no open-document list for {missing:?}");
}
