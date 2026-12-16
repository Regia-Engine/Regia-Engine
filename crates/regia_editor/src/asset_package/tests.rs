// SPDX-License-Identifier: MPL-2.0
//! Asset package tests: the dependency closure, export with `.meta` sidecars and the manifest, import
//! into another project, and the refusals (path clash, id clash, damaged file) that copy nothing.

use super::*;

/// A package job whose worker never starts fails (`pkg_io`) instead
/// of staying Running, with Cancel disabled, for the session.
#[test]
fn a_package_job_that_never_starts_is_failed() {
    let mut registry = regia_agent::jobs::JobRegistry::default();
    let (_id, handle) = registry.start("package", "export", false);
    let unstarted = handle.clone();
    // The worker closure (and its handle) dropped by a failed spawn.
    drop(handle);
    let status = spawn_failed(&unstarted, &std::io::Error::other("no threads left"));
    assert!(status.contains("no threads left"), "{status}");
    assert_eq!(unstarted.state(), regia_agent::jobs::JobState::Failed);
}

/// A package or thumbnail click acts once per egui frame, so the
/// second UI pass neither opens the folder dialog again nor queues a second import.
#[test]
fn a_menu_click_acts_once_per_frame() {
    let mut world = World::new();
    assert!(first_click_in_frame(&mut world, 8));
    assert!(!first_click_in_frame(&mut world, 8), "the second pass of frame 8");
    assert!(first_click_in_frame(&mut world, 9));
    assert_eq!(world.resource::<MenuClickFrame>().0, Some(9));
}

fn write(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(path, bytes).expect("write");
}

fn write_meta(root: &Path, rel: &str) -> String {
    let id = regia_asset::AssetId::new_random();
    let meta = regia_asset::MetaSidecar::new("test", id);
    let text = meta.to_ron_string().expect("meta");
    std::fs::write(regia_asset::meta_path_for(&root.join(rel)), text).expect("meta file");
    id.to_string()
}

/// A project whose prefab names a mesh by path and a material by id; the material names a texture by
/// path; a `.gltf` names its buffer; one asset nobody references.
fn source_project(tag: &str) -> (PathBuf, BTreeMap<&'static str, String>) {
    let root = regia_test_utils::unique_temp_dir(tag);
    let mut ids = BTreeMap::new();
    write(
        &root,
        "assets/textures/bark.png",
        &crate::os_drop::tests::tiny_png(),
    );
    ids.insert("bark", write_meta(&root, "assets/textures/bark.png"));
    write(
        &root,
        "assets/materials/bark.material.ron",
        b"(base_color_texture: \"textures/bark.png\")",
    );
    ids.insert("mat", write_meta(&root, "assets/materials/bark.material.ron"));
    write(
        &root,
        "assets/props/crate.glb",
        &crate::os_drop::tests::glb_triangle(),
    );
    ids.insert("crate", write_meta(&root, "assets/props/crate.glb"));
    write(&root, "assets/props/tree.bin", &[0u8; 12]);
    write(
        &root,
        "assets/props/tree.gltf",
        br#"{"asset":{"version":"2.0"},"buffers":[{"uri":"tree.bin","byteLength":12}],"images":[{"uri":"data:image/png;base64,AA=="}]}"#,
    );
    let prefab = format!(
        "(mesh: \"assets/props/crate.glb\", material: \"asset:{}\", extra: \"props/tree.gltf\")",
        ids["mat"]
    );
    write(&root, "assets/props/crate.prefab.ron", prefab.as_bytes());
    write(&root, "assets/unrelated.png", &crate::os_drop::tests::tiny_png());
    // A longer path that contains a packaged one must not count as a reference to it.
    write(&root, "assets/notes.ron", b"(path: \"old/props/crate.glb.bak\")");
    (root, ids)
}

#[test]
fn the_closure_follows_paths_ids_and_gltf_uris_only() {
    let (root, _) = source_project("pkg_closure");
    let index = ReferenceIndex::build(&root);
    let closure = dependency_closure(&index, &["assets/props/crate.prefab.ron".to_string()]);
    assert_eq!(
        closure,
        [
            "assets/materials/bark.material.ron",
            "assets/props/crate.glb",
            "assets/props/crate.prefab.ron",
            "assets/props/tree.bin",
            "assets/props/tree.gltf",
            "assets/textures/bark.png",
        ]
    );
    assert!(
        index.deps["assets/notes.ron"].is_empty(),
        "{:?}",
        index.deps["assets/notes.ron"]
    );
}

#[test]
fn export_then_import_keeps_paths_and_ids_and_refuses_clashes() {
    let (source, ids) = source_project("pkg_source");
    let out = regia_test_utils::unique_temp_dir("pkg_out");
    let dest = out.join("crate-package");
    let report =
        export_package(&source, &["assets/props/crate.prefab.ron".to_string()], &dest).expect("export");
    assert_eq!(report.manifest.assets.len(), 6);
    assert!(dest.join(ASSET_PACKAGE_MANIFEST).is_file());
    assert!(regia_asset::meta_path_for(&dest.join("assets/props/crate.glb")).is_file());
    assert!(!dest.join("assets/unrelated.png").exists());
    let manifest = read_manifest(&dest).expect("manifest");
    assert_eq!(manifest.roots, ["assets/props/crate.prefab.ron"]);
    // A second export into the same folder is refused.
    let again =
        export_package(&source, &["assets/props/crate.glb".to_string()], &dest).expect_err("not empty");
    assert_eq!(again.code, "pkg_dest_not_empty");

    // Another project imports it: same paths, same ids.
    let target = regia_test_utils::unique_temp_dir("pkg_target");
    std::fs::create_dir_all(target.join("assets")).expect("assets");
    let imported = import_package(&target, &dest, false).expect("import");
    assert!(
        imported.clashes.is_empty() && imported.damaged.is_empty(),
        "{imported:?}"
    );
    assert_eq!(imported.imported.len(), 6);
    assert_eq!(
        asset_id(&target, "assets/props/crate.glb").as_deref(),
        Some(ids["crate"].as_str())
    );
    assert_eq!(
        asset_id(&target, "assets/materials/bark.material.ron").as_deref(),
        Some(ids["mat"].as_str())
    );

    // Importing it again clashes on every path; nothing changes.
    let twice = import_package(&target, &dest, false).expect("refusal report");
    assert_eq!(twice.clashes.iter().filter(|c| c.kind == "path").count(), 6);
    assert!(twice.imported.is_empty());
    assert!(
        twice.summary().contains("nothing was imported"),
        "{}",
        twice.summary()
    );

    // A project that uses one of the ids at another path refuses the whole package.
    let other = regia_test_utils::unique_temp_dir("pkg_idclash");
    write(
        &other,
        "assets/mine/box.glb",
        &crate::os_drop::tests::glb_triangle(),
    );
    let meta = regia_asset::MetaSidecar::new(
        "test",
        regia_asset::MetaSidecar::from_ron(
            &std::fs::read(regia_asset::meta_path_for(&source.join("assets/props/crate.glb"))).expect("read"),
        )
        .expect("meta")
        .id,
    );
    std::fs::write(
        regia_asset::meta_path_for(&other.join("assets/mine/box.glb")),
        meta.to_ron_string().expect("ron"),
    )
    .expect("meta");
    let refused = import_package(&other, &dest, false).expect("refusal report");
    assert_eq!(refused.clashes.len(), 1, "{refused:?}");
    assert_eq!(refused.clashes[0].kind, "id");
    assert_eq!(
        refused.clashes[0].existing.as_deref(),
        Some("assets/mine/box.glb")
    );
    assert!(!other.join("assets/props").exists(), "nothing was copied");

    // A damaged file is refused too.
    std::fs::write(dest.join("assets/props/tree.bin"), [1u8; 12]).expect("damage");
    let fresh = regia_test_utils::unique_temp_dir("pkg_damaged");
    let damaged = import_package(&fresh, &dest, false).expect("refusal report");
    assert_eq!(damaged.damaged, ["assets/props/tree.bin"]);
    assert!(!fresh.join("assets/props").exists());
}

/// P-145: the Content Browser selection's Export selection with dependencies queues one package of
/// the whole selection; running it writes one manifest whose roots are the selected assets and
/// whose files are the union of their dependency closures (each file once).
#[test]
fn bulk_export_packs_the_selection_with_dependencies() {
    let (source, _) = source_project("pkg_bulk");
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(source.clone()),
    });
    let dest = regia_test_utils::unique_temp_dir("pkg_bulk_out").join("selection");
    let selection = [
        "assets/props/crate.prefab.ron".to_string(),
        "assets/unrelated.png".to_string(),
        // Selected twice (a range plus a Ctrl-click): one root.
        "assets/props/crate.prefab.ron".to_string(),
    ];
    request_export(&mut world, &selection, dest.clone());
    let Some(PackageRequest::Export(roots, to)) = world.resource::<PendingPackageRequest>().0.clone() else {
        panic!("one export request");
    };
    assert_eq!(roots, ["assets/props/crate.prefab.ron", "assets/unrelated.png"]);
    assert_eq!(to, dest);
    // The queued request is what run_pending hands the package job.
    let report = export_package(&source, &roots, &dest).expect("export");
    let manifest = read_manifest(&dest).expect("one manifest");
    assert_eq!(
        manifest.roots,
        ["assets/props/crate.prefab.ron", "assets/unrelated.png"]
    );
    let paths: Vec<&str> = manifest.assets.iter().map(|a| a.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "assets/materials/bark.material.ron",
            "assets/props/crate.glb",
            "assets/props/crate.prefab.ron",
            "assets/props/tree.bin",
            "assets/props/tree.gltf",
            "assets/textures/bark.png",
            "assets/unrelated.png",
        ],
        "the selection and every dependency, once each"
    );
    assert_eq!(report.manifest.assets.len(), 7);
    assert!(dest.join("assets/unrelated.png").is_file());
    assert!(regia_asset::meta_path_for(&dest.join("assets/props/crate.glb")).is_file());
    let _ = std::fs::remove_dir_all(&source);
    let _ = std::fs::remove_dir_all(dest.parent().unwrap_or(&dest));
}

#[test]
fn export_refuses_bad_roots_and_a_destination_inside_the_project() {
    let (source, _) = source_project("pkg_refusals");
    let dest = regia_test_utils::unique_temp_dir("pkg_refusals_out").join("p");
    for (roots, code) in [
        (vec![], "pkg_bad_params"),
        (vec!["../secret.ron".to_string()], "pkg_bad_path"),
        (vec!["assets/none.ron".to_string()], "pkg_missing"),
    ] {
        assert_eq!(
            export_package(&source, &roots, &dest)
                .map(|_| ())
                .map_err(|e| e.code),
            Err(code)
        );
    }
    let inside = source.join("export");
    assert_eq!(
        export_package(&source, &["assets/unrelated.png".to_string()], &inside)
            .map(|_| ())
            .map_err(|e| e.code),
        Err("pkg_bad_dest")
    );
    let missing = regia_test_utils::unique_temp_dir("pkg_nomanifest");
    assert_eq!(
        read_manifest(&missing).map(|_| ()).map_err(|e| e.code),
        Err("pkg_no_manifest")
    );
}

/// A project reached through a symlinked folder (macOS temp folders live under `/var`, a link to
/// `/private/var`) still refuses an export folder inside it that does not exist yet (ADR-8784): the
/// project root canonicalizes through the link, so the destination must too.
#[cfg(unix)]
#[test]
fn export_refuses_a_new_destination_inside_a_project_reached_through_a_symlink() {
    let (source, _) = source_project("pkg_symlinked_src");
    let links = regia_test_utils::unique_temp_dir("pkg_symlinked_link");
    let linked = links.join("project");
    std::os::unix::fs::symlink(&source, &linked).expect("symlink in a fresh temp dir");
    for inside in [linked.join("export"), linked.join("export").join("nested")] {
        assert_eq!(
            export_package(&linked, &["assets/unrelated.png".to_string()], &inside)
                .map(|_| ())
                .map_err(|e| e.code),
            Err("pkg_bad_dest"),
            "{} is inside the project",
            inside.display()
        );
        assert!(!inside.exists(), "nothing was written into the project");
    }
}

#[test]
fn the_agent_methods_export_and_import_through_the_extension() {
    let (source, _) = source_project("pkg_agent");
    let mut world = World::new();
    crate::agent_ext::install(&mut world);
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(source.clone()),
    });
    let extension = world.resource::<regia_agent::extension::AgentExtension>().clone();
    let (_, export) = extension.method("editor.export_package").expect("registered");
    let (_, import) = extension.method("editor.import_package").expect("registered");
    let code = |err: RpcError| err.data.and_then(|d| d.get("pkg_error").cloned());
    let err = export(&mut world, &json!({ "paths": [], "dest": "x" })).expect_err("empty");
    assert_eq!(code(err), Some(json!("pkg_bad_params")));
    let dest = regia_test_utils::unique_temp_dir("pkg_agent_out").join("pkg");
    let reply = export(
        &mut world,
        &json!({ "paths": ["assets/textures/bark.png"], "dest": dest.display().to_string() }),
    )
    .expect("export");
    assert_eq!(reply["assets"].as_array().map(Vec::len), Some(1));
    let target = regia_test_utils::unique_temp_dir("pkg_agent_target");
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(target.clone()),
    });
    let reply = import(
        &mut world,
        &json!({ "package": dest.display().to_string(), "cook": false }),
    )
    .expect("import");
    assert_eq!(reply["refused"], json!(false));
    assert_eq!(reply["imported"], json!(["assets/textures/bark.png"]));
    let reply = import(
        &mut world,
        &json!({ "package": dest.display().to_string(), "cook": false }),
    )
    .expect("again");
    assert_eq!(reply["refused"], json!(true));
    assert_eq!(reply["clashes"][0]["kind"], json!("path"));
}

/// The editor with the agent extension installed and `root` open; returns the export, import and
/// plan handlers.
fn agent_world(
    root: &Path,
) -> (
    World,
    regia_agent::extension::AgentHandler,
    regia_agent::extension::AgentHandler,
    Option<regia_agent::extension::AgentHandler>,
) {
    let mut world = World::new();
    crate::agent_ext::install(&mut world);
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    let extension = world.resource::<regia_agent::extension::AgentExtension>().clone();
    let (_, export) = extension.method("editor.export_package").expect("registered");
    let (_, import) = extension.method("editor.import_package").expect("registered");
    let plan = extension
        .method("editor.package_plan")
        .map(|(_, handler)| handler);
    (world, export, import, plan)
}

fn open_project(world: &mut World, root: &Path) {
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
}

/// AST-07: a package with one clashing file imports the others, and the report lists the skip.
#[test]
fn a_package_with_one_clashing_file_imports_the_others_and_reports_the_skip() {
    let (source, _) = source_project("pkg_one_clash_src");
    let (mut world, export, import, _) = agent_world(&source);
    let dest = regia_test_utils::unique_temp_dir("pkg_one_clash_out").join("pkg");
    export(
        &mut world,
        &json!({ "paths": ["assets/props/crate.prefab.ron"], "dest": dest.display().to_string() }),
    )
    .expect("export");
    let target = regia_test_utils::unique_temp_dir("pkg_one_clash_target");
    write(&target, "assets/props/crate.glb", b"the project's own crate");
    open_project(&mut world, &target);
    let reply = import(
        &mut world,
        &json!({
            "package": dest.display().to_string(),
            "cook": false,
            "choices": { "assets/props/crate.glb": "skip" },
        }),
    )
    .expect("import");
    assert_eq!(reply["refused"], json!(false), "{reply}");
    assert_eq!(
        reply["imported"],
        json!([
            "assets/materials/bark.material.ron",
            "assets/props/crate.prefab.ron",
            "assets/props/tree.bin",
            "assets/props/tree.gltf",
            "assets/textures/bark.png",
        ]),
        "{reply}"
    );
    assert_eq!(
        reply["skipped"],
        json!([{ "path": "assets/props/crate.glb", "reason": "clash" }]),
        "{reply}"
    );
    assert_eq!(
        std::fs::read(target.join("assets/props/crate.glb")).expect("kept"),
        b"the project's own crate"
    );
    assert!(target.join("assets/props/crate.prefab.ron").is_file());
    let _ = std::fs::remove_dir_all(&source);
    let _ = std::fs::remove_dir_all(&target);
    let _ = std::fs::remove_dir_all(dest.parent().unwrap_or(&dest));
}

/// Every file under `root/assets` (assets and `.meta` sidecars) with its bytes.
fn tree_bytes(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.join("assets")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("dir").filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = crate::content::slash_path(path.strip_prefix(root).expect("under root"));
                out.insert(rel, std::fs::read(&path).expect("read"));
            }
        }
    }
    out
}

/// AST-24: an export to a `.fpak` path writes one archive file, and importing it reproduces every
/// exported file and `.meta` sidecar byte for byte.
#[test]
fn an_archive_export_is_one_file_and_imports_byte_for_byte() {
    let (source, _) = source_project("pkg_archive_src");
    let (mut world, export, import, _) = agent_world(&source);
    let out = regia_test_utils::unique_temp_dir("pkg_archive_out");
    let dest = out.join("crate.fpak");
    export(
        &mut world,
        &json!({ "paths": ["assets/props/crate.prefab.ron"], "dest": dest.display().to_string() }),
    )
    .expect("export");
    assert!(dest.is_file(), "the export is one file");
    let written: Vec<_> = std::fs::read_dir(&out)
        .expect("out")
        .filter_map(Result::ok)
        .collect();
    assert_eq!(written.len(), 1, "nothing beside the archive");

    let target = regia_test_utils::unique_temp_dir("pkg_archive_target");
    open_project(&mut world, &target);
    let reply = import(
        &mut world,
        &json!({ "package": dest.display().to_string(), "cook": false }),
    )
    .expect("import");
    assert_eq!(reply["refused"], json!(false), "{reply}");
    assert_eq!(reply["imported"].as_array().map(Vec::len), Some(6), "{reply}");
    let expected: BTreeMap<String, Vec<u8>> = tree_bytes(&source)
        .into_iter()
        .filter(|(rel, _)| !rel.starts_with("assets/unrelated.png") && !rel.starts_with("assets/notes.ron"))
        .collect();
    assert_eq!(tree_bytes(&target), expected);
    let _ = std::fs::remove_dir_all(&source);
    let _ = std::fs::remove_dir_all(&target);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn rename_writes_a_free_path_with_a_new_id_and_overwrite_replaces_in_place() {
    let (source, ids) = source_project("pkg_choices_src");
    let out = regia_test_utils::unique_temp_dir("pkg_choices_out");
    let dest = out.join("pkg");
    export_package(&source, &["assets/props/crate.prefab.ron".to_string()], &dest).expect("export");
    // The same project already holds every file: rename the glb, overwrite the prefab, skip the rest.
    let options = ImportOptions {
        exclude: BTreeSet::from(["assets/props/tree.bin".to_string()]),
        choices: BTreeMap::from([
            ("assets/props/crate.glb".to_string(), ClashChoice::Rename),
            (
                "assets/props/crate.prefab.ron".to_string(),
                ClashChoice::Overwrite,
            ),
        ]),
        on_clash: Some(ClashChoice::Skip),
    };
    std::fs::write(source.join("assets/props/crate.prefab.ron"), b"(edited)").expect("edit");
    let report = import_package_with(&source, &dest, &options, false).expect("import");
    assert!(!report.refused(), "{report:?}");
    assert_eq!(
        report.imported,
        ["assets/props/crate_2.glb", "assets/props/crate.prefab.ron"]
    );
    assert_eq!(report.overwritten, ["assets/props/crate.prefab.ron"]);
    assert_eq!(report.renamed.len(), 1);
    assert_eq!(report.renamed[0].to, "assets/props/crate_2.glb");
    let new_id = report.renamed[0]
        .new_id
        .clone()
        .expect("the packaged id is in use");
    assert_ne!(new_id, ids["crate"]);
    assert_eq!(asset_id(&source, "assets/props/crate_2.glb"), Some(new_id));
    assert_eq!(
        asset_id(&source, "assets/props/crate.glb").as_deref(),
        Some(ids["crate"].as_str())
    );
    assert_ne!(
        std::fs::read(source.join("assets/props/crate.prefab.ron")).expect("read"),
        b"(edited)"
    );
    let reasons: Vec<(&str, &str)> = report
        .skipped
        .iter()
        .map(|skip| (skip.path.as_str(), skip.reason))
        .collect();
    assert!(
        reasons.contains(&("assets/props/tree.bin", "excluded")),
        "{reasons:?}"
    );
    assert!(
        reasons.contains(&("assets/props/tree.gltf", "clash")),
        "{reasons:?}"
    );
    assert!(report.summary().contains("skipped"), "{}", report.summary());

    // Overwrite is refused for a file whose id another project path uses.
    let other = regia_test_utils::unique_temp_dir("pkg_choices_other");
    write(&other, "assets/mine/box.glb", b"box");
    std::fs::copy(
        regia_asset::meta_path_for(&source.join("assets/props/crate.glb")),
        regia_asset::meta_path_for(&other.join("assets/mine/box.glb")),
    )
    .expect("same id");
    let bad = ImportOptions {
        on_clash: Some(ClashChoice::Overwrite),
        ..ImportOptions::default()
    };
    assert_eq!(
        import_package_with(&other, &dest, &bad, false)
            .map(|_| ())
            .map_err(|e| e.code),
        Err("pkg_bad_choice")
    );
    let typo = ImportOptions {
        exclude: BTreeSet::from(["assets/none.png".to_string()]),
        ..ImportOptions::default()
    };
    assert_eq!(
        import_package_with(&other, &dest, &typo, false)
            .map(|_| ())
            .map_err(|e| e.code),
        Err("pkg_bad_params")
    );
    assert!(!other.join("assets/props").exists(), "nothing was copied");
    let _ = std::fs::remove_dir_all(&source);
    let _ = std::fs::remove_dir_all(&other);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn export_leaves_out_excluded_files_and_the_plan_method_lists_both_sides() {
    let (source, _) = source_project("pkg_exclude_src");
    let (mut world, _, _, plan) = agent_world(&source);
    let plan = plan.expect("editor.package_plan is registered");
    let reply = plan(&mut world, &json!({ "paths": ["assets/props/crate.prefab.ron"] })).expect("plan");
    assert_eq!(reply["kind"], json!("export"));
    assert_eq!(reply["files"].as_array().map(Vec::len), Some(6), "{reply}");
    let out = regia_test_utils::unique_temp_dir("pkg_exclude_out");
    let dest = out.join("pkg.fpak");
    let exclude = BTreeSet::from(["assets/textures/bark.png".to_string()]);
    let report = export_package_with(
        &source,
        &["assets/props/crate.prefab.ron".to_string()],
        &dest,
        &exclude,
    )
    .expect("export");
    assert_eq!(report.manifest.assets.len(), 5);
    assert!(
        report
            .manifest
            .assets
            .iter()
            .all(|a| a.path != "assets/textures/bark.png")
    );
    let all_out = BTreeSet::from(["assets/props/crate.prefab.ron".to_string()]);
    assert_eq!(
        export_package_with(
            &source,
            &["assets/props/crate.prefab.ron".to_string()],
            &out.join("b.fpak"),
            &all_out
        )
        .map(|_| ())
        .map_err(|e| e.code),
        Err("pkg_bad_params")
    );
    assert_eq!(
        export_package(&source, &["assets/unrelated.png".to_string()], &dest)
            .map(|_| ())
            .map_err(|e| e.code),
        Err("pkg_dest_not_empty"),
        "an existing archive is not replaced"
    );

    // The import plan of the archive into the source project: every file clashes on path and id.
    let reply = plan(&mut world, &json!({ "package": dest.display().to_string() })).expect("plan");
    assert_eq!(reply["kind"], json!("import"));
    assert_eq!(reply["archive"], json!(true));
    let files = reply["files"].as_array().cloned().unwrap_or_default();
    assert_eq!(files.len(), 5);
    assert!(
        files
            .iter()
            .all(|f| f["clashes"].as_array().is_some_and(|c| !c.is_empty())),
        "{reply}"
    );
    let err = plan(&mut world, &json!({})).expect_err("neither side");
    assert_eq!(
        err.data.and_then(|d| d.get("pkg_error").cloned()),
        Some(json!("pkg_bad_params"))
    );
    let _ = std::fs::remove_dir_all(&source);
    let _ = std::fs::remove_dir_all(&out);
}

/// A package *folder* whose manifest lists a path that is a symlink to a file outside the package
/// must not import the symlink target's contents. The archive source stores bytes keyed by id and
/// has no filesystem symlinks, but a folder source is read from disk, and a plain
/// `std::fs::read(dir.join(rel))` follows a symlink whose name is a listed package path. The
/// manifest is rewritten so the hash and size match the secret bytes: the size/hash check alone
/// would pass (the symlink and the manifest come from the same malicious package), so the import
/// has to refuse the link itself.
#[cfg(unix)]
#[test]
fn a_folder_package_does_not_import_a_symlinked_entrys_target() {
    let (source, _) = source_project("pkg_symlink_entry_src");
    let out = regia_test_utils::unique_temp_dir("pkg_symlink_entry_out");
    let dest = out.join("package");
    export_package(&source, &["assets/props/crate.prefab.ron".to_string()], &dest).expect("export");
    // A secret outside the package; the package folder then symlinks one of its listed files to it.
    let secret = regia_test_utils::unique_temp_dir("pkg_symlink_entry_secret");
    let secret_bytes = b"S3CRET-ACCOUNT-SPREADSHEET";
    std::fs::write(secret.join("accounts.txt"), secret_bytes).expect("secret");
    let listed = dest.join("assets/textures/bark.png");
    std::fs::remove_file(&listed).expect("drop the packaged file");
    std::os::unix::fs::symlink(secret.join("accounts.txt"), &listed).expect("symlink");
    rewrite_manifest_for(&dest, "assets/textures/bark.png", secret_bytes);
    let target = regia_test_utils::unique_temp_dir("pkg_symlink_entry_target");
    // The symlinked entry is refused as a package-shaped entry (damaged), so the whole import refuses
    // and the secret never reaches the project.
    let report = import_package(&target, &dest, false).expect("import");
    assert!(
        report.refused(),
        "a symlinked entry must refuse the import: {report:?}"
    );
    assert_eq!(report.damaged, ["assets/textures/bark.png"]);
    assert!(
        !target.join("assets/textures/bark.png").exists(),
        "the symlink target's bytes must never be written into the project"
    );
    let _ = std::fs::remove_dir_all(&source);
    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_dir_all(&secret);
    let _ = std::fs::remove_dir_all(&target);
}

/// A symlinked *parent directory* under the package root escapes just like a symlinked file when
/// only the last path component is checked. The package folder replaces `assets/textures` with a
/// symlink to a folder outside the package, and the manifest is rewritten so the hash and size of
/// `assets/textures/bark.png` match the outside bytes: reading the full path follows the directory
/// link and would import them. Every component under the root must be refused as a link.
#[cfg(unix)]
#[test]
fn a_folder_package_does_not_import_through_a_symlinked_directory() {
    let (source, _) = source_project("pkg_symlink_dir_src");
    let out = regia_test_utils::unique_temp_dir("pkg_symlink_dir_out");
    let dest = out.join("package");
    export_package(&source, &["assets/props/crate.prefab.ron".to_string()], &dest).expect("export");
    // A secret folder outside the package, holding a file at the same relative path as a packaged one.
    let secret = regia_test_utils::unique_temp_dir("pkg_symlink_dir_secret");
    let secret_bytes = b"OUTSIDE-THE-PACKAGE";
    std::fs::write(secret.join("bark.png"), secret_bytes).expect("secret");
    // Replace the package's `assets/textures` directory with a symlink to the secret folder.
    let listed_dir = dest.join("assets/textures");
    std::fs::remove_dir_all(&listed_dir).expect("drop the packaged directory");
    std::os::unix::fs::symlink(&secret, &listed_dir).expect("symlink the directory");
    rewrite_manifest_for(&dest, "assets/textures/bark.png", secret_bytes);
    let target = regia_test_utils::unique_temp_dir("pkg_symlink_dir_target");
    let report = import_package(&target, &dest, false).expect("import");
    assert!(
        report.refused(),
        "a symlinked directory must refuse the import: {report:?}"
    );
    assert_eq!(report.damaged, ["assets/textures/bark.png"]);
    assert!(
        !target.join("assets/textures/bark.png").exists(),
        "the bytes behind the directory link must never be written into the project"
    );
    let _ = std::fs::remove_dir_all(&source);
    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_dir_all(&secret);
    let _ = std::fs::remove_dir_all(&target);
}

/// Rewrites the package manifest at `dest` so the entry `rel` records `bytes` (size and hash), as a
/// crafted package would to pass the integrity check while a symlink points at different content.
#[cfg(unix)]
fn rewrite_manifest_for(dest: &Path, rel: &str, bytes: &[u8]) {
    let mut manifest = read_manifest(dest).expect("manifest");
    for entry in &mut manifest.assets {
        if entry.path == rel {
            entry.bytes = bytes.len() as u64;
            entry.hash = package_hash(bytes);
        }
    }
    let text = manifest.to_ron().expect("ron");
    std::fs::write(dest.join(ASSET_PACKAGE_MANIFEST), text).expect("rewrite the manifest");
}

#[test]
fn a_failed_import_restores_overwrites_and_removes_new_files_and_sidecars() {
    for archive in [false, true] {
        let source = regia_test_utils::unique_temp_dir("pkg_rollback_src");
        for rel in ["assets/a.bin", "assets/b.bin", "assets/blocked/c.bin"] {
            write(&source, rel, b"packaged");
            write_meta(&source, rel);
        }
        let out = regia_test_utils::unique_temp_dir("pkg_rollback_out");
        let package = out.join(if archive { "pkg.fpak" } else { "pkg" });
        export_package(
            &source,
            &[
                "assets/a.bin".to_string(),
                "assets/b.bin".to_string(),
                "assets/blocked/c.bin".to_string(),
            ],
            &package,
        )
        .expect("export");
        let target = regia_test_utils::unique_temp_dir("pkg_rollback_target");
        write(&target, "assets/a.bin", b"original");
        write_meta(&target, "assets/a.bin");
        // A regular file blocks the last asset's parent after the earlier writes succeed.
        write(&target, "assets/blocked", b"keep");
        let before = tree_bytes(&target);
        let options = ImportOptions {
            on_clash: Some(ClashChoice::Overwrite),
            ..ImportOptions::default()
        };
        let error = import_package_with(&target, &package, &options, false)
            .expect_err("the last asset's parent is a regular file");
        assert_eq!(error.code, "pkg_io");
        assert_eq!(tree_bytes(&target), before, "archive: {archive}");
        for dir in [&source, &out, &target] {
            std::fs::remove_dir_all(dir).expect("cleanup");
        }
    }
}
