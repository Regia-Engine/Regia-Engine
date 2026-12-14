// SPDX-License-Identifier: MPL-2.0
//! The samples browser's integration checks (`book/agents/samples.md`) and the project thumbnail
//! the editor saves when a project closes (`recent_meta::thumbnail_source`).

use regia_ecs::prelude::*;
use regia_editor::recent_meta;
use regia_editor::samples_browser::{self, Roots};
use regia_editor::shell::EditorShell;

/// Serialises device creation and teardown across this binary's test threads (concurrent Vulkan
/// device churn can live-lock some drivers; ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn project(label: &str) -> (std::path::PathBuf, World) {
    let parent = regia_test_utils::unique_temp_dir(label);
    let mut world = World::new();
    let (created, _) = samples_browser::create_and_open(
        &mut world,
        &Roots::default(),
        "template/blank",
        &parent,
        Some("thumb_game"),
        true,
    )
    .expect("the template is copied and opened");
    (created.root, world)
}

/// Checkout path as a copied manifest stores it: forward slashes, without Windows' `\\?\` prefix.
fn cargo_checkout_path(path: &std::path::Path) -> String {
    regia_editor::save_all_dialog::user_path_text(&path.display().to_string()).replace('\\', "/")
}

#[test]
fn closing_a_project_writes_its_thumbnail() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = match regia_render::RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
    };
    let (root, mut world) = project("thumb-close");
    let root = root.canonicalize().expect("root");
    assert_eq!(
        recent_meta::thumbnail_source(&root),
        None,
        "no picture before the close"
    );
    let mut shell = EditorShell::new(Some(device), Some(root.clone()));
    // The exit every close path ends in (window close, Save and exit, quit.request).
    shell.exit_cleanup_with(&mut world);
    let file = recent_meta::thumbnail_source(&root).expect("the close saved the project's picture");
    assert!(
        file.ends_with(recent_meta::VIEWPORT_THUMBNAIL),
        "{}",
        file.display()
    );
    let picture = image::open(&file).expect("a PNG").to_rgba8();
    assert!(picture.width() <= recent_meta::THUMBNAIL_PX && picture.height() <= recent_meta::THUMBNAIL_PX);
    assert!(
        picture.width() > 16 && picture.height() > 16,
        "{}x{}",
        picture.width(),
        picture.height()
    );
    assert!(
        picture
            .pixels()
            .any(|p| p.0[..3] != picture.get_pixel(0, 0).0[..3]),
        "a picture of a scene, not one flat color"
    );
}

#[test]
fn a_close_without_a_render_device_saves_no_thumbnail_and_does_not_fail() {
    let (root, mut world) = project("thumb-nodevice");
    let root = root.canonicalize().expect("root");
    let mut shell = EditorShell::new(None, Some(root.clone()));
    assert!(shell.save_project_thumbnail(&mut world).is_err());
    shell.exit_cleanup_with(&mut world);
    assert_eq!(recent_meta::thumbnail_source(&root), None);
}

/// KI-ED-012: `editor.save_all` from an agent saves the project's thumbnail like the menu's Save
/// all does, drawn through the render device the editor world holds.
#[test]
fn an_agent_save_all_writes_the_project_thumbnail() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = match regia_render::RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
    };
    let root = regia_test_utils::unique_temp_dir("thumb-agent-save");
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    std::fs::write(root.join("Regia.toml"), "[project]\nname = \"thumb_agent\"\n").expect("manifest");
    let root = root.canonicalize().expect("root");
    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let open = regia_editor::level_io::new_level(app.world_mut());
    let world = app.world_mut();
    world.insert_resource(open);
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    world.insert_resource(device);
    // The level has unsaved edits (a clean level is skipped by Save all).
    world
        .get_resource_or_insert_with(regia_editor::command::UndoStack::new)
        .mark_dirty();
    assert_eq!(
        recent_meta::thumbnail_source(&root),
        None,
        "no picture before the save"
    );
    let (_, handler) = regia_editor::save_all_dialog::methods()
        .into_iter()
        .next()
        .expect("editor.save_all");
    let out = handler(world, &serde_json::json!({ "ids": ["level"] })).expect("save");
    assert_eq!(out["saved"], serde_json::json!(["level"]), "{out}");
    assert_eq!(out["thumbnail"]["saved"], serde_json::json!(true), "{out}");
    let file = recent_meta::thumbnail_source(&root).expect("the save wrote the project's picture");
    assert!(
        file.ends_with(recent_meta::VIEWPORT_THUMBNAIL),
        "{}",
        file.display()
    );
    let picture = image::open(&file).expect("a PNG").to_rgba8();
    assert!(picture.width() > 16 && picture.height() > 16);
    let _ = std::fs::remove_dir_all(&root);
}

/// KI-ED-012: a repo sample copied out of the engine checkout is a standalone project: its
/// workspace inheritance is resolved, and cargo reads the copy's manifest with no workspace above it.
#[test]
fn a_copied_repo_sample_has_no_workspace_inheritance_left() {
    let roots = Roots::detect();
    let Some(engine) = roots.engine.clone() else {
        panic!("this test runs in the engine checkout");
    };
    let parent = regia_test_utils::unique_temp_dir("sample-standalone");
    let mut world = World::new();
    let (created, _) = samples_browser::create_and_open(
        &mut world,
        &roots,
        "sample/hello_window",
        &parent,
        Some("hello_copy"),
        false,
    )
    .expect("the sample is copied");
    let manifest = std::fs::read_to_string(created.root.join("Cargo.toml")).expect("manifest");
    assert!(!manifest.contains("workspace = true"), "{manifest}");
    assert!(
        manifest.contains(&cargo_checkout_path(&engine.join("crates/regia"))),
        "the engine crate is a path dependency into the checkout: {manifest}"
    );
    // Cargo itself accepts the copy as a package of its own (inheritance would be an error here).
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = std::process::Command::new(cargo)
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(created.root.join("Cargo.toml"))
        .output()
        .expect("cargo runs");
    assert!(
        output.status.success(),
        "cargo metadata on the copy: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = std::fs::remove_dir_all(&parent);
}

/// A copied sample whose engine crates or sibling helper crates are path dependencies
/// (`path = "../../crates/regia"`, `path = "../../crates/regia_input"`, or
/// `path = "../procgen_common"`) must point at the checkout, while paths inside the copied sample
/// (`android/Cargo.toml`'s `path = ".."`) must stay relative to the copy.
#[test]
fn a_copied_sample_keeps_its_engine_path_dependencies_pointed_at_the_checkout() {
    let roots = Roots::detect();
    let Some(engine) = roots.engine.clone() else {
        panic!("this test runs in the engine checkout");
    };
    let engine = engine.canonicalize().unwrap_or(engine);
    let engine_regia = cargo_checkout_path(&engine.join("crates/regia"));
    let engine_regia_input = cargo_checkout_path(&engine.join("crates/regia_input"));
    let procgen_common = cargo_checkout_path(&engine.join("samples/procgen_common"));
    let parent = regia_test_utils::unique_temp_dir("sample-relpath");
    let dep_path = |table: &toml::Table, section: &str, dep: &str| -> Option<String> {
        table
            .get(section)?
            .as_table()?
            .get(dep)?
            .as_table()?
            .get("path")?
            .as_str()
            .map(str::to_owned)
    };
    let mut misses = Vec::new();
    type DepExpectation<'a> = (&'a str, &'a str, &'a str);
    let cases: [(&str, &str, &[DepExpectation<'_>]); 6] = [
        (
            "sample/dedicated_server",
            "dedi_copy",
            &[("dependencies", "regia", engine_regia.as_str())],
        ),
        (
            "sample/net_game",
            "net_copy",
            &[
                ("dependencies", "regia", engine_regia.as_str()),
                ("dependencies", "regia_input", engine_regia_input.as_str()),
                ("dev-dependencies", "regia_input", engine_regia_input.as_str()),
            ],
        ),
        (
            "sample/destruction_lab",
            "dest_copy",
            &[("dependencies", "regia", engine_regia.as_str())],
        ),
        (
            "sample/procgen_roads",
            "roads_copy",
            &[("dependencies", "procgen_common", procgen_common.as_str())],
        ),
        (
            "sample/procgen_biomes",
            "biomes_copy",
            &[("dependencies", "procgen_common", procgen_common.as_str())],
        ),
        (
            "sample/procgen_open_world",
            "open_world_copy",
            &[("dependencies", "procgen_common", procgen_common.as_str())],
        ),
    ];
    for (id, folder, expected) in cases {
        let mut world = World::new();
        let created = samples_browser::create_and_open(&mut world, &roots, id, &parent, Some(folder), false)
            .unwrap_or_else(|err| panic!("{id} did not copy: {err:?}"));
        let manifest = std::fs::read_to_string(created.0.root.join("Cargo.toml"))
            .unwrap_or_else(|err| panic!("{id}: {err}"));
        let table: toml::Table = manifest.parse().unwrap_or_else(|err| panic!("{id}: {err}"));
        for &(section, dep, want) in expected {
            let got = dep_path(&table, section, dep);
            if got.as_deref() != Some(want) {
                misses.push(format!(
                    "{id} [{section}].{dep}.path = {got:?}, want Some({want:?})"
                ));
            }
        }
    }
    // A nested manifest inside the copy keeps paths that resolve within the copied sample relative.
    let mut world = World::new();
    let hello = samples_browser::create_and_open(
        &mut world,
        &roots,
        "sample/hello_window",
        &parent,
        Some("hello_android_copy"),
        false,
    )
    .unwrap_or_else(|err| panic!("sample/hello_window did not copy: {err:?}"));
    let android_manifest =
        std::fs::read_to_string(hello.0.root.join("android/Cargo.toml")).expect("android manifest");
    let android_table: toml::Table = android_manifest.parse().expect("valid android toml");
    if dep_path(&android_table, "dependencies", "hello_window").as_deref() != Some("..") {
        misses.push(format!(
            "sample/hello_window android [dependencies].hello_window.path = {:?}, want Some(\"..\")",
            dep_path(&android_table, "dependencies", "hello_window")
        ));
    }
    let _ = std::fs::remove_dir_all(&parent);
    assert!(
        misses.is_empty(),
        "a copied sample must point checkout path dependencies at the checkout and keep internal paths relative: {misses:?}"
    );
}
