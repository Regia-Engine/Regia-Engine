// SPDX-License-Identifier: MPL-2.0
//! Tests for the material analyzer (AST-22).

use std::path::Path;

use regia_asset::{AlphaMode, AssetId, ClearcoatParams, MaterialAssetRon, MaterialShaderRef, TextureSlot};
use serde_json::{Value, json};

use super::*;

fn hosted_world(dir: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.to_path_buf()),
    });
    world.insert_resource(crate::command::UndoStack::new());
    world
}

fn named(name: &str) -> MaterialAssetRon {
    let mut m = MaterialAssetRon::default_standard();
    m.name = Some(name.into());
    m
}

fn textured(name: &str, roughness: f32, map: &str) -> MaterialAssetRon {
    let mut m = named(name);
    m.base.roughness = roughness;
    m.base.base_color_map = Some(TextureSlot::Path(map.into()));
    m
}

fn group_of<'a>(report: &'a AnalyzerReport, member: &str) -> Option<&'a MaterialGroup> {
    report
        .groups
        .iter()
        .find(|g| g.members.iter().any(|m| m == member))
}

#[test]
fn analyzer_groups_shared_base_and_parameter_sets() {
    let mut coated = named("coated_a");
    coated.clearcoat = Some(ClearcoatParams {
        factor: 0.5,
        roughness: 0.1,
        normal_map: None,
    });
    let mut coated_b = coated.clone();
    coated_b.name = Some("coated_b".into());
    coated_b.base.metallic = 0.9;
    let mut masked = textured("leaves", 0.6, "textures/leaf.png");
    masked.render_state.alpha_mode = AlphaMode::Mask;
    let mut custom = named("custom");
    custom.shader = MaterialShaderRef::Custom(AssetId::default());
    let mut custom_b = custom.clone();
    custom_b.name = Some("custom_b".into());

    let materials = vec![
        (
            "assets/brick_a.material.ron".to_string(),
            textured("brick_a", 0.7, "textures/brick.png"),
        ),
        (
            "assets/brick_b.material.ron".to_string(),
            textured("brick_b", 0.7, "textures/brick.png"),
        ),
        (
            "assets/stone.material.ron".to_string(),
            textured("stone", 0.4, "textures/stone.png"),
        ),
        ("assets/coated_a.material.ron".to_string(), coated),
        ("assets/coated_b.material.ron".to_string(), coated_b),
        ("assets/leaves.material.ron".to_string(), masked),
        ("assets/plain.material.ron".to_string(), named("plain")),
        ("assets/custom_a.material.ron".to_string(), custom),
        ("assets/custom_b.material.ron".to_string(), custom_b),
    ];
    let report = analyze(&materials);
    assert_eq!(report.scanned, 9);

    // The three textured opaque materials share the standard base and one parameter set; the
    // masked one (same slots, other alpha mode) does not join them.
    let textured_group = group_of(&report, "assets/brick_a.material.ron").expect("textured group");
    assert_eq!(textured_group.base, "standard");
    assert_eq!(
        textured_group.members,
        vec![
            "assets/brick_a.material.ron",
            "assets/brick_b.material.ron",
            "assets/stone.material.ron"
        ]
    );
    assert!(
        textured_group
            .parameter_set
            .contains(&"base_color_map".to_string())
    );
    assert!(textured_group.parameter_set.contains(&"alpha:opaque".to_string()));
    assert_eq!(textured_group.differing, vec!["roughness", "base_color_map"]);
    // The two bricks are equal in everything but the name: exact duplicates.
    assert_eq!(
        textured_group.duplicates,
        vec![vec!["assets/brick_a.material.ron", "assets/brick_b.material.ron"]]
    );
    assert!(group_of(&report, "assets/leaves.material.ron").is_none());
    assert!(group_of(&report, "assets/plain.material.ron").is_none());

    let coated_group = group_of(&report, "assets/coated_a.material.ron").expect("coated group");
    assert_eq!(coated_group.members.len(), 2);
    assert!(coated_group.parameter_set.contains(&"clearcoat".to_string()));
    assert_eq!(coated_group.differing, vec!["metallic"]);
    assert!(coated_group.duplicates.is_empty());

    let custom_group = group_of(&report, "assets/custom_a.material.ron").expect("custom group");
    assert!(custom_group.base.starts_with("custom:"), "{}", custom_group.base);
    assert!(custom_group.differing.is_empty());

    // Largest group first; grouped counts every member of every group.
    assert_eq!(report.groups[0].members.len(), 3);
    assert_eq!(report.groups.len(), 3);
    assert_eq!(report.grouped, 7);
}

fn write_material(root: &Path, rel: &str, material: &MaterialAssetRon) {
    let text = material.to_ron_string().expect("material serializes");
    crate::atomic_write::write_atomic(&root.join(rel), text.as_bytes()).expect("write material");
}

fn analyze_call(world: &mut World, params: Value) -> Value {
    let handler = methods()
        .into_iter()
        .find(|(schema, _)| schema.name == "editor.material_analyze")
        .map(|(_, handler)| handler)
        .expect("registered analyzer method");
    handler(world, &params).expect("material_analyze answers")
}

#[test]
fn analyzer_scans_project_and_opens_members() {
    let dir = regia_test_utils::unique_temp_dir("material-analyzer-scan");
    let mut world = hosted_world(&dir);
    write_material(
        &dir,
        "assets/walls/brick_a.material.ron",
        &textured("brick_a", 0.7, "t/brick.png"),
    );
    write_material(
        &dir,
        "assets/walls/brick_b.material.ron",
        &textured("brick_b", 0.5, "t/brick.png"),
    );
    write_material(&dir, "assets/plain.material.ron", &named("plain"));
    crate::atomic_write::write_atomic(&dir.join("assets/broken.material.ron"), b"not ron (")
        .expect("write broken");
    crate::atomic_write::write_atomic(&dir.join("target/x.material.ron"), b"ignored").expect("write ignored");

    let idle = analyze_call(&mut world, json!({}));
    assert_eq!(idle["state"], "idle");

    let running = analyze_call(&mut world, json!({ "op": "run", "open": true }));
    assert_eq!(running["state"], "running");
    assert!(running["job"].is_string());
    assert_eq!(running["open"], true);
    // `start` does not poll the worker first (the method does), so the scan is still held here
    // however fast it ran.
    let busy = start(&mut world).expect_err("second run refused");
    assert_eq!(
        busy.data.as_ref().and_then(|d| d["code"].as_str()),
        Some("material_analyze_busy")
    );

    world.resource_mut::<MaterialAnalyzerPanel>().wait();
    let done = analyze_call(&mut world, json!({ "op": "status" }));
    assert_eq!(done["state"], "done", "{done}");
    let report = &done["report"];
    assert_eq!(report["scanned"], 3);
    assert_eq!(report["grouped"], 2);
    assert_eq!(
        report["groups"][0]["members"],
        json!([
            "assets/walls/brick_a.material.ron",
            "assets/walls/brick_b.material.ron"
        ])
    );
    assert_eq!(report["groups"][0]["differing"], json!(["roughness"]));
    assert_eq!(report["unreadable"][0]["path"], "assets/broken.material.ron");
    assert_eq!(report["unreadable"].as_array().map(Vec::len), Some(1));

    // The window lists a heading, the instance-parameter line and one row per member, then the
    // unreadable file.
    let rows = world.resource::<MaterialAnalyzerPanel>().rows.clone();
    assert_eq!(
        rows,
        vec![
            Row::Group(0),
            Row::Differs(0),
            Row::Member(0, 0),
            Row::Member(0, 1),
            Row::Unreadable(0)
        ]
    );

    // A member opens in the Material panel; analysis edits nothing.
    let opened = analyze_call(
        &mut world,
        json!({ "op": "open", "path": "assets/walls/brick_b.material.ron" }),
    );
    assert_eq!(opened["opened"]["kind"], "material", "{opened}");
    assert_eq!(opened["opened"]["queued"], true);
    assert_eq!(
        world.resource::<crate::log_links::AssetOpenRequests>().paths,
        vec!["assets/walls/brick_b.material.ron".to_string()]
    );
    let undo = world.resource::<crate::command::UndoStack>();
    assert_eq!(undo.undo_depth(), 0);

    let code = |e: RpcError| {
        e.data
            .as_ref()
            .and_then(|d| d["code"].as_str())
            .map(str::to_string)
    };
    let unlisted = material_analyze(
        &mut world,
        &json!({ "op": "open", "path": "assets/plain.material.ron" }),
    )
    .expect_err("not in a group");
    assert_eq!(code(unlisted).as_deref(), Some("material_analyze_not_listed"));
    let bad = material_analyze(&mut world, &json!({ "op": "sideways" })).expect_err("bad op");
    assert_eq!(code(bad).as_deref(), Some("material_analyze_bad_params"));

    let mut bare = World::new();
    let none = material_analyze(&mut bare, &json!({ "op": "run" })).expect_err("no project");
    assert_eq!(code(none).as_deref(), Some("material_analyze_no_project"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn analyzer_skips_hidden_build_and_symlink_files_and_cancels() {
    let dir = regia_test_utils::unique_temp_dir("material-analyzer-limits");
    for rel in [
        "assets/a.material.ron",
        "assets/b.material.ron",
        "assets/.hidden/c.material.ron",
        "assets/build/c.material.ron",
        "assets/target/c.material.ron",
        "assets/dist/c.material.ron",
    ] {
        write_material(&dir, rel, &named("same"));
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        dir.join("assets/a.material.ron"),
        dir.join("assets/link.material.ron"),
    )
    .expect("symlink");
    let mut world = hosted_world(&dir);
    start(&mut world).expect("start");
    world.resource_mut::<MaterialAnalyzerPanel>().wait();
    tick(&mut world);
    let report = world
        .resource::<MaterialAnalyzerPanel>()
        .report
        .as_ref()
        .expect("report");
    assert_eq!(report.scanned, 2);
    assert_eq!(report.grouped, 2);
    assert!(!report.truncated);
    start(&mut world).expect("second scan");
    let panel = world.resource_mut::<MaterialAnalyzerPanel>();
    let job = panel.job.as_ref().expect("job");
    job.cancel();
    let context = job.context();
    assert_eq!(scan_project(&dir, context).expect_err("cancelled"), "Cancelled");
    world.resource_mut::<MaterialAnalyzerPanel>().wait();
    tick(&mut world);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn analyzer_distinguishes_asset_ids_from_path_strings() {
    let id = AssetId::default();
    let mut by_id = named("id");
    by_id.base.base_color_map = Some(TextureSlot::Asset(id));
    let mut by_path = named("path");
    by_path.base.base_color_map = Some(TextureSlot::Path(id.to_string()));
    let report = analyze(&[
        ("assets/id.material.ron".into(), by_id),
        ("assets/path.material.ron".into(), by_path),
    ]);
    assert_eq!(report.groups.len(), 1);
    assert_eq!(report.groups[0].differing, ["base_color_map"]);
    assert!(report.groups[0].duplicates.is_empty());
}

#[cfg(unix)]
#[test]
fn analyzer_does_not_follow_the_assets_root_symlink() {
    let dir = regia_test_utils::unique_temp_dir("material-analyzer-root-link");
    let outside = regia_test_utils::unique_temp_dir("material-analyzer-outside");
    write_material(&outside, "a.material.ron", &named("a"));
    write_material(&outside, "b.material.ron", &named("b"));
    std::fs::create_dir_all(&dir).expect("project");
    std::os::unix::fs::symlink(&outside, dir.join("assets")).expect("assets symlink");
    let mut world = hosted_world(&dir);
    start(&mut world).expect("start");
    world.resource_mut::<MaterialAnalyzerPanel>().wait();
    tick(&mut world);
    let panel = world.resource::<MaterialAnalyzerPanel>();
    assert_eq!(panel.report.as_ref().expect("report").scanned, 0);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(outside);
}
