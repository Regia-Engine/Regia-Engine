// SPDX-License-Identifier: MPL-2.0
//! The method catalogue as a client sees it (spec 23, "Read-only marks and catalogue filters"):
//! every method carries a read-only mark that agrees with what a read-only session accepts, the
//! filters of `agent.find_tool` return the right subsets, and an argument the schema does not list
//! is refused before the handler runs.
//! No subprocesses, GPU, sleeps or wall-clock assertions.

use std::collections::BTreeSet;

use regia_agent::extension::AgentExtension;
use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{METHODS, MethodSchema, ParamSchema, Permission};
use regia_agent::{AgentConfig, AgentPermissions, LocalReply, call_local};
use regia_app::prelude::*;
use serde_json::{Value, json};

/// Methods that run other methods: they take the `read` class themselves, and the call they carry
/// can be an edit, so a client must not treat them as read-only.
const CARRIERS: [&str; 2] = ["agent.call_tool", "agent.steps"];

#[derive(Resource, Default)]
struct Calls(usize);

fn world() -> World {
    let mut world = World::new();
    world.insert_resource(Time::default());
    world.insert_resource(Calls::default());
    let mut extension = AgentExtension::new();
    extension.register(
        MethodSchema {
            name: "listing.probe",
            tool: "listing_probe",
            description: "Test-only host method.",
            params: &[ParamSchema {
                name: "speed",
                kind: "number",
                required: false,
                description: "Any number.",
            }],
            result: "{ called }",
            mutating: true,
            permission: Permission::EditScene,
        },
        |world, _| {
            world.resource_mut::<Calls>().0 += 1;
            Ok(json!({ "called": true }))
        },
    );
    world.insert_resource(extension);
    world
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, Some("tool-listing")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} deferred"),
    }
}

fn rows(world: &mut World) -> Vec<Value> {
    let table = call(world, "agent.schema", json!({})).expect("schema");
    table["methods"].as_array().expect("methods").clone()
}

/// `agent.find_tool`'s rows, following no page: the limit is the largest one.
fn found(world: &mut World, mut params: Value) -> Vec<Value> {
    params["limit"] = json!(100);
    let answer = call(world, "agent.find_tool", params.clone()).unwrap_or_else(|e| panic!("{params}: {e:?}"));
    answer["tools"].as_array().expect("tools").clone()
}

fn names(rows: &[Value]) -> BTreeSet<String> {
    rows.iter()
        .map(|r| r["name"].as_str().expect("name").to_owned())
        .collect()
}

#[test]
fn every_method_carries_a_read_only_mark_that_agrees_with_the_safety_table() {
    let mut world = world();
    let rows = rows(&mut world);
    assert_eq!(
        rows.len(),
        METHODS.len() + 1,
        "built-in methods and the host's one"
    );
    let mut problems = Vec::new();
    for row in &rows {
        let name = row["name"].as_str().expect("name");
        let safe = row["mutating"] == json!(false)
            && row["permission"] == json!("read")
            && !CARRIERS.contains(&name);
        if row["read_only"] != json!(safe) {
            problems.push(format!("{name}: read_only {} for {safe}", row["read_only"]));
        }
    }
    assert!(
        problems.is_empty(),
        "{} rows:\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// The mark against the check that decides: a session with `read_only = true` admits exactly the
/// marked methods and the two carriers. Parameters that are not an object stop every admitted
/// call before its handler.
#[test]
fn a_read_only_session_admits_exactly_the_marked_methods() {
    let mut world = world();
    let rows = rows(&mut world);
    world.insert_resource(AgentPermissions {
        config: AgentConfig {
            read_only: true,
            ..AgentConfig::default()
        },
        source: None,
    });
    for row in rows {
        let name = row["name"].as_str().expect("name");
        let error = call(&mut world, name, json!([])).expect_err("not an object");
        let admitted = error.code != protocol::PERMISSION_DENIED;
        let marked = row["read_only"].as_bool().expect("a mark");
        assert_eq!(admitted, marked || CARRIERS.contains(&name), "{name}: {error:?}");
    }
}

#[test]
fn describe_and_find_carry_the_mark() {
    let mut world = world();
    for (name, marked) in [
        ("scene.spawn", false),
        ("scene.query_entities", true),
        ("agent.steps", false),
    ] {
        let entry = call(&mut world, "agent.describe_tool", json!({ "name": name })).expect("described");
        assert_eq!(entry["read_only"], json!(marked), "{name}");
        let hit = found(&mut world, json!({ "query": name }));
        assert_eq!(hit[0]["name"], name);
        assert_eq!(hit[0]["read_only"], json!(marked), "{name}");
    }
}

#[test]
fn filters_return_the_right_subsets() {
    let mut world = world();
    let all = rows(&mut world);

    // A toolset that is a namespace: exactly the methods of that namespace.
    let expected: BTreeSet<String> = METHODS
        .iter()
        .filter(|m| m.name.starts_with("save."))
        .map(|m| m.name.to_owned())
        .collect();
    assert!(!expected.is_empty() && expected.len() <= 100);
    assert_eq!(names(&found(&mut world, json!({ "toolset": "save" }))), expected);

    // The read-only filter splits that set in two.
    let marked = |wanted: bool| -> BTreeSet<String> {
        all.iter()
            .filter(|r| r["read_only"] == json!(wanted))
            .map(|r| r["name"].as_str().expect("name").to_owned())
            .filter(|n| expected.contains(n))
            .collect()
    };
    let reads = names(&found(
        &mut world,
        json!({ "toolset": "save", "read_only": true }),
    ));
    let edits = names(&found(
        &mut world,
        json!({ "toolset": "save", "read_only": false }),
    ));
    assert_eq!(reads, marked(true));
    assert_eq!(edits, marked(false));
    assert!(!reads.is_empty() && !edits.is_empty());

    // A tag is a guide topic: every hit is named by that topic's text.
    let topic = call(&mut world, "agent.guide", json!({ "topic": "safety" })).expect("topic");
    let text = topic["text"].as_str().expect("text").to_owned();
    let tagged = found(&mut world, json!({ "tag": "safety" }));
    assert!(!tagged.is_empty());
    for row in &tagged {
        assert!(text.contains(row["name"].as_str().expect("name")), "{row}");
        assert!(
            row["tags"].as_array().expect("tags").contains(&json!("safety")),
            "{row}"
        );
    }

    // Filters narrow a query, and `total` counts the matches the limit left out.
    let answer = call(
        &mut world,
        "agent.find_tool",
        json!({ "query": "scene.", "toolset": "scene", "limit": 1 }),
    )
    .expect("query with a filter");
    assert_eq!(answer["tools"].as_array().map(Vec::len), Some(1));
    let scene = METHODS.iter().filter(|m| m.name.starts_with("scene.")).count();
    assert_eq!(answer["total"], json!(scene));
}

#[test]
fn a_filter_that_names_nothing_is_refused() {
    let mut world = world();
    for (params, named) in [
        (json!({ "tag": "no_such_topic" }), "no_such_topic"),
        (json!({ "toolset": "no_such_toolset" }), "no_such_toolset"),
        (json!({ "read_only": "yes" }), "read_only"),
        (json!({}), "query"),
    ] {
        let error = call(&mut world, "agent.find_tool", params.clone()).expect_err("refused");
        assert_eq!(error.code, protocol::INVALID_PARAMS, "{params}");
        assert!(error.message.contains(named), "{params}: {}", error.message);
    }
}

#[test]
fn an_unknown_key_is_refused_before_the_handler_and_named() {
    let mut world = world();
    let refused = |world: &mut World, method: &str, params: Value| {
        let error = call(world, method, params).expect_err("an unknown key");
        assert_eq!(error.code, protocol::INVALID_PARAMS);
        assert!(error.message.contains("`sped`"), "{}", error.message);
        assert_eq!(error.data.expect("data")["param"], "sped");
    };
    refused(&mut world, "listing.probe", json!({ "sped": 2.0 }));
    refused(
        &mut world,
        "agent.call_tool",
        json!({ "name": "listing.probe", "params": { "sped": 2.0 } }),
    );
    // The envelope of `agent.call_tool` itself.
    refused(
        &mut world,
        "agent.call_tool",
        json!({ "name": "listing.probe", "sped": 2.0 }),
    );
    refused(&mut world, "scene.spawn", json!({ "name": "Rock", "sped": 2.0 }));
    assert_eq!(world.resource::<Calls>().0, 0, "no handler ran");

    // The listed key and the envelope's own `timeout_ms` still pass.
    call(
        &mut world,
        "listing.probe",
        json!({ "speed": 2.0, "timeout_ms": 1000 }),
    )
    .expect("known keys");
    assert_eq!(world.resource::<Calls>().0, 1);
}
