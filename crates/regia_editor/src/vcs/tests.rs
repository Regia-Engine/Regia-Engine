// SPDX-License-Identifier: MPL-2.0
//! Revision control: the porcelain parser, the git driver on temp repositories, the status
//! cache's poll counting, the agent methods (direct and over the dispatcher) and the panel's
//! keyboard path (ADR-7837).

use std::path::Path;
use std::process::Command;

use regia_agent::protocol::RpcError;
use regia_ecs::prelude::World;
use regia_test_utils::TempDir;
use serde_json::{Value, json};

use super::*;

/// Runs git in `dir` (the test's own setup steps; the code under test uses the driver).
pub(super) fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git runs (the build hosts have git)");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub(super) fn write(dir: &Path, rel: &str, text: &[u8]) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("dirs");
    }
    std::fs::write(path, text).expect("write");
}

/// A repository with `assets/a.txt`, `assets/b.txt` and `assets/c.bin` committed on `main`, its
/// own identity, no signing and no hooks (the user's global settings never reach the fixture).
pub(super) fn fixture(tag: &str) -> TempDir {
    let dir = TempDir::new(tag);
    git(&dir, &["init", "-q", "-b", "main"]);
    for (key, value) in [
        ("user.name", "Fixture Author"),
        ("user.email", "fixture@example.invalid"),
        ("commit.gpgsign", "false"),
        ("core.hooksPath", ".git/no-hooks"),
        ("core.autocrlf", "false"),
    ] {
        git(&dir, &["config", key, value]);
    }
    write(&dir, "assets/a.txt", b"one\ntwo\n");
    write(&dir, "assets/b.txt", b"bee\n");
    write(&dir, "assets/c.bin", &[0, 1, 2, 3, 0, 255]);
    // As the project templates do: `.regia/` is per-user editor state.
    write(&dir, ".gitignore", b"build/\n/.regia\n");
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "first"]);
    dir
}

pub(super) fn world_at(root: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    world
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    let (_, handler) = agent::methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .expect("method exists");
    handler(world, &params)
}

fn code(error: &RpcError) -> String {
    error
        .data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn state_of_file(status: &Value, path: &str) -> String {
    status["files"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|f| f["path"] == path)
        .map(|f| f["state"].as_str().unwrap_or_default().to_string())
        .unwrap_or_default()
}

#[test]
fn porcelain_v2_records_parse() {
    let bytes = b"# branch.oid 1234\0# branch.head main\0\
1 .M N... 100644 100644 100644 aaa bbb assets/a file.txt\0\
1 A. N... 000000 100644 100644 000 ccc assets/new.txt\0\
2 R. N... 100644 100644 100644 ddd ddd R100 assets/moved.txt\0assets/old.txt\0\
u UU N... 100644 100644 100644 100644 e1 e2 e3 assets/conflict.txt\0\
? assets/untracked.txt\0\
! build/\0";
    let status = git::parse_porcelain_v2(bytes);
    assert_eq!(status.branch.as_deref(), Some("main"));
    assert_eq!(status.head.as_deref(), Some("1234"));
    let states: Vec<(&str, RevisionState)> = status
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.state()))
        .collect();
    assert_eq!(
        states,
        vec![
            ("assets/a file.txt", RevisionState::Modified),
            ("assets/new.txt", RevisionState::Added),
            ("assets/moved.txt", RevisionState::Renamed),
            ("assets/conflict.txt", RevisionState::Conflicted),
            ("assets/untracked.txt", RevisionState::Untracked),
            ("build/", RevisionState::Ignored),
        ]
    );
    assert_eq!(status.files[2].orig_path.as_deref(), Some("assets/old.txt"));
    let detached = git::parse_porcelain_v2(b"# branch.oid (initial)\0# branch.head (detached)\0");
    assert!(detached.detached && detached.branch.is_none() && detached.head.is_none());
}

#[test]
fn ignored_directories_badge_what_is_inside() {
    let mut status = git::parse_porcelain_v2(b"! build/\0? assets/new.txt\0");
    status.files.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(status.state_of("build/out/x.bin"), Some(RevisionState::Ignored));
    assert_eq!(status.state_of("assets/new.txt"), Some(RevisionState::Untracked));
    assert_eq!(status.state_of("assets/other.txt"), None);
}

#[test]
fn project_paths_are_checked() {
    assert_eq!(
        git::clean_project_path("assets\\a.txt").as_deref(),
        Ok("assets/a.txt")
    );
    assert_eq!(
        git::clean_project_path("./assets/a.txt").as_deref(),
        Ok("assets/a.txt")
    );
    for bad in [
        "",
        "../outside",
        "assets/../../x",
        "/etc/passwd",
        "-rf",
        "--force",
    ] {
        assert_eq!(
            git::clean_project_path(bad).map_err(|e| e.code),
            Err("invalid_path"),
            "{bad:?}"
        );
    }
}

/// Acceptance: modify, add and delete files; the lists show them.
#[test]
fn status_lists_modified_added_deleted_and_untracked_files() {
    let repo = fixture("vcs-status-lists");
    write(&repo, "assets/a.txt", b"one\ntwo\nthree\n");
    std::fs::remove_file(repo.join("assets/b.txt")).expect("delete b");
    write(&repo, "assets/new.txt", b"new\n");
    write(&repo, "assets/staged.txt", b"staged\n");
    write(&repo, "build/out.bin", b"ignored");
    git(&repo, &["add", "assets/staged.txt"]);
    let mut world = world_at(&repo);
    let status = call(&mut world, "editor.vcs_status", json!({})).expect("status");
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(status["branch"], "main");
    assert_eq!(state_of_file(&status, "assets/a.txt"), "modified");
    assert_eq!(state_of_file(&status, "assets/b.txt"), "deleted");
    assert_eq!(state_of_file(&status, "assets/new.txt"), "untracked");
    assert_eq!(state_of_file(&status, "assets/staged.txt"), "added");
    assert_eq!(state_of_file(&status, "build/"), "ignored");
    assert_eq!(status["staged"], json!(["assets/staged.txt"]));
    assert_eq!(
        status["unstaged"],
        json!(["assets/a.txt", "assets/b.txt", "assets/new.txt"])
    );
    // The browser hook reads the same cache.
    assert_eq!(state_of(&world, "assets/a.txt"), Some(RevisionState::Modified));
    assert_eq!(state_of(&world, "build/out.bin"), Some(RevisionState::Ignored));
    assert_eq!(state_of(&world, "assets/c.bin"), None);
    assert_eq!(
        decorate_row(&world, "assets/new.txt", "new.txt".into()),
        "new.txt   [?]"
    );
}

/// Acceptance: stage and commit through the methods the panel calls; git log has the commit.
#[test]
fn stage_and_commit_make_the_expected_commit() {
    let repo = fixture("vcs-commit");
    write(&repo, "assets/a.txt", b"one\nTWO\n");
    write(&repo, "assets/new.txt", b"new\n");
    std::fs::remove_file(repo.join("assets/b.txt")).expect("delete b");
    let mut world = world_at(&repo);
    let staged = call(
        &mut world,
        "editor.vcs_stage",
        json!({ "paths": ["assets/a.txt", "assets/new.txt", "assets/b.txt"] }),
    )
    .expect("stage");
    assert_eq!(
        staged["staged"],
        json!(["assets/a.txt", "assets/b.txt", "assets/new.txt"])
    );
    let empty = call(&mut world, "editor.vcs_commit", json!({ "message": "  " })).expect_err("empty");
    assert_eq!(code(&empty), "empty_message");
    let done = call(
        &mut world,
        "editor.vcs_commit",
        json!({ "message": "Edit a, add new, drop b" }),
    )
    .expect("commit");
    let id = done["commit"].as_str().expect("commit id").to_string();
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]).trim(), id);
    assert_eq!(
        git(&repo, &["log", "-1", "--format=%s"]).trim(),
        "Edit a, add new, drop b"
    );
    assert_eq!(
        git(&repo, &["log", "-1", "--format=%an"]).trim(),
        "Fixture Author"
    );
    let names = git(&repo, &["show", "--name-status", "--format=", "HEAD"]);
    let mut rows: Vec<&str> = names.lines().filter(|l| !l.is_empty()).collect();
    rows.sort_unstable();
    assert_eq!(
        rows,
        vec!["A\tassets/new.txt", "D\tassets/b.txt", "M\tassets/a.txt"]
    );
    let after = call(&mut world, "editor.vcs_status", json!({})).expect("status");
    assert_eq!(after["changed"], 0, "{after}");
    let nothing = call(&mut world, "editor.vcs_commit", json!({ "message": "again" })).expect_err("nothing");
    assert_eq!(code(&nothing), "nothing_staged");
}

#[test]
fn unstage_keeps_the_working_tree_change() {
    let repo = fixture("vcs-unstage");
    write(&repo, "assets/a.txt", b"changed\n");
    let mut world = world_at(&repo);
    call(
        &mut world,
        "editor.vcs_stage",
        json!({ "paths": ["assets/a.txt"] }),
    )
    .expect("stage");
    let out = call(
        &mut world,
        "editor.vcs_unstage",
        json!({ "paths": ["assets/a.txt"] }),
    )
    .expect("unstage");
    assert_eq!(out["staged"], json!([]));
    assert_eq!(out["unstaged"], json!(["assets/a.txt"]));
    assert_eq!(std::fs::read(repo.join("assets/a.txt")).expect("a"), b"changed\n");
}

#[test]
fn discard_needs_confirm_then_restores_and_deletes() {
    let repo = fixture("vcs-discard");
    write(&repo, "assets/a.txt", b"scribble\n");
    write(&repo, "assets/junk.txt", b"junk\n");
    let mut world = world_at(&repo);
    let paths = json!(["assets/a.txt", "assets/junk.txt"]);
    let refused = call(&mut world, "editor.vcs_discard", json!({ "paths": paths })).expect_err("confirm");
    assert_eq!(code(&refused), "confirm_required");
    assert_eq!(
        std::fs::read(repo.join("assets/a.txt")).expect("a"),
        b"scribble\n"
    );
    let out = call(
        &mut world,
        "editor.vcs_discard",
        json!({ "paths": paths, "confirm": true }),
    )
    .expect("discard");
    assert_eq!(out["discarded"], json!(["assets/a.txt", "assets/junk.txt"]));
    assert_eq!(
        std::fs::read(repo.join("assets/a.txt")).expect("a"),
        b"one\ntwo\n"
    );
    assert!(!repo.join("assets/junk.txt").exists());
    let escape = call(
        &mut world,
        "editor.vcs_discard",
        json!({ "paths": ["../x"], "confirm": true }),
    )
    .expect_err("escape");
    assert_eq!(code(&escape), "invalid_path");
}

/// Acceptance: a file history lists two commits (newest first).
#[test]
fn file_history_lists_two_commits() {
    let repo = fixture("vcs-history");
    write(&repo, "assets/a.txt", b"second\n");
    git(&repo, &["commit", "-q", "-am", "second edit of a"]);
    write(&repo, "assets/b.txt", b"other\n");
    git(&repo, &["commit", "-q", "-am", "edit of b"]);
    let mut world = world_at(&repo);
    let log = call(&mut world, "editor.vcs_log", json!({ "path": "assets/a.txt" })).expect("log");
    let summaries: Vec<&str> = log["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|e| e["summary"].as_str())
        .collect();
    assert_eq!(summaries, vec!["second edit of a", "first"]);
    assert_eq!(log["entries"][0]["author"], "Fixture Author");
    assert!(log["entries"][0]["date"].as_str().is_some_and(|d| d.len() >= 10));
    let all = call(&mut world, "editor.vcs_log", json!({ "limit": 2 })).expect("log");
    assert_eq!(all["entries"].as_array().map(Vec::len), Some(2));
    // `open: true` shows it in the window's History tab (the Content Browser's Show history).
    call(
        &mut world,
        "editor.vcs_log",
        json!({ "path": "assets/a.txt", "open": true }),
    )
    .expect("open");
    let panel = world.resource::<panel::VcsPanel>();
    assert!(panel.open && panel.tab == panel::VcsTab::History);
}

#[test]
fn diff_shows_text_lines_and_binary_sizes() {
    let repo = fixture("vcs-diff");
    write(&repo, "assets/a.txt", b"one\nthree\n");
    write(&repo, "assets/c.bin", &[9, 0, 9, 0, 9, 0, 9, 0]);
    write(&repo, "assets/new.txt", b"fresh\n");
    let mut world = world_at(&repo);
    let text = call(&mut world, "editor.vcs_diff", json!({ "path": "assets/a.txt" })).expect("diff");
    assert_eq!(text["kind"], "text");
    let body = text["text"].as_str().expect("text");
    assert!(body.contains("-two") && body.contains("+three"), "{body}");
    let binary = call(&mut world, "editor.vcs_diff", json!({ "path": "assets/c.bin" })).expect("diff");
    assert_eq!(binary["kind"], "binary", "{binary}");
    assert_eq!(binary["old_size"], 6);
    assert_eq!(binary["new_size"], 8);
    let new = call(&mut world, "editor.vcs_diff", json!({ "path": "assets/new.txt" })).expect("diff");
    assert_eq!(new["kind"], "text");
    assert!(new["text"].as_str().is_some_and(|t| t.contains("+fresh")));
    call(
        &mut world,
        "editor.vcs_stage",
        json!({ "paths": ["assets/a.txt"] }),
    )
    .expect("stage");
    let staged = call(
        &mut world,
        "editor.vcs_diff",
        json!({ "path": "assets/a.txt", "staged": true }),
    )
    .expect("diff");
    assert!(staged["text"].as_str().is_some_and(|t| t.contains("+three")));
    let unstaged = call(&mut world, "editor.vcs_diff", json!({ "path": "assets/a.txt" })).expect("diff");
    assert_eq!(unstaged["kind"], "unchanged", "everything is staged");
}

#[test]
fn branches_list_create_and_switch_with_a_dirty_guard() {
    let repo = fixture("vcs-branch");
    let mut world = world_at(&repo);
    let list = call(&mut world, "editor.vcs_branch", json!({ "action": "list" })).expect("list");
    assert_eq!(list["current"], "main");
    let created = call(
        &mut world,
        "editor.vcs_branch",
        json!({ "action": "create", "name": "feature/look" }),
    )
    .expect("create");
    assert_eq!(created["current"], "feature/look");
    assert_eq!(created["branches"], json!(["feature/look", "main"]));
    let again = call(
        &mut world,
        "editor.vcs_branch",
        json!({ "action": "create", "name": "main" }),
    )
    .expect_err("exists");
    assert_eq!(code(&again), "branch_exists");
    let bad = call(
        &mut world,
        "editor.vcs_branch",
        json!({ "action": "create", "name": "-x" }),
    )
    .expect_err("bad name");
    assert_eq!(code(&bad), "invalid_branch");
    // A tracked change blocks the switch; an untracked file does not.
    write(&repo, "assets/a.txt", b"dirty\n");
    let dirty = call(
        &mut world,
        "editor.vcs_branch",
        json!({ "action": "switch", "name": "main" }),
    )
    .expect_err("dirty");
    assert_eq!(code(&dirty), "dirty_tree");
    git(&repo, &["checkout", "-q", "--", "assets/a.txt"]);
    write(&repo, "assets/untracked.txt", b"u\n");
    let switched = call(
        &mut world,
        "editor.vcs_branch",
        json!({ "action": "switch", "name": "main" }),
    )
    .expect("switch");
    assert_eq!(switched["current"], "main");
    let unknown = call(
        &mut world,
        "editor.vcs_branch",
        json!({ "action": "switch", "name": "nope" }),
    )
    .expect_err("unknown");
    assert_eq!(code(&unknown), "unknown_branch");
    let action = call(&mut world, "editor.vcs_branch", json!({ "action": "rebase" })).expect_err("action");
    assert_eq!(code(&action), "invalid_action");
}

#[test]
fn a_project_outside_git_shows_no_revision_control() {
    let dir = TempDir::new("vcs-no-repo");
    let mut world = world_at(&dir);
    let status = call(&mut world, "editor.vcs_status", json!({})).expect("status");
    assert_eq!(status["state"], "no_revision_control", "{status}");
    let refused = call(&mut world, "editor.vcs_stage", json!({ "paths": ["a.txt"] })).expect_err("no repo");
    assert_eq!(code(&refused), "no_revision_control");
    let mut no_project = World::new();
    let status = call(&mut no_project, "editor.vcs_status", json!({})).expect("status");
    assert_eq!(status["state"], "no_project");
}

#[test]
fn a_missing_git_program_is_reported() {
    let repo = fixture("vcs-no-git");
    let missing = repo.join("no-such-git-program");
    let error = GitDriver::open(&repo, GitProgram(missing)).expect_err("missing");
    assert_eq!(error.code, "git_not_found");
}

/// A project in a subdirectory of the repository sees project-relative paths.
#[test]
fn a_project_inside_a_larger_repository_uses_its_own_paths() {
    let repo = fixture("vcs-subdir");
    write(&repo, "game/assets/x.txt", b"x\n");
    write(&repo, "assets/a.txt", b"outside the project\n");
    let mut world = world_at(&repo.join("game"));
    let status = call(&mut world, "editor.vcs_status", json!({})).expect("status");
    assert_eq!(status["unstaged"], json!(["assets/x.txt"]), "{status}");
    call(
        &mut world,
        "editor.vcs_stage",
        json!({ "paths": ["assets/x.txt"] }),
    )
    .expect("stage");
    let staged = git(&repo, &["diff", "--cached", "--name-only"]);
    assert_eq!(staged.trim(), "game/assets/x.txt");
}

/// The cache polls on change notifications only: idle ticks start nothing.
#[test]
fn the_status_cache_polls_only_when_its_key_moves() {
    let repo = fixture("vcs-poll-count");
    let mut world = world_at(&repo);
    tick_and_wait(&mut world);
    let first = world.resource::<VcsStatus>().polls_started;
    assert_eq!(first, 1);
    for _ in 0..50 {
        tick(&mut world);
    }
    tick_and_wait(&mut world);
    assert_eq!(
        world.resource::<VcsStatus>().polls_started,
        1,
        "idle frames start no git process"
    );
    request_refresh(&mut world);
    tick_and_wait(&mut world);
    assert_eq!(world.resource::<VcsStatus>().polls_started, 2);
    assert_eq!(world.resource::<VcsStatus>().polls_finished, 2);
}

/// Acceptance: the Outliner's level row shows modified after an edit is saved. The save makes the
/// level clean again, which moves the cache's key; the poll that follows sees the new bytes.
#[test]
fn the_level_row_shows_modified_after_a_saved_edit() {
    let repo = fixture("vcs-level-row");
    write(&repo, "assets/main.level.ron", b"(entities: [])\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "level"]);
    let mut world = world_at(&repo);
    world.init_resource::<regia_ecs::reflect::AppTypeRegistry>();
    world.insert_resource(crate::level_io::OpenLevel {
        id: regia_scene::prelude::LevelId::default(),
        path: Some(repo.join("assets/main.level.ron")),
    });
    world.insert_resource(crate::command::UndoStack::new());
    world.resource_mut::<crate::command::UndoStack>().mark_saved();
    tick_and_wait(&mut world);
    assert_eq!(level_path(&world).as_deref(), Some("assets/main.level.ron"));
    assert_eq!(level_state(&world), None, "clean after the commit");
    // An edit: the level is dirty (one poll; the file on disk is unchanged).
    world.resource_mut::<crate::command::UndoStack>().mark_dirty();
    tick_and_wait(&mut world);
    assert_eq!(level_state(&world), None);
    // The save writes the file and makes the level clean.
    write(
        &repo,
        "assets/main.level.ron",
        b"(entities: [(name: \"cube\")])\n",
    );
    world.resource_mut::<crate::command::UndoStack>().mark_saved();
    tick_and_wait(&mut world);
    assert_eq!(level_state(&world), Some(RevisionState::Modified));
    assert_eq!(world.resource::<VcsStatus>().polls_started, 3);
}

/// A world with the repository's project and its committed level open.
fn world_with_level(repo: &Path) -> World {
    write(repo, "assets/main.level.ron", b"(entities: [])\n");
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "level"]);
    let mut world = world_at(repo);
    world.insert_resource(crate::level_io::OpenLevel {
        id: regia_scene::prelude::LevelId::default(),
        path: Some(repo.join("assets/main.level.ron")),
    });
    world.insert_resource(crate::command::UndoStack::new());
    world.resource_mut::<crate::command::UndoStack>().mark_saved();
    world
}

/// Acceptance: the Outliner's Revision column shows a modified level file. The poll fills the
/// hook once; reading cells afterwards starts no git process.
#[test]
fn the_revision_column_shows_a_modified_level_file() {
    use crate::outliner_columns::{Column, cell_text};
    let repo = fixture("vcs-revision-column");
    let mut world = world_with_level(&repo);
    let entity = world.spawn(regia_scene::prelude::Name::new("crate")).id();
    tick_and_wait(&mut world);
    assert_eq!(
        cell_text(&world, entity, Column::Revision),
        "",
        "clean level file"
    );
    write(
        &repo,
        "assets/main.level.ron",
        b"(entities: [(name: \"cube\")])\n",
    );
    request_refresh(&mut world);
    tick_and_wait(&mut world);
    assert_eq!(cell_text(&world, entity, Column::Revision), "modified");
    let polls = world.resource::<VcsStatus>().polls_started;
    for _ in 0..200 {
        let _ = cell_text(&world, entity, Column::Revision);
        tick(&mut world);
    }
    assert_eq!(
        world.resource::<VcsStatus>().polls_started,
        polls,
        "cells read the published state: no git call per frame"
    );
    // A level that git does not know yet is untracked.
    write(&repo, "assets/new.level.ron", b"(entities: [])\n");
    world.insert_resource(crate::level_io::OpenLevel {
        id: regia_scene::prelude::LevelId::default(),
        path: Some(repo.join("assets/new.level.ron")),
    });
    request_refresh(&mut world);
    tick_and_wait(&mut world);
    assert_eq!(cell_text(&world, entity, Column::Revision), "untracked");
}

/// Acceptance: the asset tooltip's revision line comes from git (temp repository fixture): modified,
/// untracked and unchanged files read their state; without a repository it says not tracked.
#[test]
fn the_asset_tooltip_shows_the_revision_state_from_git() {
    let repo = fixture("vcs-asset-tooltip");
    let mut world = world_at(&repo);
    tick_and_wait(&mut world);
    let tip = |world: &mut World, rel: &str| crate::content_actions::tooltip_text(world, &repo, rel, None);
    assert!(
        tip(&mut world, "assets/a.txt").contains("Revision: unchanged"),
        "{}",
        tip(&mut world, "assets/a.txt")
    );
    write(&repo, "assets/a.txt", b"one\ntwo\nthree\n");
    write(&repo, "assets/fresh.txt", b"new\n");
    request_refresh(&mut world);
    tick_and_wait(&mut world);
    assert!(tip(&mut world, "assets/a.txt").contains("Revision: modified"));
    assert!(tip(&mut world, "assets/fresh.txt").contains("Revision: untracked"));
    assert!(tip(&mut world, "assets/b.txt").contains("Revision: unchanged"));
    // Outside a repository the line stays "not tracked".
    let plain = TempDir::new("vcs-asset-tooltip-plain");
    write(&plain, "assets/a.txt", b"x\n");
    let mut loose = world_at(&plain);
    tick_and_wait(&mut loose);
    let text = crate::content_actions::tooltip_text(&mut loose, &plain, "assets/a.txt", None);
    assert!(text.contains("Revision: not tracked"), "{text}");
}

/// Acceptance: `editor.status_bar` reports the branch and the changed count the poll found.
#[test]
fn editor_status_bar_reports_the_branch() {
    let repo = fixture("vcs-status-bar");
    let mut world = world_at(&repo);
    assert!(
        crate::shell_status::values(&world).revision.is_none(),
        "nothing before the first poll"
    );
    tick_and_wait(&mut world);
    let status_bar = |world: &mut World| {
        let (_, handler) = crate::shell_status::methods()
            .into_iter()
            .find(|(schema, _)| schema.name == "editor.status_bar")
            .expect("method exists");
        handler(world, &json!({})).expect("status bar")
    };
    let reply = status_bar(&mut world);
    assert_eq!(reply["revision"]["label"], "main \u{b7} clean", "{reply}");
    write(&repo, "assets/a.txt", b"changed\n");
    request_refresh(&mut world);
    tick_and_wait(&mut world);
    let reply = status_bar(&mut world);
    assert_eq!(reply["revision"]["label"], "main \u{b7} 1 changed", "{reply}");
    assert!(
        reply["revision"]["tooltip"]
            .as_str()
            .unwrap_or_default()
            .contains("branch main"),
        "{reply}"
    );
    // A project outside git reports its state, not a branch.
    let plain = TempDir::new("vcs-status-bar-plain");
    let mut loose = world_at(&plain);
    tick_and_wait(&mut loose);
    let reply = status_bar(&mut loose);
    assert_eq!(reply["revision"]["label"], "No revision control", "{reply}");
}

/// The panel's keyboard path: Tab to a row's checkbox, Space checks it, Tab to Stage, Enter
/// stages it. Every control is named.
#[test]
fn the_panel_stages_a_file_from_the_keyboard() {
    use crate::canvas_keys::test_input::{frame, key, tab_to};
    let repo = fixture("vcs-panel-keys");
    write(&repo, "assets/a.txt", b"keyboard edit\n");
    let mut world = world_at(&repo);
    refresh_now(&mut world);
    let mut opened = panel::VcsPanel::default();
    opened.open = true;
    world.insert_resource(opened);
    let ctx = egui::Context::default();
    let size = [700.0, 1000.0];
    let mut draw = |ui: &mut egui::Ui| {
        egui::CentralPanel::default().show(ui, |ui| panel::draw_and_apply(ui, &mut world));
    };
    frame(&ctx, size, vec![], &mut draw);
    let update = frame(&ctx, size, vec![], &mut draw);
    assert_eq!(crate::a11y_audit::unnamed_widgets(&update), Vec::<String>::new());
    tab_to(&ctx, size, "assets/a.txt", false, 40, &mut draw);
    frame(
        &ctx,
        size,
        vec![key(egui::Key::Space, egui::Modifiers::NONE)],
        &mut draw,
    );
    frame(&ctx, size, vec![], &mut draw);
    tab_to(&ctx, size, "Stage", false, 40, &mut draw);
    frame(
        &ctx,
        size,
        vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        &mut draw,
    );
    frame(&ctx, size, vec![], &mut draw);
    drop(draw);
    let status = cached(&world).expect("status");
    let a = status.file("assets/a.txt").expect("row");
    assert!(a.is_staged() && !a.is_unstaged(), "{a:?}");
    assert_eq!(
        git(&repo, &["diff", "--cached", "--name-only"]).trim(),
        "assets/a.txt"
    );
    let panel = world.resource::<panel::VcsPanel>();
    assert_eq!(panel.notice, Some((false, "Staged 1 file(s)".to_string())));
}

/// A queued op runs once per frame even when the UI runs twice in that frame.
/// The panel's draw closure over `world` (one borrow per call).
fn panel_draw(world: &mut World) -> impl FnMut(&mut egui::Ui) + '_ {
    move |ui| {
        egui::CentralPanel::default().show(ui, |ui| panel::draw_and_apply(ui, world));
    }
}

/// Acceptance: a RON asset's diff in the Changes panel is structural (side by side fields), with
/// a toggle back to the text, all from the keyboard; a file that is not RON shows its text only.
#[test]
fn a_ron_asset_diffs_structurally_in_the_changes_panel() {
    use crate::canvas_keys::test_input::{frame, key, tab_to};
    let repo = fixture("vcs-panel-structural");
    write(&repo, "assets/thing.ron", b"(a: 1, b: \"x\")\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "thing"]);
    write(&repo, "assets/thing.ron", b"(a: 2, b: \"x\", c: true)\n");
    write(&repo, "assets/a.txt", b"edited\n");
    let mut world = world_at(&repo);
    refresh_now(&mut world);
    let mut opened = panel::VcsPanel::default();
    opened.open = true;
    world.insert_resource(opened);
    let ctx = egui::Context::default();
    let size = [700.0, 1100.0];
    let enter = key(egui::Key::Enter, egui::Modifiers::NONE);
    frame(&ctx, size, vec![], &mut panel_draw(&mut world));
    frame(&ctx, size, vec![], &mut panel_draw(&mut world));
    // The Changes list is sorted: assets/a.txt first (not RON), assets/thing.ron second. Every row
    // has a Diff toggle; Tab reaches the first, then on to the second.
    tab_to(&ctx, size, "Diff", false, 60, &mut panel_draw(&mut world));
    frame(&ctx, size, vec![enter.clone()], &mut panel_draw(&mut world));
    frame(&ctx, size, vec![], &mut panel_draw(&mut world));
    {
        let panel = world.resource::<panel::VcsPanel>();
        assert_eq!(panel.diff.as_ref().map(|d| d.path.as_str()), Some("assets/a.txt"));
        assert!(panel.structural.is_none(), "a text file has no structural view");
    }
    tab_to(&ctx, size, "Diff", false, 60, &mut panel_draw(&mut world));
    frame(&ctx, size, vec![enter.clone()], &mut panel_draw(&mut world));
    frame(&ctx, size, vec![], &mut panel_draw(&mut world));
    let update = frame(&ctx, size, vec![], &mut panel_draw(&mut world));
    assert_eq!(crate::a11y_audit::unnamed_widgets(&update), Vec::<String>::new());
    {
        let panel = world.resource::<panel::VcsPanel>();
        let window = panel
            .structural
            .as_ref()
            .expect("a RON asset has a structural diff");
        let diff = window.diff().expect("the diff");
        assert_eq!(diff.old.label(), "index");
        assert_eq!(diff.new.label(), "working copy");
        let changed: Vec<&str> = diff.body.fields().iter().map(|c| c.path.as_str()).collect();
        assert_eq!(changed.len(), 2, "a changed and c added: {changed:?}");
        assert!(!panel.text_diff, "the structural view is the default");
    }
    // The toggle back to the text, and again to the structural view (keyboard).
    tab_to(&ctx, size, "Text", false, 60, &mut panel_draw(&mut world));
    frame(&ctx, size, vec![enter.clone()], &mut panel_draw(&mut world));
    frame(&ctx, size, vec![], &mut panel_draw(&mut world));
    assert!(world.resource::<panel::VcsPanel>().text_diff);
    tab_to(&ctx, size, "Structural", true, 60, &mut panel_draw(&mut world));
    frame(&ctx, size, vec![enter], &mut panel_draw(&mut world));
    frame(&ctx, size, vec![], &mut panel_draw(&mut world));
    assert!(!world.resource::<panel::VcsPanel>().text_diff);
}

/// The structural diff of a staged row compares `HEAD` with the index, and a RON asset missing on
/// one side says why there is no structural view.
#[test]
fn the_structural_diff_follows_the_staged_side() {
    let repo = fixture("vcs-structural-sides");
    write(&repo, "assets/thing.ron", b"(a: 1)\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "thing"]);
    write(&repo, "assets/thing.ron", b"(a: 2)\n");
    git(&repo, &["add", "assets/thing.ron"]);
    write(&repo, "assets/thing.ron", b"(a: 3)\n");
    write(&repo, "assets/fresh.ron", b"(z: 1)\n");
    let world = world_at(&repo);
    let staged = panel::structural_diff(&world, "assets/thing.ron", true)
        .expect("ok")
        .expect("RON");
    let diff = staged.diff().expect("diff");
    assert!(diff.old.label().starts_with("HEAD ("), "{}", diff.old.label());
    assert_eq!(diff.new.label(), "index");
    let unstaged = panel::structural_diff(&world, "assets/thing.ron", false)
        .expect("ok")
        .expect("RON");
    let diff = unstaged.diff().expect("diff");
    assert_eq!(diff.new.label(), "working copy");
    assert!(
        panel::structural_diff(&world, "assets/a.txt", false)
            .expect("ok")
            .is_none()
    );
    let note = panel::structural_diff(&world, "assets/fresh.ron", false).expect_err("untracked");
    assert!(note.contains("missing on one side"), "{note}");
}

#[test]
fn a_second_ui_pass_in_one_frame_does_not_repeat_an_op() {
    let repo = fixture("vcs-panel-two-pass");
    let mut world = world_at(&repo);
    refresh_now(&mut world);
    world.insert_resource(panel::VcsPanel::default());
    let ctx = egui::Context::default();
    let mut passes = 0;
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        for _ in 0..2 {
            world
                .resource_mut::<panel::VcsPanel>()
                .pending
                .push(panel::Op::Refresh);
            panel::draw_and_apply(ui, &mut world);
            passes += 1;
        }
    });
    out.textures_delta.clear();
    assert_eq!(passes, 2);
    // The first pass ran its load refresh and the queued one; the second pass ran nothing.
    assert_eq!(world.resource::<panel::VcsPanel>().ops_applied, 2);
}

/// Validation before commit: a staged UI layout that references a missing asset refuses the
/// commit, and the report reaches the Problems panel model; without a loaded registry nothing is
/// validated and the commit goes through.
#[test]
fn commit_validates_the_staged_assets_first() {
    let repo = fixture("vcs-commit-validation");
    write(
        &repo,
        "assets/ui/hud.ui.ron",
        br#"(use: "ui/health.ui.ron", mask: (asset: "textures/btn.png"))"#,
    );
    let cache = repo.join("cache");
    std::fs::create_dir_all(&cache).expect("cache");
    regia_asset::registry::AssetRegistry::default()
        .write_to(&regia_asset::registry::cache_registry_path(&cache))
        .expect("registry");
    let loaded = regia_asset::registry::LoadedAssetRegistry::load(&cache, None)
        .expect("load")
        .expect("registry file");
    let mut world = world_at(&repo);
    world.insert_resource(loaded);
    call(
        &mut world,
        "editor.vcs_stage",
        json!({ "paths": ["assets/ui/hud.ui.ron"] }),
    )
    .expect("stage");
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let refused = call(&mut world, "editor.vcs_commit", json!({ "message": "hud" })).expect_err("refused");
    let why = code(&refused);
    assert!(
        why == "validation_failed" || why == "validation_warnings",
        "{why}: {}",
        refused.message
    );
    assert!(refused.message.contains("hud.ui.ron"), "{}", refused.message);
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), head, "no commit was made");
    assert!(
        world.get_resource::<crate::asset_panels::AssetPanels>().is_some(),
        "the report went to the Problems panel model"
    );
    // Without a registry nothing is validated.
    world.remove_resource::<regia_asset::registry::LoadedAssetRegistry>();
    let done = call(&mut world, "editor.vcs_commit", json!({ "message": "hud" })).expect("commit");
    assert_eq!(done["validated"], json!([]));
    assert_ne!(git(&repo, &["rev-parse", "HEAD"]), head);
}

/// KI-ED-062: a commit that validation refused links to the Problems panel from the window; the
/// link opens the Problems tab, from the keyboard, and goes away with the next op.
#[test]
fn a_refused_commit_links_to_the_problems_panel() {
    use crate::canvas_keys::test_input::{frame, key, labels_of, tab_to};
    let repo = fixture("vcs-problems-link");
    write(
        &repo,
        "assets/ui/hud.ui.ron",
        br#"(use: "ui/health.ui.ron", mask: (asset: "textures/btn.png"))"#,
    );
    let cache = repo.join("cache");
    std::fs::create_dir_all(&cache).expect("cache");
    regia_asset::registry::AssetRegistry::default()
        .write_to(&regia_asset::registry::cache_registry_path(&cache))
        .expect("registry");
    let loaded = regia_asset::registry::LoadedAssetRegistry::load(&cache, None)
        .expect("load")
        .expect("registry file");
    let mut world = world_at(&repo);
    world.insert_resource(loaded);
    refresh_now(&mut world);
    call(
        &mut world,
        "editor.vcs_stage",
        json!({ "paths": ["assets/ui/hud.ui.ron"] }),
    )
    .expect("stage");
    let mut opened = panel::VcsPanel::default();
    opened.open = true;
    opened.message = "hud".to_string();
    opened.pending.push(panel::Op::Commit(false));
    world.insert_resource(opened);
    let ctx = egui::Context::default();
    let size = [700.0, 1000.0];
    let mut draw = |ui: &mut egui::Ui| {
        egui::CentralPanel::default().show(ui, |ui| panel::draw_and_apply(ui, &mut world));
    };
    frame(&ctx, size, vec![], &mut draw);
    let update = frame(&ctx, size, vec![], &mut draw);
    let buttons = labels_of(&update, egui::accesskit::Role::Button);
    assert!(
        buttons.iter().any(|b| b == "Open Problems"),
        "a refused commit offers the Problems link: {buttons:?}"
    );
    tab_to(&ctx, size, "Open Problems", false, 60, &mut draw);
    frame(
        &ctx,
        size,
        vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        &mut draw,
    );
    frame(&ctx, size, vec![], &mut draw);
    drop(draw);
    let requests = world.resource::<crate::editor_layout::LayoutRequests>();
    assert_eq!(
        requests.pending.last(),
        Some(&crate::editor_layout::LayoutRequest::Open(
            crate::shell::Panel::from_id("problems").expect("the Problems panel")
        )),
        "the link brings the Problems tab forward"
    );
    assert!(world.resource::<panel::VcsPanel>().problems_link());
    // The next op ends the link.
    world
        .resource_mut::<panel::VcsPanel>()
        .pending
        .push(panel::Op::Unstage(vec!["assets/ui/hud.ui.ron".to_string()]));
    let mut draw = panel_draw(&mut world);
    frame(&ctx, size, vec![], &mut draw);
    let update = frame(&ctx, size, vec![], &mut draw);
    drop(draw);
    assert!(!world.resource::<panel::VcsPanel>().problems_link());
    assert!(
        !labels_of(&update, egui::accesskit::Role::Button)
            .iter()
            .any(|b| b == "Open Problems"),
        "the link is gone"
    );
}

/// The methods are reachable over the real dispatcher (schema rows, dispatch arms).
#[test]
fn the_methods_answer_through_the_agent_dispatcher() {
    let repo = fixture("vcs-dispatch");
    write(&repo, "assets/a.txt", b"dispatched\n");
    let mut app = crate::engine::app::App::new();
    app.add_plugins(crate::engine::app::MinimalPlugins);
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(repo.to_path_buf()),
    });
    app.add_plugins(regia_agent::AgentPlugin);
    crate::agent_ext::install(app.world_mut());
    app.insert_resource(crate::agent_ext::EditorProject {
        root: Some(repo.to_path_buf()),
    });
    app.finish_plugins();
    let (sender, inbox) = crossbeam_channel::unbounded();
    app.insert_resource(regia_agent::AgentInbox(inbox));
    let mut call = |method: &str, params: Value| {
        let (reply, answer) = crossbeam_channel::bounded(1);
        sender
            .send(regia_agent::server::Inbound {
                request: regia_agent::protocol::Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("agent inbox");
        app.update();
        let response = answer.try_recv().expect("dispatch answers in one frame");
        assert!(response.error.is_none(), "{method}: {:?}", response.error);
        response.result.expect("agent result")
    };
    let status = call("editor.vcs_status", json!({}));
    assert_eq!(status["unstaged"], json!(["assets/a.txt"]), "{status}");
    call("editor.vcs_stage", json!({ "paths": ["assets/a.txt"] }));
    let done = call("editor.vcs_commit", json!({ "message": "over the dispatcher" }));
    assert!(done["commit"].as_str().is_some_and(|c| c.len() >= 40), "{done}");
    let log = call("editor.vcs_log", json!({ "path": "assets/a.txt" }));
    assert_eq!(log["entries"][0]["summary"], "over the dispatcher");
    let amended = call(
        "editor.vcs_amend",
        json!({ "message": "amended over the dispatcher", "confirm": true }),
    );
    assert!(amended["commit"].as_str().is_some_and(|c| c.len() >= 40));
    call(
        "editor.vcs_branch",
        json!({ "action": "create", "name": "dispatcher-side", "switch": false }),
    );
    let merged = call(
        "editor.vcs_branch",
        json!({ "action": "merge", "name": "dispatcher-side", "confirm": true }),
    );
    assert_eq!(merged["merge"]["up_to_date"], true);
    call(
        "editor.vcs_branch",
        json!({ "action": "delete", "name": "dispatcher-side", "confirm": true }),
    );
    write(&repo, "assets/a.txt", b"stashed over the dispatcher\n");
    let pushed = call("editor.vcs_stash", json!({ "action": "push" }));
    assert_eq!(pushed["entry"]["index"], 0);
    call("editor.vcs_stash", json!({ "action": "apply", "index": 0 }));
    assert_eq!(read_text(&repo, "assets/a.txt"), "stashed over the dispatcher\n");
    let dropped = call(
        "editor.vcs_stash",
        json!({ "action": "drop", "index": 0, "confirm": true }),
    );
    assert_eq!(dropped["stashes"], json!([]));
}

#[test]
fn every_error_code_is_protocol_shaped() {
    for code in agent::ERROR_CODES {
        assert!(
            code.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "{code}"
        );
    }
    let names: Vec<&str> = agent::methods().iter().map(|(m, _)| m.name).collect();
    assert_eq!(
        names,
        vec![
            "editor.vcs_status",
            "editor.vcs_stage",
            "editor.vcs_unstage",
            "editor.vcs_discard",
            "editor.vcs_commit",
            "editor.vcs_diff",
            "editor.vcs_log",
            "editor.vcs_branch",
            "editor.vcs_setup",
            "editor.vcs_amend",
            "editor.vcs_stash",
            "editor.vcs_fetch",
            "editor.vcs_pull",
            "editor.vcs_push",
        ]
    );
}

fn read_text(dir: &Path, rel: &str) -> String {
    std::fs::read_to_string(dir.join(rel)).unwrap_or_default()
}

/// VCS-03: one call sets up a project that has no revision control. The status is clean, the
/// per-user state and build output are ignored, the binary assets are lockable LFS files, an
/// existing `.gitignore` keeps its lines, and a second call is refused.
#[test]
fn vcs03_setup_gives_a_clean_status_and_lockable_binaries() {
    let dir = TempDir::new("vcs03-setup");
    write(&dir, "assets/tex.png", &[137, 80, 78, 71, 0, 1]);
    write(&dir, "assets/main.level.ron", b"(entities: [])\n");
    write(&dir, ".regia/state.ron", b"()\n");
    write(&dir, "build/out.bin", &[1, 2]);
    write(&dir, ".gitignore", b"notes.txt\n");
    write(&dir, "notes.txt", b"mine\n");
    let mut world = world_at(&dir);
    let half = call(
        &mut world,
        "editor.vcs_setup",
        json!({ "author_name": "Setup Author" }),
    )
    .expect_err("half an identity");
    assert_eq!(code(&half), "invalid_identity");
    assert!(!dir.join(".git").exists(), "nothing was set up");
    let report = call(
        &mut world,
        "editor.vcs_setup",
        json!({ "author_name": "Setup Author", "author_email": "setup@example.invalid" }),
    )
    .expect("setup");
    assert_eq!(report["committed"], 4, "{report}");
    let ignore_added = report["ignore_added"].to_string();
    assert!(
        ignore_added.contains("/.regia") && ignore_added.contains("/build"),
        "{report}"
    );
    assert!(
        report["attributes_added"]
            .as_array()
            .is_some_and(|lines| lines.contains(&json!(setup::attribute_line("png")))),
        "{report}"
    );
    assert!(read_text(&dir, ".gitignore").starts_with("notes.txt\n"));
    let status = call(&mut world, "editor.vcs_status", json!({})).expect("status");
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(status["changed"], 0, "{status}");
    assert_eq!(status["head"], report["commit"], "{status}");
    git(&dir, &["check-ignore", "-q", ".regia/state.ron"]);
    git(&dir, &["check-ignore", "-q", "build/out.bin"]);
    let tracked = git(&dir, &["ls-files"]);
    assert_eq!(
        tracked.lines().collect::<Vec<_>>(),
        vec![
            ".gitattributes",
            ".gitignore",
            "assets/main.level.ron",
            "assets/tex.png"
        ]
    );
    assert_eq!(
        git(&dir, &["check-attr", "lockable", "--", "assets/tex.png"]).trim(),
        "assets/tex.png: lockable: set"
    );
    let driver = GitDriver::open(&dir, GitProgram::default()).expect("driver");
    let rules = locks::LockRules::read(driver.top(), driver.prefix());
    assert!(rules.is_lockable("assets/tex.png"));
    assert!(!rules.is_lockable("assets/main.level.ron"));
    let again = call(&mut world, "editor.vcs_setup", json!({})).expect_err("again");
    assert_eq!(code(&again), "already_set_up");
    let mut no_project = World::new();
    let refused = call(&mut no_project, "editor.vcs_setup", json!({})).expect_err("no project");
    assert_eq!(code(&refused), "no_project");
}

/// VCS-03: when git has no usable author the first commit fails with `no_identity`, the new
/// repository is removed again, and setup with an author then succeeds.
#[cfg(unix)]
#[test]
fn vcs03_a_failed_first_commit_leaves_no_repository() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = TempDir::new("vcs03-no-identity");
    write(&dir, "project/assets/a.txt", b"a\n");
    let project = dir.join("project");
    // An empty user.name on the command line overrides every configured author.
    let wrapper = dir.join("git-no-author");
    std::fs::write(&wrapper, "#!/bin/sh\nexec git -c user.name= \"$@\"\n").expect("wrapper");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let error = setup::set_up(&project, &GitProgram(wrapper), None).expect_err("no author");
    assert_eq!(error.code, "no_identity", "{}", error.message);
    assert!(!project.join(".git").exists(), "the new repository is removed");
    assert!(read_text(&project, ".gitignore").contains("/build"));
    let identity = setup::Identity {
        name: "Retry Author".into(),
        email: "retry@example.invalid".into(),
    };
    let report = setup::set_up(&project, &GitProgram::default(), Some(&identity)).expect("retry");
    assert!(report.ignore_added.is_empty(), "{report:?}");
    assert_eq!(report.committed, 3, "{report:?}");
    assert_eq!(
        git(&project, &["log", "-1", "--format=%an"]).trim(),
        "Retry Author"
    );
}

/// VCS-04: deleting a branch needs confirmation, refuses the current branch and one whose commits
/// are not merged (unless forced), and deletes a merged one.
#[test]
fn vcs04_delete_branch_needs_confirmation_and_refuses_unmerged() {
    let repo = fixture("vcs04-delete");
    let mut world = world_at(&repo);
    git(&repo, &["checkout", "-q", "-b", "side"]);
    write(&repo, "assets/side.txt", b"side\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "side work"]);
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["branch", "done"]);
    let unconfirmed = call(
        &mut world,
        "editor.vcs_branch",
        json!({ "action": "delete", "name": "done" }),
    )
    .expect_err("confirm");
    assert_eq!(code(&unconfirmed), "confirm_required");
    let refuse = |world: &mut World, name: &str| {
        code(
            &call(
                world,
                "editor.vcs_branch",
                json!({ "action": "delete", "name": name, "confirm": true }),
            )
            .expect_err("refused"),
        )
    };
    assert_eq!(refuse(&mut world, "side"), "not_merged");
    assert_eq!(refuse(&mut world, "main"), "branch_current");
    assert_eq!(refuse(&mut world, "nope"), "unknown_branch");
    assert_eq!(refuse(&mut world, "-x"), "invalid_branch");
    let merged = call(
        &mut world,
        "editor.vcs_branch",
        json!({ "action": "delete", "name": "done", "confirm": true }),
    )
    .expect("delete merged");
    assert_eq!(merged["branches"], json!(["main", "side"]));
    let forced = call(
        &mut world,
        "editor.vcs_branch",
        json!({ "action": "delete", "name": "side", "confirm": true, "force": true }),
    )
    .expect("force delete");
    assert_eq!(forced["branches"], json!(["main"]));
    assert_eq!(forced["current"], "main");
}

/// VCS-04: merging a branch into the current one: a merge commit, already up to date, a fast
/// forward, the dirty-tree guard, and a conflicting merge that is undone.
#[test]
fn vcs04_merge_branch_into_current() {
    let repo = fixture("vcs04-merge");
    let mut world = world_at(&repo);
    let commit_file = |rel: &str, text: &[u8], message: &str| {
        write(&repo, rel, text);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", message]);
    };
    git(&repo, &["checkout", "-q", "-b", "feature"]);
    commit_file("assets/b.txt", b"bee\nfeature\n", "feature");
    git(&repo, &["checkout", "-q", "main"]);
    commit_file("assets/d.txt", b"main side\n", "main");
    let merge = |world: &mut World, name: &str| {
        call(
            world,
            "editor.vcs_branch",
            json!({ "action": "merge", "name": name, "confirm": true }),
        )
    };
    let unconfirmed = call(
        &mut world,
        "editor.vcs_branch",
        json!({ "action": "merge", "name": "feature" }),
    )
    .expect_err("confirm");
    assert_eq!(code(&unconfirmed), "confirm_required");
    let merged = merge(&mut world, "feature").expect("merge");
    assert_eq!(merged["current"], "main");
    assert_eq!(merged["merge"]["up_to_date"], false, "{merged}");
    assert_eq!(merged["merge"]["fast_forward"], false, "{merged}");
    assert_eq!(read_text(&repo, "assets/b.txt"), "bee\nfeature\n");
    let parents = git(&repo, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(parents.split_whitespace().count(), 3, "a merge commit: {parents}");
    assert_eq!(
        merged["merge"]["head"].as_str().unwrap_or_default(),
        git(&repo, &["rev-parse", "HEAD"]).trim()
    );
    let again = merge(&mut world, "feature").expect("again");
    assert_eq!(again["merge"]["up_to_date"], true, "{again}");
    assert_eq!(
        code(&merge(&mut world, "main").expect_err("current")),
        "branch_current"
    );
    // Fast forward.
    git(&repo, &["checkout", "-q", "-b", "ahead"]);
    commit_file("assets/e.txt", b"ahead\n", "ahead");
    git(&repo, &["checkout", "-q", "main"]);
    let forward = merge(&mut world, "ahead").expect("fast forward");
    assert_eq!(forward["merge"]["fast_forward"], true, "{forward}");
    assert_eq!(read_text(&repo, "assets/e.txt"), "ahead\n");
    // A tracked change blocks the merge.
    git(&repo, &["checkout", "-q", "-b", "clash"]);
    commit_file("assets/a.txt", b"clash\n", "clash");
    git(&repo, &["checkout", "-q", "main"]);
    commit_file("assets/a.txt", b"main\n", "main edit");
    write(&repo, "assets/b.txt", b"dirty\n");
    assert_eq!(
        code(&merge(&mut world, "clash").expect_err("dirty")),
        "dirty_tree"
    );
    git(&repo, &["checkout", "-q", "--", "assets/b.txt"]);
    // A conflicting merge is undone: the tree is as it was.
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let conflict = merge(&mut world, "clash").expect_err("conflict");
    assert_eq!(code(&conflict), "merge_conflicts");
    assert!(conflict.message.contains("assets/a.txt"), "{}", conflict.message);
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), head);
    assert_eq!(read_text(&repo, "assets/a.txt"), "main\n");
    assert!(!repo.join(".git/MERGE_HEAD").exists());
    let status = call(&mut world, "editor.vcs_status", json!({})).expect("status");
    assert_eq!(status["changed"], 0, "{status}");
}

/// VCS-04: amending replaces the last commit with its changes plus the staged ones; a new message
/// replaces the old one, an absent one keeps it.
#[test]
fn vcs04_amend_replaces_the_last_commit() {
    let repo = fixture("vcs04-amend");
    let mut world = world_at(&repo);
    let first = git(&repo, &["rev-parse", "HEAD"]);
    write(&repo, "assets/a.txt", b"amended\n");
    let unconfirmed = call(
        &mut world,
        "editor.vcs_amend",
        json!({ "paths": ["assets/a.txt"] }),
    )
    .expect_err("confirm");
    assert_eq!(code(&unconfirmed), "confirm_required");
    let wrong = call(
        &mut world,
        "editor.vcs_amend",
        json!({ "message": 5, "confirm": true }),
    )
    .expect_err("wrong type");
    assert_eq!(
        wrong.data.as_ref().and_then(|d| d.get("param")),
        Some(&json!("message"))
    );
    let empty = call(
        &mut world,
        "editor.vcs_amend",
        json!({ "message": "  ", "confirm": true }),
    )
    .expect_err("empty");
    assert_eq!(code(&empty), "empty_message");
    let amended = call(
        &mut world,
        "editor.vcs_amend",
        json!({ "message": "first, amended", "paths": ["assets/a.txt"], "confirm": true }),
    )
    .expect("amend");
    let head = git(&repo, &["rev-parse", "HEAD"]);
    assert_eq!(amended["commit"].as_str().unwrap_or_default(), head.trim());
    assert_ne!(head, first);
    assert_eq!(git(&repo, &["log", "--format=%s"]), "first, amended\n");
    assert_eq!(git(&repo, &["show", "HEAD:assets/a.txt"]), "amended\n");
    write(&repo, "assets/b.txt", b"bee, amended\n");
    git(&repo, &["add", "assets/b.txt"]);
    let kept = call(&mut world, "editor.vcs_amend", json!({ "confirm": true })).expect("keep message");
    assert_eq!(git(&repo, &["log", "--format=%s"]), "first, amended\n");
    assert_eq!(git(&repo, &["show", "HEAD:assets/b.txt"]), "bee, amended\n");
    assert_ne!(kept["commit"], amended["commit"]);
    let status = call(&mut world, "editor.vcs_status", json!({})).expect("status");
    assert_eq!(status["changed"], 0, "{status}");
    // A repository without commits has nothing to amend.
    let fresh = TempDir::new("vcs04-amend-fresh");
    git(&fresh, &["init", "-q"]);
    let mut empty_world = world_at(&fresh);
    let none =
        call(&mut empty_world, "editor.vcs_amend", json!({ "confirm": true })).expect_err("no commits");
    assert_eq!(code(&none), "no_commits");
}

/// VCS-08: stash the project's changes (untracked files too), list, apply and drop.
#[test]
fn vcs08_stash_push_list_apply_drop() {
    let repo = fixture("vcs08-stash");
    let mut world = world_at(&repo);
    let stash = |world: &mut World, params: Value| call(world, "editor.vcs_stash", params);
    let nothing = stash(&mut world, json!({ "action": "push" })).expect_err("clean");
    assert_eq!(code(&nothing), "nothing_to_stash");
    write(&repo, "assets/a.txt", b"stashed\n");
    write(&repo, "assets/new.txt", b"new\n");
    let pushed = stash(&mut world, json!({ "action": "push", "message": "wip look" })).expect("push");
    assert_eq!(pushed["entry"]["index"], 0, "{pushed}");
    assert!(
        pushed["entry"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("wip look")),
        "{pushed}"
    );
    assert_eq!(pushed["stashes"].as_array().map(Vec::len), Some(1));
    assert_eq!(read_text(&repo, "assets/a.txt"), "one\ntwo\n");
    assert!(!repo.join("assets/new.txt").exists());
    let status = call(&mut world, "editor.vcs_status", json!({})).expect("status");
    assert_eq!(status["changed"], 0, "{status}");
    let listed = stash(&mut world, json!({ "action": "list" })).expect("list");
    assert_eq!(listed["stashes"][0]["id"], pushed["entry"]["id"]);
    assert!(listed.get("entry").is_none());
    let missing = stash(&mut world, json!({ "action": "apply", "index": 3 })).expect_err("missing");
    assert_eq!(code(&missing), "stash_not_found");
    let no_index = stash(&mut world, json!({ "action": "apply" })).expect_err("no index");
    assert_eq!(code(&no_index), "stash_not_found");
    let applied = stash(&mut world, json!({ "action": "apply", "index": 0 })).expect("apply");
    assert_eq!(read_text(&repo, "assets/a.txt"), "stashed\n");
    assert_eq!(read_text(&repo, "assets/new.txt"), "new\n");
    assert_eq!(
        applied["stashes"].as_array().map(Vec::len),
        Some(1),
        "apply keeps the entry"
    );
    let dirty = stash(&mut world, json!({ "action": "apply", "index": 0 })).expect_err("dirty");
    assert_eq!(code(&dirty), "dirty_tree");
    let unconfirmed = stash(&mut world, json!({ "action": "drop", "index": 0 })).expect_err("confirm");
    assert_eq!(code(&unconfirmed), "confirm_required");
    let dropped = stash(
        &mut world,
        json!({ "action": "drop", "index": 0, "confirm": true }),
    )
    .expect("drop");
    assert_eq!(dropped["stashes"], json!([]));
    let gone = stash(
        &mut world,
        json!({ "action": "drop", "index": 0, "confirm": true }),
    )
    .expect_err("gone");
    assert_eq!(code(&gone), "stash_not_found");
    let bad = stash(&mut world, json!({ "action": "pop" })).expect_err("action");
    assert_eq!(code(&bad), "invalid_action");
}

/// A stash scopes literal project paths without collecting changes from sibling directories.
#[test]
fn vcs08_stash_in_a_project_with_pathspec_characters() {
    let repo = fixture("vcs08-stash-subdir");
    let project = "game[1]";
    write(&repo, "game[1]/assets/a.txt", b"committed\n");
    write(&repo, "game1/assets/a.txt", b"sibling\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "projects"]);
    write(&repo, "game[1]/assets/a.txt", b"edited\n");
    write(&repo, "game[1]/assets/new.txt", b"untracked\n");
    write(&repo, "game1/assets/a.txt", b"outside\n");
    let mut world = world_at(&repo.join(project));
    agent::stash_push(&mut world, "project only").expect("push");
    assert_eq!(read_text(&repo, "game[1]/assets/a.txt"), "committed\n");
    assert!(!repo.join("game[1]/assets/new.txt").exists());
    assert_eq!(read_text(&repo, "game1/assets/a.txt"), "outside\n");
    agent::stash_apply(&mut world, 0).expect("apply");
    assert_eq!(read_text(&repo, "game[1]/assets/a.txt"), "edited\n");
    assert_eq!(read_text(&repo, "game[1]/assets/new.txt"), "untracked\n");
    assert_eq!(read_text(&repo, "game1/assets/a.txt"), "outside\n");
}

/// Git can restore tracked files before failing to restore a colliding untracked file.
#[test]
fn vcs08_partial_stash_apply_refreshes_the_open_level() {
    let repo = fixture("vcs08-partial-apply");
    let level = repo.join("assets/main.level.ron");
    write(&repo, "assets/main.level.ron", b"committed level text\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "level"]);
    let mut world = world_at(&repo);
    world.init_resource::<regia_ecs::reflect::AppTypeRegistry>();
    world.insert_resource(crate::level_io::OpenLevel {
        id: regia_scene::prelude::LevelId::default(),
        path: Some(level.clone()),
    });
    world.insert_resource(crate::command::UndoStack::new());
    world.resource_mut::<crate::command::UndoStack>().mark_dirty();
    write(&repo, "assets/main.level.ron", b"stashed level text\n");
    write(&repo, "assets/new.txt", b"stashed untracked text\n");
    agent::stash_push(&mut world, "partial apply").expect("push");
    world.remove_resource::<crate::asset_watch::PendingLevelReload>();
    write(&repo, "assets/new.txt", b"keep this collision\n");
    let error = agent::stash_apply(&mut world, 0).expect_err("untracked collision");
    assert_eq!(error.code, "git_failed");
    assert_eq!(read_text(&repo, "assets/main.level.ron"), "stashed level text\n");
    assert_eq!(read_text(&repo, "assets/new.txt"), "keep this collision\n");
    let pending = world
        .get_resource::<crate::asset_watch::PendingLevelReload>()
        .expect("partial apply asks before reloading over unsaved edits");
    assert_eq!(pending.path, level);
    assert_eq!(agent::stash_list(&world).expect("list").len(), 1);
}

/// VCS-08: stashing and applying rewrite the open level's file, so the open level follows: with
/// unsaved edits the editor asks before reloading.
#[test]
fn vcs08_stash_reloads_the_open_level() {
    let repo = fixture("vcs08-stash-level");
    let level = repo.join("assets/main.level.ron");
    write(&repo, "assets/main.level.ron", b"committed level text\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "level"]);
    let mut world = world_at(&repo);
    world.init_resource::<regia_ecs::reflect::AppTypeRegistry>();
    world.insert_resource(crate::level_io::OpenLevel {
        id: regia_scene::prelude::LevelId::default(),
        path: Some(level.clone()),
    });
    world.insert_resource(crate::command::UndoStack::new());
    world.resource_mut::<crate::command::UndoStack>().mark_dirty();
    write(&repo, "assets/main.level.ron", b"edited level text\n");
    agent::stash_push(&mut world, "level edit").expect("push");
    assert_eq!(
        read_text(&repo, "assets/main.level.ron"),
        "committed level text\n"
    );
    let pending = world
        .remove_resource::<crate::asset_watch::PendingLevelReload>()
        .expect("asks before reloading over unsaved edits");
    assert_eq!(pending.path, level);
    agent::stash_apply(&mut world, 0).expect("apply");
    assert_eq!(read_text(&repo, "assets/main.level.ron"), "edited level text\n");
    assert!(
        world
            .get_resource::<crate::asset_watch::PendingLevelReload>()
            .is_some(),
        "apply asks too"
    );
}

/// Opens the panel on `tab` in `world`, with `edit` applied to it first.
fn open_panel(world: &mut World, tab: panel::VcsTab, edit: impl FnOnce(&mut panel::VcsPanel)) {
    let mut opened = panel::VcsPanel::default();
    opened.open = true;
    opened.tab = tab;
    edit(&mut opened);
    world.insert_resource(opened);
}

/// Presses Enter on the control named `name`, reached with Tab.
fn press(ctx: &egui::Context, size: [f32; 2], name: &str, draw: &mut impl FnMut(&mut egui::Ui)) {
    use crate::canvas_keys::test_input::{frame, key, tab_to};
    tab_to(ctx, size, name, false, 60, &mut *draw);
    frame(
        ctx,
        size,
        vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        &mut *draw,
    );
    frame(ctx, size, vec![], &mut *draw);
}

fn notice(world: &World) -> Option<(bool, String)> {
    world.resource::<panel::VcsPanel>().notice.clone()
}

/// VCS-03: the no-repository state offers Set up revision control; one press from the keyboard
/// leaves a clean status. Every control of that state is named.
#[test]
fn vcs03_the_panel_sets_up_revision_control_from_the_keyboard() {
    use crate::canvas_keys::test_input::frame;
    let dir = TempDir::new("vcs03-panel-setup");
    write(&dir, "assets/tex.png", &[137, 80, 78, 71, 9]);
    let mut world = world_at(&dir);
    refresh_now(&mut world);
    assert!(matches!(
        world.get_resource::<VcsStatus>().map(|s| &s.state),
        Some(VcsState::NoRevisionControl)
    ));
    open_panel(&mut world, panel::VcsTab::Changes, |panel| {
        panel.author_name = "Panel Author".into();
        panel.author_email = "panel@example.invalid".into();
    });
    let ctx = egui::Context::default();
    let size = [700.0, 1000.0];
    let mut draw = panel_draw(&mut world);
    frame(&ctx, size, vec![], &mut draw);
    let update = frame(&ctx, size, vec![], &mut draw);
    assert_eq!(crate::a11y_audit::unnamed_widgets(&update), Vec::<String>::new());
    press(&ctx, size, "Set up revision control", &mut draw);
    let update = frame(&ctx, size, vec![], &mut draw);
    assert_eq!(crate::a11y_audit::unnamed_widgets(&update), Vec::<String>::new());
    drop(draw);
    let Some(status) = cached(&world) else {
        panic!(
            "not ready: {:?}",
            world.get_resource::<VcsStatus>().map(|s| &s.state)
        );
    };
    assert_eq!(status.changed_count(), 0, "{status:?}");
    assert!(status.head.is_some());
    assert_eq!(
        git(&dir, &["log", "-1", "--format=%an %s"]).trim(),
        format!("Panel Author {}", setup::FIRST_COMMIT_MESSAGE)
    );
    let (error, text) = notice(&world).expect("notice");
    assert!(!error && text.starts_with("Revision control is set up"), "{text}");
}

/// VCS-04: Merge into current and Delete branch each ask first, then act; amend asks first and
/// replaces the last commit's message.
#[test]
fn vcs04_the_panel_merges_deletes_and_amends_with_confirmation() {
    use crate::canvas_keys::test_input::frame;
    let repo = fixture("vcs04-panel");
    git(&repo, &["checkout", "-q", "-b", "side"]);
    write(&repo, "assets/side.txt", b"side\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "on side"]);
    git(&repo, &["checkout", "-q", "main"]);
    let mut world = world_at(&repo);
    refresh_now(&mut world);
    let branches = GitDriver::open(&repo, GitProgram::default())
        .expect("driver")
        .branches()
        .expect("branches");
    open_panel(&mut world, panel::VcsTab::Changes, |panel| {
        panel.branches = branches;
        panel.branch_target = "side".into();
    });
    let ctx = egui::Context::default();
    let size = [700.0, 1000.0];
    let before = git(&repo, &["rev-parse", "main"]);
    let mut draw = panel_draw(&mut world);
    frame(&ctx, size, vec![], &mut draw);
    let update = frame(&ctx, size, vec![], &mut draw);
    assert_eq!(crate::a11y_audit::unnamed_widgets(&update), Vec::<String>::new());
    press(&ctx, size, "Merge into current…", &mut draw);
    // Nothing happens before the confirmation.
    assert_eq!(git(&repo, &["rev-parse", "main"]), before);
    assert!(!repo.join("assets/side.txt").exists());
    press(&ctx, size, "Merge", &mut draw);
    drop(draw);
    assert!(repo.join("assets/side.txt").exists(), "merged");
    assert_eq!(
        notice(&world),
        Some((false, "Fast-forwarded to side".to_string()))
    );
    world.resource_mut::<panel::VcsPanel>().branch_target = "side".into();
    let mut draw = panel_draw(&mut world);
    frame(&ctx, size, vec![], &mut draw);
    press(&ctx, size, "Delete branch…", &mut draw);
    assert!(git(&repo, &["branch", "--list", "side"]).contains("side"));
    press(&ctx, size, "Delete", &mut draw);
    drop(draw);
    assert_eq!(git(&repo, &["branch", "--list", "side"]).trim(), "");
    assert_eq!(notice(&world), Some((false, "Deleted branch side".to_string())));
    world.resource_mut::<panel::VcsPanel>().message = "on side, amended".into();
    let mut draw = panel_draw(&mut world);
    frame(&ctx, size, vec![], &mut draw);
    press(&ctx, size, "Amend last commit…", &mut draw);
    assert_eq!(git(&repo, &["log", "-1", "--format=%s"]).trim(), "on side");
    let update = frame(&ctx, size, vec![], &mut draw);
    assert_eq!(crate::a11y_audit::unnamed_widgets(&update), Vec::<String>::new());
    press(&ctx, size, "Amend", &mut draw);
    drop(draw);
    assert_eq!(
        git(&repo, &["log", "--format=%s"]).trim(),
        "on side, amended\nfirst"
    );
    let (error, text) = notice(&world).expect("notice");
    assert!(!error && text.starts_with("Amended the last commit"), "{text}");
}

/// VCS-08: the Stashes tab stashes the changes, lists the entry, applies it and drops it after the
/// confirmation, all from the keyboard.
#[test]
fn vcs08_the_panel_stashes_applies_and_drops_from_the_keyboard() {
    use crate::canvas_keys::test_input::frame;
    let repo = fixture("vcs08-panel");
    write(&repo, "assets/a.txt", b"stashed edit\n");
    let mut world = world_at(&repo);
    refresh_now(&mut world);
    open_panel(&mut world, panel::VcsTab::Stashes, |panel| {
        panel.stash_message = "panel wip".into();
    });
    let ctx = egui::Context::default();
    let size = [700.0, 1000.0];
    let mut draw = panel_draw(&mut world);
    frame(&ctx, size, vec![], &mut draw);
    let update = frame(&ctx, size, vec![], &mut draw);
    assert_eq!(crate::a11y_audit::unnamed_widgets(&update), Vec::<String>::new());
    press(&ctx, size, "Stash changes", &mut draw);
    assert_eq!(read_text(&repo, "assets/a.txt"), "one\ntwo\n");
    let update = frame(&ctx, size, vec![], &mut draw);
    assert_eq!(crate::a11y_audit::unnamed_widgets(&update), Vec::<String>::new());
    press(&ctx, size, "Apply", &mut draw);
    assert_eq!(read_text(&repo, "assets/a.txt"), "stashed edit\n");
    press(&ctx, size, "Drop…", &mut draw);
    drop(draw);
    assert_eq!(world.resource::<panel::VcsPanel>().stashes.len(), 1, "asks first");
    let mut draw = panel_draw(&mut world);
    press(&ctx, size, "Drop", &mut draw);
    drop(draw);
    let panel = world.resource::<panel::VcsPanel>();
    assert!(panel.stashes.is_empty(), "{:?}", panel.stashes);
    assert_eq!(panel.notice, Some((false, "Dropped stash entry 0".to_string())));
    assert_eq!(git(&repo, &["stash", "list"]).trim(), "");
}

/// If a step after `git init` fails (such as `git add` when an LFS clean filter fails), setup
/// removes the new `.git` directory and leaves every user file untouched.
#[cfg(unix)]
#[test]
fn rv2_vcs03_setup_rolls_back_git_on_add_failure_and_keeps_user_files() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = TempDir::new("rv2-vcs03-add-fail");
    let project = dir.join("project");
    write(&project, "assets/a.txt", b"user text\n");
    write(&project, "assets/tex.png", &[137, 80, 78, 71, 42]);
    let wrapper = dir.join("git-fail-add");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"add\" ]; then\n    echo \"simulated lfs clean filter failure\" >&2\n    exit 1\n  fi\ndone\nexec git \"$@\"\n",
    )
    .expect("wrapper");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let identity = setup::Identity {
        name: "Setup Author".into(),
        email: "setup@example.invalid".into(),
    };
    let error = setup::set_up(&project, &GitProgram(wrapper), Some(&identity)).expect_err("add fails");
    assert_eq!(error.code, "git_failed", "{}", error.message);
    assert!(
        !project.join(".git").exists(),
        "a failed add must roll back the new .git directory"
    );
    assert_eq!(read_text(&project, "assets/a.txt"), "user text\n");
    assert_eq!(
        std::fs::read(project.join("assets/tex.png")).expect("png"),
        vec![137, 80, 78, 71, 42]
    );
}

/// A pre-existing non-worktree `.git` entry in the project directory is refused and never deleted.
#[test]
fn rv2_vcs03_setup_refuses_preexisting_git_entry_without_deleting_it() {
    let dir = TempDir::new("rv2-vcs03-preexisting-git");
    write(&dir, ".git/sentinel.txt", b"keep me\n");
    write(&dir, "assets/a.txt", b"user file\n");
    let identity = setup::Identity {
        name: "Setup Author".into(),
        email: "setup@example.invalid".into(),
    };
    let error = setup::set_up(&dir, &GitProgram::default(), Some(&identity)).expect_err("preexisting .git");
    assert_eq!(error.code, "already_set_up", "{}", error.message);
    assert_eq!(read_text(&dir, ".git/sentinel.txt"), "keep me\n");
    assert_eq!(read_text(&dir, "assets/a.txt"), "user file\n");
}

/// `merge_branch` must not run `git merge --abort` on a pre-existing merge already in progress.
#[test]
fn rv2_vcs04_merge_does_not_abort_preexisting_merge_head() {
    let repo = fixture("rv2-vcs04-preexisting-merge");
    write(&repo, "game/assets/g.txt", b"game\n");
    write(&repo, "other/shared.txt", b"base\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "layout"]);
    git(&repo, &["checkout", "-q", "-b", "other-clash"]);
    write(&repo, "other/shared.txt", b"theirs\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "other clash"]);
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["checkout", "-q", "-b", "extra"]);
    write(&repo, "game/assets/extra.txt", b"extra\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "extra commit"]);
    git(&repo, &["checkout", "-q", "main"]);
    write(&repo, "other/shared.txt", b"ours\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "main edit"]);
    // Leave an external merge conflict outside the project subdirectory so project status is clean
    // while MERGE_HEAD exists at the repository root.
    let status = std::process::Command::new("git")
        .args(["merge", "--no-edit", "other-clash"])
        .current_dir(&*repo)
        .status()
        .expect("git merge");
    assert!(!status.success(), "external merge stops on conflict");
    assert!(repo.join(".git/MERGE_HEAD").is_file());
    let mut world = world_at(&repo.join("game"));
    let err = call(
        &mut world,
        "editor.vcs_branch",
        json!({ "action": "merge", "name": "extra", "confirm": true }),
    )
    .expect_err("merge refused while another merge is open");
    assert_eq!(code(&err), "conflicts", "{}", err.message);
    assert!(
        repo.join(".git/MERGE_HEAD").is_file(),
        "the pre-existing MERGE_HEAD must remain untouched"
    );
}

/// Merging a local branch resolves `refs/heads/<name>` even when a tag shares the same name.
#[test]
fn rv2_vcs04_merge_branch_ignores_same_named_tag() {
    let repo = fixture("rv2-vcs04-tag-collision");
    git(&repo, &["checkout", "-q", "-b", "release"]);
    write(&repo, "assets/from_branch.txt", b"branch content\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "release branch"]);
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["tag", "release", "HEAD"]);
    write(&repo, "assets/main_only.txt", b"main content\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "main progress"]);
    let mut world = world_at(&repo);
    let merged = call(
        &mut world,
        "editor.vcs_branch",
        json!({ "action": "merge", "name": "release", "confirm": true }),
    )
    .expect("merge branch despite colliding tag");
    assert_eq!(merged["merge"]["up_to_date"], false, "{merged}");
    assert_eq!(read_text(&repo, "assets/from_branch.txt"), "branch content\n");
}

/// Deleting an unmerged branch in the panel requires two confirmations ("Delete", then "Delete
/// anyway"), and detached HEAD shows a readable label in branch confirmations.
#[test]
fn rv2_vcs04_panel_unmerged_delete_double_confirm_and_detached_head() {
    use crate::canvas_keys::test_input::{frame, labels_of};
    let repo = fixture("rv2-vcs04-double-confirm");
    git(&repo, &["checkout", "-q", "-b", "unmerged"]);
    write(&repo, "assets/unmerged.txt", b"keep\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "unmerged work"]);
    git(&repo, &["checkout", "-q", "main"]);
    let mut world = world_at(&repo);
    refresh_now(&mut world);
    let branches = GitDriver::open(&repo, GitProgram::default())
        .expect("driver")
        .branches()
        .expect("branches");
    open_panel(&mut world, panel::VcsTab::Changes, |panel| {
        panel.branches = branches;
        panel.branch_target = "unmerged".into();
    });
    let ctx = egui::Context::default();
    let size = [700.0, 1000.0];
    let mut draw = panel_draw(&mut world);
    frame(&ctx, size, vec![], &mut draw);
    press(&ctx, size, "Delete branch…", &mut draw);
    press(&ctx, size, "Delete", &mut draw);
    let update = frame(&ctx, size, vec![], &mut draw);
    drop(draw);
    // First confirmation refuses an unmerged branch and opens the second confirmation.
    assert!(
        git(&repo, &["branch", "--list", "unmerged"]).contains("unmerged"),
        "first confirm must not delete an unmerged branch"
    );
    let buttons = labels_of(&update, egui::accesskit::Role::Button);
    assert!(
        buttons.iter().any(|b| b == "Delete anyway"),
        "second confirmation offers Delete anyway: {buttons:?}"
    );
    let mut draw = panel_draw(&mut world);
    press(&ctx, size, "Delete anyway", &mut draw);
    drop(draw);
    assert_eq!(git(&repo, &["branch", "--list", "unmerged"]).trim(), "");
    // Detached HEAD must not produce an empty target branch name in the merge prompt.
    git(&repo, &["branch", "side"]);
    git(&repo, &["checkout", "-q", "--detach", "HEAD"]);
    refresh_now(&mut world);
    let branches = GitDriver::open(&repo, GitProgram::default())
        .expect("driver")
        .branches()
        .expect("branches");
    {
        let mut p = world.resource_mut::<panel::VcsPanel>();
        p.branches = branches;
        p.branch_target = "side".into();
    }
    let mut draw = panel_draw(&mut world);
    frame(&ctx, size, vec![], &mut draw);
    press(&ctx, size, "Merge into current…", &mut draw);
    let mut output = ctx.run_ui(crate::canvas_keys::test_input::raw(size, Vec::new()), &mut draw);
    output.textures_delta.clear();
    drop(draw);
    fn collect_text(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect_text(s, out)),
            egui::Shape::Text(text) => out.push(text.galley.text().to_string()),
            _ => {}
        }
    }
    let mut labels = Vec::new();
    for clipped in &output.shapes {
        collect_text(&clipped.shape, &mut labels);
    }
    assert!(
        labels.iter().any(|l| l.contains("Merge side into (detached)")),
        "detached merge confirmation should name (detached): {labels:?}"
    );
    assert!(
        !labels.iter().any(|l| l.contains("into ?")),
        "detached merge confirmation must not have an empty branch name: {labels:?}"
    );
}

/// `editor.vcs_stash` returns `entry` on `apply` and `drop`, and a conflicting `apply` lists the
/// conflicted path in the `merge_conflicts` message.
#[test]
fn rv2_vcs08_stash_apply_and_drop_return_entry_and_conflict_paths() {
    let repo = fixture("rv2-vcs08-entry-conflicts");
    let mut world = world_at(&repo);
    write(&repo, "assets/a.txt", b"stashed line\n");
    let pushed = call(
        &mut world,
        "editor.vcs_stash",
        json!({ "action": "push", "message": "stash-one" }),
    )
    .expect("push");
    let pushed_id = pushed["entry"]["id"].as_str().expect("id").to_string();
    let applied = call(
        &mut world,
        "editor.vcs_stash",
        json!({ "action": "apply", "index": 0 }),
    )
    .expect("apply");
    assert_eq!(applied["entry"]["id"], pushed_id, "{applied}");
    // Reset and commit a conflicting edit to assets/a.txt, then apply the same stash.
    git(&repo, &["checkout", "-q", "--", "assets/a.txt"]);
    write(&repo, "assets/a.txt", b"conflicting main line\n");
    git(&repo, &["add", "assets/a.txt"]);
    git(&repo, &["commit", "-q", "-m", "conflict base"]);
    let conflict = call(
        &mut world,
        "editor.vcs_stash",
        json!({ "action": "apply", "index": 0 }),
    )
    .expect_err("stash conflict");
    assert_eq!(code(&conflict), "merge_conflicts", "{}", conflict.message);
    assert!(
        conflict.message.contains("assets/a.txt"),
        "conflict message should name the conflicted path: {}",
        conflict.message
    );
    git(&repo, &["reset", "-q", "--hard", "HEAD"]);
    let dropped = call(
        &mut world,
        "editor.vcs_stash",
        json!({ "action": "drop", "index": 0, "confirm": true }),
    )
    .expect("drop");
    assert_eq!(dropped["entry"]["id"], pushed_id, "{dropped}");
}

/// `editor.vcs_amend` rejects a blank message before staging `paths` and accepts `paths: null`.
#[test]
fn rv2_vcs04_amend_blank_message_does_not_stage_paths() {
    let repo = fixture("rv2-vcs04-amend-order");
    let mut world = world_at(&repo);
    write(&repo, "assets/a.txt", b"unstaged edit\n");
    let blank = call(
        &mut world,
        "editor.vcs_amend",
        json!({ "message": "   ", "paths": ["assets/a.txt"], "confirm": true }),
    )
    .expect_err("blank message");
    assert_eq!(code(&blank), "empty_message");
    let status = call(&mut world, "editor.vcs_status", json!({})).expect("status");
    assert_eq!(
        status["staged"],
        json!([]),
        "rejecting a blank message must not stage paths as a side effect: {status}"
    );
    let kept = call(
        &mut world,
        "editor.vcs_amend",
        json!({ "paths": null, "confirm": true }),
    )
    .expect("paths null treated as absent");
    assert!(kept["commit"].as_str().is_some_and(|c| c.len() >= 40));
}

/// Merging a branch that changes the open level notifies the level reload path (asking first when
/// the open level has unsaved edits).
#[test]
fn rv2_vcs04_merge_reloads_open_level() {
    let repo = fixture("rv2-vcs04-merge-level");
    let level = repo.join("assets/main.level.ron");
    write(&repo, "assets/main.level.ron", b"base level\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "level base"]);
    git(&repo, &["checkout", "-q", "-b", "level-edit"]);
    write(&repo, "assets/main.level.ron", b"merged level\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "level branch"]);
    git(&repo, &["checkout", "-q", "main"]);
    let mut world = world_at(&repo);
    world.init_resource::<regia_ecs::reflect::AppTypeRegistry>();
    world.insert_resource(crate::level_io::OpenLevel {
        id: regia_scene::prelude::LevelId::default(),
        path: Some(level.clone()),
    });
    world.insert_resource(crate::command::UndoStack::new());
    world.resource_mut::<crate::command::UndoStack>().mark_dirty();
    call(
        &mut world,
        "editor.vcs_branch",
        json!({ "action": "merge", "name": "level-edit", "confirm": true }),
    )
    .expect("merge level branch");
    assert_eq!(read_text(&repo, "assets/main.level.ron"), "merged level\n");
    let pending = world
        .get_resource::<crate::asset_watch::PendingLevelReload>()
        .expect("merge over unsaved open level asks before reloading");
    assert_eq!(pending.path, level);
}
