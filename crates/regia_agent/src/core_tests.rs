// SPDX-License-Identifier: MPL-2.0
//! Rules of `regia_agent_core` whose proof needs the dispatcher, the discovery handlers or the plugin.

#![cfg(test)]

use std::path::{Path, PathBuf};

use regia_ecs::prelude::*;
use regia_test_utils::path_escapes::{PathEscapes, symlink_file};
use serde_json::{Value, json};

use crate::confined_fs::swap_after_check;
use crate::contract::{
    CONTRACTS, EXTENSION_CONTRACTS, RELEASE_HOST_CONTRACTS, UNIVERSAL_ERRORS, contract, is_error_code,
};
use crate::protocol::RpcError;
use crate::{extension, schema};

/// `errors.explain` answers every code a contract lists.
#[test]
fn errors_explain_answers_every_contract_code() {
    let mut unknown = Vec::new();
    let editor = contract("editor.dsp_audition").expect("contract");
    for contract in CONTRACTS.iter().chain(RELEASE_HOST_CONTRACTS).chain([editor]) {
        for code in contract.errors {
            if crate::discovery::errors_explain(&json!({ "code": code })).is_err() {
                unknown.push(format!("{}: `{code}`", contract.method));
            }
        }
    }
    assert!(
        unknown.is_empty(),
        "errors.explain does not know:\n{}",
        unknown.join("\n")
    );
}

/// ADR-3206: the render-out rule, which adds the temp dir on its own, refuses an output root that is
/// the whole filesystem.
#[test]
fn render_out_roots_cannot_widen_to_a_whole_filesystem() {
    let root = regia_test_utils::unique_temp_dir("render-out-wide");
    let target = if cfg!(windows) {
        "C:\\Windows\\x"
    } else {
        "/etc/regia-threat-model"
    };
    assert!(
        crate::render_out::resolve_under_roots(
            &root,
            &[PathBuf::from("/"), PathBuf::from("//evil/share")],
            Path::new(target),
        )
        .is_err()
    );
    let _ = std::fs::remove_dir_all(root);
}

/// A project from before the rename (ADR-1388) keeps its agent folder in the legacy directory.
#[test]
fn a_legacy_state_dir_keeps_the_agent_folder() {
    let dir = regia_test_utils::unique_temp_dir("agent-dir-legacy");
    let legacy = dir.join(regia_core::brand::LEGACY_PROJECT_STATE_DIR);
    std::fs::create_dir_all(&legacy).expect("mkdir");
    std::fs::write(legacy.join("agent.toml"), "read_only = true\n").expect("write");
    assert_eq!(crate::endpoint::agent_dir(&dir), legacy.join("agent"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// ADR-1809: every built-in extension method has one contract in [`EXTENSION_CONTRACTS`],
/// whose example fits the extension's schema row and whose codes are well formed.
#[test]
fn every_builtin_extension_method_has_one_extension_contract() {
    let mut world = regia_app::prelude::World::new();
    crate::install_builtin_extensions(&mut world);
    let extension = world.resource::<extension::AgentExtension>();
    let mut methods = crate::builtin_extension_methods();
    methods.sort_unstable();
    let mut contracts: Vec<&str> = EXTENSION_CONTRACTS.iter().map(|c| c.method).collect();
    contracts.sort_unstable();
    assert_eq!(
        methods, contracts,
        "EXTENSION_CONTRACTS names exactly the built-in extension methods"
    );
    assert!(methods.contains(&"curves.set_curve") && methods.contains(&"physics.cloth_stats"));
    let mut problems = Vec::new();
    for contract in EXTENSION_CONTRACTS {
        if schema::method(contract.method).is_some() {
            problems.push(format!("{}: also a schema method", contract.method));
        }
        let Some(schema) = extension.method_schema(contract.method) else {
            problems.push(format!("{}: not an extension method", contract.method));
            continue;
        };
        match serde_json::from_str::<Value>(contract.example) {
            Ok(Value::Object(example)) => {
                for key in example.keys() {
                    if !schema.params.iter().any(|p| p.name == key.as_str()) {
                        problems.push(format!("{}: example names undeclared `{key}`", contract.method));
                    }
                }
                for param in schema.params.iter().filter(|p| p.required) {
                    if !example.contains_key(param.name) {
                        problems.push(format!("{}: example lacks `{}`", contract.method, param.name));
                    }
                }
            }
            _ => problems.push(format!("{}: example is not a JSON object", contract.method)),
        }
        let mut sorted = contract.errors.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        if sorted != contract.errors {
            problems.push(format!("{}: errors are not sorted and unique", contract.method));
        }
        for code in contract.errors {
            if !is_error_code(code) || UNIVERSAL_ERRORS.contains(code) {
                problems.push(format!("{}: bad code `{code}`", contract.method));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "extension contracts:\n{}",
        problems.join("\n")
    );
    assert_eq!(
        contract("curves.set_curve").map(|c| c.method),
        Some("curves.set_curve"),
        "the lookup falls back to the extension table"
    );
}

const FILE: &str = "guard.statetree.ron";
const TREE: &str =
    r#"(format_version: 2, root: "Root", states: [(name: "Root", children: ["Idle"]), (name: "Idle")])"#;

/// The escape fixture plus `own.statetree.ron` and `sub/guard.statetree.ron` in the project, or
/// `None` where the host makes no symlinks.
fn fixture() -> Option<(regia_test_utils::TempDir, PathEscapes)> {
    let temp = regia_test_utils::TempDir::new("confined-fs");
    let table = PathEscapes::new(temp.path(), FILE, TREE.as_bytes());
    std::fs::write(table.project().join("own.statetree.ron"), TREE).expect("own file");
    std::fs::write(table.project().join("sub").join(FILE), TREE).expect("sub file");
    if symlink_file(&table.secret_file(), &table.project().join("probe")).is_err() {
        println!("skipped: no symlinks here");
        return None;
    }
    Some((temp, table))
}

/// Puts a symlink to the secret file where `path` is.
fn swap_file(table: &PathEscapes, path: &Path) {
    let (secret, path) = (table.secret_file(), path.to_path_buf());
    swap_after_check(move || {
        std::fs::remove_file(&path).expect("unlink");
        symlink_file(&secret, &path).expect("link");
    });
}

/// The same swap under a live method: the answer is the uniform refusal, whatever text the handler
/// made of the I/O error, and nothing from outside is in it.
#[test]
fn a_method_names_the_swap() {
    let Some((_temp, table)) = fixture() else { return };
    let mut world = World::new();
    world.insert_resource(crate::AgentSettings {
        project_dir: Some(table.project().to_path_buf()),
    });
    swap_file(&table, &table.project().join("own.statetree.ron"));
    let reply: Result<Value, RpcError> = match crate::call_local(
        &mut world,
        "statetree.compile",
        json!({ "path": "own.statetree.ron" }),
        None,
    ) {
        crate::LocalReply::Done(result) => result,
        crate::LocalReply::Pending(_) => panic!("statetree.compile deferred"),
    };
    let error = reply.expect_err("read a swapped file");
    let data = error.data.as_ref().expect("error data");
    assert_eq!(data["reason"], "path_outside_project", "{error:?}");
    assert_eq!(data["path_reason"], "path_swapped", "{error:?}");
}
