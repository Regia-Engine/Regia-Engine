// SPDX-License-Identifier: MPL-2.0
//! The Overrides window, its Apply targets and Edit in place (UI parity addendum § 9.1-9.2,
//! ADR-7790).

use std::path::{Path, PathBuf};

use regia_app::prelude::App;
use regia_core::id::Guid;
use regia_core::math::Vec3;
use regia_scene::prefab::{AddedComponentEntry, PrefabInstance, PrefabLink, RemovedComponentEntry};
use regia_scene::prelude::{EntityGuid, SceneFile, Transform};
use serde_json::json;

use super::*;
use crate::command::{UndoStack, redo_world, undo_world};
use crate::inspector;

/// The crate prefab's lid (one meter up).
const LID: u128 = 0x8b6f_2a11_0000_4000_8000_0000_0000_0002;
/// The crate prefab's root.
const CRATE_ROOT: u128 = 0x8b6f_2a11_0000_4000_8000_0000_0000_0001;
/// The stack prefab's root (it nests the crate under its second record).
const STACK_ROOT: u128 = 0x6e0c_0000_0000_4000_8000_0000_0000_0001;

fn app_with_project(label: &str) -> (App, PathBuf) {
    let dir = regia_test_utils::unique_temp_dir(label);
    std::fs::create_dir_all(dir.join("assets/props")).expect("dir");
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    app.world_mut().insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.clone()),
    });
    let open = crate::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    app.insert_resource(UndoStack::new());
    (app, dir)
}

/// A prefab with a root and one child ("Lid") one meter up.
fn write_crate(dir: &Path) -> PathBuf {
    let path = dir.join("assets/props/crate.prefab.ron");
    let text = r#"( format_version: 1, entities: [
        ( guid: "8b6f2a11-0000-4000-8000-000000000001", name: "Crate",
          components: { "regia_scene::transform::Transform": () } ),
        ( guid: "8b6f2a11-0000-4000-8000-000000000002", name: "Lid", parent: Some("8b6f2a11-0000-4000-8000-000000000001"),
          components: { "regia_scene::transform::Transform": ( translation: (0.0, 1.0, 0.0) ) } ),
    ] )"#;
    std::fs::write(&path, text).expect("prefab");
    path
}

/// The crate plus a "stack" prefab that nests it; both registered. Returns (crate, stack).
fn write_stack(app: &mut App, dir: &Path) -> (PathBuf, PathBuf) {
    let inner = write_crate(dir);
    let inner_id = crate::content::prefab_asset_id(&inner).expect("meta").0;
    let outer = dir.join("assets/props/stack.prefab.ron");
    let text = format!(
        r#"( format_version: 1, entities: [
        ( guid: "6e0c0000-0000-4000-8000-000000000001", name: "Stack",
          components: {{ "regia_scene::transform::Transform": () }} ),
        ( guid: "6e0c0000-0000-4000-8000-000000000002", parent: Some("6e0c0000-0000-4000-8000-000000000001"),
          components: {{ "regia_scene::transform::Transform": () }},
          prefab_instance: ( prefab: "asset:{inner_id}" ) ),
    ] )"#
    );
    std::fs::write(&outer, text).expect("outer");
    crate::prefab_variant_edit::register_prefab_file(app.world_mut(), &inner).expect("inner");
    (inner, outer)
}

/// The live entity of `local` inside the instance rooted at `root`, when it is spawned.
fn find_member(world: &mut World, root: Entity, local: u128) -> Option<Entity> {
    let mut links = world.query::<(Entity, &PrefabLink)>();
    let candidates: Vec<Entity> = links
        .iter(world)
        .filter(|(_, link)| link.local_id == local)
        .map(|(entity, _)| entity)
        .collect();
    candidates.into_iter().find(|entity| {
        let mut cursor = Some(*entity);
        while let Some(at) = cursor {
            if at == root {
                return true;
            }
            cursor = world.get::<ChildOf>(at).map(ChildOf::parent);
        }
        false
    })
}

/// The live entity of `local` inside the instance rooted at `root`.
fn member(world: &mut World, root: Entity, local: u128) -> Entity {
    find_member(world, root, local).expect("member of the instance")
}

/// Two instances of one crate prefab. Returns the file and the instance roots.
fn two_crates(app: &mut App, dir: &Path) -> (PathBuf, Entity, Entity) {
    let path = write_crate(dir);
    let one = crate::content::spawn_prefab_asset(app.world_mut(), &path, Vec3::ZERO).expect("one");
    let two = crate::content::spawn_prefab_asset(app.world_mut(), &path, Vec3::X).expect("two");
    (path, one, two)
}

fn assert_no_tmp(dir: &Path) {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(at) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&at) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let name = entry.file_name();
            assert!(
                !name.to_string_lossy().ends_with(".tmp"),
                "leftover temp {}",
                path.display()
            );
        }
    }
}

/// A component the level adds onto a prefab entity.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
struct Marker {
    value: f32,
}

/// The added child's stable id (it becomes the prefab-local id on Apply).
const KNOB: u128 = 0x8b6f_2a11_0000_4000_8000_0000_0000_00a1;

fn translation(world: &mut World, root: Entity, local: u128) -> Vec3 {
    let entity = member(world, root, local);
    world.get::<Transform>(entity).expect("transform").translation
}

fn set_translation(world: &mut World, root: Entity, local: u128, at: Vec3) {
    let entity = member(world, root, local);
    inspector::edit_value(world, &[entity], "Transform", "translation", Box::new(at)).expect("edit");
}

/// The text of `component` on the record `guid` of a prefab file.
fn record_component(text: &str, guid: u128) -> String {
    let file = SceneFile::from_ron_str(text).expect("parses");
    let record = file
        .entities
        .iter()
        .find(|record| record.guid == Guid::from_u128(guid))
        .expect("record");
    record
        .components
        .values()
        .map(|raw| raw.get_ron().to_string())
        .collect::<Vec<_>>()
        .join(";")
}

fn reason(err: &regia_agent::protocol::RpcError) -> Option<String> {
    err.data
        .as_ref()
        .and_then(|data| data.get("reason"))
        .and_then(|reason| reason.as_str())
        .map(str::to_string)
}

/// Acceptance (P-163): on a nested fixture, one field applied to the outer prefab and another to
/// the inner (nested) prefab write the expected bytes into each file, and one undo restores both.
#[test]
fn nested_fixture_applies_to_outer_and_inner_in_one_undo_step() {
    let (mut app, dir) = app_with_project("overrides-nested-acceptance");
    let (inner, outer) = write_stack(&mut app, &dir);
    let inner_before = std::fs::read(&inner).expect("inner");
    let outer_before = std::fs::read(&outer).expect("outer");
    let one = crate::content::spawn_prefab_asset(app.world_mut(), &outer, Vec3::ZERO).expect("one");
    let two = crate::content::spawn_prefab_asset(app.world_mut(), &outer, Vec3::X).expect("two");
    set_translation(app.world_mut(), one, LID, Vec3::new(0.0, 3.0, 0.0));
    set_translation(app.world_mut(), one, STACK_ROOT, Vec3::new(0.0, 0.0, 2.0));
    let lid = member(app.world_mut(), one, LID);
    let stack_root = member(app.world_mut(), one, STACK_ROOT);
    let depth = app.world().resource::<UndoStack>().undo_depth();

    let report = apply_rows(
        app.world_mut(),
        &[
            RowRef {
                entity: stack_root,
                component: "Transform".into(),
                path: "translation".into(),
                target: Some(ApplyTarget::Outer),
            },
            RowRef {
                entity: lid,
                component: "Transform".into(),
                path: "translation".into(),
                target: Some(ApplyTarget::Nested),
            },
        ],
    )
    .expect("apply both");
    assert_eq!(report.done, 2);
    assert_eq!(report.files, vec![outer.clone(), inner.clone()]);
    assert_eq!(
        app.world().resource::<UndoStack>().undo_depth(),
        depth + 1,
        "both applies are one undo step"
    );

    // The inner file: the lid's own record holds 3.0, the crate root is as it was, and the bytes
    // are canonical (they parse back to the same text).
    let inner_text = std::fs::read_to_string(&inner).expect("inner");
    let inner_file = SceneFile::from_ron_str(&inner_text).expect("parse");
    assert_eq!(
        inner_file.to_ron_string().expect("ron"),
        inner_text,
        "canonical bytes"
    );
    assert!(record_component(&inner_text, LID).contains("3.0"), "{inner_text}");
    let before_text = String::from_utf8(inner_before.clone()).expect("utf8");
    assert_eq!(
        record_component(&inner_text, CRATE_ROOT),
        record_component(&before_text, CRATE_ROOT),
        "the crate root record is unchanged"
    );
    // The outer file: the stack root's record holds 2.0; the nested record carries no override
    // (the lid went to the inner prefab, not as an outer-wins override).
    let outer_text = std::fs::read_to_string(&outer).expect("outer");
    let outer_file = SceneFile::from_ron_str(&outer_text).expect("parse");
    assert_eq!(
        outer_file.to_ron_string().expect("ron"),
        outer_text,
        "canonical bytes"
    );
    assert!(
        record_component(&outer_text, STACK_ROOT).contains("2.0"),
        "{outer_text}"
    );
    let nested = outer_file
        .entities
        .iter()
        .find_map(|record| record.prefab_instance.as_ref())
        .expect("nested record");
    assert!(nested.overrides.is_empty(), "{:?}", nested.overrides);

    // Both overrides left instance one; instance two follows both files.
    let world = app.world_mut();
    let rows = override_rows(world, one).expect("rows");
    assert!(
        rows.rows.iter().all(|row| row.kind != RowKind::Field),
        "{:?}",
        rows.rows
    );
    assert_eq!(translation(world, two, LID), Vec3::new(0.0, 3.0, 0.0));
    assert_eq!(translation(world, two, STACK_ROOT), Vec3::new(0.0, 0.0, 2.0));
    let inner_after = std::fs::read(&inner).expect("inner");
    let outer_after = std::fs::read(&outer).expect("outer");

    // One undo: both files' bytes and both overrides come back; instance two goes back.
    assert!(undo_world(app.world_mut()));
    assert_eq!(std::fs::read(&inner).expect("inner"), inner_before);
    assert_eq!(std::fs::read(&outer).expect("outer"), outer_before);
    let world = app.world_mut();
    let fields = override_rows(world, one)
        .expect("rows")
        .rows
        .into_iter()
        .filter(|row| row.kind == RowKind::Field)
        .count();
    assert_eq!(fields, 2, "both overrides are back");
    assert_eq!(translation(world, one, LID), Vec3::new(0.0, 3.0, 0.0));
    assert_eq!(translation(world, two, LID), Vec3::new(0.0, 1.0, 0.0));
    assert_eq!(translation(world, two, STACK_ROOT), Vec3::ZERO);
    // Redo writes the same bytes again.
    assert!(redo_world(app.world_mut()));
    assert_eq!(std::fs::read(&inner).expect("inner"), inner_after);
    assert_eq!(std::fs::read(&outer).expect("outer"), outer_after);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The rows of a nested instance: prefab and instance values side by side, the valid targets of
/// each field and the default the inspector's Apply picks, and a child the level added.
#[test]
fn rows_show_both_values_targets_and_added_children() {
    let (mut app, dir) = app_with_project("overrides-rows");
    let (inner, outer) = write_stack(&mut app, &dir);
    let one = crate::content::spawn_prefab_asset(app.world_mut(), &outer, Vec3::ZERO).expect("one");
    set_translation(app.world_mut(), one, LID, Vec3::new(0.0, 3.0, 0.0));
    set_translation(app.world_mut(), one, STACK_ROOT, Vec3::new(0.0, 0.0, 2.0));
    let lid = member(app.world_mut(), one, LID);
    let added = app
        .world_mut()
        .spawn((Transform::default(), EntityGuid::new_random(), ChildOf(lid)))
        .id();

    let list = override_rows(app.world(), lid).expect("rows");
    assert_eq!(list.root, one, "any member resolves to the level-authored root");
    let lid_row = list
        .rows
        .iter()
        .find(|row| row.kind == RowKind::Field && row.entity == lid.to_bits())
        .expect("lid row");
    assert_eq!(lid_row.path, "translation");
    assert!(lid_row.prefab_value.contains("1.0"), "{lid_row:?}");
    assert!(lid_row.instance_value.contains("3.0"), "{lid_row:?}");
    assert_eq!(
        lid_row.targets,
        vec![
            ApplyChoice {
                target: ApplyTarget::Nested,
                file: inner.clone()
            },
            ApplyChoice {
                target: ApplyTarget::Outer,
                file: outer.clone()
            },
        ]
    );
    assert_eq!(
        lid_row.default_target,
        Some(ApplyTarget::Outer),
        "the inspector's Apply writes the outer file"
    );
    let root_row = list
        .rows
        .iter()
        .find(|row| row.kind == RowKind::Field && row.entity != lid.to_bits())
        .expect("stack root row");
    assert_eq!(
        root_row.targets.iter().map(|c| c.target).collect::<Vec<_>>(),
        vec![ApplyTarget::Outer],
        "an entity of the outer prefab has no nested target"
    );
    assert!(
        list.rows.iter().any(|row| {
            row.kind == RowKind::AddedChild
                && row.entity == added.to_bits()
                && row.editable()
                && row.default_target == Some(ApplyTarget::Outer)
        }),
        "{:?}",
        list.rows
    );
    // A plain entity is no instance.
    let plain = app.world_mut().spawn(Transform::default()).id();
    assert_eq!(
        override_rows(app.world(), plain).expect_err("plain").code,
        "not_prefab_instance"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A variant instance's override: the variant file (default) or the base; Apply to the base
/// writes the base file, leaves the variant file, and every instance of the base and the variant
/// follows. A variant step that overrides the field takes the base out of the choices.
#[test]
fn a_variant_override_applies_to_the_base_when_asked() {
    let (mut app, dir) = app_with_project("overrides-variant-base");
    let base = write_crate(&dir);
    let variant = dir.join("assets/props/crate_tall.variant.ron");
    crate::prefab_variant_edit::create_prefab_variant(app.world_mut(), &base, &variant, None)
        .expect("variant");
    let variant_before = std::fs::read(&variant).expect("variant");
    let base_before = std::fs::read(&base).expect("base");
    let a = crate::content::spawn_prefab_asset(app.world_mut(), &variant, Vec3::ZERO).expect("a");
    let b = crate::content::spawn_prefab_asset(app.world_mut(), &variant, Vec3::X).expect("b");
    let plain = crate::content::spawn_prefab_asset(app.world_mut(), &base, Vec3::Z).expect("plain");
    set_translation(app.world_mut(), a, LID, Vec3::new(0.0, 6.0, 0.0));
    let lid_a = member(app.world_mut(), a, LID);

    let (choices, default) =
        crate::inspector::multi::prefab_apply_targets(app.world(), lid_a, "Transform", "translation");
    assert_eq!(
        choices.iter().map(|c| c.target).collect::<Vec<_>>(),
        vec![ApplyTarget::Variant, ApplyTarget::Base]
    );
    assert_eq!(default, Some(ApplyTarget::Variant));

    crate::inspector::multi::apply_prefab_override_to(
        app.world_mut(),
        lid_a,
        "Transform",
        "translation",
        Some(ApplyTarget::Base),
    )
    .expect("apply to base");
    assert_eq!(
        std::fs::read(&variant).expect("variant"),
        variant_before,
        "the variant file is untouched"
    );
    let base_text = std::fs::read_to_string(&base).expect("base");
    assert!(record_component(&base_text, LID).contains("6.0"), "{base_text}");
    let world = app.world_mut();
    assert!(world.get::<PrefabInstance>(a).expect("a").overrides.is_empty());
    assert_eq!(
        translation(world, b, LID).y,
        6.0,
        "a variant instance follows its base"
    );
    assert_eq!(translation(world, plain, LID).y, 6.0, "a base instance follows");
    assert!(undo_world(app.world_mut()));
    assert_eq!(std::fs::read(&base).expect("base"), base_before);
    assert_eq!(translation(app.world_mut(), b, LID).y, 1.0);

    // A variant step that sets the field shadows the base: not offered, refused when asked.
    crate::prefab_variant_edit::set_variant_override(
        app.world_mut(),
        &variant,
        Guid::from_u128(LID),
        "regia_scene::transform::Transform",
        "translation",
        Some("(0.0, 2.0, 0.0)"),
    )
    .expect("variant override");
    let a = crate::command::resolve_entity(app.world(), a.to_bits()).expect("a respawned");
    set_translation(app.world_mut(), a, LID, Vec3::new(0.0, 7.0, 0.0));
    let lid_a = member(app.world_mut(), a, LID);
    let (choices, _) =
        crate::inspector::multi::prefab_apply_targets(app.world(), lid_a, "Transform", "translation");
    assert_eq!(
        choices.iter().map(|c| c.target).collect::<Vec<_>>(),
        vec![ApplyTarget::Variant]
    );
    let err = crate::inspector::multi::apply_prefab_override_to(
        app.world_mut(),
        lid_a,
        "Transform",
        "translation",
        Some(ApplyTarget::Base),
    )
    .expect_err("shadowed");
    assert_eq!(err.code, "apply_target_invalid");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Revert all is one undo step; a batch with a row that fails reverts the rows already applied
/// and leaves the files as they were.
#[test]
fn revert_all_is_one_step_and_a_failing_batch_rolls_back() {
    let (mut app, dir) = app_with_project("overrides-revert-all");
    let (inner, outer) = write_stack(&mut app, &dir);
    let outer_before = std::fs::read(&outer).expect("outer");
    let inner_before = std::fs::read(&inner).expect("inner");
    let one = crate::content::spawn_prefab_asset(app.world_mut(), &outer, Vec3::ZERO).expect("one");
    set_translation(app.world_mut(), one, LID, Vec3::new(0.0, 3.0, 0.0));
    set_translation(app.world_mut(), one, STACK_ROOT, Vec3::new(0.0, 0.0, 2.0));
    let lid = member(app.world_mut(), one, LID);
    let stack_root = member(app.world_mut(), one, STACK_ROOT);

    // The stack root cannot go to a nested target: the batch fails and the lid's Apply is undone.
    let depth = app.world().resource::<UndoStack>().undo_depth();
    let err = apply_rows(
        app.world_mut(),
        &[
            RowRef {
                entity: lid,
                component: "Transform".into(),
                path: "translation".into(),
                target: Some(ApplyTarget::Nested),
            },
            RowRef {
                entity: stack_root,
                component: "Transform".into(),
                path: "translation".into(),
                target: Some(ApplyTarget::Nested),
            },
        ],
    )
    .expect_err("second row has no nested target");
    assert_eq!(err.code, "apply_target_invalid");
    assert_eq!(std::fs::read(&inner).expect("inner"), inner_before);
    assert_eq!(std::fs::read(&outer).expect("outer"), outer_before);
    assert_eq!(app.world().resource::<UndoStack>().undo_depth(), depth);
    let list = override_rows(app.world(), one).expect("rows");
    assert_eq!(list.rows.iter().filter(|row| row.editable()).count(), 2);

    let rows = all_rows(app.world(), &list, None);
    let report = revert_rows(app.world_mut(), &rows).expect("revert all");
    assert_eq!(report.done, 2);
    assert_eq!(report.undo_depth, depth + 1, "one undo step");
    assert_eq!(translation(app.world_mut(), one, LID), Vec3::new(0.0, 1.0, 0.0));
    assert_eq!(translation(app.world_mut(), one, STACK_ROOT), Vec3::ZERO);
    assert!(undo_world(app.world_mut()));
    assert_eq!(translation(app.world_mut(), one, LID), Vec3::new(0.0, 3.0, 0.0));
    assert_eq!(
        translation(app.world_mut(), one, STACK_ROOT),
        Vec3::new(0.0, 0.0, 2.0)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The agent surface end to end through the dispatcher: rows, a batch apply with per-row
/// targets, the `target` of `editor.prefab_apply_override`, revert, and the error reasons.
#[test]
fn agent_methods_list_apply_and_revert() {
    let (mut app, dir) = app_with_project("overrides-agent");
    crate::agent_ext::install(app.world_mut());
    let (_inner, outer) = write_stack(&mut app, &dir);
    let one = crate::content::spawn_prefab_asset(app.world_mut(), &outer, Vec3::ZERO).expect("one");
    let two = crate::content::spawn_prefab_asset(app.world_mut(), &outer, Vec3::X).expect("two");
    set_translation(app.world_mut(), one, LID, Vec3::new(0.0, 4.0, 0.0));
    set_translation(app.world_mut(), one, STACK_ROOT, Vec3::new(0.0, 0.0, 5.0));
    let lid = member(app.world_mut(), one, LID);
    let call = |app: &mut App, method: &str, params: serde_json::Value| {
        let (_, handler) = app
            .world()
            .resource::<regia_agent::extension::AgentExtension>()
            .method(method)
            .unwrap_or_else(|| panic!("{method} registered"));
        handler(app.world_mut(), &params)
    };

    let listed = call(
        &mut app,
        "editor.prefab_overrides",
        json!({ "entity": lid.to_bits() }),
    )
    .expect("rows");
    assert_eq!(listed["root"], json!(one.to_bits()));
    let rows = listed["rows"].as_array().expect("rows");
    let lid_row = rows
        .iter()
        .find(|row| row["entity"] == json!(lid.to_bits()))
        .expect("lid row");
    assert_eq!(lid_row["kind"], json!("field"));
    assert_eq!(lid_row["default_target"], json!("outer"));
    assert_eq!(lid_row["targets"][0]["target"], json!("nested"));
    assert_eq!(
        lid_row["targets"][0]["file"],
        json!("assets/props/crate.prefab.ron")
    );

    // Unknown target name, and a target the row cannot take.
    let err = call(
        &mut app,
        "editor.prefab_apply_override",
        json!({ "entity": lid.to_bits(), "component": "Transform", "field": "translation", "target": "sideways" }),
    )
    .expect_err("unknown");
    assert_eq!(reason(&err).as_deref(), Some("apply_target_unknown"));
    let root_member = member(app.world_mut(), one, STACK_ROOT);
    let err = call(
        &mut app,
        "editor.prefab_apply_override",
        json!({ "entity": root_member.to_bits(), "component": "Transform", "field": "translation", "target": "nested" }),
    )
    .expect_err("no nested target");
    assert_eq!(reason(&err).as_deref(), Some("apply_target_invalid"));

    // The single-field method with a target.
    let reply = call(
        &mut app,
        "editor.prefab_apply_override",
        json!({ "entity": lid.to_bits(), "component": "Transform", "field": "translation", "target": "nested" }),
    )
    .expect("apply nested");
    assert_eq!(reply["file"], json!("assets/props/crate.prefab.ron"));
    assert_eq!(translation(app.world_mut(), two, LID).y, 4.0);

    // The batch method: every field row (the stack root's) to its default.
    let reply = call(
        &mut app,
        "editor.prefab_overrides_apply",
        json!({ "entity": one.to_bits() }),
    )
    .expect("apply all");
    assert_eq!(reply["applied"], json!(1));
    assert_eq!(reply["files"], json!(["assets/props/stack.prefab.ron"]));
    assert_eq!(translation(app.world_mut(), two, STACK_ROOT).z, 5.0);

    // Revert with explicit rows; nothing left to revert answers the reason.
    set_translation(app.world_mut(), one, LID, Vec3::new(0.0, 9.0, 0.0));
    let reply = call(
        &mut app,
        "editor.prefab_overrides_revert",
        json!({ "entity": one.to_bits(), "rows": [{ "entity": lid.to_bits(), "component": "Transform", "field": "translation" }] }),
    )
    .expect("revert");
    assert_eq!(reply["reverted"], json!(1));
    assert_eq!(translation(app.world_mut(), one, LID).y, 4.0);
    let err = call(
        &mut app,
        "editor.prefab_overrides_revert",
        json!({ "entity": one.to_bits() }),
    )
    .expect_err("nothing to revert");
    assert_eq!(reason(&err).as_deref(), Some("rows_empty"));
    let opened = call(
        &mut app,
        "editor.prefab_overrides_open",
        json!({ "entity": lid.to_bits() }),
    )
    .expect("open");
    assert_eq!(opened["open"], json!(true));
    assert!(app.world().resource::<PrefabOverridesWindow>().open);
    let err = call(
        &mut app,
        "editor.prefab_overrides",
        json!({ "entity": 999_999_u64 }),
    )
    .expect_err("missing entity");
    assert_eq!(err.code, regia_agent::protocol::NOT_FOUND);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Keyboard path (accessibility bar): Tab reaches the window's Apply all and Enter presses it.
#[test]
fn apply_all_is_reachable_from_the_keyboard() {
    use crate::canvas_keys::test_input::{frame, key, tab_to};
    let (mut app, dir) = app_with_project("overrides-keyboard");
    let (_inner, outer) = write_stack(&mut app, &dir);
    let one = crate::content::spawn_prefab_asset(app.world_mut(), &outer, Vec3::ZERO).expect("one");
    let two = crate::content::spawn_prefab_asset(app.world_mut(), &outer, Vec3::X).expect("two");
    set_translation(app.world_mut(), one, STACK_ROOT, Vec3::new(0.0, 0.0, 8.0));
    open_for(app.world_mut(), one);
    let ctx = egui::Context::default();
    let size = [800.0, 600.0];
    let world = app.world_mut();
    let mut draw = |ui: &mut egui::Ui| {
        egui::CentralPanel::default().show(ui, |ui| overrides_ui(ui, world));
    };
    frame(&ctx, size, vec![], &mut draw);
    let update = tab_to(&ctx, size, "Apply all", false, 40, &mut draw);
    assert!(
        crate::canvas_keys::test_input::labels_of(&update, egui::accesskit::Role::Button)
            .iter()
            .any(|label| label == "Apply Transform.translation"),
        "each row's Apply has a spoken name"
    );
    frame(
        &ctx,
        size,
        vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        &mut draw,
    );
    frame(&ctx, size, vec![], &mut draw);
    drop(draw);
    let world = app.world_mut();
    assert_eq!(translation(world, two, STACK_ROOT).z, 8.0, "Apply all ran");
    assert!(
        world
            .resource::<PrefabOverridesWindow>()
            .status
            .starts_with("Applied 1"),
        "{}",
        world.resource::<PrefabOverridesWindow>().status
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// P-160 Edit in place: the level stays as read-only context (not pickable, not part of the
/// prefab), the prefab's contents sit in the instance's frame, Save writes the prefab and
/// rebuilds every instance (the context ones too), and close restores the level.
#[test]
fn edit_in_place_keeps_the_level_as_context_and_close_restores_it() {
    let (mut app, dir) = app_with_project("overrides-in-place");
    crate::agent_ext::install(app.world_mut());
    let path = write_crate(&dir);
    let a = crate::content::spawn_prefab_asset(app.world_mut(), &path, Vec3::new(4.0, 0.0, 0.0)).expect("a");
    let b = crate::content::spawn_prefab_asset(app.world_mut(), &path, Vec3::new(-4.0, 0.0, 0.0)).expect("b");
    let plain = app
        .world_mut()
        .spawn((Transform::from_translation(Vec3::Y), EntityGuid::new_random()))
        .id();
    crate::visibility::ensure_snapshot_identity(app.world_mut());
    let a_guid = app.world().get::<EntityGuid>(a).expect("guid").0;
    let b_guid = app.world().get::<EntityGuid>(b).expect("guid").0;
    let level_path = app.world().resource::<crate::level_io::OpenLevel>().path.clone();
    let lid_a = member(app.world_mut(), a, LID);
    let (_, handler) = app
        .world()
        .resource::<regia_agent::extension::AgentExtension>()
        .method("editor.prefab_edit_in_place")
        .expect("registered");
    let reply = handler(app.world_mut(), &json!({ "entity": lid_a.to_bits() })).expect("in place");
    assert_eq!(reply["in_context"], json!(true));
    assert_eq!(reply["editing"], json!("assets/props/crate.prefab.ron"));
    let (_, mode) = app
        .world()
        .resource::<regia_agent::extension::AgentExtension>()
        .method("editor.prefab_mode")
        .expect("registered");
    let state = mode(app.world_mut(), &json!({})).expect("mode");
    assert_eq!(state["in_context"], json!(true), "{state}");

    let world = app.world_mut();
    // The level is still there, read-only.
    assert!(world.get_entity(plain).is_ok(), "the level stays drawn");
    assert!(world.get::<crate::prefab_edit::PrefabContext>(plain).is_some());
    assert!(
        crate::viewport_ops::is_locked(world, plain),
        "context is not pickable"
    );
    assert!(
        crate::visibility::is_hidden(world, plain),
        "context is out of the Outliner"
    );
    assert_eq!(
        world.get::<regia_scene::prelude::Visibility>(a).copied(),
        Some(regia_scene::prelude::Visibility::Hidden),
        "the instance opened in place is hidden"
    );
    // The prefab's contents: plain editable entities under a frame at the instance's transform.
    let edit_root = world
        .query::<(Entity, &EntityGuid)>()
        .iter(world)
        .find(|(entity, guid)| {
            guid.0 == Guid::from_u128(CRATE_ROOT) && world.get::<PrefabLink>(*entity).is_none()
        })
        .map(|(entity, _)| entity)
        .expect("the prefab root is editable");
    assert!(
        world
            .get::<crate::prefab_edit::PrefabContext>(edit_root)
            .is_none()
    );
    let frame = world
        .get::<ChildOf>(edit_root)
        .map(ChildOf::parent)
        .expect("framed");
    assert_eq!(
        world.get::<Transform>(frame).expect("frame").translation,
        Vec3::new(4.0, 0.0, 0.0)
    );
    let edit_lid = world
        .query::<(Entity, &EntityGuid)>()
        .iter(world)
        .find(|(_, guid)| guid.0 == Guid::from_u128(LID))
        .map(|(entity, _)| entity)
        .expect("lid");

    // Edit and save: the file has the new lid, one root without a parent, and every instance
    // (both in the context) is rebuilt and stays context.
    inspector::edit_value(
        world,
        &[edit_lid],
        "Transform",
        "translation",
        Box::new(Vec3::new(0.0, 2.5, 0.0)),
    )
    .expect("edit");
    let updated = crate::prefab_edit::save_prefab(world).expect("save");
    assert_eq!(updated, 2, "both instances update");
    let saved = std::fs::read_to_string(&path).expect("saved");
    let file = SceneFile::from_ron_str(&saved).expect("parse");
    assert_eq!(file.entities.len(), 2, "only the prefab's own entities: {saved}");
    assert_eq!(
        file.entities
            .iter()
            .filter(|record| record.parent.is_none())
            .count(),
        1
    );
    assert!(record_component(&saved, LID).contains("2.5"), "{saved}");
    let live_b = world
        .query::<(Entity, &EntityGuid)>()
        .iter(world)
        .find(|(_, guid)| guid.0 == b_guid)
        .map(|(entity, _)| entity)
        .expect("b");
    assert_eq!(
        translation(world, live_b, LID).y,
        2.5,
        "a context instance updates"
    );
    assert!(
        world.get::<crate::prefab_edit::PrefabContext>(live_b).is_some(),
        "and stays read-only context"
    );

    // Close: the context goes, the level comes back from the stash with its path.
    crate::prefab_edit::exit_prefab_edit(world, false).expect("close");
    assert_eq!(
        world
            .query_filtered::<Entity, With<crate::prefab_edit::PrefabContext>>()
            .iter(world)
            .count(),
        0
    );
    assert_eq!(world.resource::<crate::level_io::OpenLevel>().path, level_path);
    let live_a = world
        .query::<(Entity, &EntityGuid)>()
        .iter(world)
        .find(|(_, guid)| guid.0 == a_guid)
        .map(|(entity, _)| entity)
        .expect("a restored");
    assert_ne!(
        world.get::<regia_scene::prelude::Visibility>(live_a).copied(),
        Some(regia_scene::prelude::Visibility::Hidden),
        "the instance shows again"
    );
    assert_eq!(
        translation(world, live_a, LID).y,
        2.5,
        "restored from the saved prefab"
    );
    assert!(
        !crate::viewport_ops::is_locked(world, live_a),
        "the level is pickable again"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A variant cannot be opened in place (variant edit mode is out of scope, spec 83 § 9), and a
/// plain entity is no instance.
#[test]
fn edit_in_place_refuses_variants_and_plain_entities() {
    let (mut app, dir) = app_with_project("overrides-in-place-variant");
    crate::agent_ext::install(app.world_mut());
    let base = write_crate(&dir);
    let variant = dir.join("assets/props/crate_tall.variant.ron");
    crate::prefab_variant_edit::create_prefab_variant(app.world_mut(), &base, &variant, None)
        .expect("variant");
    let a = crate::content::spawn_prefab_asset(app.world_mut(), &variant, Vec3::ZERO).expect("a");
    let (_, handler) = app
        .world()
        .resource::<regia_agent::extension::AgentExtension>()
        .method("editor.prefab_edit_in_place")
        .expect("registered");
    let err = handler(app.world_mut(), &json!({ "entity": a.to_bits() })).expect_err("variant");
    assert_eq!(reason(&err).as_deref(), Some("prefab_variant_in_place"));
    assert!(!crate::prefab_edit::in_prefab_mode(app.world()));
    let plain = app.world_mut().spawn(Transform::default()).id();
    let err = handler(app.world_mut(), &json!({ "entity": plain.to_bits() })).expect_err("plain");
    assert_eq!(reason(&err).as_deref(), Some("not_prefab_instance"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A variant that nests the prefab and overrides the field in its edit
/// list shadows the nested prefab's file, so Nested is not offered and an Apply to it is refused
/// (it would write the inner file while the variant's value still wins on this instance). The
/// same variant without the override still offers Nested.
#[test]
fn a_variant_that_overrides_a_nested_field_takes_nested_out_of_the_choices() {
    let (mut app, dir) = app_with_project("overrides-variant-nested-shadow");
    let (inner, outer) = write_stack(&mut app, &dir);
    let variant = dir.join("assets/props/stack_tall.variant.ron");
    crate::prefab_variant_edit::create_prefab_variant(app.world_mut(), &outer, &variant, None)
        .expect("variant");
    let a = crate::content::spawn_prefab_asset(app.world_mut(), &variant, Vec3::ZERO).expect("a");
    set_translation(app.world_mut(), a, LID, Vec3::new(0.0, 3.0, 0.0));
    let lid = member(app.world_mut(), a, LID);
    let (choices, _) =
        crate::inspector::multi::prefab_apply_targets(app.world(), lid, "Transform", "translation");
    assert!(
        choices
            .iter()
            .any(|c| c.target == ApplyTarget::Nested && c.file == inner),
        "no variant override yet: the nested file is a target ({choices:?})"
    );

    // The variant overrides the lid in its edit list.
    crate::prefab_variant_edit::set_variant_override(
        app.world_mut(),
        &variant,
        Guid::from_u128(LID),
        "regia_scene::transform::Transform",
        "translation",
        Some("(0.0, 2.0, 0.0)"),
    )
    .expect("variant override");
    let b = crate::content::spawn_prefab_asset(app.world_mut(), &variant, Vec3::X).expect("b");
    assert_eq!(
        translation(app.world_mut(), b, LID).y,
        2.0,
        "the variant's override reaches the nested lid"
    );
    let a = crate::command::resolve_entity(app.world(), a.to_bits()).expect("a respawned");
    set_translation(app.world_mut(), a, LID, Vec3::new(0.0, 7.0, 0.0));
    let lid = member(app.world_mut(), a, LID);
    let (choices, _) =
        crate::inspector::multi::prefab_apply_targets(app.world(), lid, "Transform", "translation");
    assert!(
        choices.iter().all(|c| c.target != ApplyTarget::Nested),
        "the variant shadows the nested file: {choices:?}"
    );
    let inner_before = std::fs::read(&inner).expect("inner");
    let err = crate::inspector::multi::apply_prefab_override_to(
        app.world_mut(),
        lid,
        "Transform",
        "translation",
        Some(ApplyTarget::Nested),
    )
    .expect_err("shadowed");
    assert_eq!(err.code, "apply_target_invalid");
    assert_eq!(
        std::fs::read(&inner).expect("inner"),
        inner_before,
        "nothing written"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// In Edit in place the prefab's contents are pickable in the viewport
/// and listed in the Outliner (as roots: the frame they hang under is not listed), while the level
/// around them stays locked and out of the Outliner.
#[test]
fn edit_in_place_contents_are_pickable_and_listed_in_the_outliner() {
    let (mut app, dir) = app_with_project("overrides-in-place-pick");
    let path = write_crate(&dir);
    let a = crate::content::spawn_prefab_asset(app.world_mut(), &path, Vec3::new(4.0, 0.0, 0.0)).expect("a");
    let plain = app
        .world_mut()
        .spawn((Transform::from_translation(Vec3::Y), EntityGuid::new_random()))
        .id();
    let lid = member(app.world_mut(), a, LID);
    crate::prefab_edit::enter_prefab_edit_in_context(app.world_mut(), lid).expect("in place");
    let world = app.world_mut();
    let edit = |world: &mut World, local: u128| {
        world
            .query::<(Entity, &EntityGuid)>()
            .iter(world)
            .find(|(entity, guid)| {
                guid.0 == Guid::from_u128(local) && world.get::<PrefabLink>(*entity).is_none()
            })
            .map(|(entity, _)| entity)
            .expect("editable prefab entity")
    };
    let edit_root = edit(world, CRATE_ROOT);
    let edit_lid = edit(world, LID);
    for entity in [edit_root, edit_lid] {
        assert!(
            !crate::viewport_ops::is_locked(world, entity),
            "the opened prefab is not locked"
        );
        assert!(
            crate::viewport_ops::pickable(world, entity),
            "the opened prefab is pickable"
        );
    }
    let frame = world
        .get::<ChildOf>(edit_root)
        .map(ChildOf::parent)
        .expect("framed");
    assert!(crate::prefab_edit::is_in_place_frame(world, frame));
    assert!(
        crate::visibility::is_hidden(world, frame),
        "the frame is no Outliner row"
    );
    let tree = crate::outliner::hierarchy_tree(world);
    let root_row = tree
        .iter()
        .find(|node| node.entity == edit_root)
        .expect("the prefab's root is an Outliner root");
    assert!(
        root_row.children.iter().any(|node| node.entity == edit_lid),
        "with its children"
    );
    assert!(
        tree.iter()
            .all(|node| node.entity != frame && node.entity != plain)
    );
    assert!(
        crate::viewport_ops::is_locked(world, plain),
        "the level stays locked"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// While a prefab is open in place, a level save is refused (the
/// shared save path and `editor.save_level`, with or without `path`): nothing is written, the
/// level file keeps its bytes, and the prefab's unsaved edits stay dirty. After close, the level
/// saves again and the instance opened in place is not hidden in the file.
#[test]
fn a_level_save_is_refused_while_a_prefab_is_open_in_place() {
    let (mut app, dir) = app_with_project("overrides-in-place-save");
    crate::agent_ext::install(app.world_mut());
    let path = write_crate(&dir);
    let a = crate::content::spawn_prefab_asset(app.world_mut(), &path, Vec3::new(4.0, 0.0, 0.0)).expect("a");
    let level = dir.join("assets/arena.level.ron");
    let mut open = app.world().resource::<crate::level_io::OpenLevel>().clone();
    open.path = Some(level.clone());
    app.world_mut().insert_resource(open.clone());
    crate::level_io::save_level_and_terrain(app.world_mut(), &open, &level).expect("first save");
    let level_before = std::fs::read(&level).expect("level");
    let copy = dir.join("assets/copy.level.ron");

    let lid = member(app.world_mut(), a, LID);
    crate::prefab_edit::enter_prefab_edit_in_context(app.world_mut(), lid).expect("in place");
    let world = app.world_mut();
    let edit_lid = world
        .query::<(Entity, &EntityGuid)>()
        .iter(world)
        .find(|(entity, guid)| guid.0 == Guid::from_u128(LID) && world.get::<PrefabLink>(*entity).is_none())
        .map(|(entity, _)| entity)
        .expect("lid");
    inspector::edit_value(
        world,
        &[edit_lid],
        "Transform",
        "translation",
        Box::new(Vec3::new(0.0, 2.5, 0.0)),
    )
    .expect("edit");
    assert!(crate::prefab_edit::is_dirty(world));

    // The shared save path (File ▸ Save level / Save level as, the close modal, Save all).
    let open_now = world.resource::<crate::level_io::OpenLevel>().clone();
    let err = crate::level_io::save_level_and_terrain(world, &open_now, &level).expect_err("refused");
    assert_eq!(err, crate::prefab_edit::LEVEL_SAVE_IN_PLACE);
    // The agent method, with and without a path.
    let (_, save) = world
        .resource::<regia_agent::extension::AgentExtension>()
        .method("editor.save_level")
        .expect("registered");
    for params in [
        json!({ "path": "assets/arena.level.ron" }),
        json!({ "path": "assets/copy.level.ron" }),
        json!({}),
    ] {
        let err = save(world, &params).expect_err("refused");
        assert_eq!(reason(&err).as_deref(), Some("prefab_in_place"), "{params}");
    }
    assert_eq!(
        std::fs::read(&level).expect("level"),
        level_before,
        "the level file is untouched"
    );
    assert!(!copy.exists(), "no save-as copy");
    assert!(
        crate::prefab_edit::is_dirty(world),
        "the prefab's edits are still unsaved"
    );

    // Close: the level saves again, and the instance is not hidden in the file.
    crate::prefab_edit::exit_prefab_edit(world, false).expect("close");
    let reply = save(world, &json!({})).expect("saves after close");
    assert!(reply.is_object(), "{reply}");
    let text = std::fs::read_to_string(&level).expect("level");
    assert!(!text.contains("Hidden"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// KI-ED-033: the inspector's Apply (`editor.prefab_apply_override`) on an override of a prefab
/// nested inside a variant instance writes the override into the variant's edit list instead of
/// refusing (`prefab_apply_failed` before the fix). The Overrides window offers Variant as the
/// default target; the inner and base files stay as they were; another instance of the variant
/// follows; one undo puts the variant bytes, the override and the other instance back.
#[test]
fn an_override_nested_inside_a_variant_instance_applies_to_the_variant() {
    let (mut app, dir) = app_with_project("overrides-variant-nested-apply");
    crate::agent_ext::install(app.world_mut());
    let (inner, outer) = write_stack(&mut app, &dir);
    let variant = dir.join("assets/props/stack_tall.variant.ron");
    crate::prefab_variant_edit::create_prefab_variant(app.world_mut(), &outer, &variant, None)
        .expect("variant");
    let inner_before = std::fs::read(&inner).expect("inner");
    let outer_before = std::fs::read(&outer).expect("outer");
    let variant_before = std::fs::read(&variant).expect("variant");
    let a = crate::content::spawn_prefab_asset(app.world_mut(), &variant, Vec3::ZERO).expect("a");
    let b = crate::content::spawn_prefab_asset(app.world_mut(), &variant, Vec3::X).expect("b");
    set_translation(app.world_mut(), a, LID, Vec3::new(0.0, 3.0, 0.0));
    let lid = member(app.world_mut(), a, LID);

    let (choices, default) =
        crate::inspector::multi::prefab_apply_targets(app.world(), lid, "Transform", "translation");
    assert!(
        choices
            .iter()
            .any(|c| c.target == ApplyTarget::Variant && c.file == variant),
        "the variant file is a target: {choices:?}"
    );
    assert_eq!(default, Some(ApplyTarget::Variant), "and the inspector's default");

    let depth = app.world().resource::<UndoStack>().undo_depth();
    let (_, handler) = app
        .world()
        .resource::<regia_agent::extension::AgentExtension>()
        .method("editor.prefab_apply_override")
        .expect("registered");
    let reply = handler(
        app.world_mut(),
        &json!({ "entity": lid.to_bits(), "component": "Transform", "field": "translation" }),
    )
    .expect("the nested override applies to the variant");
    assert_eq!(
        reply["file"],
        json!("assets/props/stack_tall.variant.ron"),
        "{reply}"
    );
    assert_eq!(app.world().resource::<UndoStack>().undo_depth(), depth + 1);
    let variant_text = std::fs::read_to_string(&variant).expect("variant");
    let parsed = regia_scene::prefab_variant::PrefabVariantFile::from_ron_str(&variant_text).expect("parses");
    let entry = parsed
        .base
        .overrides
        .iter()
        .find(|o| o.target == Guid::from_u128(LID))
        .expect("the variant's edit list holds the lid override");
    assert!(entry.value.get_ron().contains("3.0"), "{variant_text}");
    assert_eq!(
        std::fs::read(&inner).expect("inner"),
        inner_before,
        "inner untouched"
    );
    assert_eq!(
        std::fs::read(&outer).expect("outer"),
        outer_before,
        "base untouched"
    );
    let world = app.world_mut();
    let fields = override_rows(world, a)
        .expect("rows")
        .rows
        .into_iter()
        .filter(|row| row.kind == RowKind::Field)
        .count();
    assert_eq!(fields, 0, "the override left instance a");
    assert_eq!(translation(world, a, LID), Vec3::new(0.0, 3.0, 0.0));
    assert_eq!(
        translation(world, b, LID),
        Vec3::new(0.0, 3.0, 0.0),
        "another variant instance follows"
    );
    // A fresh instance resolves the value from the variant file.
    let c = crate::content::spawn_prefab_asset(app.world_mut(), &variant, Vec3::Z).expect("c");
    assert_eq!(translation(app.world_mut(), c, LID).y, 3.0);

    // Undo back to before the Apply (the spawn of c may be its own step).
    while app.world().resource::<UndoStack>().undo_depth() > depth {
        assert!(undo_world(app.world_mut()), "undo");
    }
    assert_eq!(std::fs::read(&variant).expect("variant"), variant_before);
    let world = app.world_mut();
    assert_eq!(translation(world, b, LID), Vec3::new(0.0, 1.0, 0.0));
    let fields = override_rows(world, a)
        .expect("rows")
        .rows
        .into_iter()
        .filter(|row| row.kind == RowKind::Field)
        .count();
    assert_eq!(fields, 1, "the override is back on instance a");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `editor.set_property` on a nested member of a variant instance records the override on the
/// outer instance so `editor.prefab_overrides` lists it and `editor.prefab_apply_override`
/// writes it to the variant file; one undo reverts both the field and the override (ADR-13685).
#[test]
fn set_property_on_a_nested_variant_member_records_and_applies_the_override() {
    let (mut app, dir) = app_with_project("set-property-variant-nested-override");
    crate::agent_ext::install(app.world_mut());
    let (_inner, outer) = write_stack(&mut app, &dir);
    let variant = dir.join("assets/props/stack_tall.variant.ron");
    crate::prefab_variant_edit::create_prefab_variant(app.world_mut(), &outer, &variant, None)
        .expect("variant");
    let a = crate::content::spawn_prefab_asset(app.world_mut(), &variant, Vec3::ZERO).expect("a");
    let lid = member(app.world_mut(), a, LID);

    let call = |app: &mut App, method: &str, params: Value| -> Result<Value, RpcError> {
        let (_, handler) = app
            .world()
            .resource::<regia_agent::extension::AgentExtension>()
            .method(method)
            .unwrap_or_else(|| panic!("{method} registered"));
        handler(app.world_mut(), &params)
    };

    call(
        &mut app,
        "editor.set_property",
        json!({
            "entity": lid.to_bits(),
            "component": "Transform",
            "path": "translation",
            "value": [0.0, 3.0, 0.0],
        }),
    )
    .expect("set_property whole translation");
    let listed = call(
        &mut app,
        "editor.prefab_overrides",
        json!({ "entity": lid.to_bits() }),
    )
    .expect("prefab_overrides");
    let rows = listed["rows"].as_array().expect("rows array");
    assert!(
        rows.iter().any(
            |r| r["component"].as_str().is_some_and(|c| c.ends_with("Transform"))
                && r["field"] == "translation"
        ),
        "expected translation override row after editor.set_property, got: {listed}"
    );
    let applied = call(
        &mut app,
        "editor.prefab_apply_override",
        json!({ "entity": lid.to_bits(), "component": "Transform", "field": "translation" }),
    )
    .expect("prefab_apply_override");
    assert_eq!(applied["file"], json!("assets/props/stack_tall.variant.ron"));

    // Expression sub-field edits (`translation.y`) record an override too and undo cleanly.
    call(
        &mut app,
        "editor.set_property",
        json!({
            "entity": lid.to_bits(),
            "component": "Transform",
            "path": "translation.y",
            "expr": "5",
        }),
    )
    .expect("set_property expr");
    let listed_expr = call(
        &mut app,
        "editor.prefab_overrides",
        json!({ "entity": lid.to_bits() }),
    )
    .expect("prefab_overrides after expr");
    let expr_rows = listed_expr["rows"].as_array().expect("rows array");
    assert!(
        expr_rows.iter().any(|r| r["field"] == "translation.y"),
        "expected translation.y override row after expr edit, got: {listed_expr}"
    );
    assert!(undo_world(app.world_mut()), "undo expr edit");
    assert_eq!(translation(app.world_mut(), a, LID).y, 3.0);
    let after_undo = call(
        &mut app,
        "editor.prefab_overrides",
        json!({ "entity": lid.to_bits() }),
    )
    .expect("prefab_overrides after undo");
    assert_eq!(
        after_undo["rows"].as_array().map(Vec::len),
        Some(0),
        "undo removes the recorded override: {after_undo}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// KI-ED-033: when the base nests the same prefab twice, a variant override writes a `via` path
/// so `variant` is offered as the default target, Apply writes `via` into `.variant.ron`, only
/// the targeted copy changes (leaving its twin untouched), and one undo restores the file.
#[test]
fn a_prefab_nested_twice_in_a_variant_applies_to_the_variant_with_via() {
    let (mut app, dir) = app_with_project("overrides-variant-nested-twice");
    let inner = write_crate(&dir);
    let inner_id = crate::content::prefab_asset_id(&inner).expect("meta").0;
    let outer = dir.join("assets/props/pair.prefab.ron");
    let text = format!(
        r#"( format_version: 1, entities: [
        ( guid: "6e0c0000-0000-4000-8000-000000000001", name: "Pair",
          components: {{ "regia_scene::transform::Transform": () }} ),
        ( guid: "6e0c0000-0000-4000-8000-000000000002", parent: Some("6e0c0000-0000-4000-8000-000000000001"),
          components: {{ "regia_scene::transform::Transform": () }},
          prefab_instance: ( prefab: "asset:{inner_id}" ) ),
        ( guid: "6e0c0000-0000-4000-8000-000000000003", parent: Some("6e0c0000-0000-4000-8000-000000000001"),
          components: {{ "regia_scene::transform::Transform": ( translation: (2.0, 0.0, 0.0) ) }},
          prefab_instance: ( prefab: "asset:{inner_id}" ) ),
    ] )"#
    );
    std::fs::write(&outer, text).expect("outer");
    crate::prefab_variant_edit::register_prefab_file(app.world_mut(), &inner).expect("inner");
    let variant = dir.join("assets/props/pair_tall.variant.ron");
    crate::prefab_variant_edit::create_prefab_variant(app.world_mut(), &outer, &variant, None)
        .expect("variant");
    let variant_before = std::fs::read(&variant).expect("variant");
    let a = crate::content::spawn_prefab_asset(app.world_mut(), &variant, Vec3::ZERO).expect("a");
    let b = crate::content::spawn_prefab_asset(app.world_mut(), &variant, Vec3::Z * 5.0).expect("b");
    let lids_in = |world: &mut World, root: Entity| -> Vec<Entity> {
        let mut links = world.query::<(Entity, &PrefabLink)>();
        let all: Vec<Entity> = links
            .iter(world)
            .filter(|(_, link)| link.local_id == LID)
            .map(|(entity, _)| entity)
            .collect();
        let mut found: Vec<Entity> = all
            .into_iter()
            .filter(|&e| {
                let mut at = e;
                while let Some(p) = world.get::<ChildOf>(at).map(ChildOf::parent) {
                    if p == root {
                        return true;
                    }
                    at = p;
                }
                false
            })
            .collect();
        found.sort_by_key(|&e| {
            let mut at = e;
            while let Some(p) = world.get::<ChildOf>(at).map(ChildOf::parent) {
                if world.get::<PrefabInstance>(p).is_some()
                    && let Some(link) = world.get::<PrefabLink>(p)
                {
                    return link.local_id;
                }
                at = p;
            }
            0
        });
        found
    };
    let a_lids = lids_in(app.world_mut(), a);
    let b_lids = lids_in(app.world_mut(), b);
    assert_eq!(a_lids.len(), 2, "two copies of the lid");
    assert_eq!(b_lids.len(), 2, "two copies of the lid in b");
    inspector::edit_value(
        app.world_mut(),
        &[a_lids[0]],
        "Transform",
        "translation",
        Box::new(Vec3::new(0.0, 4.0, 0.0)),
    )
    .expect("edit");
    let (choices, default) =
        crate::inspector::multi::prefab_apply_targets(app.world(), a_lids[0], "Transform", "translation");
    assert!(
        choices
            .iter()
            .any(|c| c.target == ApplyTarget::Variant && c.file == variant),
        "{choices:?}"
    );
    assert_eq!(default, Some(ApplyTarget::Variant));
    crate::inspector::multi::apply_prefab_override(app.world_mut(), a_lids[0], "Transform", "translation")
        .expect("applies to variant with via");
    let variant_text = std::fs::read_to_string(&variant).expect("variant");
    let parsed = regia_scene::prefab_variant::PrefabVariantFile::from_ron_str(&variant_text).expect("parse");
    let entry = parsed
        .base
        .overrides
        .iter()
        .find(|o| o.target == Guid::from_u128(LID))
        .expect("override written");
    assert_eq!(
        entry.via,
        vec![Guid::from_u128(0x6e0c_0000_0000_4000_8000_0000_0000_0002)],
        "{variant_text}"
    );
    assert_eq!(
        app.world().get::<Transform>(a_lids[0]).expect("t").translation.y,
        4.0
    );
    assert_eq!(
        app.world().get::<Transform>(a_lids[1]).expect("t").translation.y,
        1.0
    );
    assert_eq!(
        app.world().get::<Transform>(b_lids[0]).expect("t").translation.y,
        4.0
    );
    assert_eq!(
        app.world().get::<Transform>(b_lids[1]).expect("t").translation.y,
        1.0
    );
    assert!(undo_world(app.world_mut()));
    assert_eq!(std::fs::read(&variant).expect("variant"), variant_before);
    assert_eq!(
        app.world().get::<Transform>(b_lids[0]).expect("t").translation.y,
        1.0
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The menu bar's Prefab menu groups the prefab actions (ADR-13419): Create prefab from
/// selection…, Open prefab, Apply all overrides, Revert all overrides, Break prefab link and
/// Create variant…, in that order, each the palette command `editor.command { run }` runs.
#[test]
fn the_prefab_menu_groups_the_prefab_actions() {
    assert!(
        crate::menus::MENUS.contains(&"Prefab"),
        "Prefab is a menu of the menu bar"
    );
    let listed: Vec<(String, &str, serde_json::Value)> = crate::menus::menu_tree()
        .iter()
        .filter(|item| item.menu == "Prefab")
        .map(|item| (item.label.clone(), item.method, item.params.clone()))
        .collect();
    let expected = [
        ("Create prefab from selection\u{2026}", "prefab.create"),
        ("Open prefab", "prefab.open"),
        ("Apply all overrides", "prefab.apply_all"),
        ("Revert all overrides", "prefab.revert_all"),
        ("Break prefab link", "prefab.break_link"),
        ("Create variant\u{2026}", "prefab.create_variant"),
    ];
    assert_eq!(listed.len(), expected.len(), "{listed:?}");
    for ((label, method, params), (want_label, run)) in listed.iter().zip(expected) {
        assert_eq!(label, want_label);
        assert_eq!(*method, "editor.command", "{label}");
        assert_eq!(params, &json!({ "run": run }), "{label}");
        assert!(
            crate::command_palette::find(run).is_some(),
            "{run} is a palette command"
        );
    }
}

/// The selection's prefab instance with one added component (the Marker on the lid of `one`).
fn crates_with_an_added_component(app: &mut App, dir: &Path) -> (PathBuf, Entity, Entity) {
    app.register_type::<Marker>();
    let (path, one, two) = two_crates(app, dir);
    let lid = member(app.world_mut(), one, LID);
    app.world_mut()
        .get_entity_mut(lid)
        .expect("lid")
        .insert(Marker { value: 7.0 });
    app.world_mut()
        .get_mut::<PrefabInstance>(one)
        .expect("instance")
        .added_components
        .push(AddedComponentEntry {
            target: LID,
            component: "Marker".to_string(),
            value: "(value: 7.0)".to_string(),
        });
    (path, one, two)
}

fn select(world: &mut World, entities: &[Entity]) {
    world
        .get_resource_or_insert_with(crate::selection::Selection::default)
        .select_only(entities);
}

fn prefab_item_enabled(world: &World, run: &str) -> bool {
    let items = crate::menus::menu_tree();
    let item = items
        .iter()
        .find(|item| item.menu == "Prefab" && item.params["run"] == run)
        .expect("a Prefab menu item");
    crate::menus::item_enabled(world, item)
}

/// KI-ED-034 through the Prefab menu (ADR-13419): Apply all overrides on the selected instance
/// writes its structural row (an added component) into the prefab and the other instance follows,
/// as one undo step that restores the file bytes; Revert all overrides removes it from the
/// instance and leaves the file. Both are greyed out while the instance has no overrides.
#[test]
fn prefab_menu_apply_all_and_revert_all_take_structural_rows() {
    let (mut app, dir) = app_with_project("prefab-menu-apply-all");
    let (path, one, two) = crates_with_an_added_component(&mut app, &dir);
    let before = std::fs::read(&path).expect("before");
    let world = app.world_mut();
    select(world, &[]);
    assert!(
        !prefab_item_enabled(world, "prefab.apply_all"),
        "nothing selected"
    );
    let lid = member(world, one, LID);
    select(world, &[lid]);
    assert!(prefab_item_enabled(world, "prefab.apply_all"));
    assert!(prefab_item_enabled(world, "prefab.revert_all"));
    let depth = world.resource::<UndoStack>().undo_depth();
    let message = crate::command_palette::run(world, "prefab.apply_all").expect("a palette command");
    assert_eq!(message, "Applied 1 override", "{message}");
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth + 1,
        "one undo step"
    );
    assert!(
        std::fs::read_to_string(&path)
            .expect("written")
            .contains("Marker")
    );
    let other = member(world, two, LID);
    assert_eq!(
        world.get::<Marker>(other).map(|m| m.value),
        Some(7.0),
        "the other instance follows"
    );
    assert!(
        !prefab_item_enabled(world, "prefab.apply_all"),
        "no overrides left to apply"
    );
    assert_eq!(
        crate::command_palette::run(world, "prefab.apply_all").as_deref(),
        Some("The selected prefab instance has no overrides")
    );
    assert!(undo_world(world));
    assert_eq!(std::fs::read(&path).expect("restored"), before);

    // A fresh pair: Revert all removes the component here and leaves the file.
    let (path, one, _) = crates_with_an_added_component(&mut app, &dir);
    let before = std::fs::read(&path).expect("before revert");
    let world = app.world_mut();
    select(world, &[one]);
    let message = crate::command_palette::run(world, "prefab.revert_all").expect("a palette command");
    assert_eq!(message, "Reverted 1 override", "{message}");
    let lid = member(world, one, LID);
    assert!(world.get::<Marker>(lid).is_none());
    assert_eq!(std::fs::read(&path).expect("file"), before);
    assert!(undo_world(world));
    assert_eq!(
        world.get::<Marker>(lid).map(|m| m.value),
        Some(7.0),
        "undo puts it back"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The other Prefab menu items on the selection (ADR-13419): Break prefab link unlinks the
/// instance as one undo step, Open prefab opens the instance's prefab file in prefab edit mode,
/// Create prefab from selection… opens the Create prefab dialog for the selection, and Create
/// variant… opens the variant dialog for one selected instance. With a plain entity selected the
/// instance items are greyed out and answer a hint.
#[test]
fn prefab_menu_break_open_create_and_variant_act_on_the_selection() {
    let (mut app, dir) = app_with_project("prefab-menu-break-open");
    let (path, one, _) = two_crates(&mut app, &dir);
    let world = app.world_mut();
    let plain = world.spawn(Transform::default()).id();
    select(world, &[plain]);
    for run in [
        "prefab.open",
        "prefab.apply_all",
        "prefab.revert_all",
        "prefab.break_link",
    ] {
        assert!(!prefab_item_enabled(world, run), "{run} on a plain entity");
        assert_eq!(
            crate::command_palette::run(world, run).as_deref(),
            Some("Select a prefab instance first"),
            "{run}"
        );
    }
    assert!(prefab_item_enabled(world, "prefab.create"));
    let message = crate::command_palette::run(world, "prefab.create").expect("a palette command");
    assert_eq!(message, "Create prefab from 1 entity", "{message}");
    assert_eq!(
        crate::prefab_menu::take_create_request(world),
        Some(vec![plain]),
        "the dialog opens for the selection"
    );

    select(world, &[one]);
    assert!(prefab_item_enabled(world, "prefab.create_variant"));
    let depth = world.resource::<UndoStack>().undo_depth();
    let message = crate::command_palette::run(world, "prefab.break_link").expect("a palette command");
    assert_eq!(
        message, "Prefab link broken (2 entities unlinked)",
        "the instance's Crate and Lid: {message}"
    );
    assert!(world.get::<PrefabInstance>(one).is_none());
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth + 1,
        "one undo step"
    );
    assert!(undo_world(world));
    assert!(world.get::<PrefabInstance>(one).is_some(), "undo relinks");

    assert!(prefab_item_enabled(world, "prefab.open"));
    let message = crate::command_palette::run(world, "prefab.open").expect("a palette command");
    assert!(message.starts_with("Editing "), "{message}");
    let editing = world
        .get_resource::<crate::prefab_edit::PrefabEditMode>()
        .and_then(|mode| mode.editing().map(Path::to_path_buf));
    assert_eq!(
        editing.and_then(|p| p.canonicalize().ok()),
        path.canonicalize().ok(),
        "the instance's prefab file is open"
    );
    assert!(
        !prefab_item_enabled(world, "prefab.open"),
        "already editing a prefab"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Apply of an added component writes it into the prefab and onto the other instance. Undo
/// restores the file bytes. Revert removes it from this instance and leaves the file.
#[test]
fn apply_and_revert_an_added_component() {
    let (mut app, dir) = app_with_project("overrides-added-component");
    app.register_type::<Marker>();
    let (path, one, two) = two_crates(&mut app, &dir);
    let before = std::fs::read(&path).expect("before");
    let lid = member(app.world_mut(), one, LID);
    app.world_mut()
        .get_entity_mut(lid)
        .expect("lid")
        .insert(Marker { value: 7.0 });
    {
        let mut instance = app.world_mut().get_mut::<PrefabInstance>(one).expect("instance");
        instance.added_components.push(AddedComponentEntry {
            target: LID,
            component: "Marker".to_string(),
            value: "(value: 7.0)".to_string(),
        });
    }
    let listed = override_rows(app.world(), one).expect("rows");
    let row = listed
        .rows
        .iter()
        .find(|row| row.kind == RowKind::AddedComponent)
        .expect("added component row");
    assert!(row.editable());
    assert_eq!(row.default_target, Some(ApplyTarget::Outer));

    let report = apply_rows(
        app.world_mut(),
        &[RowRef {
            entity: lid,
            component: "Marker".into(),
            path: String::new(),
            target: None,
        }],
    )
    .expect("apply");
    assert_eq!(report.files, vec![path.clone()]);
    assert_eq!(report.done, 1);
    let written = std::fs::read_to_string(&path).expect("written");
    let file = SceneFile::from_ron_str(&written).expect("parses");
    let record = file
        .entities
        .iter()
        .find(|record| record.guid.as_u128() == LID)
        .expect("lid record");
    let marker = record
        .components
        .iter()
        .find(|(key, _)| key.ends_with("Marker"))
        .expect("marker in the prefab");
    assert!(marker.1.get_ron().contains('7'), "{}", marker.1.get_ron());
    assert_eq!(
        app.world().get::<Marker>(lid).map(|marker| marker.value),
        Some(7.0),
        "this instance keeps the component"
    );
    assert!(
        app.world()
            .get::<PrefabInstance>(one)
            .expect("instance")
            .added_components
            .is_empty(),
        "the override record is gone"
    );
    let other = member(app.world_mut(), two, LID);
    assert_eq!(
        app.world().get::<Marker>(other).map(|marker| marker.value),
        Some(7.0),
        "the other instance follows"
    );
    assert_no_tmp(&dir);

    assert!(undo_world(app.world_mut()));
    assert_eq!(std::fs::read(&path).expect("restored"), before);
    assert!(
        find_member(app.world_mut(), two, LID)
            .is_some_and(|entity| { app.world().get::<Marker>(entity).is_none() })
    );
    assert!(redo_world(app.world_mut()));
    assert!(std::fs::read_to_string(&path).expect("redone").contains("Marker"));

    // A fresh pair: Revert removes the component here and does not touch the file.
    let (path, one, two) = two_crates(&mut app, &dir);
    let before = std::fs::read(&path).expect("before revert");
    let lid = member(app.world_mut(), one, LID);
    app.world_mut()
        .get_entity_mut(lid)
        .expect("lid")
        .insert(Marker { value: 7.0 });
    app.world_mut()
        .get_mut::<PrefabInstance>(one)
        .expect("instance")
        .added_components
        .push(AddedComponentEntry {
            target: LID,
            component: "Marker".to_string(),
            value: "(value: 7.0)".to_string(),
        });
    revert_rows(
        app.world_mut(),
        &[RowRef {
            entity: lid,
            component: "Marker".into(),
            path: String::new(),
            target: None,
        }],
    )
    .expect("revert");
    assert!(app.world().get::<Marker>(lid).is_none());
    assert!(
        app.world()
            .get::<PrefabInstance>(one)
            .expect("instance")
            .added_components
            .is_empty()
    );
    assert_eq!(std::fs::read(&path).expect("file"), before);
    assert!(
        find_member(app.world_mut(), two, LID)
            .is_some_and(|entity| { app.world().get::<Marker>(entity).is_none() })
    );
    assert_no_tmp(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Apply of a removed component deletes it from the prefab entity. Revert puts the prefab's
/// value back on this instance and leaves the file.
#[test]
fn apply_and_revert_a_removed_component() {
    let (mut app, dir) = app_with_project("overrides-removed-component");
    let (path, one, two) = two_crates(&mut app, &dir);
    let before = std::fs::read(&path).expect("before");
    let lid = member(app.world_mut(), one, LID);
    app.world_mut()
        .get_entity_mut(lid)
        .expect("lid")
        .remove::<Transform>();
    app.world_mut()
        .get_mut::<PrefabInstance>(one)
        .expect("instance")
        .removed_components
        .push(RemovedComponentEntry {
            target: LID,
            component: "regia_scene::transform::Transform".to_string(),
        });
    apply_rows(
        app.world_mut(),
        &[RowRef {
            entity: lid,
            component: "Transform".into(),
            path: String::new(),
            target: None,
        }],
    )
    .expect("apply");
    let written = std::fs::read_to_string(&path).expect("written");
    let file = SceneFile::from_ron_str(&written).expect("parses");
    let record = file
        .entities
        .iter()
        .find(|record| record.guid.as_u128() == LID)
        .expect("lid");
    assert!(
        record.components.keys().all(|key| !key.contains("Transform")),
        "{written}"
    );
    assert!(
        file.entities
            .iter()
            .find(|record| record.guid.as_u128() == CRATE_ROOT)
            .expect("root")
            .components
            .keys()
            .any(|key| key.contains("Transform")),
        "the crate root keeps its transform"
    );
    let other_lid = member(app.world_mut(), two, LID);
    assert!(app.world().get::<Transform>(other_lid).is_none());
    assert!(
        app.world()
            .get::<PrefabInstance>(one)
            .expect("instance")
            .removed_components
            .is_empty()
    );
    assert_no_tmp(&dir);
    assert!(undo_world(app.world_mut()));
    assert_eq!(std::fs::read(&path).expect("restored"), before);
    let other_lid = member(app.world_mut(), two, LID);
    assert!(app.world().get::<Transform>(other_lid).is_some());

    let (path, one, two) = two_crates(&mut app, &dir);
    let before = std::fs::read(&path).expect("before revert");
    let lid = member(app.world_mut(), one, LID);
    app.world_mut()
        .get_entity_mut(lid)
        .expect("lid")
        .remove::<Transform>();
    app.world_mut()
        .get_mut::<PrefabInstance>(one)
        .expect("instance")
        .removed_components
        .push(RemovedComponentEntry {
            target: LID,
            component: "regia_scene::transform::Transform".to_string(),
        });
    revert_rows(
        app.world_mut(),
        &[RowRef {
            entity: lid,
            component: "Transform".into(),
            path: String::new(),
            target: None,
        }],
    )
    .expect("revert");
    assert_eq!(translation(app.world_mut(), one, LID).y, 1.0);
    assert!(
        app.world()
            .get::<PrefabInstance>(one)
            .expect("instance")
            .removed_components
            .is_empty()
    );
    assert_eq!(std::fs::read(&path).expect("file"), before);
    let other_lid = member(app.world_mut(), two, LID);
    assert!(app.world().get::<Transform>(other_lid).is_some());
    assert_no_tmp(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Apply of an added child writes it into the prefab and spawns it under the other instance.
/// Revert despawns it here and leaves the file.
#[test]
fn apply_and_revert_an_added_child() {
    let (mut app, dir) = app_with_project("overrides-added-child");
    let (path, one, two) = two_crates(&mut app, &dir);
    let before = std::fs::read(&path).expect("before");
    let lid = member(app.world_mut(), one, LID);
    let child = app
        .world_mut()
        .spawn((
            regia_scene::prelude::Name::new("Knob"),
            Transform::default(),
            EntityGuid(Guid::from_u128(KNOB)),
            ChildOf(lid),
        ))
        .id();
    let report = apply_rows(
        app.world_mut(),
        &[RowRef {
            entity: child,
            component: String::new(),
            path: String::new(),
            target: None,
        }],
    )
    .expect("apply");
    assert_eq!(report.files, vec![path.clone()]);
    let written = std::fs::read_to_string(&path).expect("written");
    let file = SceneFile::from_ron_str(&written).expect("parses");
    let record = file
        .entities
        .iter()
        .find(|record| record.guid.as_u128() == KNOB)
        .expect("knob in the prefab");
    assert_eq!(record.parent, Some(Guid::from_u128(LID)));
    assert_eq!(record.name.as_deref(), Some("Knob"));
    assert_eq!(
        app.world().get::<PrefabLink>(child).map(|link| link.local_id),
        Some(KNOB),
        "this child is now prefab-owned"
    );
    assert_eq!(
        app.world().get::<EntityGuid>(child).map(|guid| guid.0.as_u128()),
        Some(KNOB),
        "its guid stays"
    );
    let followed = find_member(app.world_mut(), two, KNOB).expect("the other instance gained the child");
    assert_eq!(
        app.world()
            .get::<regia_scene::prelude::Name>(followed)
            .map(|name| name.as_str().to_string()),
        Some("Knob".to_string())
    );
    assert_no_tmp(&dir);
    assert!(undo_world(app.world_mut()));
    assert_eq!(std::fs::read(&path).expect("restored"), before);
    assert!(find_member(app.world_mut(), two, KNOB).is_none());
    assert!(app.world().get::<PrefabLink>(child).is_none());
    app.world_mut().get_entity_mut(child).expect("child").despawn();

    let (path, one, _two) = two_crates(&mut app, &dir);
    let before = std::fs::read(&path).expect("before revert");
    let lid = member(app.world_mut(), one, LID);
    let child = app
        .world_mut()
        .spawn((
            regia_scene::prelude::Name::new("Knob"),
            Transform::default(),
            EntityGuid(Guid::from_u128(KNOB)),
            ChildOf(lid),
        ))
        .id();
    revert_rows(
        app.world_mut(),
        &[RowRef {
            entity: child,
            component: String::new(),
            path: String::new(),
            target: None,
        }],
    )
    .expect("revert");
    assert!(app.world().get_entity(child).is_err(), "the added child is gone");
    assert_eq!(std::fs::read(&path).expect("file"), before);
    assert_no_tmp(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Apply of a removed child deletes it from the prefab and from the other instance. Revert
/// spawns it back here and leaves the file.
#[test]
fn apply_and_revert_a_removed_child() {
    let (mut app, dir) = app_with_project("overrides-removed-child");
    let (path, one, two) = two_crates(&mut app, &dir);
    let before = std::fs::read(&path).expect("before");
    let lid = member(app.world_mut(), one, LID);
    app.world_mut().get_entity_mut(lid).expect("lid").despawn();
    app.world_mut()
        .get_mut::<PrefabInstance>(one)
        .expect("instance")
        .removed_children
        .push(LID);
    let listed = override_rows(app.world(), one).expect("rows");
    let row = listed
        .rows
        .iter()
        .find(|row| row.kind == RowKind::RemovedChild)
        .expect("removed child row");
    assert!(row.editable());
    assert_eq!(row.path, Guid::from_u128(LID).to_string());
    apply_rows(
        app.world_mut(),
        &[RowRef {
            entity: one,
            component: String::new(),
            path: row.path.clone(),
            target: None,
        }],
    )
    .expect("apply");
    let written = std::fs::read_to_string(&path).expect("written");
    let file = SceneFile::from_ron_str(&written).expect("parses");
    assert!(file.entities.iter().all(|record| record.guid.as_u128() != LID));
    assert!(
        file.entities
            .iter()
            .any(|record| record.guid.as_u128() == CRATE_ROOT)
    );
    assert!(find_member(app.world_mut(), two, LID).is_none());
    assert!(
        app.world()
            .get::<PrefabInstance>(one)
            .expect("instance")
            .removed_children
            .is_empty()
    );
    assert_no_tmp(&dir);
    assert!(undo_world(app.world_mut()));
    assert_eq!(std::fs::read(&path).expect("restored"), before);
    assert!(find_member(app.world_mut(), two, LID).is_some());

    let (path, one, two) = two_crates(&mut app, &dir);
    let before = std::fs::read(&path).expect("before revert");
    let lid = member(app.world_mut(), one, LID);
    app.world_mut().get_entity_mut(lid).expect("lid").despawn();
    app.world_mut()
        .get_mut::<PrefabInstance>(one)
        .expect("instance")
        .removed_children
        .push(LID);
    revert_rows(
        app.world_mut(),
        &[RowRef {
            entity: one,
            component: String::new(),
            path: Guid::from_u128(LID).to_string(),
            target: None,
        }],
    )
    .expect("revert");
    assert!(find_member(app.world_mut(), one, LID).is_some());
    assert!(
        app.world()
            .get::<PrefabInstance>(one)
            .expect("instance")
            .removed_children
            .is_empty()
    );
    assert_eq!(std::fs::read(&path).expect("file"), before);
    assert!(find_member(app.world_mut(), two, LID).is_some());
    assert_no_tmp(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// PO-238: Revert of a removed component on a variant instance puts back the value the variant
/// resolves to (its own override over the base), and leaves both files as they were.
#[test]
fn po_238_revert_of_a_removed_component_on_a_variant_instance_reads_the_resolved_variant() {
    let (mut app, dir) = app_with_project("po238-variant-revert");
    let base = write_crate(&dir);
    let variant = dir.join("assets/props/crate_tall.variant.ron");
    crate::prefab_variant_edit::create_prefab_variant(app.world_mut(), &base, &variant, None)
        .expect("variant");
    crate::prefab_variant_edit::set_variant_override(
        app.world_mut(),
        &variant,
        Guid::from_u128(LID),
        "regia_scene::transform::Transform",
        "translation",
        Some("(0.0, 2.0, 0.0)"),
    )
    .expect("variant override");
    let variant_before = std::fs::read(&variant).expect("variant");
    let base_before = std::fs::read(&base).expect("base");
    let one = crate::content::spawn_prefab_asset(app.world_mut(), &variant, Vec3::ZERO).expect("one");
    assert_eq!(
        translation(app.world_mut(), one, LID).y,
        2.0,
        "the variant's value"
    );
    let lid = member(app.world_mut(), one, LID);
    app.world_mut()
        .get_entity_mut(lid)
        .expect("lid")
        .remove::<Transform>();
    app.world_mut()
        .get_mut::<PrefabInstance>(one)
        .expect("instance")
        .removed_components
        .push(RemovedComponentEntry {
            target: LID,
            component: "regia_scene::transform::Transform".to_string(),
        });
    // Resolve the component using the variant's own edits over its base.
    let reverted = revert_rows(
        app.world_mut(),
        &[RowRef {
            entity: lid,
            component: "Transform".into(),
            path: String::new(),
            target: None,
        }],
    );
    assert!(
        reverted.is_ok(),
        "revert of a removed component on a variant instance: {:?}",
        reverted.err().map(|err| (err.code, err.message))
    );
    assert_eq!(
        translation(app.world_mut(), one, LID).y,
        2.0,
        "the restored Transform is the variant's resolved value, not the base's 1.0"
    );
    assert!(
        app.world()
            .get::<PrefabInstance>(one)
            .expect("instance")
            .removed_components
            .is_empty()
    );
    assert_eq!(std::fs::read(&variant).expect("variant"), variant_before);
    assert_eq!(std::fs::read(&base).expect("base"), base_before);
    assert!(undo_world(app.world_mut()), "the revert is one undo step");
    let lid = member(app.world_mut(), one, LID);
    assert!(
        app.world().get::<Transform>(lid).is_none(),
        "undo removes it again"
    );
    assert_eq!(
        app.world()
            .get::<PrefabInstance>(one)
            .expect("instance")
            .removed_components
            .len(),
        1,
        "undo puts the removal back on the instance"
    );
    assert_no_tmp(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// PO-238: the structural Apply rules (ADR-12418). An added child that instantiates a prefab is
/// refused with `prefab_child_nested`; a child under an entity the prefab does not own (the
/// instance root, or another added child) is refused with `prefab_child_parent`. Neither writes
/// the file or changes the instance, and Revert of the same row still works.
#[test]
fn po_238_structural_apply_refuses_nested_prefab_children_and_non_prefab_parents() {
    let (mut app, dir) = app_with_project("po238-apply-rules");
    let (path, one, _two) = two_crates(&mut app, &dir);
    let before = std::fs::read(&path).expect("before");
    let lid = member(app.world_mut(), one, LID);
    let apply_child = |world: &mut World, child: Entity| {
        apply_rows(
            world,
            &[RowRef {
                entity: child,
                component: String::new(),
                path: String::new(),
                target: None,
            }],
        )
    };

    let knob = app
        .world_mut()
        .spawn((
            regia_scene::prelude::Name::new("Knob"),
            Transform::default(),
            EntityGuid(Guid::from_u128(KNOB)),
            ChildOf(lid),
        ))
        .id();

    // An added scene child whose subtree holds a prefab instance.
    let holder = app
        .world_mut()
        .spawn((
            regia_scene::prelude::Name::new("Holder"),
            Transform::default(),
            EntityGuid(Guid::from_u128(KNOB + 1)),
            ChildOf(lid),
        ))
        .id();
    let held = crate::content::spawn_prefab_asset(app.world_mut(), &path, Vec3::Y).expect("held");
    app.world_mut()
        .get_entity_mut(held)
        .expect("held")
        .insert(ChildOf(holder));
    let err = apply_child(app.world_mut(), holder).expect_err("a child holding a prefab instance");
    assert_eq!(err.code, "prefab_child_nested", "{}", err.message);
    assert_eq!(std::fs::read(&path).expect("file"), before);

    // A child of another added child: Apply the added parent, which takes the child with it.
    let grandchild = app
        .world_mut()
        .spawn((
            regia_scene::prelude::Name::new("Grip"),
            Transform::default(),
            EntityGuid(Guid::from_u128(KNOB + 2)),
            ChildOf(knob),
        ))
        .id();
    let err = apply_child(app.world_mut(), grandchild).expect_err("a child of an added child");
    assert_eq!(err.code, "prefab_child_parent", "{}", err.message);
    assert_eq!(std::fs::read(&path).expect("file"), before);

    // A child of the instance root: the prefab's own root is a child of that entity, and a
    // prefab file has exactly one root.
    let beside_root = app
        .world_mut()
        .spawn((
            regia_scene::prelude::Name::new("Tag"),
            Transform::default(),
            EntityGuid(Guid::from_u128(KNOB + 3)),
            ChildOf(one),
        ))
        .id();
    let err = apply_child(app.world_mut(), beside_root).expect_err("a child of the instance root");
    assert_eq!(err.code, "prefab_child_parent", "{}", err.message);
    assert_eq!(std::fs::read(&path).expect("file"), before);
    assert!(app.world().get::<PrefabLink>(beside_root).is_none());

    // Revert of a refused row still removes the child from this instance.
    revert_rows(
        app.world_mut(),
        &[RowRef {
            entity: beside_root,
            component: String::new(),
            path: String::new(),
            target: None,
        }],
    )
    .expect("revert");
    assert!(app.world().get_entity(beside_root).is_err());
    assert_eq!(std::fs::read(&path).expect("file"), before);
    assert_no_tmp(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// PO-238: there is no session-only structural Apply. Apply writes a prefab document or is
/// refused; with no prefab file in the project it is refused (`prefab_apply_failed`) and the
/// instance keeps its override.
#[test]
fn po_238_structural_apply_without_a_prefab_file_is_refused_and_keeps_the_override() {
    let (mut app, dir) = app_with_project("po238-no-session-apply");
    let (path, one, _two) = two_crates(&mut app, &dir);
    let lid = member(app.world_mut(), one, LID);
    app.world_mut()
        .get_entity_mut(lid)
        .expect("lid")
        .remove::<Transform>();
    app.world_mut()
        .get_mut::<PrefabInstance>(one)
        .expect("instance")
        .removed_components
        .push(RemovedComponentEntry {
            target: LID,
            component: "regia_scene::transform::Transform".to_string(),
        });
    std::fs::remove_file(&path).expect("remove the prefab file");
    let _ = std::fs::remove_file(regia_asset::meta_path_for(&path));
    let depth = app.world().resource::<UndoStack>().undo_depth();
    let err = apply_rows(
        app.world_mut(),
        &[RowRef {
            entity: lid,
            component: "Transform".into(),
            path: String::new(),
            target: None,
        }],
    )
    .expect_err("no file to write");
    assert_eq!(err.code, "prefab_apply_failed", "{}", err.message);
    assert_eq!(
        app.world()
            .get::<PrefabInstance>(one)
            .expect("instance")
            .removed_components
            .len(),
        1,
        "the instance keeps its override"
    );
    assert_eq!(
        app.world().resource::<UndoStack>().undo_depth(),
        depth,
        "no undo step"
    );
    assert!(!path.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Prefabs nested two levels deep with duplicate sibling copies (Room -> 2x Fixture -> 2x Crate,
/// four copies of `LID`): edits on one copy survive save and reload without moving twins, Apply
/// to a variant writes a `via` path and updates only the matching copy on other variant instances,
/// Apply to the outer prefab writes a `via` path on the nested record and updates only that copy,
/// and Revert restores one copy while leaving another twin's override intact.
#[test]
fn nested_prefabs_two_levels_deep_and_twins_apply_revert_and_round_trip() {
    let (mut app, dir) = app_with_project("overrides-nested-two-deep-twins");
    crate::agent_ext::install(app.world_mut());
    let crate_path = write_crate(&dir);
    let crate_id = crate::content::prefab_asset_id(&crate_path)
        .expect("crate meta")
        .0;

    // Fixture nests Crate twice (two sibling copies of LID).
    let fix_a = Guid::from_u128(0x6e0c_1000_0000_4000_8000_0000_0000_0002);
    let fix_b = Guid::from_u128(0x6e0c_1000_0000_4000_8000_0000_0000_0003);
    let fixture_path = dir.join("assets/props/fixture.prefab.ron");
    let fixture_text = format!(
        r#"( format_version: 16, entities: [
        ( guid: "6e0c1000-0000-4000-8000-000000000001", name: "Fixture",
          components: {{ "regia_scene::transform::Transform": () }} ),
        ( guid: "{fix_a}", name: "CrateA", parent: Some("6e0c1000-0000-4000-8000-000000000001"),
          components: {{ "regia_scene::transform::Transform": () }},
          prefab_instance: ( prefab: "asset:{crate_id}" ) ),
        ( guid: "{fix_b}", name: "CrateB", parent: Some("6e0c1000-0000-4000-8000-000000000001"),
          components: {{ "regia_scene::transform::Transform": ( translation: (2.0, 0.0, 0.0) ) }},
          prefab_instance: ( prefab: "asset:{crate_id}" ) ),
    ] )"#
    );
    std::fs::write(&fixture_path, fixture_text).expect("fixture");
    crate::prefab_variant_edit::register_prefab_file(app.world_mut(), &crate_path).expect("crate");
    let fixture_id = crate::content::prefab_asset_id(&fixture_path)
        .expect("fix meta")
        .0;

    // Room nests Fixture twice (two levels deep, four copies of LID).
    let room_left = Guid::from_u128(0x6e0c_2000_0000_4000_8000_0000_0000_0002);
    let room_right = Guid::from_u128(0x6e0c_2000_0000_4000_8000_0000_0000_0003);
    let room_path = dir.join("assets/props/room.prefab.ron");
    let room_text = format!(
        r#"( format_version: 16, entities: [
        ( guid: "6e0c2000-0000-4000-8000-000000000001", name: "Room",
          components: {{ "regia_scene::transform::Transform": () }} ),
        ( guid: "{room_left}", name: "Left", parent: Some("6e0c2000-0000-4000-8000-000000000001"),
          components: {{ "regia_scene::transform::Transform": () }},
          prefab_instance: ( prefab: "asset:{fixture_id}" ) ),
        ( guid: "{room_right}", name: "Right", parent: Some("6e0c2000-0000-4000-8000-000000000001"),
          components: {{ "regia_scene::transform::Transform": ( translation: (10.0, 0.0, 0.0) ) }},
          prefab_instance: ( prefab: "asset:{fixture_id}" ) ),
    ] )"#
    );
    std::fs::write(&room_path, room_text).expect("room");
    crate::prefab_variant_edit::register_prefab_file(app.world_mut(), &fixture_path).expect("fixture");

    let variant_path = dir.join("assets/props/room_tall.variant.ron");
    crate::prefab_variant_edit::create_prefab_variant(app.world_mut(), &room_path, &variant_path, None)
        .expect("variant");
    let variant_before = std::fs::read(&variant_path).expect("variant before");

    let inst_a = crate::content::spawn_prefab_asset(app.world_mut(), &variant_path, Vec3::ZERO).expect("a");
    let inst_b =
        crate::content::spawn_prefab_asset(app.world_mut(), &variant_path, Vec3::Z * 20.0).expect("b");

    // Find the four copies of LID under one instance by their (room_side, fix_side) ancestor path.
    let lid_at = |world: &mut World, root: Entity, side: Guid, slot: Guid| -> Entity {
        let mut q = world.query::<(Entity, &PrefabLink)>();
        let candidates: Vec<Entity> = q
            .iter(world)
            .filter(|(_, link)| link.local_id == LID)
            .map(|(e, _)| e)
            .collect();
        candidates
            .into_iter()
            .find(|&e| {
                let mut saw_slot = false;
                let mut saw_side = false;
                let mut at = e;
                while let Some(parent) = world.get::<ChildOf>(at).map(ChildOf::parent) {
                    if parent == root {
                        return saw_slot && saw_side;
                    }
                    if let Some(link) = world.get::<PrefabLink>(parent) {
                        if link.guid() == slot {
                            saw_slot = true;
                        } else if link.guid() == side {
                            saw_side = true;
                        }
                    }
                    at = parent;
                }
                false
            })
            .expect("lid copy at path")
    };

    let a_right_b = lid_at(app.world_mut(), inst_a, room_right, fix_b);
    let a_right_a = lid_at(app.world_mut(), inst_a, room_right, fix_a);
    let a_left_b = lid_at(app.world_mut(), inst_a, room_left, fix_b);
    let b_right_b = lid_at(app.world_mut(), inst_b, room_right, fix_b);
    let b_right_a = lid_at(app.world_mut(), inst_b, room_right, fix_a);

    // Edit two distinct twins on inst_a: Right/CrateB -> y=5, Left/CrateB -> y=7.
    inspector::edit_value(
        app.world_mut(),
        &[a_right_b],
        "Transform",
        "translation",
        Box::new(Vec3::new(0.0, 5.0, 0.0)),
    )
    .expect("edit right_b");
    inspector::edit_value(
        app.world_mut(),
        &[a_left_b],
        "Transform",
        "translation",
        Box::new(Vec3::new(0.0, 7.0, 0.0)),
    )
    .expect("edit left_b");

    // Saving and reloading the level preserves both twin overrides independently via `via`.
    let snap =
        regia_scene::prelude::snapshot_scene(app.world_mut(), &regia_scene::spawn::SnapshotFilter::default())
            .expect("snapshot");
    let ron = snap.to_ron_string().expect("ron");
    assert!(
        ron.contains("via:"),
        "ambiguous nested overrides write via: {ron}"
    );
    {
        let mut fresh = App::new();
        fresh.add_plugins(regia_scene::ScenePlugin);
        *fresh
            .world_mut()
            .resource_mut::<regia_scene::prelude::PrefabLibrary>() = app
            .world()
            .resource::<regia_scene::prelude::PrefabLibrary>()
            .clone();
        let parsed = SceneFile::from_ron_str(&ron).expect("parse");
        regia_scene::prelude::spawn_scene(
            fresh.world_mut(),
            &parsed,
            &regia_scene::prelude::SpawnOptions::default(),
        )
        .expect("respawn");
        let fresh_a = {
            let mut q = fresh
                .world_mut()
                .query_filtered::<(Entity, &PrefabInstance, &Transform), Without<PrefabLink>>();
            q.iter(fresh.world())
                .find(|(_, _, t)| t.translation == Vec3::ZERO)
                .map(|(e, _, _)| e)
                .expect("fresh a")
        };
        let r_b = lid_at(fresh.world_mut(), fresh_a, room_right, fix_b);
        let r_a = lid_at(fresh.world_mut(), fresh_a, room_right, fix_a);
        let l_b = lid_at(fresh.world_mut(), fresh_a, room_left, fix_b);
        assert_eq!(fresh.world().get::<Transform>(r_b).expect("t").translation.y, 5.0);
        assert_eq!(fresh.world().get::<Transform>(l_b).expect("t").translation.y, 7.0);
        assert_eq!(fresh.world().get::<Transform>(r_a).expect("t").translation.y, 1.0);
    }

    // Revert Left/CrateB: only that twin reverts; Right/CrateB keeps its override.
    crate::inspector::multi::revert_prefab_override(app.world_mut(), a_left_b, "Transform", "translation")
        .expect("revert left_b");
    assert_eq!(
        app.world().get::<Transform>(a_left_b).expect("t").translation.y,
        1.0
    );
    assert_eq!(
        app.world().get::<Transform>(a_right_b).expect("t").translation.y,
        5.0
    );

    // Apply Right/CrateB to the variant (KI-ED-033): offered as default, writes `via`,
    // updates only Right/CrateB on inst_b, leaves twins untouched, and undoes in one step.
    let (choices, default) =
        crate::inspector::multi::prefab_apply_targets(app.world(), a_right_b, "Transform", "translation");
    assert!(
        choices
            .iter()
            .any(|c| c.target == ApplyTarget::Variant && c.file == variant_path),
        "variant is offered for nested twins: {choices:?}"
    );
    assert_eq!(default, Some(ApplyTarget::Variant));
    let depth = app.world().resource::<UndoStack>().undo_depth();
    crate::inspector::multi::apply_prefab_override(app.world_mut(), a_right_b, "Transform", "translation")
        .expect("apply nested twin to variant");
    assert_eq!(app.world().resource::<UndoStack>().undo_depth(), depth + 1);
    let variant_text = std::fs::read_to_string(&variant_path).expect("variant");
    let variant_parsed =
        regia_scene::prefab_variant::PrefabVariantFile::from_ron_str(&variant_text).expect("parse");
    let applied = variant_parsed
        .base
        .overrides
        .iter()
        .find(|o| o.target == Guid::from_u128(LID))
        .expect("override in variant");
    assert_eq!(applied.via, vec![room_right, fix_b], "{variant_text}");
    assert_eq!(
        app.world().get::<Transform>(a_right_b).expect("t").translation.y,
        5.0
    );
    assert_eq!(
        app.world().get::<Transform>(a_right_a).expect("t").translation.y,
        1.0
    );
    assert_eq!(
        app.world().get::<Transform>(b_right_b).expect("t").translation.y,
        5.0,
        "matching copy on another variant instance follows"
    );
    assert_eq!(
        app.world().get::<Transform>(b_right_a).expect("t").translation.y,
        1.0,
        "non-matching twin on another variant instance stays untouched"
    );

    // Undo restores the variant file, the override, and inst_b.
    assert!(undo_world(app.world_mut()));
    assert_eq!(std::fs::read(&variant_path).expect("variant"), variant_before);
    assert_eq!(
        app.world().get::<Transform>(b_right_b).expect("t").translation.y,
        1.0
    );

    // Apply Right/CrateB to the base prefab (Room.prefab.ron): writes `via: [fix_b]` onto the
    // Right nested record in Room.prefab.ron, updating only Right/CrateB on other instances.
    let room_before = std::fs::read(&room_path).expect("room before");
    crate::inspector::multi::apply_prefab_override_to(
        app.world_mut(),
        a_right_b,
        "Transform",
        "translation",
        Some(ApplyTarget::Base),
    )
    .expect("apply nested twin to base");
    let room_after = std::fs::read_to_string(&room_path).expect("room after");
    let room_file = SceneFile::from_ron_str(&room_after).expect("room parse");
    let right_rec = room_file
        .entities
        .iter()
        .find(|e| e.guid == room_right)
        .and_then(|e| e.prefab_instance.as_ref())
        .expect("right nested record");
    let nested_entry = right_rec
        .overrides
        .iter()
        .find(|o| o.target == Guid::from_u128(LID))
        .expect("override on Right record");
    assert_eq!(nested_entry.via, vec![fix_b], "{room_after}");
    assert_eq!(
        app.world().get::<Transform>(b_right_b).expect("t").translation.y,
        5.0
    );
    assert_eq!(
        app.world().get::<Transform>(b_right_a).expect("t").translation.y,
        1.0
    );
    assert!(undo_world(app.world_mut()));
    assert_eq!(std::fs::read(&room_path).expect("room"), room_before);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------------------------
// Overlapping overrides: a wildcard entry and a `via`-scoped one on the same nested field

/// The root of the prefab that nests the crate twice.
const TWINS_ROOT: Guid = Guid::from_u128(0x6e0c_3000_0000_4000_8000_0000_0000_0001);
/// The nested instance root of the first crate ("CrateA").
const SLOT_A: Guid = Guid::from_u128(0x6e0c_3000_0000_4000_8000_0000_0000_0002);
/// The nested instance root of the second crate ("CrateB").
const SLOT_B: Guid = Guid::from_u128(0x6e0c_3000_0000_4000_8000_0000_0000_0003);
/// The level record that instances the twins prefab.
const TWIN_LEVEL: Guid = Guid::from_u128(0x7a00_0000_0000_4000_8000_0000_0000_0001);

/// Writes the crate and a prefab that nests it twice (two sibling copies of `LID`); both are
/// registered. Returns the twins file.
fn write_twins(app: &mut App, dir: &Path) -> PathBuf {
    let crate_path = write_crate(dir);
    let crate_id = crate::content::prefab_asset_id(&crate_path)
        .expect("crate meta")
        .0;
    let path = dir.join("assets/props/twins.prefab.ron");
    let text = format!(
        r#"( format_version: 16, entities: [
        ( guid: "{TWINS_ROOT}", name: "Twins", components: {{ "regia_scene::transform::Transform": () }} ),
        ( guid: "{SLOT_A}", name: "CrateA", parent: Some("{TWINS_ROOT}"),
          components: {{ "regia_scene::transform::Transform": () }}, prefab_instance: ( prefab: "asset:{crate_id}" ) ),
        ( guid: "{SLOT_B}", name: "CrateB", parent: Some("{TWINS_ROOT}"),
          components: {{ "regia_scene::transform::Transform": ( translation: (2.0, 0.0, 0.0) ) }},
          prefab_instance: ( prefab: "asset:{crate_id}" ) ),
    ] )"#
    );
    std::fs::write(&path, text).expect("twins");
    crate::prefab_variant_edit::register_prefab_file(app.world_mut(), &crate_path).expect("crate");
    crate::prefab_variant_edit::register_prefab_file(app.world_mut(), &path).expect("twins");
    path
}

/// An override of `LID`'s `Transform.translation` that lifts it to `y`, addressed to every copy
/// (`via` empty) or to the copy under `via`. The value is the RON the inspector writes, so a
/// hand-authored entry and an edited one compare equal.
fn lid_translation(world: &World, y: f32, via: &[Guid]) -> regia_scene::format::PrefabOverride {
    let registry = world.resource::<AppTypeRegistry>().clone();
    let ron = ReflectCodec::new(&registry.read())
        .to_ron_typed(&Vec3::new(0.0, y, 0.0))
        .expect("ron");
    regia_scene::format::PrefabOverride {
        target: Guid::from_u128(LID),
        component: "regia_scene::transform::Transform".into(),
        path: ".translation".into(),
        value: ron::value::RawValue::from_ron(&ron).expect("raw").to_owned(),
        via: via.to_vec(),
    }
}

/// Spawns a level record that instances the twins prefab with `entries` on the instance, in the
/// order given, as a hand-authored or an older file may hold them. The loader applies the
/// matching entries in list order, so the last one gives each copy its value.
fn spawn_twin_level(app: &mut App, dir: &Path, entries: &[regia_scene::format::PrefabOverride]) -> Entity {
    let twins = write_twins(app, dir);
    let prefab =
        regia_scene::format::SceneAssetRef(crate::content::prefab_asset_id(&twins).expect("twins meta").0);
    let mut components = std::collections::BTreeMap::new();
    components.insert(
        "regia_scene::transform::Transform".to_string(),
        ron::value::RawValue::from_ron("()").expect("raw").to_owned(),
    );
    let mut file = SceneFile::new();
    file.entities.push(regia_scene::format::SceneEntity {
        guid: TWIN_LEVEL,
        name: Some("Twin level".into()),
        parent: None,
        components,
        prefab_instance: Some(regia_scene::format::PrefabInstanceData {
            prefab,
            overrides: entries.to_vec(),
            ..regia_scene::format::PrefabInstanceData::plain(prefab)
        }),
    });
    regia_scene::prelude::spawn_scene(
        app.world_mut(),
        &file,
        &regia_scene::prelude::SpawnOptions::default(),
    )
    .expect("spawn the level")
    .roots[0]
}

/// The live copy of `LID` under the instance `root` whose enclosing nested instance is `slot`.
fn lid_under(world: &mut World, root: Entity, slot: Guid) -> Entity {
    let candidates: Vec<Entity> = {
        let mut links = world.query::<(Entity, &PrefabLink)>();
        links
            .iter(world)
            .filter(|(_, link)| link.local_id == LID)
            .map(|(entity, _)| entity)
            .collect()
    };
    candidates
        .into_iter()
        .find(|&entity| {
            let mut at = entity;
            while let Some(parent) = world.get::<ChildOf>(at).map(ChildOf::parent) {
                if parent == root {
                    return false;
                }
                if world
                    .get::<PrefabLink>(parent)
                    .is_some_and(|link| link.guid() == slot)
                {
                    return true;
                }
                at = parent;
            }
            false
        })
        .expect("a copy of LID under the slot")
}

fn lid_y(world: &World, entity: Entity) -> f32 {
    world.get::<Transform>(entity).expect("transform").translation.y
}

/// The `LID` translation overrides on the instance `root`, as `(via, value)`.
fn lid_overrides(world: &World, root: Entity) -> Vec<(Vec<u128>, String)> {
    world
        .get::<PrefabInstance>(root)
        .expect("instance")
        .overrides
        .iter()
        .filter(|entry| entry.target == LID && entry.path.ends_with("translation"))
        .map(|entry| (entry.via.clone(), entry.value.clone()))
        .collect()
}

fn overrides_of(entries: &[regia_scene::format::PrefabOverride]) -> Vec<(Vec<u128>, String)> {
    entries
        .iter()
        .map(|entry| {
            (
                entry.via.iter().map(|g| g.as_u128()).collect(),
                entry.value.get_ron().to_string(),
            )
        })
        .collect()
}

/// What a save and a reload of `app`'s scene give the `LID` copy under `slot`: the loader
/// applies the instance record's entries in list order, so the live world must show the same.
fn reloaded_lid_y(app: &mut App, slot: Guid) -> f32 {
    let snapshot =
        regia_scene::prelude::snapshot_scene(app.world_mut(), &regia_scene::spawn::SnapshotFilter::default())
            .expect("snapshot");
    let ron = snapshot.to_ron_string().expect("ron");
    let mut fresh = App::new();
    fresh.add_plugins(regia_scene::ScenePlugin);
    *fresh.world_mut().resource_mut::<PrefabLibrary>() = app.world().resource::<PrefabLibrary>().clone();
    let parsed = SceneFile::from_ron_str(&ron).expect("parse");
    let _ = regia_scene::prelude::spawn_scene(
        fresh.world_mut(),
        &parsed,
        &regia_scene::prelude::SpawnOptions::default(),
    )
    .expect("respawn");
    let root = {
        let mut records = fresh.world_mut().query::<(Entity, &EntityGuid)>();
        records
            .iter(fresh.world())
            .find(|(_, guid)| guid.0 == TWIN_LEVEL)
            .map(|(entity, _)| entity)
    }
    .expect("the level record after a reload");
    let lid = lid_under(fresh.world_mut(), root, slot);
    lid_y(fresh.world(), lid)
}

/// Both copies show `(a, b)` live and after a save and a reload.
fn assert_twins(app: &mut App, a: Entity, b: Entity, values: [f32; 2], what: &str) {
    let live = [lid_y(app.world(), a), lid_y(app.world(), b)];
    assert_eq!(live, values, "{what}: live");
    let reloaded = [reloaded_lid_y(app, SLOT_A), reloaded_lid_y(app, SLOT_B)];
    assert_eq!(reloaded, values, "{what}: a save and a reload");
}

/// A wildcard override and a `via`-scoped one on the same nested field, in either order. The
/// loader applies matching entries in list order, so the last one gives each copy its value.
/// Revert through a copy drops that entry, restores every copy it addressed to what the
/// remaining entries give, and leaves the live world equal to a save and a reload; one undo
/// brings the entry and both values back.
#[test]
fn reverting_overlapping_wildcard_and_scoped_overrides_keeps_live_equal_to_a_reload() {
    for (order, scoped_first, start, after, undo_back) in [
        // The scoped entry first: the wildcard gives both copies 4; dropping it leaves the
        // scoped 9 on A and the prefab's 1 on B.
        ("scoped, then wildcard", true, [4.0, 4.0], [9.0, 1.0], [4.0, 4.0]),
        // The wildcard first: the scoped entry gives A 9; dropping it leaves the wildcard's 4
        // on A and touches nothing on B.
        ("wildcard, then scoped", false, [9.0, 4.0], [4.0, 4.0], [9.0, 4.0]),
    ] {
        let (mut app, dir) = app_with_project("overrides-overlapping");
        let scoped = lid_translation(app.world(), 9.0, &[SLOT_A]);
        let wildcard = lid_translation(app.world(), 4.0, &[]);
        let (entries, expected_left) = if scoped_first {
            (vec![scoped.clone(), wildcard.clone()], overrides_of(&[scoped]))
        } else {
            (vec![wildcard.clone(), scoped.clone()], overrides_of(&[wildcard]))
        };
        let root = spawn_twin_level(&mut app, &dir, &entries);
        let a = lid_under(app.world_mut(), root, SLOT_A);
        let b = lid_under(app.world_mut(), root, SLOT_B);
        assert_twins(&mut app, a, b, start, &format!("{order}: as loaded"));
        assert_eq!(
            lid_overrides(app.world(), root),
            overrides_of(&entries),
            "{order}"
        );

        let depth = app.world().resource::<UndoStack>().undo_depth();
        crate::inspector::revert_prefab_override(app.world_mut(), a, "Transform", "translation")
            .expect("revert through the first copy");
        assert_eq!(
            app.world().resource::<UndoStack>().undo_depth(),
            depth + 1,
            "{order}: one undo step"
        );
        assert_twins(&mut app, a, b, after, &format!("{order}: after the revert"));
        assert_eq!(
            lid_overrides(app.world(), root),
            expected_left,
            "{order}: the other entry stays"
        );

        assert!(undo_world(app.world_mut()), "{order}: undo");
        assert_twins(&mut app, a, b, undo_back, &format!("{order}: after undo"));
        assert_eq!(
            lid_overrides(app.world(), root),
            overrides_of(&entries),
            "{order}: the entry is back"
        );
        assert!(redo_world(app.world_mut()), "{order}: redo");
        assert_twins(&mut app, a, b, after, &format!("{order}: after redo"));
        assert_eq!(
            lid_overrides(app.world(), root),
            expected_left,
            "{order}: after redo"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The inspector's edit of one copy over an existing wildcard override (KI-ED-033): the writer
/// keeps the wildcard and appends a scoped entry. Revert drops the scoped entry and restores the
/// wildcard's value, which still addresses the copy; before it wrote the prefab's own value,
/// which a reload replaced with the wildcard's.
#[test]
fn reverting_an_edit_made_over_a_wildcard_override_restores_the_wildcards_value() {
    let (mut app, dir) = app_with_project("overrides-edit-over-wildcard");
    let wildcard = lid_translation(app.world(), 4.0, &[]);
    let root = spawn_twin_level(&mut app, &dir, std::slice::from_ref(&wildcard));
    let a = lid_under(app.world_mut(), root, SLOT_A);
    let b = lid_under(app.world_mut(), root, SLOT_B);
    assert_twins(&mut app, a, b, [4.0, 4.0], "the wildcard as loaded");

    inspector::edit_value(
        app.world_mut(),
        &[a],
        "Transform",
        "translation",
        Box::new(Vec3::new(0.0, 9.0, 0.0)),
    )
    .expect("edit the first copy");
    let scoped = lid_translation(app.world(), 9.0, &[SLOT_A]);
    assert_eq!(
        lid_overrides(app.world(), root),
        overrides_of(&[wildcard.clone(), scoped.clone()]),
        "the wildcard stays and the scoped entry is appended"
    );
    assert_twins(&mut app, a, b, [9.0, 4.0], "after the edit");

    inspector::revert_prefab_override(app.world_mut(), a, "Transform", "translation")
        .expect("revert the edit");
    assert_eq!(
        lid_overrides(app.world(), root),
        overrides_of(std::slice::from_ref(&wildcard))
    );
    assert_twins(&mut app, a, b, [4.0, 4.0], "after the revert");
    assert!(undo_world(app.world_mut()));
    assert_twins(&mut app, a, b, [9.0, 4.0], "after undo");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A wildcard entry addresses every copy, so its revert restores all of them: the Overrides
/// window lists it once per copy, and Revert all of those rows is one undo step that drops the
/// entry once. Before, only the row's own copy was restored and the other kept the override's
/// value until a reload.
#[test]
fn reverting_a_wildcard_restores_every_copy_it_addressed() {
    let (mut app, dir) = app_with_project("overrides-wildcard-copies");
    let wildcard = lid_translation(app.world(), 4.0, &[]);
    let root = spawn_twin_level(&mut app, &dir, std::slice::from_ref(&wildcard));
    let a = lid_under(app.world_mut(), root, SLOT_A);
    let b = lid_under(app.world_mut(), root, SLOT_B);
    assert_twins(&mut app, a, b, [4.0, 4.0], "the wildcard as loaded");

    let depth = app.world().resource::<UndoStack>().undo_depth();
    crate::inspector::revert_prefab_override(app.world_mut(), b, "Transform", "translation")
        .expect("revert through the second copy");
    assert_eq!(app.world().resource::<UndoStack>().undo_depth(), depth + 1);
    assert!(lid_overrides(app.world(), root).is_empty());
    assert_twins(&mut app, a, b, [1.0, 1.0], "both copies after the revert");
    assert!(undo_world(app.world_mut()));
    assert_twins(&mut app, a, b, [4.0, 4.0], "one undo restores both copies");
    assert_eq!(
        lid_overrides(app.world(), root),
        overrides_of(std::slice::from_ref(&wildcard))
    );
    assert!(redo_world(app.world_mut()));
    assert_twins(&mut app, a, b, [1.0, 1.0], "after redo");
    assert!(undo_world(app.world_mut()));
    assert_twins(&mut app, a, b, [4.0, 4.0], "back before the revert");

    // Revert all: two rows, one entry, one undo step.
    let list = override_rows(app.world(), root).expect("rows");
    let rows = all_rows(app.world(), &list, None);
    assert_eq!(rows.len(), 2, "one row per copy: {:?}", list.rows);
    let depth = app.world().resource::<UndoStack>().undo_depth();
    let report = revert_rows(app.world_mut(), &rows).expect("revert all");
    assert_eq!(report.done, 2);
    assert_eq!(report.undo_depth, depth + 1, "one undo step");
    assert!(lid_overrides(app.world(), root).is_empty());
    assert_twins(&mut app, a, b, [1.0, 1.0], "after Revert all");
    assert!(undo_world(app.world_mut()));
    assert_twins(
        &mut app,
        a,
        b,
        [4.0, 4.0],
        "one undo restores the entry and both copies",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Revert all of rows that share a field (a scoped entry and a wildcard on the same copy) drops
/// every entry behind them in one undo step, and a row with no override behind it still fails
/// the batch and puts the rows already reverted back.
#[test]
fn revert_all_of_overlapping_rows_drops_every_entry_in_one_undo_step() {
    let (mut app, dir) = app_with_project("overrides-overlapping-rows");
    let scoped = lid_translation(app.world(), 9.0, &[SLOT_A]);
    let wildcard = lid_translation(app.world(), 4.0, &[]);
    let root = spawn_twin_level(&mut app, &dir, &[scoped.clone(), wildcard.clone()]);
    let a = lid_under(app.world_mut(), root, SLOT_A);
    let b = lid_under(app.world_mut(), root, SLOT_B);
    assert_twins(&mut app, a, b, [4.0, 4.0], "as loaded");

    let list = override_rows(app.world(), root).expect("rows");
    let field_rows = list
        .rows
        .iter()
        .filter(|row| row.kind == RowKind::Field && row.path == "translation")
        .count();
    assert_eq!(
        field_rows, 3,
        "the scoped entry on A, the wildcard on A and on B: {:?}",
        list.rows
    );
    let depth = app.world().resource::<UndoStack>().undo_depth();
    let rows = all_rows(app.world(), &list, None);
    let report = revert_rows(app.world_mut(), &rows).expect("revert all");
    assert_eq!(report.done, 3);
    assert_eq!(report.undo_depth, depth + 1, "one undo step");
    assert!(lid_overrides(app.world(), root).is_empty(), "every entry is gone");
    assert_twins(&mut app, a, b, [1.0, 1.0], "after Revert all");
    assert!(undo_world(app.world_mut()));
    assert_twins(&mut app, a, b, [4.0, 4.0], "one undo restores both entries");

    // A row with no override behind it fails the batch and rolls back the rows before it.
    let before =
        regia_scene::prelude::snapshot_scene(app.world_mut(), &regia_scene::spawn::SnapshotFilter::default())
            .expect("snapshot")
            .to_ron_string()
            .expect("ron");
    let stale = RowRef {
        entity: a,
        component: "Transform".into(),
        path: "scale".into(),
        target: None,
    };
    let depth = app.world().resource::<UndoStack>().undo_depth();
    let first_row = all_rows(app.world(), &list, None)[0].clone();
    let err = revert_rows(app.world_mut(), &[first_row, stale]).expect_err("the second row has no override");
    assert_eq!(err.code, "override_absent");
    assert_eq!(app.world().resource::<UndoStack>().undo_depth(), depth);
    assert_twins(&mut app, a, b, [4.0, 4.0], "the first row is put back");
    assert_eq!(
        regia_scene::prelude::snapshot_scene(app.world_mut(), &regia_scene::spawn::SnapshotFilter::default())
            .expect("snapshot")
            .to_ron_string()
            .expect("ron"),
        before,
        "the scene is as it was"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A field override dropped while an override of its whole component remains: the field shows the
/// component override's value, as it does after a reload (an entry on an ancestor path is one of
/// the remaining overrides that give the field its value). Before, the prefab's own value came
/// back.
#[test]
fn reverting_a_field_under_a_whole_component_override_restores_that_value() {
    let (mut app, dir) = app_with_project("overrides-field-under-component");
    let whole = regia_scene::format::PrefabOverride {
        target: Guid::from_u128(LID),
        component: "regia_scene::transform::Transform".into(),
        path: String::new(),
        value: ron::value::RawValue::from_ron(
            "(translation: (0.0, 6.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))",
        )
        .expect("raw")
        .to_owned(),
        via: Vec::new(),
    };
    let scoped = lid_translation(app.world(), 9.0, &[SLOT_A]);
    let root = spawn_twin_level(&mut app, &dir, &[whole.clone(), scoped.clone()]);
    let a = lid_under(app.world_mut(), root, SLOT_A);
    let b = lid_under(app.world_mut(), root, SLOT_B);
    assert_twins(&mut app, a, b, [9.0, 6.0], "as loaded");

    crate::inspector::revert_prefab_override(app.world_mut(), a, "Transform", "translation")
        .expect("revert the field");
    let left: Vec<(String, Vec<u128>)> = app
        .world()
        .get::<PrefabInstance>(root)
        .expect("instance")
        .overrides
        .iter()
        .map(|entry| (entry.path.clone(), entry.via.clone()))
        .collect();
    assert_eq!(
        left,
        vec![(String::new(), Vec::new())],
        "the component override stays"
    );
    assert_twins(&mut app, a, b, [6.0, 6.0], "after the revert");
    assert!(undo_world(app.world_mut()));
    assert_twins(&mut app, a, b, [9.0, 6.0], "after undo");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The `Tags` component, by its type path.
const TAGS: &str = "regia_scene::components::Tags";

/// Two structural differences on one prefab entity are two rows: reverting the second one leaves
/// the first alone, for added and for removed components.
#[test]
fn reverting_one_of_two_component_rows_takes_that_component() {
    use regia_scene::prelude::Tags;
    let (mut app, dir) = app_with_project("overrides-two-components");
    let (_, one, two) = crates_with_an_added_component(&mut app, &dir);
    let world = app.world_mut();
    let lid = member(world, one, LID);
    world.entity_mut(lid).insert(Tags::default());
    world
        .get_mut::<PrefabInstance>(one)
        .expect("instance")
        .added_components
        .push(AddedComponentEntry {
            target: LID,
            component: TAGS.to_string(),
            value: "([])".to_string(),
        });
    let row = |entity: Entity, component: &str| RowRef {
        entity,
        component: component.to_string(),
        path: String::new(),
        target: None,
    };
    revert_rows(world, &[row(lid, TAGS)]).expect("revert the second");
    assert!(world.get::<Tags>(lid).is_none(), "the row's component is gone");
    assert!(world.get::<Marker>(lid).is_some(), "the other one stays");
    let added = &world
        .get::<PrefabInstance>(one)
        .expect("instance")
        .added_components;
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].component, "Marker");
    assert!(undo_world(world));
    assert!(world.get::<Tags>(lid).is_some() && world.get::<Marker>(lid).is_some());

    // Removed: the prefab's lid holds both.
    let lid = member(world, two, LID);
    let path = dir.join("assets/props/crate.prefab.ron");
    let text = std::fs::read_to_string(&path).expect("text").replace(
        "( translation: (0.0, 1.0, 0.0) )",
        &format!(
            r#"( translation: (0.0, 1.0, 0.0) ), "{TAGS}": (["lid"]), "{}": ( value: 3.0 )"#,
            Marker::type_path()
        ),
    );
    std::fs::write(&path, text).expect("prefab");
    world
        .get_mut::<PrefabInstance>(two)
        .expect("instance")
        .removed_components
        .extend([TAGS, "Marker"].map(|component| RemovedComponentEntry {
            target: LID,
            component: component.to_string(),
        }));
    revert_rows(world, &[row(lid, "Marker")]).expect("revert the second");
    assert_eq!(world.get::<Marker>(lid).map(|m| m.value), Some(3.0));
    assert!(world.get::<Tags>(lid).is_none(), "the other one stays removed");
    let removed = &world
        .get::<PrefabInstance>(two)
        .expect("instance")
        .removed_components;
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].component, TAGS);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Undo and redo of an Apply refuse when the prefab file changed on disk since the step wrote it,
/// and change nothing in the level then. A batch of a structural and a field row writes the file
/// twice in one step: it still undoes and redoes as a whole.
#[test]
fn apply_history_never_overwrites_a_prefab_changed_on_disk() {
    let (mut app, dir) = app_with_project("overrides-history-changed");
    let (path, one, two) = crates_with_an_added_component(&mut app, &dir);
    let world = app.world_mut();
    let read = || std::fs::read(&path).expect("file");
    let before = read();
    set_translation(world, one, LID, Vec3::new(0.0, 4.0, 0.0));
    let lid = member(world, one, LID);
    let rows = [("Marker", ""), ("Transform", "translation")].map(|(component, field)| RowRef {
        entity: lid,
        component: component.to_string(),
        path: field.to_string(),
        target: None,
    });
    let depth = world.resource::<UndoStack>().undo_depth();
    apply_rows(world, &rows).expect("apply");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
    let applied = read();
    let marked = |world: &mut World| {
        let other = member(world, two, LID);
        world.get::<Marker>(other).is_some()
    };
    assert!(marked(world), "the other instance follows");

    let mut other = applied.clone();
    other.extend_from_slice(b"// from elsewhere");
    std::fs::write(&path, &other).expect("outside change");
    assert!(!undo_world(world), "the file changed on disk");
    assert_eq!(read(), other);
    assert!(marked(world), "a refused undo changes nothing");
    std::fs::write(&path, &applied).expect("back as it was");
    assert!(undo_world(world));
    assert_eq!(read(), before);
    assert!(!marked(world));
    assert_eq!(translation(world, one, LID), Vec3::new(0.0, 4.0, 0.0));

    std::fs::write(&path, &other).expect("outside change");
    assert!(!redo_world(world), "the file changed on disk");
    assert_eq!(read(), other);
    assert!(!marked(world), "a refused redo changes nothing");
    std::fs::write(&path, &before).expect("back as it was");
    assert!(redo_world(world));
    assert_eq!(read(), applied);
    assert!(marked(world));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A child removed from an instance of a variant comes back from the variant's resolved template:
/// the base's entity with the variant's edits.
#[test]
fn reverting_a_removed_child_of_a_variant_instance_restores_it() {
    let (mut app, dir) = app_with_project("overrides-variant-child");
    let world = app.world_mut();
    let base = write_crate(&dir);
    let variant = dir.join("assets/props/tall.variant.ron");
    crate::prefab_variant_edit::create_prefab_variant(world, &base, &variant, None).expect("variant");
    crate::prefab_variant_edit::set_variant_override(
        world,
        &variant,
        Guid::from_u128(LID),
        "regia_scene::transform::Transform",
        "translation",
        Some("(0.0, 6.0, 0.0)"),
    )
    .expect("override");
    let one = crate::content::spawn_prefab_asset(world, &variant, Vec3::ZERO).expect("instance");
    assert_eq!(translation(world, one, LID), Vec3::new(0.0, 6.0, 0.0));
    let lid = member(world, one, LID);
    let name = |world: &World, entity: Entity| {
        world
            .get::<regia_scene::prelude::Name>(entity)
            .map(|name| name.as_str().to_owned())
    };
    let (guid, called) = (world.get::<EntityGuid>(lid).copied(), name(world, lid));
    world.despawn(lid);
    world
        .get_mut::<PrefabInstance>(one)
        .expect("instance")
        .removed_children
        .push(LID);
    revert_rows(
        world,
        &[RowRef {
            entity: one,
            component: String::new(),
            path: Guid::from_u128(LID).to_string(),
            target: None,
        }],
    )
    .expect("revert");
    assert_eq!(translation(world, one, LID), Vec3::new(0.0, 6.0, 0.0));
    let lid = member(world, one, LID);
    assert_eq!(world.get::<EntityGuid>(lid).copied(), guid, "the same identity");
    assert_eq!(name(world, lid), called);
    let root = world.get::<ChildOf>(lid).map(ChildOf::parent).expect("parent");
    assert_eq!(
        world.get::<PrefabLink>(root).map(|l| l.local_id),
        Some(CRATE_ROOT)
    );
    assert!(undo_world(world));
    assert!(find_member(world, one, LID).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// An edit that does nothing, to fill the history.
struct Filler;

impl EditorCommand for Filler {
    fn apply(&mut self, _world: &mut World) {}
    fn revert(&mut self, _world: &mut World) {}
    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }
    fn description(&self) -> String {
        "Filler".to_owned()
    }
}

/// With a full history every push drops the oldest entry, so its length does not grow: a batch
/// still becomes one entry, and one that fails still puts back what it did.
#[test]
fn batches_are_one_step_and_roll_back_with_a_full_history() {
    let (mut app, dir) = app_with_project("overrides-full-history");
    let (path, one, _) = two_crates(&mut app, &dir);
    let world = app.world_mut();
    let before = std::fs::read(&path).expect("file");
    set_translation(world, one, LID, Vec3::new(0.0, 3.0, 0.0));
    set_translation(world, one, CRATE_ROOT, Vec3::new(0.0, 0.0, 2.0));
    let fill = |world: &mut World| {
        let mut stack = world.resource_mut::<UndoStack>();
        for _ in 0..crate::command::UNDO_CAP {
            stack.push(Box::new(Filler));
        }
        assert_eq!(stack.undo_depth(), crate::command::UNDO_CAP);
    };
    fill(world);
    let (lid, root) = (member(world, one, LID), member(world, one, CRATE_ROOT));
    let row = |entity: Entity, target: Option<ApplyTarget>| RowRef {
        entity,
        component: "Transform".to_string(),
        path: "translation".to_string(),
        target,
    };
    let err = apply_rows(world, &[row(lid, None), row(root, Some(ApplyTarget::Nested))])
        .expect_err("no nested target");
    assert_eq!(err.code, "apply_target_invalid");
    assert_eq!(
        std::fs::read(&path).expect("file"),
        before,
        "the first row is undone"
    );
    revert_rows(world, &[row(lid, None), row(root, Some(ApplyTarget::Nested))]).expect("revert both");
    assert_eq!(translation(world, one, LID), Vec3::new(0.0, 1.0, 0.0));
    assert!(undo_world(world));
    assert_eq!(translation(world, one, LID), Vec3::new(0.0, 3.0, 0.0), "one step");
    assert_eq!(translation(world, one, CRATE_ROOT), Vec3::new(0.0, 0.0, 2.0));

    fill(world);
    apply_rows(world, &[row(lid, None), row(root, None)]).expect("apply both");
    assert_ne!(std::fs::read(&path).expect("file"), before);
    assert!(undo_world(world));
    assert_eq!(std::fs::read(&path).expect("file"), before, "one step");
    let _ = std::fs::remove_dir_all(&dir);
}
