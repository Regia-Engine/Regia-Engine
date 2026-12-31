// SPDX-License-Identifier: MPL-2.0
//! Method aliases (spec 23, "Aliases"): an old name keeps working, resolves before any check, and
//! is listed once, on the row of the method it stands for.

use regia_agent::extension::AgentExtension;
use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{MethodSchema, Permission};
use regia_agent::{AgentConfig, AgentPermissions, LocalReply, call_local};
use regia_app::prelude::*;
use serde_json::{Value, json};

fn world() -> World {
    let mut world = World::new();
    world.insert_resource(Time::default());
    let mut extension = AgentExtension::new();
    extension.register(
        MethodSchema {
            name: "listing.new_probe",
            tool: "listing_new_probe",
            description: "Test-only host method.",
            params: &[],
            result: "{ called }",
            mutating: true,
            permission: Permission::EditScene,
        },
        |_, _| Ok(json!({ "called": true })),
    );
    extension.alias("listing.old_probe", "listing.new_probe");
    // A real method's name is never taken over.
    extension.alias("scene.spawn", "listing.new_probe");
    world.insert_resource(extension);
    world
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, Some("tool-alias")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} deferred"),
    }
}

#[test]
fn an_alias_resolves_on_every_path_that_takes_a_name() {
    let mut world = world();
    let called = json!({ "called": true });
    assert_eq!(
        call(&mut world, "listing.old_probe", json!({})).expect("direct"),
        called
    );
    assert_eq!(
        call(
            &mut world,
            "agent.call_tool",
            json!({ "name": "listing.old_probe" })
        )
        .expect("carried"),
        called
    );
    let entry = call(
        &mut world,
        "agent.describe_tool",
        json!({ "name": "listing.old_probe" }),
    )
    .expect("described");
    assert_eq!(entry["name"], "listing.new_probe");
    let one = call(
        &mut world,
        "agent.schema",
        json!({ "method": "listing.old_probe" }),
    )
    .expect("one entry");
    assert_eq!(one["methods"][0]["name"], "listing.new_probe");
    let hits = call(
        &mut world,
        "agent.find_tool",
        json!({ "query": "listing.old_probe" }),
    )
    .expect("found");
    assert_eq!(hits["tools"][0]["name"], "listing.new_probe");
    assert_eq!(hits["total"], 1);
}

#[test]
fn an_alias_is_listed_once_on_the_row_of_its_method() {
    let mut world = world();
    let table = call(&mut world, "agent.schema", json!({})).expect("schema");
    let rows = table["methods"].as_array().expect("methods");
    assert!(
        rows.iter().all(|r| r["name"] != "listing.old_probe"),
        "no row of its own"
    );
    let row = rows
        .iter()
        .find(|r| r["name"] == "listing.new_probe")
        .expect("the method");
    assert_eq!(row["aliases"], json!(["listing.old_probe"]));
    let mentions = table.to_string().matches("listing.old_probe").count();
    assert_eq!(mentions, 1, "listed once");
    let spawn = rows.iter().filter(|r| r["name"] == "scene.spawn").count();
    assert_eq!(spawn, 1);
}

#[test]
fn an_alias_gets_the_checks_of_its_method() {
    let mut world = world();
    world.insert_resource(AgentPermissions {
        config: AgentConfig {
            read_only: true,
            ..AgentConfig::default()
        },
        source: None,
    });
    let error = call(&mut world, "listing.old_probe", json!({})).expect_err("an edit");
    assert_eq!(error.code, protocol::PERMISSION_DENIED);
    assert!(error.message.contains("edit_scene"), "{}", error.message);
}
