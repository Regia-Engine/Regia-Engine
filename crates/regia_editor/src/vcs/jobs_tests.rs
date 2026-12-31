// SPDX-License-Identifier: MPL-2.0
//! KI-ED-061 and KI-ED-062: lock and unlock leave the caller, a direct write refuses a foreign
//! lock, and fetch, pull and push run as jobs.

use std::path::Path;
use std::sync::atomic::Ordering;

use regia_ecs::prelude::*;
use serde_json::json;

use super::locks::{
    LfsReply, LfsScript, LockOp, LockSupport, VcsLocks, apply as apply_locks, cancel_lock_jobs,
    finish_lock_jobs, install_lfs_script, lock_busy_label,
};
use super::panel::{Op, VcsPanel, apply as apply_panel};
use super::remote::{self, FakeRemote, RemoteKind, VcsRemote, install_fake};
use super::tests::{fixture, git, world_at, write};

fn job_status(world: &mut World, id: &str) -> serde_json::Value {
    regia_agent::jobs::job_status(world, &json!({ "job": id }), &mut |_world, _method, _params| {
        Ok(json!({}))
    })
    .expect("job status")
}

/// The worker's thread is not the caller's. A delayed reply can refuse or cancel without
/// updating the cache, and a lock reply is applied only when the job is still running.
#[test]
fn kib_editor_vcs_jobs_lock_offthread_delay_refuse_and_cancel() {
    let mut world = World::new();
    let (script, gate) = LfsScript::pair();
    install_lfs_script(&mut world, script);
    {
        let mut locks = world.resource_mut::<VcsLocks>();
        locks.support = LockSupport::Available;
        locks.rules.add_text("*.bin lockable\n", "");
    }

    world
        .resource_mut::<VcsLocks>()
        .pending
        .push(LockOp::Lock(vec!["a.bin".into()]));
    apply_locks(&mut world);
    let worker = gate.entered.recv().expect("worker entered");
    assert_ne!(
        worker,
        std::thread::current().id(),
        "git lfs lock must not run on the caller"
    );
    assert!(world.resource::<VcsLocks>().lock_of("a.bin").is_none());
    assert_eq!(lock_busy_label(&world).as_deref(), Some("Locking..."));
    assert_eq!(
        world.resource::<VcsLocks>().notice,
        Some((false, "Locking...".to_string()))
    );
    gate.replies
        .send(LfsReply::Refuse {
            code: "lfs_failed",
            message: "the server refused the lock".into(),
        })
        .expect("reply");
    finish_lock_jobs(&mut world);
    assert!(!gate.applied.load(Ordering::Acquire));
    assert!(world.resource::<VcsLocks>().lock_of("a.bin").is_none());
    let notice = world.resource::<VcsLocks>().notice.clone().expect("notice");
    assert!(notice.0 && notice.1.contains("lfs_failed"), "{notice:?}");

    world
        .resource_mut::<VcsLocks>()
        .pending
        .push(LockOp::Lock(vec!["a.bin".into()]));
    apply_locks(&mut world);
    let _worker = gate.entered.recv().expect("worker entered");
    cancel_lock_jobs(&mut world);
    gate.replies
        .send(LfsReply::Lock {
            id: "1".into(),
            owner: "Fixture".into(),
        })
        .expect("reply");
    finish_lock_jobs(&mut world);
    assert!(
        !gate.applied.load(Ordering::Acquire),
        "a cancel does not apply the lock"
    );
    assert!(world.resource::<VcsLocks>().lock_of("a.bin").is_none());

    world
        .resource_mut::<VcsLocks>()
        .pending
        .push(LockOp::Lock(vec!["a.bin".into()]));
    apply_locks(&mut world);
    let _worker = gate.entered.recv().expect("worker entered");
    gate.replies
        .send(LfsReply::Lock {
            id: "2".into(),
            owner: "Fixture".into(),
        })
        .expect("reply");
    finish_lock_jobs(&mut world);
    assert!(gate.applied.load(Ordering::Acquire));
    assert!(
        world
            .resource::<VcsLocks>()
            .lock_of("a.bin")
            .is_some_and(|lock| lock.mine)
    );
    assert_eq!(
        world.resource::<VcsLocks>().notice,
        Some((false, "Locked 1 file(s)".to_string()))
    );
}

/// `write_direct` refuses a path someone else locks and leaves the bytes in place.
#[test]
fn kib_editor_vcs_jobs_direct_write_refuses_a_foreign_lock() {
    let root = regia_test_utils::unique_temp_dir("kib_editor_vcs_jobs_direct");
    let file = root.join("assets/note.txt");
    std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
    std::fs::write(&file, b"old").expect("seed");
    let mut locked = std::collections::BTreeMap::new();
    locked.insert("assets/note.txt".to_string(), "Jane".to_string());
    crate::atomic_write::set_locked_by_others(&root, locked);
    let error = crate::atomic_write::write_direct(&file, b"new").expect_err("refused");
    assert!(error.contains("locked_by_other"), "{error}");
    assert!(error.contains("Jane"), "{error}");
    assert_eq!(std::fs::read(&file).expect("bytes"), b"old");
    crate::atomic_write::set_locked_by_others(&root, std::collections::BTreeMap::new());
    crate::atomic_write::write_direct(&file, b"new").expect("unlocked write");
    assert_eq!(std::fs::read(&file).expect("bytes"), b"new");
}

/// Calls an asset method of the agent surface.
fn asset_method(
    world: &mut World,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, regia_agent::protocol::RpcError> {
    let (_, handler) = crate::asset_ops_agent::methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .expect("method exists");
    handler(world, &params)
}

/// Publishes locks of someone else on `paths` in the project at `root`.
fn lock_for_jane(root: &Path, paths: &[&str]) {
    crate::atomic_write::set_locked_by_others(
        root,
        paths
            .iter()
            .map(|p| ((*p).to_string(), "Jane".to_string()))
            .collect(),
    );
}

/// Every way to delete an asset refuses a file someone else locks, and a folder that holds one,
/// before anything is touched. A name that only starts like the locked one is deleted.
#[test]
fn kib_editor_vcs_jobs_delete_refuses_a_foreign_lock() {
    type Delete = Box<dyn FnMut(&Path) -> Result<(), String>>;
    let deletes: [(&str, Delete); 7] = [
        (
            "Delete",
            Box::new(|root| {
                crate::content::delete_asset(root, "assets/props/crate.txt").map_err(|e| e.join("; "))
            }),
        ),
        (
            "Delete anyway",
            Box::new(|root| crate::content::delete_asset_force(root, "assets/props/crate.txt")),
        ),
        (
            "Delete of the folder",
            Box::new(|root| crate::content::delete_asset(root, "assets/props").map_err(|e| e.join("; "))),
        ),
        (
            "Delete anyway of the folder",
            Box::new(|root| crate::content::delete_asset_force(root, "assets/props")),
        ),
        (
            "Delete and replace",
            Box::new(|root| {
                crate::content_actions::delete_with_replace(
                    &mut world_at(root),
                    root,
                    "assets/props/crate.txt",
                    "assets/props/barrel.txt",
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }),
        ),
        (
            "editor.delete_asset",
            Box::new(|root| {
                let params = json!({ "path": "assets/props/crate.txt", "confirm": true });
                match asset_method(&mut world_at(root), "editor.delete_asset", params) {
                    Ok(_) => Ok(()),
                    Err(error) => Err(format!("{:?}", error.data)),
                }
            }),
        ),
        (
            "editor.delete_asset without confirm",
            Box::new(|root| {
                let params = json!({ "path": "assets/props/crate.txt" });
                match asset_method(&mut world_at(root), "editor.delete_asset", params) {
                    Ok(_) => Ok(()),
                    Err(error) => Err(format!("{:?}", error.data)),
                }
            }),
        ),
    ];
    let mut wrong = Vec::new();
    for (name, mut delete) in deletes {
        let root = regia_test_utils::unique_temp_dir("kib_editor_vcs_jobs_delete");
        for file in ["crate.txt", "crate.txt.meta", "barrel.txt"] {
            write(&root.join("assets/props"), file, file.as_bytes());
        }
        let before = tree(&root);
        lock_for_jane(&root, &["assets/props/crate.txt"]);
        let result = delete(&root);
        lock_for_jane(&root, &[]);
        match result {
            Err(error) if error.contains("locked_by_other") => {}
            other => wrong.push(format!("{name}: {other:?}")),
        }
        if tree(&root) != before {
            wrong.push(format!("{name}: the project changed"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    let root = regia_test_utils::unique_temp_dir("kib_editor_vcs_jobs_delete_other");
    write(&root, "assets/props/crate.txt", b"locked");
    write(&root, "assets/props2/crate.txt", b"free");
    write(&root, "assets/props.txt", b"free");
    lock_for_jane(&root, &["assets/props/crate.txt"]);
    crate::content::delete_asset_force(&root, "assets/props2").expect("another folder");
    crate::content::delete_asset_force(&root, "assets/props.txt").expect("another file");
    lock_for_jane(&root, &[]);
    crate::content::delete_asset_force(&root, "assets/props").expect("the lock is gone");
}

/// Converting a level folder to another layout deletes or renames its entity files, so a lock of
/// someone else on one of them refuses the conversion before anything is touched.
#[test]
fn kib_editor_vcs_jobs_level_conversion_keeps_a_foreign_locked_entity_file() {
    use crate::level_storage::{LevelStorageMode, convert_level_storage};
    let root = regia_test_utils::unique_temp_dir("kib_editor_vcs_jobs_convert");
    let level = format!(
        r#"SceneFile(format_version: {v}, entities: [(guid: "5a00000a-0000-4000-8000-00000000000a", components: {{}})], resources: {{}})"#,
        v = regia_scene::format::SCENE_FORMAT_VERSION
    );
    write(&root, "assets/town.level.ron", level.as_bytes());
    let mut world = world_at(&root);
    let mut convert = |mode| convert_level_storage(&mut world, Some("assets/town.level.d"), mode, false);
    convert(LevelStorageMode::DirGuid).expect("a level folder");
    let before = tree(&root);
    let entity = before
        .iter()
        .map(|(path, _)| path.strip_prefix(&root).expect("in the project"))
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .find(|path| path.ends_with(".entity.ron"))
        .expect("an entity file");

    let mut wrong = Vec::new();
    lock_for_jane(&root, &[&entity]);
    for mode in [LevelStorageMode::File, LevelStorageMode::DirReadable] {
        let result = convert(mode);
        if !matches!(&result, Err(error) if error.code == "locked_by_other") {
            wrong.push(format!("to {}: {result:?}", mode.as_str()));
        }
        if tree(&root) != before {
            wrong.push(format!("to {}: the project changed", mode.as_str()));
            break;
        }
    }
    lock_for_jane(&root, &[]);
    assert!(wrong.is_empty(), "{wrong:#?}");

    convert(LevelStorageMode::File).expect("the lock is gone");
    assert!(root.join("assets/town.level.ron").is_file());
    assert!(!root.join("assets/town.level.d").exists());
}

/// An undo that takes back a created file leaves it when someone else locks it by now, and works
/// again once the lock is gone.
#[test]
fn kib_editor_vcs_jobs_undo_keeps_a_foreign_locked_file() {
    use crate::command::{EditorCommand, UndoStack, undo_world};
    let mut wrong = Vec::new();

    let root = regia_test_utils::unique_temp_dir("kib_editor_vcs_jobs_undo_tags");
    let rel = "assets/config/tags.ron";
    let file = root.join(rel);
    write(&root, rel, b"mine");
    let mut world = world_at(&root);
    let mut created = crate::tag_manager::command::TagFileEdit::new(
        "Create a tag table",
        vec![crate::tag_manager::model::FileChange {
            file: rel.into(),
            path: file.clone(),
            before: None,
            after: Some("mine".into()),
        }],
    );
    lock_for_jane(&root, &[rel]);
    created.revert(&mut world);
    if !file.is_file() {
        wrong.push("a tag table edit removed the locked file");
    }
    lock_for_jane(&root, &[]);
    created.revert(&mut world);
    assert!(!file.exists(), "the undo works once the lock is gone");

    let root = regia_test_utils::unique_temp_dir("kib_editor_vcs_jobs_undo_copy");
    write(&root, "assets/crate.txt", b"crate");
    let mut world = world_at(&root);
    world.insert_resource(UndoStack::new());
    let copies = crate::content_copy::duplicate_assets(&mut world, &root, &["assets/crate.txt".into()])
        .expect("duplicate");
    let copy = copies.rows[0].to.clone().expect("the copy's path");
    assert!(root.join(&copy).is_file(), "{copy}");
    lock_for_jane(&root, &[&copy]);
    assert!(undo_world(&mut world), "one step to undo");
    if !root.join(&copy).is_file() {
        wrong.push("a duplicate's undo removed the locked file");
    }
    lock_for_jane(&root, &[]);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Fetch, pull and push share the job service. A dirty pull is refused, progress matches
/// `agent.job_status`, and a cancel writes nothing.
#[test]
fn kib_editor_vcs_jobs_fetch_pull_push_fake_remote() {
    let dir = regia_test_utils::unique_temp_dir("kib_editor_vcs_jobs_remote");
    let file = dir.join("note.txt");
    std::fs::write(&file, b"old").expect("seed");
    let (fake, gate) = FakeRemote::pair();
    let mut world = World::new();
    world.insert_resource(VcsPanel::default());
    install_fake(&mut world, fake);
    {
        let mut control = gate.control.lock().expect("control");
        control.dirty_conflict = true;
        control.write = Some((file.clone(), b"new".to_vec()));
    }

    let id = remote::start(&mut world, RemoteKind::Pull).expect("pull");
    let worker = gate.entered.recv().expect("worker entered");
    assert_ne!(worker, std::thread::current().id());
    let status = job_status(&mut world, &id);
    assert_eq!(status["state"], "running");
    assert_eq!(status["message"], "pulling");
    assert_eq!(world.resource::<VcsRemote>().line, "pulling");
    let busy = remote::start(&mut world, RemoteKind::Push).expect_err("second job");
    assert_eq!(busy.code, "remote_busy");
    gate.release.send(()).expect("release");
    remote::finish(&mut world);
    assert_eq!(std::fs::read(&file).expect("bytes"), b"old");
    assert!(!gate.applied.load(Ordering::Acquire));
    let status = job_status(&mut world, &id);
    assert_eq!(status["state"], "failed");
    assert_eq!(status["message"], world.resource::<VcsRemote>().line);
    assert_eq!(status["message"], "pulling");
    assert_eq!(status["error"]["reason"], "dirty_conflict");
    let notice = world.resource::<VcsPanel>().notice.clone().expect("notice");
    assert!(notice.0);
    assert_eq!(status["error"]["message"], notice.1);
    assert_eq!(
        world.resource::<VcsRemote>().error_code.as_deref(),
        Some("dirty_conflict")
    );

    {
        let mut control = gate.control.lock().expect("control");
        control.write = None;
        control.fail = None;
    }
    let mut panel = world.remove_resource::<VcsPanel>().unwrap_or_default();
    panel.pending.push(Op::Fetch);
    apply_panel(&mut world, &mut panel);
    let fetch_id = world.resource::<VcsRemote>().job_id.clone().expect("job");
    assert!(
        panel
            .notice
            .as_ref()
            .is_some_and(|(_, text)| text.contains(&fetch_id)),
        "{:?}",
        panel.notice
    );
    world.insert_resource(panel);
    let _worker = gate.entered.recv().expect("fetch entered");
    gate.release.send(()).expect("release");
    remote::finish(&mut world);
    let status = job_status(&mut world, &fetch_id);
    assert_eq!(status["state"], "done");
    assert_eq!(status["message"], "done");
    assert_eq!(world.resource::<VcsRemote>().line, "done");
    assert!(gate.applied.load(Ordering::Acquire));

    gate.applied.store(false, Ordering::Release);
    {
        let mut control = gate.control.lock().expect("control");
        control.dirty_conflict = false;
        control.fail = Some(("push_rejected", "the remote rejected the push".into()));
    }
    let push_id = remote::start(&mut world, RemoteKind::Push).expect("push");
    let _worker = gate.entered.recv().expect("push entered");
    gate.release.send(()).expect("release");
    remote::finish(&mut world);
    let status = job_status(&mut world, &push_id);
    assert_eq!(status["state"], "failed");
    assert_eq!(status["message"], "pushing");
    assert_eq!(status["message"], world.resource::<VcsRemote>().line);
    assert_eq!(status["error"]["reason"], "push_rejected");
    let notice = world.resource::<VcsPanel>().notice.clone().expect("notice");
    assert_eq!(status["error"]["message"], notice.1);
    assert!(!gate.applied.load(Ordering::Acquire));
    assert_eq!(std::fs::read(&file).expect("bytes"), b"old");

    {
        let mut control = gate.control.lock().expect("control");
        control.fail = None;
        control.dirty_conflict = false;
        control.write = Some((file.clone(), b"new".to_vec()));
    }
    let pull_id = remote::start(&mut world, RemoteKind::Pull).expect("pull");
    let _worker = gate.entered.recv().expect("pull entered");
    remote::cancel(&mut world);
    gate.release.send(()).expect("release");
    remote::finish(&mut world);
    assert_eq!(std::fs::read(&file).expect("bytes"), b"old");
    assert!(!gate.applied.load(Ordering::Acquire));
    let status = job_status(&mut world, &pull_id);
    assert_eq!(status["state"], "cancelled");
    let notice = world.resource::<VcsPanel>().notice.clone().expect("notice");
    assert!(notice.0 && notice.1.contains("cancelled"), "{notice:?}");
    assert_eq!(
        world.resource::<VcsRemote>().error_code.as_deref(),
        Some("cancelled")
    );

    let pull_id = remote::start(&mut world, RemoteKind::Pull).expect("pull");
    let _worker = gate.entered.recv().expect("pull entered");
    gate.release.send(()).expect("release");
    remote::finish(&mut world);
    assert_eq!(std::fs::read(&file).expect("bytes"), b"new");
    assert!(gate.applied.load(Ordering::Acquire));
    let status = job_status(&mut world, &pull_id);
    assert_eq!(status["state"], "done");
    assert_eq!(status["message"], "done");
    assert_eq!(world.resource::<VcsRemote>().line, "done");
}

/// Every file under `dir` with its bytes, sorted by path.
fn tree(dir: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).expect("folder") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let bytes = std::fs::read(&path).expect("bytes");
                out.push((path, bytes));
            }
        }
    }
    out.sort();
    out
}

/// Each asset editor's own Save refuses a file someone else locks: the file keeps its bytes and no
/// other file appears. The same Save works once the lock is gone.
#[test]
fn kib_editor_vcs_jobs_editor_saves_refuse_a_foreign_lock() {
    type Save = Box<dyn FnMut(&Path, &Path) -> Result<(), String>>;
    let root = regia_test_utils::unique_temp_dir("kib_editor_vcs_jobs_saves");
    let manifest = "# a comment the settings writer drops\n[project]\nname = \"Lock Test\"\nid = \"com.example.lock_test\"\nversion = \"0.1.0\"\nbuild_number = 1\nengine = \"0.1\"\n";
    let material = regia_asset::MaterialAssetRon::default_standard()
        .to_ron_string()
        .expect("material text");
    let editors: [(&str, String, Save); 7] = [
        (
            "assets/ui/mine.theme.ron",
            "theirs".into(),
            Box::new(|_, path| {
                let mut panel = crate::theme_panel::ThemePanel::new();
                panel.new_child("mine", "regia-dark").map_err(|e| e.to_string())?;
                panel.save_to(path).map_err(|e| e.to_string())
            }),
        ),
        (
            "assets/ui/menu.ui.ron",
            "theirs".into(),
            Box::new(|_, path| {
                let mut designer = crate::ui_designer::UiDesigner::default();
                designer.new_document();
                let doc = designer.doc_mut().map_err(|e| e.to_string())?;
                doc.save(Some(path.to_path_buf()))
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }),
        ),
        (
            "assets/ui/fade.uianim.ron",
            "theirs".into(),
            Box::new(|_, path| {
                crate::ui_anim_doc::UiAnimDoc::new_document(Some(path.to_path_buf()))
                    .save(None)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }),
        ),
        (
            "assets/paint.material.ron",
            material,
            Box::new(|_, path| {
                let mut editor = crate::material_editor::MaterialEditorState::default();
                editor.open(path)?;
                editor.edit(|m| m.base.roughness = 0.35);
                editor.save()
            }),
        ),
        (
            "assets/roads/lane.corridor.ron",
            "theirs".into(),
            Box::new(|root, _| {
                crate::terrain_corridor::save_profile_to_project(
                    &world_at(root),
                    "assets/roads/lane.corridor.ron",
                    &regia_terrain::CorridorProfile::default(),
                )
                .map(|_| ())
            }),
        ),
        (
            "assets/loot.table.ron",
            "theirs".into(),
            Box::new(|_, path| {
                crate::data_panels::write_atomic(path, "ours", "table").map_err(|e| e.message)
            }),
        ),
        (
            "Regia.toml",
            manifest.into(),
            Box::new(|root, _| {
                let mut settings = crate::project_settings::ProjectSettingsState::default();
                settings.load(root)?;
                settings.save(root)
            }),
        ),
    ];
    for (rel, seed, _) in &editors {
        write(&root, rel, seed.as_bytes());
    }
    for (rel, seed, mut save) in editors {
        let path = root.join(rel);
        let before = tree(&root);
        let locked = std::collections::BTreeMap::from([(rel.to_string(), "Jane".to_string())]);
        crate::atomic_write::set_locked_by_others(&root, locked);
        let error = save(&root, &path).expect_err(rel);
        assert!(
            error.contains("locked_by_other") && error.contains("Jane"),
            "{rel}: {error}"
        );
        assert!(tree(&root) == before, "{rel}: a refused save changed the project");
        crate::atomic_write::set_locked_by_others(&root, std::collections::BTreeMap::new());
        save(&root, &path).unwrap_or_else(|e| panic!("{rel} without the lock: {e}"));
        assert_ne!(std::fs::read(&path).expect("bytes"), seed.as_bytes(), "{rel}");
    }
}

/// Runs one remote job to its end; answers its job status.
fn run_remote(world: &mut World, kind: RemoteKind) -> serde_json::Value {
    let id = remote::start(world, kind).expect("the job starts");
    remote::finish(world);
    let status = job_status(world, &id);
    let state = world.resource::<VcsRemote>();
    assert!(!state.busy);
    assert_eq!(status["message"], state.line, "window and job show one line");
    if status["state"] == "failed" {
        assert_eq!(status["error"]["reason"], json!(state.error_code), "{status}");
        assert_eq!(status["error"]["message"], json!(state.error_message), "{status}");
    }
    status
}

fn failure(status: &serde_json::Value) -> &str {
    assert_eq!(status["state"], "failed", "{status}");
    status["error"]["reason"].as_str().unwrap_or_default()
}

/// The jobs with the real git and a bare repository on disk as the server: the counts, a pull that
/// writes the work tree, a push that arrives, and each refusal with the files untouched.
#[test]
fn kib_editor_vcs_jobs_real_git_against_a_local_remote() {
    let server = regia_test_utils::TempDir::new("kib-vcs-server");
    git(&server, &["init", "-q", "--bare", "-b", "main"]);
    let url = server.to_path_buf().display().to_string();
    let local = fixture("kib-vcs-local");
    git(&local, &["remote", "add", "origin", &url]);
    git(&local, &["push", "-q", "-u", "origin", "main"]);
    // A second person's clone of the same server.
    let other = fixture("kib-vcs-other");
    git(&other, &["remote", "add", "origin", &url]);
    git(&other, &["fetch", "-q"]);
    git(&other, &["reset", "-q", "--hard", "origin/main"]);
    git(&other, &["branch", "-q", "--set-upstream-to=origin/main"]);
    let commit = |dir: &Path, rel: &str, text: &[u8]| {
        write(dir, rel, text);
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", rel]);
    };
    let head = |dir: &Path| git(dir, &["rev-parse", "main"]);
    let read = |rel: &str| std::fs::read(local.join(rel)).expect("bytes");
    let mut world = world_at(&local);
    world.insert_resource(VcsPanel::default());

    commit(&other, "assets/a.txt", b"theirs\n");
    git(&other, &["push", "-q"]);
    let status = run_remote(&mut world, RemoteKind::Fetch);
    assert_eq!(status["state"], "done", "{status}");
    {
        let state = world.resource::<VcsRemote>();
        assert_eq!(
            (state.upstream.as_str(), state.ahead, state.behind),
            ("origin/main", 0, 1)
        );
    }
    assert_eq!(
        read("assets/a.txt"),
        b"one\ntwo\n",
        "a fetch leaves the files alone"
    );

    write(&local, "assets/b.txt", b"unsaved work\n");
    let before = head(&local);
    let status = run_remote(&mut world, RemoteKind::Pull);
    assert_eq!(failure(&status), "dirty_conflict", "{status}");
    assert_eq!(head(&local), before);
    assert_eq!(read("assets/a.txt"), b"one\ntwo\n");
    assert_eq!(read("assets/b.txt"), b"unsaved work\n");
    write(&local, "assets/b.txt", b"bee\n");

    let status = run_remote(&mut world, RemoteKind::Pull);
    assert_eq!(status["state"], "done", "{status}");
    assert_eq!(read("assets/a.txt"), b"theirs\n");
    assert_eq!(world.resource::<VcsRemote>().behind, 0);

    commit(&local, "assets/b.txt", b"ours\n");
    let status = run_remote(&mut world, RemoteKind::Push);
    assert_eq!(status["state"], "done", "{status}");
    assert_eq!(head(&server), head(&local), "the server has the pushed commit");

    // Both sides commit: neither a push nor a fast-forward is possible.
    git(&other, &["pull", "-q", "--ff-only"]);
    commit(&other, "assets/a.txt", b"theirs again\n");
    git(&other, &["push", "-q"]);
    commit(&local, "assets/b.txt", b"ours again\n");
    let (ours, theirs) = (head(&local), head(&server));
    let status = run_remote(&mut world, RemoteKind::Push);
    assert_eq!(failure(&status), "push_rejected", "{status}");
    assert_eq!(head(&server), theirs);
    let status = run_remote(&mut world, RemoteKind::Pull);
    assert_eq!(failure(&status), "not_fast_forward", "{status}");
    assert_eq!(head(&local), ours);
    assert_eq!(read("assets/a.txt"), b"theirs\n");
    assert_eq!(read("assets/b.txt"), b"ours again\n");

    let missing = server.join("missing").display().to_string();
    git(&local, &["remote", "set-url", "origin", &missing]);
    let status = run_remote(&mut world, RemoteKind::Fetch);
    assert_eq!(
        failure(&status),
        "git_failed",
        "a wrong address is no sign-in problem: {status}"
    );
}

/// A cancel ends a git that waits for the server: the job ends `cancelled`, not after git's own
/// time, and the work tree stays.
#[cfg(unix)]
#[test]
fn kib_editor_vcs_jobs_cancel_ends_a_waiting_git() {
    use std::os::unix::fs::PermissionsExt as _;
    let local = fixture("kib-vcs-cancel");
    let tools = regia_test_utils::TempDir::new("kib-vcs-cancel-shim");
    let entered = tools.join("entered");
    let made = std::process::Command::new("mkfifo").arg(&entered).status();
    assert!(made.is_ok_and(|status| status.success()), "mkfifo");
    // A git whose fetch reports that it runs, then waits. Opening the pipe pairs it with the test.
    let shim = tools.join("git-shim");
    std::fs::write(
        &shim,
        "#!/bin/sh\nif [ \"$1\" = fetch ]; then\n  echo fetching > \"$(dirname \"$0\")/entered\"\n  exec sleep 60\nfi\nexec git \"$@\"\n",
    )
    .expect("shim");
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).expect("mode");
    let mut world = world_at(&local);
    world.insert_resource(VcsPanel::default());
    let mut prefs = crate::editor_prefs::EditorPreferences::default();
    prefs
        .set(
            super::GIT_COMMAND_PREF,
            &crate::editor_prefs::PrefValue::Text(shim.display().to_string()),
        )
        .expect("git preference");
    world.insert_resource(prefs);
    let before = (
        git(&local, &["rev-parse", "HEAD"]),
        std::fs::read(local.join("assets/a.txt")).expect("bytes"),
    );
    for kind in [RemoteKind::Fetch, RemoteKind::Pull] {
        let id = remote::start(&mut world, kind).expect("the job starts");
        assert_eq!(std::fs::read(&entered).expect("git runs"), b"fetching\n");
        assert_eq!(job_status(&mut world, &id)["state"], "running");
        let mut panel = world.remove_resource::<VcsPanel>().unwrap_or_default();
        panel.pending.push(Op::CancelRemote);
        apply_panel(&mut world, &mut panel);
        world.insert_resource(panel);
        remote::finish(&mut world);
        assert_eq!(job_status(&mut world, &id)["state"], "cancelled", "{kind:?}");
        let state = world.resource::<VcsRemote>();
        assert_eq!(state.error_code.as_deref(), Some("cancelled"));
        assert!(!state.busy);
    }
    let after = (
        git(&local, &["rev-parse", "HEAD"]),
        std::fs::read(local.join("assets/a.txt")).expect("bytes"),
    );
    assert_eq!(before, after);
}
