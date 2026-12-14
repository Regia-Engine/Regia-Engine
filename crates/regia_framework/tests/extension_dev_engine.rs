// SPDX-License-Identifier: MPL-2.0
//! ADR-13370: a game's development run finds the engine it builds against through the project's
//! `regia` path dependency and discovers that engine's `extensions/` as the editor does. Fixed app
//! steps; no GPU, no wall-clock.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_app::prelude::*;
use regia_framework::extension::discover::{MANIFEST_FILE, engine_dir_for};
use regia_framework::extension::prelude::*;
use regia_framework::extension::{ExtensionPlugin, ExtensionRegistry, ExtensionState, LinkedExtensions};
use regia_test_utils::unique_temp_dir;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

struct Dirs {
    base: PathBuf,
    project: PathBuf,
    engine: PathBuf,
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// An engine checkout with the content-only `engine_kit` and a project that enables it and
/// builds its game crate (`game/Cargo.toml`) against `<engine>/crates/regia`.
fn dirs(tag: &str) -> Dirs {
    let base = unique_temp_dir(tag);
    let engine = base.join("engine");
    let project = base.join("project");
    write(
        &engine.join("extensions/engine_kit").join(MANIFEST_FILE),
        "format_version = 1\nid = \"engine_kit\"\nversion = \"1.0.0\"\n[[content]]\nroot = \"content\"\n",
    );
    write(&engine.join("extensions/engine_kit/content/a.txt"), "a");
    write(
        &project.join("Regia.toml"),
        "[project]\nname = \"dev\"\n\n[extensions]\nenabled = [\"engine_kit\"]\n",
    );
    write(
        &project.join("game/Cargo.toml"),
        "[package]\nname = \"dev\"\nversion = \"0.1.0\"\n\n[dependencies]\nregia = { path = \"../../engine/crates/regia\" }\n",
    );
    Dirs {
        base,
        project,
        engine,
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    std::fs::canonicalize(a).unwrap() == std::fs::canonicalize(b).unwrap()
}

#[test]
fn the_engine_is_found_through_the_regia_path_dependency() {
    let d = dirs("ext-dev-engine-dep");
    let found = engine_dir_for(&d.project, None).expect("the game crate names the engine");
    assert!(same_dir(&found, &d.engine), "{}", found.display());

    // A workspace dependency in the project's root manifest counts too.
    std::fs::remove_file(d.project.join("game/Cargo.toml")).unwrap();
    assert_eq!(engine_dir_for(&d.project, None), None, "no dependency, no engine");
    write(
        &d.project.join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.dependencies]\nregia = { path = \"../engine/crates/regia\" }\n",
    );
    let found = engine_dir_for(&d.project, None).expect("workspace dependency");
    assert!(same_dir(&found, &d.engine), "{}", found.display());

    // A dependency that is not the engine's `crates/regia` is not an engine.
    write(
        &d.project.join("Cargo.toml"),
        "[workspace.dependencies]\nregia = { path = \"../engine/other/regia\" }\n",
    );
    assert_eq!(engine_dir_for(&d.project, None), None);

    // An invalid root manifest does not hide a valid launcher dependency.
    write(&d.project.join("Cargo.toml"), "not valid TOML [");
    write(
        &d.project.join("launcher/Cargo.toml"),
        "[dependencies]\nregia = { path = \"../../engine/crates/regia\" }\n",
    );
    let found = engine_dir_for(&d.project, None).expect("launcher dependency");
    assert!(same_dir(&found, &d.engine));
}

#[test]
fn the_environment_names_the_engine_before_the_manifests() {
    let d = dirs("ext-dev-engine-env");
    let other = d.base.join("other");
    std::fs::create_dir_all(other.join("extensions")).unwrap();
    assert_eq!(engine_dir_for(&d.project, Some(&other)), Some(other.clone()));
    // A directory without `extensions/` is no engine to discover from.
    let empty = d.base.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    assert_eq!(engine_dir_for(&d.project, Some(&empty)), None);
    // An empty value is unset.
    let found = engine_dir_for(&d.project, Some(Path::new(""))).expect("manifest");
    assert!(same_dir(&found, &d.engine));
}

#[derive(Default)]
struct Linked;

impl RegiaExtension for Linked {
    fn id(&self) -> &str {
        "linked_game"
    }

    fn build(&self, _cx: &mut ExtensionContext<'_>) -> Result<(), ExtensionError> {
        Ok(())
    }
}

#[test]
fn a_dev_run_lists_and_loads_the_engine_extensions() {
    let d = dirs("ext-dev-engine-run");
    let linked = LinkedExtensions {
        extensions: vec![Arc::new(Linked)],
        manifests: Vec::new(),
        config: "",
    };
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(ExtensionPlugin::for_game(Some(d.project.clone()), linked));
    app.update();
    let registry = app.world().resource::<ExtensionRegistry>();
    let diagnostics: Vec<String> = registry
        .diagnostics()
        .iter()
        .map(|diag| format!("{} {}", diag.id, diag.code))
        .collect();
    assert_eq!(
        registry.state("engine_kit"),
        Some(ExtensionState::Active),
        "{diagnostics:?}"
    );
    let kit = registry.discovered("engine_kit").unwrap();
    assert!(
        same_dir(Path::new(&kit.path), &d.engine.join("extensions/engine_kit")),
        "loaded from the engine root: {}",
        kit.path
    );
    assert_eq!(registry.mounts().list().len(), 1, "its content is mounted");
}

/// Linked game code is built from an engine manifest, alongside content-only discovery.
#[test]
fn a_dev_run_builds_linked_code_from_the_engine_extensions() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct EngineCode(Arc<AtomicUsize>);
    impl RegiaExtension for EngineCode {
        fn id(&self) -> &str {
            "engine_code"
        }

        fn build(&self, _cx: &mut ExtensionContext<'_>) -> Result<(), ExtensionError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    let d = dirs("ext-dev-engine-linked-code");
    write(
        &d.engine.join("extensions/engine_code").join(MANIFEST_FILE),
        "format_version = 1\nid = \"engine_code\"\nversion = \"1.0.0\"\ncapabilities = [\"systems\"]\n\n[[code]]\ncrate = \"fixture_engine_code\"\naudience = [\"game\"]\n",
    );
    write(
        &d.project.join("Regia.toml"),
        "[project]\nname = \"dev\"\n\n[extensions]\nenabled = [\"engine_code\", \"engine_kit\"]\n",
    );
    let builds = Arc::new(AtomicUsize::new(0));
    let linked = LinkedExtensions {
        extensions: vec![Arc::new(EngineCode(Arc::clone(&builds)))],
        manifests: Vec::new(),
        config: "",
    };
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(ExtensionPlugin::for_game(Some(d.project.clone()), linked));
    app.update();
    let registry = app.world().resource::<ExtensionRegistry>();
    assert_eq!(registry.state("engine_code"), Some(ExtensionState::Active));
    assert_eq!(registry.state("engine_kit"), Some(ExtensionState::Active));
    assert_eq!(
        registry.mounts().list().len(),
        1,
        "content mounts with linked code"
    );
    let found = registry.discovered("engine_code").expect("engine manifest");
    assert!(same_dir(
        Path::new(&found.path),
        &d.engine.join("extensions/engine_code")
    ));
    assert_eq!(builds.load(Ordering::Relaxed), 1, "the linked engine code ran");
    app.update();
    app.update();
    assert_eq!(builds.load(Ordering::Relaxed), 1, "idle frames do not rebuild it");
}
