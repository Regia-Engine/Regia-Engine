// SPDX-License-Identifier: MPL-2.0
//! Project save controls through the editor's registered protocol surface.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use regia_agent::protocol::RpcError;
use regia_app::App;
use regia_test_utils::TempDir;
use serde_json::{Value, json};

const MANIFEST: &str = ".regia/guarded/manifest.project-save.ron";
const LEVEL: &str = "assets/map.level.ron";

struct Fixture {
    _scratch: TempDir,
    root: PathBuf,
}
impl std::ops::Deref for Fixture {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.root
    }
}
fn fixture() -> Fixture {
    let scratch = TempDir::new("guarded-save");
    let root = scratch.join("project");
    fs::create_dir(&root).expect("project directory");
    fs::write(
        root.join("Regia.toml"),
        "[project]\nname='test'\nid='org.example.guard'\n",
    )
    .expect("project");
    Fixture {
        _scratch: scratch,
        root,
    }
}

fn open(root: &Path) -> (App, Option<String>) {
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    crate::project::set_recent_file_for_tests(root.with_extension("recent").join("projects"));
    let result = crate::project::open_project(app.world_mut(), root).expect("open");
    (app, result.warning)
}

fn call(app: &mut App, name: &str, params: Value) -> Result<Value, RpcError> {
    let (_, handler) = crate::agent_ext::all_methods()
        .into_iter()
        .find(|(method, _)| method.name == name)
        .expect("registered agent method");
    handler(app.world_mut(), &params)
}

fn save(app: &mut App, path: &str) -> Result<Value, RpcError> {
    call(app, "editor.save_level", json!({"path":path}))
}

fn tree(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                files.extend(tree(&path));
            } else {
                files.insert(path.clone(), fs::read(path).expect("bytes"));
            }
        }
    }
    files
}

#[derive(serde::Deserialize)]
struct Manifest {
    revision: u64,
    files: BTreeMap<String, String>,
}

#[test]
fn manifest_digests_and_revision_match_saved_bytes() {
    let root = fixture();
    let (mut app, _) = open(&root);
    for revision in 1..=2 {
        save(&mut app, LEVEL).expect("save");
        let record: Manifest = ron::de::from_bytes(&fs::read(root.join(MANIFEST)).expect("saved manifest"))
            .expect("parse manifest");
        assert_eq!(record.revision, revision);
        assert_eq!(
            record.files[LEVEL],
            blake3::hash(&fs::read(root.join(LEVEL)).expect("level"))
                .to_hex()
                .as_str()
        );
    }
}

#[test]
fn changed_revision_refuses_before_touching_files() {
    let root = fixture();
    let (mut app, _) = open(&root);
    let path = root.join(MANIFEST);
    fs::create_dir_all(path.parent().expect("parent")).expect("metadata directory");
    fs::write(path, "(format_version:1,revision:19,files:{})").expect("another writer");
    let before = tree(&root);
    let err = save(&mut app, LEVEL).expect_err("revision conflict");
    let data = err.data.expect("structured conflict");
    assert_eq!(data["code"], "project_revision_conflict");
    assert_eq!(data["disk_revision"], 19);
    assert!(err.message.to_lowercase().contains("save as"));
    assert_eq!(tree(&root), before);
}

#[test]
fn older_checkpoints_are_byte_identical() {
    let root = fixture();
    let (mut app, _) = open(&root);
    let mut history = BTreeMap::new();
    for n in 1..=4 {
        save(&mut app, LEVEL).expect("save");
        let now = tree(&root.join(".regia/guarded/checkpoints"));
        assert_eq!(now.len(), n, "one immutable checkpoint per save");
        for (path, bytes) in history {
            assert_eq!(now.get(&path), Some(&bytes));
        }
        history = now;
    }
}

fn child(root: &Path, action: &str) -> std::process::ExitStatus {
    Command::new(std::env::current_exe().expect("test exe"))
        .args(["--exact", "guarded_save_tests::child_process"])
        .env("REGIA_GUARD_TEST_ROOT", root)
        .env("REGIA_GUARD_TEST_ACTION", action)
        .status()
        .expect("child status")
}

#[test]
fn child_process() {
    let Some(root) = std::env::var_os("REGIA_GUARD_TEST_ROOT") else {
        return;
    };
    if std::env::var("REGIA_GUARD_TEST_ACTION").as_deref() == Ok("interrupt_requirement") {
        let session = crate::guarded_save::ProjectSession::open(Path::new(&root)).expect("lease");
        session
            .save(&BTreeMap::from([("Regia.toml".into(), Some(requirement("0.9")))]))
            .expect("replace requirement");
        return;
    }
    let (mut app, _) = open(Path::new(&root));
    match std::env::var("REGIA_GUARD_TEST_ACTION").as_deref() {
        Ok("abandon") => std::process::exit(88),
        Ok("published") => {
            save(&mut app, "assets/published.level.ron").expect("publish");
        }
        Ok("interrupt_bundle") => {
            app.world()
                .resource::<crate::guarded_save::ProjectSession>()
                .save(&BTreeMap::from([
                    ("assets/edited.txt".into(), Some(b"new bytes".to_vec())),
                    ("assets/deleted.txt".into(), None),
                    ("assets/created.txt".into(), Some(b"first bytes".to_vec())),
                ]))
                .expect("start compound save");
        }
        Ok("interrupt") => {
            save(&mut app, "assets/aborted.level.ron").expect("start save");
        }
        _ => panic!("unknown test command"),
    }
}

fn requirement(line: &str) -> Vec<u8> {
    format!("[project]\nname='test'\nengine='{line}'\n").into_bytes()
}

#[test]
fn interrupted_requirement_is_recovered_before_inspection() {
    let root = fixture();
    let manifest = root.join("Regia.toml");
    let session = crate::guarded_save::ProjectSession::open(&root).expect("writer");
    session
        .save(&BTreeMap::from([("Regia.toml".into(), Some(requirement("0.8")))]))
        .expect("commit older requirement");
    drop(session);
    assert_eq!(child(&root, "interrupt_requirement").code(), Some(89));
    assert_eq!(fs::read(&manifest).expect("interim"), requirement("0.9"));

    let mut app = App::new();
    let err = crate::project::open_project(app.world_mut(), &root).expect_err("restored requirement");
    assert!(err.starts_with("upgrade_required"), "{err}");
    assert_eq!(fs::read(manifest).expect("restored"), requirement("0.8"));
    assert!(crate::project_upgrade::prompt(app.world()).is_some());
    assert!(!app.world().contains_resource::<crate::agent_ext::EditorProject>());
    assert!(
        !app.world()
            .contains_resource::<crate::guarded_save::ProjectSession>()
    );
}

#[test]
fn interrupted_manifest_rename_keeps_previous_project_loadable() {
    let root = fixture();
    let (mut app, _) = open(&root);
    save(&mut app, LEVEL).expect("first save");
    drop(app);
    let bytes = fs::read(root.join(LEVEL)).expect("last good");
    let status = child(&root, "interrupt");
    assert_eq!(
        status.code(),
        Some(89),
        "stopped between temp sync and manifest rename"
    );
    let (mut app, _) = open(&root);
    crate::level_io::open_level_file(app.world_mut(), &root.join(LEVEL)).expect("last level loads");
    assert_eq!(fs::read(root.join(LEVEL)).expect("restored level"), bytes);
    assert!(!root.join("assets/aborted.level.ron").exists());
    assert_eq!(
        call(&mut app, "editor.project_lock", json!({})).expect("lock")["revision"],
        1
    );
    assert_eq!(save(&mut app, LEVEL).expect("next save")["revision"], 2);
}

#[test]
fn other_user_lock_opens_read_only_and_refuses_write() {
    let root = fixture();
    let dir = root.join(".regia/guarded");
    fs::create_dir_all(&dir).expect("metadata");
    fs::write(
        dir.join("owner.project-lock.ron"),
        "(format_version:1,user:\"artist-b\",host:\"other-machine\",pid:31)",
    )
    .expect("foreign owner");
    let before = tree(&root);
    let (mut app, warning) = open(&root);
    assert!(
        warning.unwrap_or_default().contains("artist-b"),
        "open names holder"
    );
    let state = call(&mut app, "editor.project_lock", json!({})).expect("query lock");
    assert_eq!(state["read_only"], true);
    assert_eq!(state["holder"]["user"], "artist-b");
    let err = save(&mut app, "new/should-not-exist.level.ron").expect_err("read-only");
    assert_eq!(err.data.expect("code")["code"], "project_read_only");
    assert_eq!(tree(&root), before);
    assert!(!root.join("new").exists());
}

#[test]
fn dead_local_holder_is_reclaimed_with_notice() {
    let root = fixture();
    assert_eq!(child(&root, "abandon").code(), Some(88));
    let (mut app, warning) = open(&root);
    assert!(
        warning.unwrap_or_default().contains("stale"),
        "stale takeover notice"
    );
    let state = call(&mut app, "editor.project_lock", json!({})).expect("lock");
    assert_eq!(state["read_only"], false);
    save(&mut app, LEVEL).expect("new writer");
}

#[test]
fn agent_reports_revision_and_live_holder() {
    let root = fixture();
    let (mut writer, _) = open(&root);
    assert_eq!(save(&mut writer, LEVEL).expect("agent save")["revision"], 1);
    let (mut reader, _) = open(&root);
    let state = call(&mut reader, "editor.project_lock", json!({})).expect("lock");
    assert_eq!(state["revision"], 1);
    assert_eq!(state["holder"]["pid"], std::process::id());
    assert_eq!(state["read_only"], true);
    let before = tree(&root);
    assert!(call(&mut reader, "editor.save_all", json!({})).is_err());
    assert_eq!(tree(&root), before);
    drop(reader);
    assert_eq!(
        save(&mut writer, LEVEL).expect("writer retains ownership")["revision"],
        2
    );
}

fn dispatch(app: &mut App, method: &str, params: Value) -> Result<Value, RpcError> {
    match regia_agent::call_local(app.world_mut(), method, params, Some("guarded-save-test")) {
        regia_agent::LocalReply::Done(result) => result,
        regia_agent::LocalReply::Pending(_) => panic!("{method} must reply before the next frame"),
    }
}

fn protocol_app(root: &Path) -> App {
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<regia_app::prelude::Time>();
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    app.insert_resource(regia_agent::AgentPermissions::default());
    crate::agent_ext::install(app.world_mut());
    crate::project::set_recent_file_for_tests(root.with_extension("recent").join("projects"));
    dispatch(&mut app, "editor.open_project", json!({"path":root})).expect("dispatch project open");
    app
}

#[test]
fn dispatch_checks_lock_and_conflict_before_mutating() {
    let root = fixture();
    let mut writer = protocol_app(&root);
    let state = dispatch(&mut writer, "editor.project_lock", json!({})).expect("owner");
    assert_eq!(state["read_only"], false);
    let saved =
        dispatch(&mut writer, "editor.save_level", json!({"path":LEVEL})).expect("save through dispatcher");
    assert_eq!(saved["revision"], 1);
    let settings = dispatch(
        &mut writer,
        "editor.project_settings_set",
        json!({"project":{"name":"Saved project"}}),
    )
    .expect("settings save");
    assert_eq!(settings["revision"], 2);
    let manifest: Manifest =
        ron::de::from_bytes(&fs::read(root.join(MANIFEST)).expect("manifest")).expect("valid manifest");
    assert_eq!(
        manifest.files["Regia.toml"],
        blake3::hash(&fs::read(root.join("Regia.toml")).expect("settings"))
            .to_hex()
            .as_str()
    );
    let mut reader = protocol_app(&root);
    let before = tree(&root);
    for (method, params) in [
        ("editor.save_all", json!({})),
        ("editor.create_script", json!({"name":"Blocked"})),
        ("editor.save_level", json!({"path":"new/blocked.level.ron"})),
    ] {
        assert_eq!(
            dispatch(&mut reader, method, params)
                .expect_err("lock")
                .data
                .expect("lock detail")["code"],
            "project_read_only"
        );
    }
    assert_eq!(
        dispatch(&mut reader, "editor.project_lock", json!({})).expect("reader")["holder"],
        state["holder"]
    );
    assert_eq!(tree(&root), before);
    let settings = dispatch(
        &mut writer,
        "editor.project_settings_set",
        json!({"project":{"name":"Writer with an open reader"}}),
    )
    .expect("the owning world may save while another world reads the same project");
    assert_eq!(settings["revision"], 3);
    fs::write(root.join(MANIFEST), "(format_version:1,revision:7,files:{})").expect("competing write");
    let before = tree(&root);
    let err = dispatch(&mut writer, "editor.save_level", json!({"path":LEVEL})).expect_err("conflict");
    assert_eq!(err.data.expect("conflict")["code"], "project_revision_conflict");
    assert_eq!(tree(&root), before);
    let dest = root.with_file_name("agent-copy");
    let copied =
        dispatch(&mut writer, "editor.save_project_as", json!({"dest":dest})).expect("copy edited level");
    assert_eq!(copied["revision"], 1);
    assert!(dest.join(LEVEL).is_file());
    assert_eq!(tree(&root), before);
}

#[test]
fn conflicting_session_can_save_edited_bytes_in_a_fresh_project() {
    use crate::guarded_save::ProjectSession;
    let root = fixture();
    let session = ProjectSession::open(&root).expect("session");
    let changes = BTreeMap::from([(LEVEL.into(), Some(b"unsaved edits".to_vec()))]);
    fs::write(root.join(MANIFEST), "(format_version:1,revision:6,files:{})").expect("conflict");
    let before = tree(&root);
    assert_eq!(
        session.save(&changes).expect_err("refusal").code(),
        "project_revision_conflict"
    );
    let copy = root.with_file_name("copy");
    assert_eq!(session.save_as(&copy, &changes).expect("save as"), 1);
    assert_eq!(fs::read(copy.join(LEVEL)).expect("new content"), b"unsaved edits");
    assert_eq!(tree(&root), before);
    let copied = ProjectSession::open(&copy).expect("open copy");
    assert_eq!(copied.check_revision().expect("copied revision"), 1);
    assert!(session.save_as(&copy, &changes).is_err());
    assert!(session.save_as(&root.join("new").join("bad"), &changes).is_err());
    assert_eq!(tree(&root), before);
}

#[test]
fn aliasing_payloads_refused_before_transaction_start() {
    let root = fixture();
    let session = crate::guarded_save::ProjectSession::open(&root).expect("session");
    let before = tree(&root);
    for names in [
        ["maps/level", "Maps/LEVEL"],
        ["maps", "maps/level"],
        [".regia/guarded/open.lease", "valid"],
    ] {
        let changes = names
            .into_iter()
            .map(|name| (name.into(), Some(vec![2])))
            .collect();
        assert!(session.save(&changes).is_err());
        assert_eq!(tree(&root), before);
    }
}

#[test]
fn recovery_repairs_compound_creation_replacement_and_deletion() {
    let root = fixture();
    let files = BTreeMap::from([
        ("assets/edited.txt".to_owned(), Some(b"previous bytes".to_vec())),
        ("assets/deleted.txt".to_owned(), Some(b"restore me".to_vec())),
    ]);
    {
        let session = crate::guarded_save::ProjectSession::open(&root).expect("open");
        assert_eq!(session.save(&files).expect("first save"), 1);
    }
    let old = tree(&root.join("assets"));
    let checkpoints = tree(&root.join(".regia/guarded/checkpoints"));
    assert_eq!(child(&root, "interrupt_bundle").code(), Some(89));
    assert_ne!(tree(&root.join("assets")), old);
    let session = crate::guarded_save::ProjectSession::open(&root).expect("recover");
    assert_eq!(session.revision(), 1);
    assert_eq!(tree(&root.join("assets")), old);
    assert_eq!(tree(&root.join(".regia/guarded/checkpoints")), checkpoints);
}

#[test]
fn recovery_completes_published_checkpoint_once() {
    let root = fixture();
    let (mut app, _) = open(&root);
    save(&mut app, LEVEL).expect("first revision");
    drop(app);
    let history = tree(&root.join(".regia/guarded/checkpoints"));
    assert_eq!(child(&root, "published").code(), Some(90));
    assert_eq!(tree(&root.join(".regia/guarded/checkpoints")), history);
    let head = fs::read(root.join(MANIFEST)).expect("published head");
    let (mut app, _) = open(&root);
    crate::level_io::open_level_file(app.world_mut(), &root.join("assets/published.level.ron"))
        .expect("published level opens");
    assert_eq!(
        fs::read(root.join(".regia/guarded/checkpoints/00000000000000000002.project-save.ron"))
            .expect("recovered checkpoint"),
        head
    );
    for (file, bytes) in history {
        assert_eq!(fs::read(file).expect("old checkpoint"), bytes);
    }
    assert!(!root.join(".regia/guarded/pending.project-undo.ron").exists());
    assert_eq!(save(&mut app, LEVEL).expect("next save")["revision"], 3);
}

#[test]
fn simultaneous_first_opens_choose_one_writer() {
    let root = fixture();
    let barrier = std::sync::Barrier::new(2);
    let results = std::thread::scope(|threads| {
        let open_together = || {
            barrier.wait();
            let session = crate::guarded_save::ProjectSession::open(&root);
            barrier.wait();
            let session = session.expect("open concurrent session");
            let result = session
                .save(&BTreeMap::from([(LEVEL.to_owned(), Some(vec![3]))]))
                .map_err(|error| error.code());
            (session.holder().clone(), result)
        };
        let other = threads.spawn(open_together);
        let ours = open_together();
        [ours, other.join().expect("second opener")]
    });
    assert_eq!(results[0].0, results[1].0);
    assert_eq!(results.iter().filter(|(_, result)| *result == Ok(1)).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|(_, result)| *result == Err("project_read_only"))
            .count(),
        1
    );
}

#[test]
fn directory_level_and_tilemap_publish_together_after_staging_succeeds() {
    use crate::mode2d::{Mode2d, TileDocument};
    use regia_2d::tilemap::{TILEMAP_FORMAT_VERSION, TileMapAsset};
    use regia_scene::prelude::{EntityGuid, LevelMember, Name, Transform};

    let root = fixture();
    let (mut app, _) = open(&root);
    let world = app.world_mut();
    let open = world.resource::<crate::level_io::OpenLevel>().clone();
    world.spawn((
        Name::new("Lamp"),
        Transform::default(),
        LevelMember::from_level(open.id),
        EntityGuid(regia_core::id::Guid::from_u128(17)),
    ));
    let map = TileMapAsset::from_ron(&format!(
        "(version:{TILEMAP_FORMAT_VERSION},width:1,height:1,tile_width:1,tile_height:1,tilesets:[],layers:[])"
    ))
    .expect("map");
    let tile = "assets/floor.tilemap.ron";
    world.get_resource_or_insert_with(Mode2d::default).doc = Some(TileDocument {
        path: root.join("assets/floor.bad"),
        dirty: true,
        images: Vec::new(),
        map,
    });
    let level = "assets/room.level.d";
    let before = tree(&root);
    save(&mut app, level).expect_err("invalid sidecar refuses the whole level");
    assert_eq!(tree(&root), before);
    let mut mode = app.world_mut().resource_mut::<Mode2d>();
    let doc = mode.doc.as_mut().expect("tile document");
    assert!(doc.dirty);
    doc.path = root.join("removed/floor.tilemap.ron");
    save(&mut app, level).expect_err("a missing tile map folder refuses the compound save");
    assert_eq!(tree(&root), before);
    let mut mode = app.world_mut().resource_mut::<Mode2d>();
    let doc = mode.doc.as_mut().expect("tile document");
    assert!(doc.dirty);
    doc.path = root.join(tile);
    assert_eq!(save(&mut app, level).expect("compound save")["revision"], 1);
    assert!(
        !app.world()
            .resource::<Mode2d>()
            .doc
            .as_ref()
            .expect("tile document")
            .dirty
    );
    let snapshot: Manifest =
        ron::de::from_bytes(&fs::read(root.join(MANIFEST)).expect("manifest")).expect("valid manifest");
    assert!(snapshot.files.contains_key(tile));
    assert!(snapshot.files.contains_key("assets/room.level.d/level.ron"));
    assert!(snapshot.files.keys().any(|key| key.ends_with(".entity.ron")));
    for (key, digest) in snapshot.files {
        let bytes = fs::read(root.join(key)).expect("authored file");
        assert_eq!(blake3::hash(&bytes).to_hex().as_str(), digest);
        assert_eq!(
            fs::read(root.join(".regia/guarded/objects").join(digest)).expect("checkpoint object"),
            bytes
        );
    }
}

#[test]
fn legacy_writer_blocks_both_upgrade_paths() {
    let root = fixture();
    fs::rename(root.join("Regia.toml"), root.join("Ferrite.toml")).expect("legacy manifest");
    let writer = crate::guarded_save::ProjectSession::open(&root).expect("writer");
    assert!(root.join(".ferrite/guarded/writer.lease").is_file());
    let before = tree(&root);
    let mut app = App::new();
    let err = crate::project_upgrade::confirm(app.world_mut(), &root, true).expect_err("live writer");
    assert!(err.starts_with("project_read_only"), "{err}");
    assert_eq!(tree(&root), before);
    let err = crate::project_upgrade::apply_in_background(&root, true).expect_err("live writer");
    assert!(err.starts_with("project_read_only"), "{err}");
    assert_eq!(tree(&root), before);
    assert!(!root.join(".regia").exists());
    writer.check_revision().expect("still held");
}

#[test]
fn legacy_project_keeps_its_lease_and_history_when_modern_cache_appears() {
    use crate::guarded_save::ProjectSession;
    let root = fixture();
    fs::rename(root.join("Regia.toml"), root.join("Ferrite.toml")).expect("legacy manifest");
    let owner = ProjectSession::open(&root).expect("legacy open");
    let changes = BTreeMap::from([(LEVEL.to_owned(), Some(b"legacy level".to_vec()))]);
    assert_eq!(owner.save(&changes).expect("first save"), 1);
    let checkpoint = root.join(".ferrite/guarded/checkpoints/00000000000000000001.project-save.ron");
    let before = fs::read(&checkpoint).expect("legacy checkpoint");
    fs::create_dir(root.join(".regia")).expect("independent cache");
    let reader = ProjectSession::open(&root).expect("reader");
    assert!(reader.read_only());
    assert_eq!(reader.revision(), 1);
    assert_eq!(owner.save(&changes).expect("second save"), 2);
    assert_eq!(fs::read(checkpoint).expect("original checkpoint"), before);
    assert!(!root.join(".regia/guarded").exists());
}

#[test]
fn occupied_next_checkpoint_returns_a_named_error_and_preserves_history() {
    let root = fixture();
    let (mut app, _) = open(&root);
    save(&mut app, LEVEL).expect("first save");
    let later = root.join(".regia/guarded/checkpoints/00000000000000000002.project-save.ron");
    fs::write(later, "existing checkpoint").expect("preexisting history");
    let before = tree(&root);
    let err = save(&mut app, LEVEL).expect_err("occupied checkpoint");
    assert_eq!(err.data.expect("error details")["code"], "project_save_failed");
    assert!(err.message.contains("checkpoint"));
    assert_eq!(tree(&root), before);
}

#[test]
fn held_os_lease_wins_over_a_dead_looking_pid() {
    use crate::guarded_save::ProjectSession;
    let original = fixture();
    let abandoned = fixture();
    assert_eq!(child(&abandoned, "abandon").code(), Some(88));
    let metadata = ".regia/guarded/owner.project-lock.ron";
    let _writer = ProjectSession::open(&original).expect("writer lease");
    fs::copy(abandoned.join(metadata), original.join(metadata)).expect("holder outside this PID namespace");
    let before = tree(&original);
    let reader = ProjectSession::open(&original).expect("reader");
    assert!(reader.read_only());
    assert_eq!(
        reader.save(&BTreeMap::new()).expect_err("live lease").code(),
        "project_read_only"
    );
    assert_eq!(tree(&original), before);
}

#[test]
fn per_user_recents_under_the_project_do_not_create_authored_revisions() {
    let root = fixture();
    let prefs = root.join("config/user/recent_projects.txt");
    crate::project::set_recent_file_for_tests(prefs.clone());
    let mut writer = App::new();
    crate::project::open_project(writer.world_mut(), &root).expect("writer open");
    assert!(prefs.is_file());
    assert!(!root.join(MANIFEST).exists());
    let before = tree(&root);
    let mut reader = App::new();
    crate::project::open_project(reader.world_mut(), &root).expect("reader open");
    assert!(crate::guarded_save::is_read_only(reader.world()));
    assert_eq!(tree(&root), before);
}
