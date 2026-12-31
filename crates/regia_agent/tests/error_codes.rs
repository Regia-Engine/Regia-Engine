// SPDX-License-Identifier: MPL-2.0
//! The stable error codes and the published result schemas (spec 23 § 4, ADR-16828), as a client
//! sees them: every error names a code `errors.explain` knows, a refused key is named, the table
//! never loses or changes a row, and every method says what its answer looks like.
//! No subprocesses, GPU, sleeps or wall-clock assertions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regia_agent::extension::AgentExtension;
use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{METHODS, MethodSchema, ParamSchema, Permission};
use regia_agent::{AgentConfig, AgentPermissions, LocalReply, call_local};
use regia_app::prelude::*;
use serde_json::{Value, json};

/// A key no method lists.
const UNLISTED: &str = "zz_unlisted";

/// The locked rows of the table: code, JSON-RPC number and a hash of the meaning. The unit test
/// `error_codes::tests::new_codes_are_appended_on_request` appends the new ones.
const SNAPSHOT: &str = "tests/snapshots/error_codes.txt";

fn world() -> World {
    let mut world = World::new();
    world.insert_resource(Time::default());
    let mut extension = AgentExtension::new();
    extension.register(
        MethodSchema {
            name: "codes.fail",
            tool: "codes_fail",
            description: "Test-only host method that fails the way `how` says.",
            params: &[ParamSchema {
                name: "how",
                kind: "string",
                required: true,
                description: "The shape of the error's data.",
            }],
            result: "{ never }",
            mutating: false,
            permission: Permission::Read,
        },
        |_, params| {
            let data = match params["how"].as_str() {
                Some("no data") => None,
                Some("text") => Some(json!("disk full")),
                Some("own code") => Some(json!({ "code": "a_games_own" })),
                Some("own error code") => Some(json!({ "error_code": "a_games_own" })),
                Some("known") => Some(json!({ "code": "F0002", "error_code": "not_running" })),
                _ => Some(json!({ "code": 7 })),
            };
            Err(RpcError {
                code: protocol::NOT_FOUND,
                message: "failed as asked".into(),
                data,
            })
        },
    );
    world.insert_resource(extension);
    // Every permission, so that no call stops before its arguments are read.
    let config = AgentConfig {
        permissions: ["read", "edit_scene", "play", "assets", "tools", "build", "review"]
            .map(str::to_owned)
            .into(),
        ..AgentConfig::default()
    };
    world.insert_resource(AgentPermissions { config, source: None });
    world
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, Some("error-codes")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} deferred"),
    }
}

fn rows(world: &mut World) -> Vec<Value> {
    let table = call(world, "agent.schema", json!({})).expect("schema");
    table["methods"].as_array().expect("methods").clone()
}

/// The table, one `errors.explain` answer at a time.
#[derive(Default)]
struct Table(BTreeMap<String, bool>);

impl Table {
    fn holds(&mut self, world: &mut World, code: &str) -> bool {
        if let Some(known) = self.0.get(code) {
            return *known;
        }
        let known = call(world, "errors.explain", json!({ "code": code })).is_ok();
        self.0.insert(code.to_owned(), known);
        known
    }

    /// What is wrong with the code of `error`, if anything.
    fn problem(&mut self, world: &mut World, error: &RpcError) -> Option<String> {
        let Some(code) = error.data.as_ref().and_then(|data| data["error_code"].as_str()) else {
            return Some(format!("no `error_code`: {error:?}"));
        };
        (!self.holds(world, code)).then(|| format!("`{code}` is not in the table"))
    }
}

fn assert_none(what: &str, problems: &[String]) {
    let shown: Vec<&str> = problems.iter().take(40).map(String::as_str).collect();
    assert!(
        problems.is_empty(),
        "{} {what}, the first ones:\n{}",
        problems.len(),
        shown.join("\n")
    );
}

#[test]
fn every_method_refuses_an_unlisted_key_by_name_with_a_stable_code() {
    let mut world = world();
    let mut table = Table::default();
    let mut problems = Vec::new();
    let names: Vec<&str> = METHODS.iter().map(|m| m.name).chain(["codes.fail"]).collect();
    for name in names {
        let error = match call_local(&mut world, name, json!({ UNLISTED: 1 }), Some("error-codes")) {
            LocalReply::Done(Err(error)) => error,
            LocalReply::Done(Ok(answer)) => {
                problems.push(format!("{name} took the key: {answer}"));
                continue;
            }
            LocalReply::Pending(_) => {
                problems.push(format!("{name} took the key and deferred"));
                continue;
            }
        };
        if let Some(why) = table.problem(&mut world, &error) {
            problems.push(format!("{name}: {why}"));
        }
        let data = error.data.clone().unwrap_or_default();
        if data["param"] != UNLISTED {
            problems.push(format!("{name}: `param` is {}: {}", data["param"], error.message));
        }
    }
    assert_none("refusals", &problems);

    // The usual code of such a refusal, through the call tool as well.
    for (method, params) in [
        ("codes.fail", json!({ UNLISTED: 1 })),
        ("scene.spawn", json!({ UNLISTED: 1 })),
        (
            "agent.call_tool",
            json!({ "name": "scene.spawn", "params": { UNLISTED: 1 } }),
        ),
    ] {
        let data = call(&mut world, method, params)
            .expect_err("refused")
            .data
            .expect("data");
        assert_eq!(data["error_code"], "unknown_param", "{method}: {data}");
        assert_eq!(data["code"], "F0002", "{method}: the older field stays: {data}");
    }
}

#[test]
fn errors_before_and_after_the_handler_carry_a_code_of_the_table() {
    let mut world = world();
    let mut table = Table::default();
    let mut problems = Vec::new();
    for name in METHODS.iter().map(|m| m.name) {
        let error = call(&mut world, name, json!([1])).expect_err("params must be an object");
        problems.extend(
            table
                .problem(&mut world, &error)
                .map(|why| format!("{name}: {why}")),
        );
    }
    for (method, params) in [
        ("no.such_method", json!({})),
        ("errors.explain", json!({ "code": 3 })),
        ("errors.explain", json!({ "code": "no_such_code_at_all" })),
        ("agent.call_tool", json!({ "name": "no.such_method" })),
    ] {
        let error = call(&mut world, method, params.clone()).expect_err("refused");
        problems.extend(
            table
                .problem(&mut world, &error)
                .map(|why| format!("{method} {params}: {why}")),
        );
    }
    assert_none("errors", &problems);

    // A host method's own error, whatever its data holds. Nothing it sent is lost.
    for (how, code, kept) in [
        ("no data", "F0003", None),
        ("text", "F0003", Some(("detail", "disk full"))),
        ("own code", "F0003", Some(("code", "a_games_own"))),
        ("own error code", "F0003", Some(("own_code", "a_games_own"))),
        ("known", "not_running", Some(("code", "F0002"))),
        ("number", "F0003", None),
    ] {
        let error = call(&mut world, "codes.fail", json!({ "how": how })).expect_err("fails");
        assert_eq!(table.problem(&mut world, &error), None, "{how}");
        let data = error.data.expect("data");
        assert_eq!(data["error_code"], code, "{how}: {data}");
        if let Some((key, value)) = kept {
            assert_eq!(data[key], value, "{how}: {data}");
        }
    }
}

#[test]
fn an_old_name_explains_the_current_code() {
    let mut world = world();
    let answer = call(&mut world, "errors.explain", json!({ "code": "invalid_params" })).expect("an alias");
    assert_eq!(answer["code"], "F0002");
    assert_eq!(answer["alias"], "invalid_params");
}

/// Every Rust source of the crates that make agent errors, without test modules.
fn sources() -> Vec<(PathBuf, String)> {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
            .map(|entry| entry.expect("entry").path())
            .collect();
        entries.sort();
        for path in entries {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if path.is_dir() {
                if name != "tests" {
                    walk(&path, out);
                }
            } else if name.ends_with(".rs") && !name.ends_with("tests.rs") && !name.ends_with("_test.rs") {
                let text = std::fs::read_to_string(&path).expect("source");
                if !text.contains("RpcError") {
                    continue;
                }
                let text = text.replace("\r\n", "\n");
                let end = text.find("#[cfg(test)]\nmod ").unwrap_or(text.len());
                out.push((path, text[..end].to_owned()));
            }
        }
    }
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&crates).expect("crates") {
        let src = entry.expect("crate").path().join("src");
        if src.is_dir() {
            walk(&src, &mut out);
        }
    }
    out
}

/// The string literal `text` starts with, after white space.
fn literal(text: &str) -> Option<&str> {
    text.trim_start()
        .strip_prefix('"')?
        .split_once('"')
        .map(|(inside, _)| inside)
}

/// The codes written out in `text`: the second argument of `RpcError::new`, and the value of an
/// `error_code` or `code` key.
fn written_codes(text: &str) -> Vec<(usize, &str)> {
    let mut found = Vec::new();
    for (at, call) in text.match_indices("RpcError::new(") {
        let rest = &text[at + call.len()..];
        let code = rest
            .split_once(',')
            .filter(|(first, _)| !first.contains(['"', '(']))
            .and_then(|(_, rest)| literal(rest));
        found.extend(code.map(|code| (at, code)));
    }
    for key in ["\"error_code\"", "\"code\""] {
        for (at, _) in text.match_indices(key) {
            let rest = text[at + key.len()..].trim_start();
            let rest = [".into()", ".to_owned()", ".to_string()"]
                .iter()
                .find_map(|call| rest.strip_prefix(call))
                .unwrap_or(rest)
                .trim_start();
            let code = rest.strip_prefix([':', ',']).and_then(literal);
            // `"code"` is also a parameter name (its kind follows) and a word of other lists.
            let shaped = |code: &&str| {
                key == "\"error_code\""
                    || code.contains('_')
                    || (code.len() == 5
                        && code.starts_with('F')
                        && code[1..].bytes().all(|b| b.is_ascii_digit()))
            };
            found.extend(code.filter(shaped).map(|code| (at, code)));
        }
    }
    found
}

#[test]
fn the_scan_reads_each_way_a_code_is_written() {
    let text = r#"
        RpcError::new(INVALID_PARAMS, "first_code", "m", "h");
        RpcError::new(
            protocol::NOT_FOUND,
            "second_code",
        );
        RpcError::new(kind, code, "not_this", "h");
        json!({ "error_code": "third", "code": "F0002" });
        data.insert("error_code".into(), "fourth_code".into());
        param("code", "string");
    "#;
    let codes: Vec<&str> = written_codes(text).into_iter().map(|(_, code)| code).collect();
    assert_eq!(
        codes,
        ["first_code", "second_code", "third", "fourth_code", "F0002"]
    );
}

/// The scan: every code written in the source and every code a method lists is in the table, so a
/// new code cannot ship without a row.
#[test]
fn every_code_the_engine_writes_or_lists_is_in_the_table() {
    let mut world = world();
    let mut table = Table::default();
    let mut problems = Vec::new();
    let mut sites = 0;
    for (path, text) in sources() {
        for (at, code) in written_codes(&text) {
            sites += 1;
            if !table.holds(&mut world, code) {
                let line = text[..at].matches('\n').count() + 1;
                problems.push(format!("{}:{line}: `{code}`", path.display()));
            }
        }
    }
    assert!(sites > 700, "the scan found only {sites} codes");
    let mut listed = 0;
    for row in rows(&mut world) {
        for error in row["errors"].as_array().into_iter().flatten() {
            let code = error.as_str().or_else(|| error["code"].as_str());
            let Some(code) = code else {
                problems.push(format!("{}: an error without a code: {error}", row["name"]));
                continue;
            };
            listed += 1;
            if !table.holds(&mut world, code) {
                problems.push(format!("{} lists `{code}`", row["name"]));
            }
        }
    }
    assert!(listed > 1000, "the methods list only {listed} codes");
    assert_none("codes without a row", &problems);
}

/// FNV-1a, 64 bits.
fn hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// What a changed table does to the locked rows: the problems, and the codes without a row.
fn compare(locked: &str, table: &BTreeMap<String, (i64, u64)>) -> (Vec<String>, Vec<String>) {
    let (mut problems, mut seen) = (Vec::new(), BTreeSet::new());
    for line in locked.lines().filter(|line| !line.is_empty()) {
        let cells: Vec<&str> = line.split('\t').collect();
        let [code, jsonrpc, meaning] = cells.as_slice() else {
            problems.push(format!("not a row: {line}"));
            continue;
        };
        seen.insert((*code).to_owned());
        match table.get(*code) {
            None => problems.push(format!("`{code}` was removed; keep the row, or make it an alias")),
            Some((number, _)) if number.to_string() != *jsonrpc => {
                problems.push(format!("`{code}` moved from {jsonrpc} to {number}"));
            }
            Some((_, hash)) if format!("{hash:016x}") != *meaning => {
                problems.push(format!(
                    "`{code}` means something else; give the new meaning a new code"
                ));
            }
            Some(_) => {}
        }
    }
    let new = table
        .keys()
        .filter(|code| !seen.contains(*code))
        .cloned()
        .collect();
    (problems, new)
}

#[test]
fn a_new_code_passes_and_a_changed_or_removed_one_fails() {
    let row = |jsonrpc: i64, meaning: &str| (jsonrpc, hash(meaning));
    let table = BTreeMap::from([
        ("kept".to_owned(), row(-1, "Kept.")),
        ("new".to_owned(), row(-1, "New.")),
    ]);
    let kept = format!("kept\t-1\t{:016x}\n", hash("Kept."));
    assert_eq!(compare(&kept, &table), (vec![], vec!["new".to_owned()]));
    for changed in [
        format!("kept\t-2\t{:016x}\n", hash("Kept.")),
        format!("kept\t-1\t{:016x}\n", hash("Something else.")),
        format!("{kept}gone\t-1\t{:016x}\n", hash("Gone.")),
        "kept\n".to_owned(),
    ] {
        assert_eq!(compare(&changed, &table).0.len(), 1, "{changed}");
    }
}

#[test]
fn the_table_keeps_every_row_it_ever_had() {
    let mut world = world();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(SNAPSHOT);
    let locked = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .replace("\r\n", "\n");
    let mut table = BTreeMap::new();
    let codes: BTreeSet<String> = locked
        .lines()
        .filter_map(|line| line.split('\t').next())
        .map(str::to_owned)
        .collect();
    for code in codes {
        if let Ok(row) = call(&mut world, "errors.explain", json!({ "code": code }))
            && row["code"] == code.as_str()
        {
            let number = row["jsonrpc"].as_i64().expect("a number");
            table.insert(code, (number, hash(row["meaning"].as_str().expect("a meaning"))));
        }
    }
    assert!(locked.lines().count() > 5_000, "the snapshot lost its rows");
    let (problems, _) = compare(&locked, &table);
    assert_none("locked rows changed", &problems);
}

#[test]
fn every_method_publishes_a_result_schema_an_agent_can_read() {
    let mut world = world();
    let mut problems = Vec::new();
    let mut shaped = 0;
    for name in METHODS.iter().map(|m| m.name).chain(["codes.fail"]) {
        let answer = call(&mut world, "agent.schema", json!({ "method": name })).expect("an answer");
        let entry = &answer["methods"][0];
        assert_eq!(entry["name"], name, "the entry asked for");
        let schema = &entry["result_schema"];
        if !schema.is_object() || schema.as_object().is_some_and(serde_json::Map::is_empty) {
            problems.push(format!("{name}: no `result_schema`"));
            continue;
        }
        let text = entry["result"].as_str().unwrap_or_default().trim();
        if !text.starts_with('{') {
            continue;
        }
        shaped += 1;
        let object = |schema: &Value| schema["type"] == "object";
        let known = object(schema)
            || schema["anyOf"]
                .as_array()
                .is_some_and(|cases| cases.iter().any(object));
        if !known {
            problems.push(format!("{name}: `{text}` gave {schema}"));
        }
    }
    assert_none("methods", &problems);
    assert!(shaped > METHODS.len() * 9 / 10, "only {shaped} object answers");

    let entry = call(
        &mut world,
        "agent.describe_tool",
        json!({ "name": "errors.explain" }),
    )
    .expect("described");
    let properties = &entry["result_schema"]["properties"];
    for key in ["code", "jsonrpc", "meaning", "fix"] {
        assert!(properties[key].is_object(), "{key}: {entry}");
    }
}
