// SPDX-License-Identifier: MPL-2.0
//! Agent file access stays inside its roots (ADR-16773): the shared escape table
//! (`regia_test_utils::path_escapes`) through the request-path resolvers and through live methods,
//! and the paths that must keep working.

use std::path::Path;

use regia_agent::protocol::RpcError;
use regia_agent::{AgentSettings, LocalReply, call_local};
use regia_app::prelude::*;
use regia_test_utils::path_escapes::{
    EscapeAccess, PathEscapes, SpecialFiles, answers_at_once, symlink_dir, symlink_file,
};
use serde_json::{Value, json};

const FILE: &str = "guard.statetree.ron";
const TREE: &str =
    r#"(format_version: 2, root: "Root", states: [(name: "Root", children: ["Idle"]), (name: "Idle")])"#;

fn table() -> PathEscapes {
    // Not the system temp directory, which some rules allow.
    let table = PathEscapes::new(Path::new(env!("CARGO_TARGET_TMPDIR")), FILE, TREE.as_bytes());
    for (name, why) in table.skipped() {
        println!("skipped: {name}: {why}");
    }
    table
}

fn world(project: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(AgentSettings {
        project_dir: Some(project.to_path_buf()),
    });
    // A successful edit records provenance and reads the frame count.
    world.insert_resource(Time::default());
    world
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, None) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} deferred; these methods answer immediately"),
    }
}

fn read(world: &mut World, path: &str) -> Result<Value, RpcError> {
    call(world, "statetree.compile", json!({ "path": path }))
}

fn write(world: &mut World, path: &str, create: bool) -> Result<Value, RpcError> {
    let ops = if create {
        json!([{ "op": "add_state", "name": "Root" }])
    } else {
        json!([{ "op": "add_state", "name": "Alert", "parent": "Root" }])
    };
    call(
        world,
        "ai.statetree_edit",
        json!({ "path": path, "create": create, "save": true, "ops": ops }),
    )
}

fn path_reason(error: &RpcError) -> Option<&str> {
    error.data.as_ref()?.get("path_reason")?.as_str()
}

/// Every row, read and written through live methods. All failures are listed at once, so a red run
/// names each open escape.
#[test]
fn every_escape_is_refused_by_the_methods() {
    let table = table();
    let mut open = Vec::new();
    for case in table.cases() {
        for access in case.access {
            let mut world = world(table.project());
            let reply = match access {
                EscapeAccess::Read => read(&mut world, &case.path),
                EscapeAccess::Write => {
                    let exists = table.project().join(&case.path).exists();
                    write(&mut world, &case.path, !exists)
                }
            };
            if let Ok(reply) = reply {
                open.push(format!("{} ({access:?}, {}): {reply}", case.name, case.path));
            }
            table.assert_outside_untouched(case.name);
        }
    }
    assert!(open.is_empty(), "accepted:\n{}", open.join("\n"));
}

/// A FIFO nobody writes to, a socket, a folder and a device at a project path: a method answers with
/// an error at once instead of waiting, whether it reads or writes.
#[test]
fn a_special_file_in_the_project_never_blocks_a_method() {
    let table = table();
    let special = SpecialFiles::new(table.project(), FILE);
    for (name, why) in &special.skipped {
        println!("skipped: {name}: {why}");
    }
    for (name, path) in &special.rows {
        // The device lies outside the project, where the escape table's rows already are.
        let Ok(path) = path.strip_prefix(table.project()) else {
            continue;
        };
        for (what, writes) in [("read", false), ("write", true)] {
            let project = table.project().to_path_buf();
            let path = path.to_string_lossy().into_owned();
            let context = format!("{what} of a {name}");
            let reply = answers_at_once(&context, move || {
                let mut world = world(&project);
                if writes {
                    write(&mut world, &path, false)
                } else {
                    read(&mut world, &path)
                }
            });
            assert!(reply.is_err(), "{context}: {reply:?}");
        }
    }
}

/// The resolvers name the broken rule. A hard link is no resolver's business (a read of one is
/// allowed), so its row is held to the write below.
#[test]
fn every_escape_is_named_by_the_resolvers() {
    use regia_agent::req_path::{allowed_path, document_path, project_file, project_path};
    let table = table();
    let world = world(table.project());
    let mut wrong = Vec::new();
    for case in table.cases() {
        if case.reasons == ["path_hard_link"] {
            continue;
        }
        let mut answers = vec![
            ("project_path", project_path(&world, "path", &case.path)),
            ("document_path", document_path(&world, "path", &case.path)),
            ("allowed_path", allowed_path(&world, "path", &case.path)),
        ];
        if case.access.contains(&EscapeAccess::Read) {
            answers.push(("project_file", project_file(&world, "path", &case.path)));
        }
        for (rule, answer) in answers {
            let reason = answer.as_ref().err().and_then(path_reason);
            if !reason.is_some_and(|reason| case.reasons.contains(&reason)) {
                wrong.push(format!(
                    "{} ({}) through {rule}: {answer:?}",
                    case.name, case.path
                ));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "not refused, or misnamed:\n{}",
        wrong.join("\n")
    );
}

/// A project file that shares its data with a file outside is not written, whichever way the method
/// writes; the refusal says so. Reading it stays allowed: an overlay publishes its files into the
/// project as hard links.
#[test]
fn a_hard_linked_file_is_read_and_not_written() {
    let table = table();
    if std::fs::hard_link(table.secret_file(), table.project().join("shared.statetree.ron")).is_err() {
        println!("skipped: no hard links here");
        return;
    }
    let mut world = world(table.project());
    let reply = read(&mut world, "shared.statetree.ron").expect("reading a hard link is allowed");
    assert_eq!(reply["ok"], json!(true), "{reply}");

    let error = write(&mut world, "shared.statetree.ron", false).expect_err("a hard link was written");
    let data = error.data.as_ref().expect("error data");
    assert_eq!(data["code"], "F0002", "{error:?}");
    assert_eq!(data["reason"], "path_outside_project", "{error:?}");
    assert_eq!(data["path_reason"], "path_hard_link", "{error:?}");
    assert!(data["hint"].as_str().is_some_and(|hint| !hint.is_empty()));
    table.assert_outside_untouched("hard link");
    // No temp file is left beside it.
    assert!(!table.project().join("shared.statetree.ron.new").exists());

    // The way out the hint names: a copy is the project's own file.
    std::fs::remove_file(table.project().join("shared.statetree.ron")).expect("unlink");
    std::fs::copy(table.secret_file(), table.project().join("shared.statetree.ron")).expect("copy");
    write(&mut world, "shared.statetree.ron", false).expect("a copy is writable");
}

/// The confinement must not cost the ordinary paths: new and existing files, new folders, and a
/// file reached through a link that stays in the project.
#[test]
fn paths_inside_the_project_still_work() {
    let table = table();
    let project = table.project();
    let mut world = world(project);
    write(&mut world, "ai/new/guard.statetree.ron", true).expect("a new file in new folders");
    std::fs::write(project.join("sub/own.statetree.ron"), TREE).expect("file");
    read(&mut world, "sub/own.statetree.ron").expect("a plain read");
    write(&mut world, "sub/own.statetree.ron", false).expect("a plain write");
    assert!(
        std::fs::read_to_string(project.join("sub/own.statetree.ron"))
            .expect("file")
            .contains("Alert")
    );

    if symlink_dir(&project.join("sub"), &project.join("inner")).is_err() {
        println!("skipped: no symlinks here");
        return;
    }
    symlink_file(
        &project.join("sub/own.statetree.ron"),
        &project.join("inner.statetree.ron"),
    )
    .expect("file link");
    read(&mut world, "inner/own.statetree.ron").expect("a read through an inner folder link");
    read(&mut world, "inner.statetree.ron").expect("a read through an inner file link");
    write(&mut world, "inner/made.statetree.ron", true).expect("a write through an inner folder link");
    assert!(project.join("sub/made.statetree.ron").is_file());
}
