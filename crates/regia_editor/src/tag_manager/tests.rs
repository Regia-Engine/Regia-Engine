// SPDX-License-Identifier: MPL-2.0
//! Tag manager tests: the agent methods over a temporary project and an editor world.

use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_ecs::prelude::*;
use regia_framework::tags::{TagContainer, TagRegistry, TagTable};
use serde_json::{Value, json};

use super::model::{self, TagTree};
use crate::command::UndoStack;

const TABLE: &str = r#"(
    version: 1,
    tags: [
        // Damage kinds.
        (name: "Combat.Damage.Fire", description: "Fire damage"),
        (name: "Status.Burning"),
    ],
)
"#;

const DATA: &str = r#"// An ability that deals fire damage.
(
    name: "Fireball",
    grants: ["Combat.Damage.Fire", "Status.Burning"],
    note: "Combat.Damage.Fire is a \"quoted\" word here",
)
"#;

fn project(tag: &str) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(tag);
    write(&root, "assets/game.tags.ron", TABLE);
    write(&root, "assets/abilities/fireball.ron", DATA);
    root
}

fn write(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create dirs");
    }
    std::fs::write(path, text).expect("write");
}

fn read(root: &Path, file: &str) -> String {
    std::fs::read_to_string(root.join(file)).expect("read")
}

fn world(root: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(UndoStack::default());
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    world
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    let handler = super::methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .map(|(_, handler)| handler)
        .expect("method exists");
    handler(world, &params)
}

fn code(error: &RpcError) -> &str {
    error
        .data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn undo(world: &mut World) -> bool {
    world.resource_scope(|world, mut stack: Mut<UndoStack>| stack.undo(world))
}

fn redo(world: &mut World) -> bool {
    world.resource_scope(|world, mut stack: Mut<UndoStack>| stack.redo(world))
}

fn depth(world: &World) -> usize {
    world.resource::<UndoStack>().undo_depth()
}

fn names(world: &World, entity: Entity) -> Vec<String> {
    world
        .get::<TagContainer>(entity)
        .map(|c| c.names().into_iter().map(str::to_owned).collect())
        .unwrap_or_default()
}

fn table(root: &Path) -> TagTable {
    TagTable::from_ron(&read(root, "assets/game.tags.ron")).expect("table parses")
}

fn declared(root: &Path) -> Vec<String> {
    table(root)
        .tags
        .into_iter()
        .filter(|d| d.redirect_target().is_none())
        .map(|d| d.name)
        .collect()
}

#[test]
fn tag_add_rename_delete_write_the_table_as_undo_steps() {
    let root = project("tag-manager-edits");
    let mut world = world(&root);
    let burning = world
        .spawn(TagContainer::from_names(["Combat.Damage.Fire"]).expect("names"))
        .id();

    // Add a child: the table gains it next to its relatives, as one undo step.
    let added = call(
        &mut world,
        "editor.tag_add",
        json!({ "name": "Combat.Damage.Ice", "comment": "Cold damage" }),
    )
    .expect("add");
    assert_eq!(added["result"]["files"], json!(["assets/game.tags.ron"]));
    assert_eq!(
        added["result"]["comments_dropped"],
        json!(["assets/game.tags.ron"])
    );
    assert_eq!(
        declared(&root),
        ["Combat.Damage.Fire", "Combat.Damage.Ice", "Status.Burning"]
    );
    assert_eq!(depth(&world), 1);
    assert!(undo(&mut world));
    assert_eq!(
        read(&root, "assets/game.tags.ron"),
        TABLE,
        "undo restores the exact text"
    );
    assert!(redo(&mut world));
    assert!(declared(&root).contains(&"Combat.Damage.Ice".to_owned()));
    let refused = call(
        &mut world,
        "editor.tag_add",
        json!({ "name": "Combat.Damage.Ice" }),
    )
    .expect_err("exists");
    assert_eq!(code(&refused), "tag_exists");
    let refused = call(&mut world, "editor.tag_add", json!({ "name": "Bad..Name" })).expect_err("bad");
    assert_eq!(code(&refused), "bad_tag_name");

    // Rename the branch: tables, data files and level entities follow, with redirects left.
    let renamed = call(
        &mut world,
        "editor.tag_rename",
        json!({ "name": "Combat.Damage", "new_name": "Combat.Harm" }),
    )
    .expect("rename");
    assert_eq!(depth(&world), 2, "the rename is one undo step");
    assert_eq!(
        renamed["result"]["files"],
        json!(["assets/game.tags.ron", "assets/abilities/fireball.ron"])
    );
    assert_eq!(
        declared(&root),
        ["Combat.Harm.Fire", "Combat.Harm.Ice", "Status.Burning"]
    );
    let redirects: Vec<(String, String)> = table(&root)
        .tags
        .iter()
        .filter_map(|d| d.redirect_target().map(|to| (d.name.clone(), to.to_owned())))
        .collect();
    assert!(redirects.contains(&("Combat.Damage.Fire".to_owned(), "Combat.Harm.Fire".to_owned())));
    assert!(redirects.contains(&("Combat.Damage.Ice".to_owned(), "Combat.Harm.Ice".to_owned())));
    let data = read(&root, "assets/abilities/fireball.ron");
    assert!(
        data.contains(r#"grants: ["Combat.Harm.Fire", "Status.Burning"]"#),
        "{data}"
    );
    assert!(
        data.starts_with("// An ability"),
        "data file comments survive: {data}"
    );
    assert!(
        data.contains(r#""Combat.Damage.Fire is a \"quoted\" word here""#),
        "{data}"
    );
    assert_eq!(names(&world, burning), ["Combat.Harm.Fire"]);
    assert!(undo(&mut world));
    assert!(declared(&root).contains(&"Combat.Damage.Fire".to_owned()));
    assert_eq!(read(&root, "assets/abilities/fireball.ron"), DATA);
    assert_eq!(names(&world, burning), ["Combat.Damage.Fire"]);
    assert!(redo(&mut world));
    assert_eq!(names(&world, burning), ["Combat.Harm.Fire"]);

    // Delete: refused while used, then an unused tag goes (with the redirect to it).
    let refused = call(
        &mut world,
        "editor.tag_delete",
        json!({ "name": "Combat.Harm.Fire" }),
    )
    .expect_err("in use");
    assert_eq!(code(&refused), "tag_in_use");
    let usages = call(&mut world, "editor.tag_usages", json!({ "name": "Combat.Harm" })).expect("usages");
    assert_eq!(usages["files"][0]["file"], json!("assets/abilities/fireball.ron"));
    assert_eq!(usages["files"][0]["line"], json!(4));
    assert_eq!(usages["entities"][0]["entity"], json!(burning.to_bits()));
    call(
        &mut world,
        "editor.tag_delete",
        json!({ "name": "Combat.Harm.Ice" }),
    )
    .expect("delete");
    assert_eq!(depth(&world), 3);
    assert_eq!(declared(&root), ["Combat.Harm.Fire", "Status.Burning"]);
    assert!(table(&root).tags.iter().all(|d| d.name != "Combat.Damage.Ice"));
    assert!(undo(&mut world));
    assert!(declared(&root).contains(&"Combat.Harm.Ice".to_owned()));

    // Comments: set one, refuse one that would read as a redirect.
    call(
        &mut world,
        "editor.tag_comment",
        json!({ "name": "Status.Burning", "comment": "On fire" }),
    )
    .expect("comment");
    let tree = TagTree::scan(&root);
    assert_eq!(tree.nodes["Status.Burning"].comment(), "On fire");
    let refused = call(
        &mut world,
        "editor.tag_comment",
        json!({ "name": "Status.Burning", "comment": "redirect:Combat" }),
    )
    .expect_err("redirect prefix");
    assert_eq!(code(&refused), "bad_tag_comment");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_renamed_table_loads_the_old_name_as_the_new_tag() {
    let root = project("tag-manager-redirect");
    let mut world = world(&root);
    call(
        &mut world,
        "editor.tag_rename",
        json!({ "name": "Combat.Damage.Fire", "new_name": "Combat.Damage.Flame", "fix_references": false }),
    )
    .expect("rename");
    // The data file still names the old tag; the written table resolves it to the new one.
    assert!(read(&root, "assets/abilities/fireball.ron").contains("\"Combat.Damage.Fire\""));
    let table = table(&root);
    assert!(table.problems().is_empty(), "{:?}", table.problems());
    let registry = TagRegistry::from_table(&table).expect("registry");
    let resolved = registry.resolve("Combat.Damage.Fire").expect("old name resolves");
    assert_eq!(resolved.name(), "Combat.Damage.Flame");
    let tree = TagTree::scan(&root);
    assert_eq!(tree.resolve("Combat.Damage.Fire"), Some("Combat.Damage.Flame"));

    // Renaming back drops the redirect rather than making a cycle.
    call(
        &mut world,
        "editor.tag_rename",
        json!({ "name": "Combat.Damage.Flame", "new_name": "Combat.Damage.Fire", "fix_references": false }),
    )
    .expect("rename back");
    let table = self::table(&root);
    assert!(table.problems().is_empty(), "{:?}", table.problems());
    let redirects: Vec<&str> = table
        .tags
        .iter()
        .filter(|d| d.redirect_target().is_some())
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(redirects, ["Combat.Damage.Flame"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn tag_pick_refuses_an_undeclared_tag() {
    let root = project("tag-manager-pick");
    write(
        &root,
        "assets/more.tags.ron",
        r#"(version: 1, tags: [(name: "Status.Burning", description: "Also here"), (name: "Old.Burn", description: "redirect:Status.Burning")])"#,
    );
    let mut world = world(&root);
    let entity = world.spawn_empty().id();
    let bits = entity.to_bits();

    let refused = call(
        &mut world,
        "editor.tag_pick",
        json!({ "entity": bits, "tag": "Combat.Damage.Frost" }),
    )
    .expect_err("undeclared");
    assert_eq!(code(&refused), "undeclared_tag");
    assert!(world.get::<TagContainer>(entity).is_none());
    assert_eq!(depth(&world), 0);
    let refused = call(&mut world, "editor.tag_pick", json!({ "entity": bits, "tag": 5 })).expect_err("type");
    assert_eq!(refused.code, regia_agent::protocol::INVALID_PARAMS);

    let picked = call(
        &mut world,
        "editor.tag_pick",
        json!({ "entity": bits, "tag": "Combat.Damage.Fire" }),
    )
    .expect("declared");
    assert_eq!(picked["tags"], json!(["Combat.Damage.Fire"]));
    // An implicit parent is declared; a redirected old name stores its target.
    call(
        &mut world,
        "editor.tag_pick",
        json!({ "entity": bits, "tag": "Combat" }),
    )
    .expect("parent");
    call(
        &mut world,
        "editor.tag_pick",
        json!({ "entity": bits, "tag": "Old.Burn" }),
    )
    .expect("redirect");
    assert_eq!(
        names(&world, entity),
        ["Combat", "Combat.Damage.Fire", "Status.Burning"]
    );
    assert_eq!(depth(&world), 3);
    call(
        &mut world,
        "editor.tag_pick",
        json!({ "entity": bits, "tag": "Combat", "remove": true }),
    )
    .expect("remove");
    assert_eq!(names(&world, entity), ["Combat.Damage.Fire", "Status.Burning"]);
    assert!(undo(&mut world));
    assert_eq!(
        names(&world, entity),
        ["Combat", "Combat.Damage.Fire", "Status.Burning"]
    );

    // The tree marks the tag two tables declare.
    let tree = call(&mut world, "editor.tag_tree", json!({ "search": "burning" })).expect("tree");
    assert_eq!(tree["duplicates"], json!(["Status.Burning"]));
    assert_eq!(tree["tags"][0]["duplicate"], json!(true));
    assert_eq!(tree["tags"][0]["sources"][1]["comment"], json!("Also here"));
    assert_eq!(tree["redirects"][0]["from"], json!("Old.Burn"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn tag_cleanup_removes_unknown_tags_in_one_undo_step() {
    let root = project("tag-manager-cleanup");
    write(
        &root,
        "assets/more.tags.ron",
        r#"(version: 1, tags: [(name: "Old.Burn", description: "redirect:Status.Burning")])"#,
    );
    let mut world = world(&root);
    let a = world
        .spawn(TagContainer::from_names(["Combat.Damage.Fire", "Gone.Tag"]).expect("names"))
        .id();
    let b = world
        .spawn(TagContainer::from_names(["Old.Burn", "Gone.Other"]).expect("names"))
        .id();
    let clean = world
        .spawn(TagContainer::from_names(["Status.Burning"]).expect("names"))
        .id();

    let found = call(&mut world, "editor.tag_unknown", json!({})).expect("unknown");
    assert_eq!(found["count"], json!(2));
    // Entries are sorted by entity bits, and spawned ids may reuse freed slots, so look each one up.
    let entry = |entity: Entity| {
        found["entities"]
            .as_array()
            .and_then(|list| list.iter().find(|e| e["entity"] == json!(entity.to_bits())))
            .cloned()
            .unwrap_or(Value::Null)
    };
    assert_eq!(entry(a)["unknown"], json!(["Gone.Tag"]));
    assert_eq!(entry(b)["unknown"], json!(["Gone.Other"]));
    assert_eq!(entry(b)["redirected"], json!([["Old.Burn", "Status.Burning"]]));

    call(&mut world, "editor.tag_cleanup", json!({})).expect("cleanup");
    assert_eq!(names(&world, a), ["Combat.Damage.Fire"]);
    assert_eq!(names(&world, b), ["Status.Burning"]);
    assert_eq!(names(&world, clean), ["Status.Burning"]);
    assert_eq!(depth(&world), 1, "the clean-up is one undo step");
    let found = call(&mut world, "editor.tag_unknown", json!({})).expect("unknown");
    assert_eq!(found["count"], json!(0));

    assert!(undo(&mut world));
    assert_eq!(names(&world, a), ["Combat.Damage.Fire", "Gone.Tag"]);
    assert_eq!(names(&world, b), ["Gone.Other", "Old.Burn"]);
    assert_eq!(depth(&world), 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cleanup_refuses_a_project_without_tag_tables() {
    let root = regia_test_utils::unique_temp_dir("tag-manager-no-tables");
    let mut world = world(&root);
    world.spawn(TagContainer::from_names(["Any.Tag"]).expect("names"));
    let refused = call(&mut world, "editor.tag_cleanup", json!({})).expect_err("no tables");
    assert_eq!(code(&refused), "no_tag_tables");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn every_method_refuses_wrong_typed_parameters_without_writing() {
    let root = project("tag-manager-types");
    let mut world = world(&root);
    for (schema, handler) in super::methods() {
        for param in schema.params {
            let params = json!({ param.name: [1, 2] });
            let refused = handler(&mut world, &params);
            assert!(refused.is_err(), "{} took {}: [1, 2]", schema.name, param.name);
        }
    }
    assert_eq!(read(&root, "assets/game.tags.ron"), TABLE);
    assert_eq!(depth(&world), 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_plans_refuse_a_rename_into_its_own_branch_and_a_taken_name() {
    let tree = TagTree::build(
        Path::new("/p"),
        vec![model::TableFile {
            file: "a.tags.ron".to_owned(),
            path: PathBuf::from("/p/a.tags.ron"),
            text: TABLE.to_owned(),
            table: TagTable::from_ron(TABLE).map_err(|e| e.to_string()),
        }],
    );
    let inside = model::plan_rename(&tree, "Combat", "Combat.Sub", true).expect_err("inside");
    assert_eq!(inside.code(), "bad_tag_name");
    let taken = model::plan_rename(&tree, "Combat.Damage.Fire", "Status.Burning", true).expect_err("taken");
    assert_eq!(taken.code(), "tag_exists");
    let missing = model::plan_delete(&tree, "Nope").expect_err("missing");
    assert_eq!(missing.code(), "tag_missing");
    assert_eq!(
        model::rewrite_quoted(r#"["A.B", "A.Bc", "A.B.C", "x \"A.B\" y"]"#, |s| model::moved(
            s, "A.B", "Z"
        )),
        Some(r#"["Z", "A.Bc", "Z.C", "x \"A.B\" y"]"#.to_owned())
    );
    assert!(model::check_file("../x.tags.ron").is_err());
    assert!(model::check_file("assets/x.ron").is_err());
    assert!(model::check_file("assets/x.tags.ron").is_ok());
}

#[test]
fn cleanup_refuses_invalid_tables_without_removing_held_tags() {
    let root = project("tag-manager-invalid-cleanup");
    write(&root, "assets/other.tags.ron", "not a tag table");
    let mut world = world(&root);
    let entity = world
        .spawn(TagContainer::from_names(["Combat.Damage.Fire", "Other.Known"]).expect("names"))
        .id();

    let refused = call(&mut world, "editor.tag_cleanup", json!({}))
        .expect_err("an unreadable table cannot classify its tags as unknown");
    assert_eq!(code(&refused), "tag_table_invalid");
    assert_eq!(names(&world, entity), ["Combat.Damage.Fire", "Other.Known"]);
    assert_eq!(depth(&world), 0);
    assert_eq!(read(&root, "assets/other.tags.ron"), "not a tag table");
    std::fs::remove_dir_all(root).expect("remove fixture");
}
