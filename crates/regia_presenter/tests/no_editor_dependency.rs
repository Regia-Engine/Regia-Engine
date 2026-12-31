// SPDX-License-Identifier: MPL-2.0
//! The presenter must stay mountable by any egui desktop app: neither the editor crate nor the
//! editor-side asset pipeline may enter its build, with or without features.
//!
//! The check walks the workspace manifests from `regia_presenter` over normal and build
//! dependencies, for every target, and follows optional dependencies as if every feature of every
//! crate were on. Only a workspace crate can depend on the forbidden crates, so registry crates
//! need no walk and the check works offline on a host that has fetched only its own target's
//! packages. Development dependencies are left out on purpose: `regia_agent`'s own tests use the
//! asset pipeline, and those never reach a build that depends on the presenter.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

/// Crates the presenter must never depend on, directly or through another crate.
const FORBIDDEN: &[&str] = &["regia_editor", "regia_asset_pipeline"];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// `cargo metadata` of the workspace manifests (read-only, no network, no lock file change).
fn workspace_metadata() -> Value {
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--locked",
            "--offline",
        ])
        .current_dir(root())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) => panic!("run cargo metadata: {error}"),
    };
    assert!(
        output.status.success(),
        "cargo metadata: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    match serde_json::from_slice(&output.stdout) {
        Ok(metadata) => metadata,
        Err(error) => panic!("cargo metadata JSON: {error}"),
    }
}

/// Every crate reachable from `start`, each with the crate that pulled it in.
fn reachable(metadata: &Value, start: &str) -> BTreeMap<String, Option<String>> {
    let mut edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for package in metadata["packages"].as_array().into_iter().flatten() {
        let targets = package["dependencies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|dependency| dependency["kind"] != "dev")
            .filter_map(|dependency| dependency["name"].as_str());
        if let Some(name) = package["name"].as_str() {
            edges.entry(name).or_default().extend(targets);
        }
    }
    let mut from = BTreeMap::from([(start.to_owned(), None)]);
    let mut queue = VecDeque::from([start]);
    while let Some(name) = queue.pop_front() {
        for next in edges.get(name).into_iter().flatten().copied() {
            if let Entry::Vacant(slot) = from.entry(next.to_owned()) {
                slot.insert(Some(name.to_owned()));
                queue.push_back(next);
            }
        }
    }
    from
}

/// One `presenter -> ... -> crate` chain for each forbidden crate that `from` reaches.
fn forbidden_chains(from: &BTreeMap<String, Option<String>>) -> Vec<String> {
    let mut chains = Vec::new();
    for forbidden in FORBIDDEN {
        if !from.contains_key(*forbidden) {
            continue;
        }
        let mut chain = vec![(*forbidden).to_owned()];
        let mut at = *forbidden;
        while let Some(Some(parent)) = from.get(at) {
            chain.push(parent.clone());
            at = parent;
        }
        chain.reverse();
        chains.push(chain.join(" -> "));
    }
    chains
}

#[test]
fn presenter_does_not_depend_on_the_editor() {
    let metadata = workspace_metadata();
    // The forbidden names are real workspace crates, so a rename cannot turn the check off.
    for forbidden in FORBIDDEN {
        assert!(
            metadata["packages"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|package| package["name"] == *forbidden),
            "`{forbidden}` is not a workspace crate"
        );
    }
    let from = reachable(&metadata, "regia_presenter");
    // The real graph with the agent adapter on and its dependencies walked, not an empty one.
    for required in ["egui", "regia_agent", "regia_core"] {
        assert!(
            from.contains_key(required),
            "the presenter's graph lost `{required}`"
        );
    }
    let chains = forbidden_chains(&from);
    assert!(
        chains.is_empty(),
        "regia_presenter reaches an editor crate (ADR-16639: it must mount without the editor): {chains:?}"
    );
}

/// Optional and build dependencies are followed through other crates and development ones are
/// not, so the check above can fail and fails only for a graph that a build can link.
#[test]
fn an_editor_crate_behind_another_crate_is_reported() {
    let graph = |kind: Value| {
        json!({ "packages": [
            { "name": "regia_presenter", "dependencies": [
                { "name": "helper", "kind": null, "optional": true, "target": "cfg(windows)" },
            ]},
            { "name": "helper", "dependencies": [{ "name": "regia_editor", "kind": kind }]},
            { "name": "regia_editor", "dependencies": [] },
        ]})
    };
    for kind in [Value::Null, json!("build")] {
        assert_eq!(
            forbidden_chains(&reachable(&graph(kind), "regia_presenter")),
            ["regia_presenter -> helper -> regia_editor"]
        );
    }
    assert!(forbidden_chains(&reachable(&graph(json!("dev")), "regia_presenter")).is_empty());
}
