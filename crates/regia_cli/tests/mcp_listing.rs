// SPDX-License-Identifier: MPL-2.0
//! Wire acceptance for the short MCP tool list and for capped replies (spec 23, "Short tool
//! entries" and "Reply cap"). The adapter is the real `regia mcp` process; the app behind it is a
//! fake protocol server that counts its calls. Nothing sleeps or reads a clock.

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

use regia_agent::protocol::{self, Response};
use serde_json::{Value, json};

/// Most bytes the default `tools/list` answer may take, as JSON.
const LIST_BUDGET: usize = 640 * 1024;

/// Most bytes one listed tool may take, as JSON.
const ENTRY_BUDGET: usize = 2 * 1024;

const TOKEN: &str = "mcp-listing-test-token";

struct Wire {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next: u64,
}

impl Wire {
    fn start(args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_regia"))
            .arg("mcp")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("MCP child");
        let input = child.stdin.take().expect("stdin");
        let output = BufReader::new(child.stdout.take().expect("stdout"));
        let mut wire = Self {
            child,
            input,
            output,
            next: 0,
        };
        wire.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": { "name": "listing-test", "version": "1" } }),
        );
        wire.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        wire
    }

    fn send(&mut self, value: &Value) {
        writeln!(self.input, "{value}").expect("write");
        self.input.flush().expect("flush");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let mut line = String::new();
            assert_ne!(
                self.output.read_line(&mut line).expect("read"),
                0,
                "adapter ended"
            );
            let answer: Value = serde_json::from_str(&line).expect("JSON");
            if answer["id"] == json!(id) {
                return answer;
            }
        }
    }

    fn tools(&mut self) -> Vec<Value> {
        self.request("tools/list", json!({}))["result"]["tools"]
            .as_array()
            .expect("tools")
            .clone()
    }

    /// The content texts and the error flag of one tool call.
    fn call(&mut self, tool: &str, arguments: Value) -> (Vec<String>, bool) {
        let answer = self.request("tools/call", json!({ "name": tool, "arguments": arguments }));
        let result = &answer["result"];
        let texts = result["content"]
            .as_array()
            .unwrap_or_else(|| panic!("{tool}: {answer}"))
            .iter()
            .map(|block| block["text"].as_str().unwrap_or("").to_owned())
            .collect();
        (texts, result["isError"] == json!(true))
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A fake app under a fresh project directory. `scene.serialize` answers `big`; every other method
/// echoes its name and parameters. Returns the project and the methods called, in order.
fn fake_app(name: &str, big: Value) -> (PathBuf, Arc<Mutex<Vec<String>>>) {
    let project = regia_test_utils::unique_temp_dir(name);
    let agent_dir = regia_agent::endpoint::agent_dir(&project);
    let server = regia_agent::server::start(TOKEN.into()).expect("fake app");
    let endpoint = protocol::Endpoint {
        url: format!("ws://{}", server.addr),
        pid: std::process::id(),
        protocol: protocol::PROTOCOL_VERSION.into(),
        token_file: agent_dir.join("token").display().to_string(),
        app: "mcp-listing".into(),
    };
    regia_agent::endpoint::write(&agent_dir, &endpoint, TOKEN).expect("endpoint");
    // `regia mcp` attaches with the assistant credential, not the app's own token.
    regia_agent::endpoint::write_owner_only(&agent_dir, "assistant-token", TOKEN.as_bytes())
        .expect("assistant fixture credential");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&calls);
    std::thread::spawn(move || {
        while let Ok(inbound) = server.inbox.recv() {
            let method = inbound.request.method.clone();
            let answer = match method.as_str() {
                "agent.schema" => json!({
                    "protocol": protocol::PROTOCOL_VERSION,
                    "methods": [{
                        "name": "editor.new_probe", "tool": "editor_new_probe",
                        "aliases": ["editor.old_probe", "editor_old_probe"],
                        "description": "Probe the editor. More text that only the full entry carries.",
                        "params": { "type": "object", "additionalProperties": false,
                                    "properties": { "path": { "type": "string", "description": "Long text." } } },
                        "result": "{}", "mutating": false, "permission": "read", "read_only": true,
                    }],
                }),
                "scene.serialize" => big.clone(),
                _ => json!({ "method": method, "params": inbound.request.params }),
            };
            if method != "agent.schema" {
                seen.lock().expect("calls").push(method);
            }
            let id = inbound.request.id.unwrap_or(Value::Null);
            let _ = inbound.reply.send(Response::ok(id, answer));
        }
    });
    (project, calls)
}

fn project_args(project: &Path) -> [&str; 3] {
    ["--project", project.to_str().expect("path"), "--attach"]
}

#[test]
fn the_default_listing_fits_its_byte_budget() {
    let mut wire = Wire::start(&[]);
    let tools = wire.tools();
    assert_eq!(
        tools.len(),
        regia_agent::schema::METHODS
            .iter()
            .filter(|m| !m.tool.is_empty())
            .count(),
        "every method stays listed"
    );
    let bytes = serde_json::to_vec(&tools).expect("json").len();
    eprintln!("{} tools, {bytes} bytes", tools.len());
    assert!(
        bytes <= LIST_BUDGET,
        "{bytes} bytes for a budget of {LIST_BUDGET}"
    );
    for tool in &tools {
        let name = tool["name"].as_str().expect("name");
        let bytes = tool.to_string().len();
        assert!(bytes <= ENTRY_BUDGET, "{name}: {bytes} bytes");
        assert!(
            !tool["description"].as_str().expect("description").is_empty(),
            "{name}"
        );
        // The short entry still says what the call takes: every parameter by name, and the
        // required ones.
        let method = regia_agent::schema::method_by_tool(name).expect("a schema method");
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object", "{name}");
        for param in method.params {
            assert!(
                schema["properties"].get(param.name).is_some(),
                "{name}.{}",
                param.name
            );
            let required = schema["required"]
                .as_array()
                .is_some_and(|r| r.contains(&json!(param.name)));
            assert_eq!(required, param.required, "{name}.{}", param.name);
        }
    }
}

#[test]
fn full_schemas_are_one_flag_away() {
    let mut wire = Wire::start(&["--full-schemas"]);
    let tools = wire.tools();
    let spawn = tools.iter().find(|t| t["name"] == "spawn").expect("spawn");
    let method = regia_agent::schema::method("scene.spawn").expect("scene.spawn");
    assert_eq!(spawn["description"], method.description);
    assert_eq!(spawn["inputSchema"], method.params_json_schema());
}

#[test]
fn every_listed_tool_says_whether_it_is_read_only() {
    let (project, _) = fake_app("mcp-listing-hints", Value::Null);
    let mut wire = Wire::start(&project_args(&project));
    let tools = wire.tools();
    for tool in &tools {
        let name = tool["name"].as_str().expect("name");
        let hint = tool["annotations"]["readOnlyHint"].as_bool();
        let expected = match regia_agent::schema::method_by_tool(name) {
            Some(m) => {
                !m.mutating
                    && m.permission == regia_agent::schema::Permission::Read
                    && !["agent.call_tool", "agent.steps"].contains(&m.name)
            }
            None => name == "editor_new_probe",
        };
        assert_eq!(hint, Some(expected), "{name}");
    }
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn a_host_alias_is_listed_once_and_calls_its_method() {
    let (project, calls) = fake_app("mcp-listing-alias", Value::Null);
    let mut wire = Wire::start(&project_args(&project));
    let tools = wire.tools();
    let named = |name: &str| tools.iter().filter(|t| t["name"] == name).count();
    assert_eq!(named("editor_new_probe"), 1);
    assert_eq!(named("editor_old_probe"), 0);
    let (texts, failed) = wire.call("editor_old_probe", json!({ "path": "a.level.ron" }));
    assert!(!failed, "{texts:?}");
    let answer: Value = serde_json::from_str(&texts[0]).expect("JSON");
    assert_eq!(answer["method"], "editor.new_probe");
    assert_eq!(answer["params"]["path"], "a.level.ron");
    assert_eq!(*calls.lock().expect("calls"), ["editor.new_probe"]);
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn an_oversized_reply_is_capped_says_so_and_can_be_read_to_the_end() {
    // Multi-byte text, so a page boundary cannot fall inside a character.
    let whole = json!({ "ron": "é€x".repeat(60_000), "entities": 3 });
    let (project, calls) = fake_app("mcp-listing-cap", whole.clone());
    let project_args = project_args(&project);
    let mut args = project_args.to_vec();
    args.extend(["--max-reply-bytes", "65536"]);
    let mut wire = Wire::start(&args);

    let (texts, failed) = wire.call("serialize_scene", json!({}));
    assert!(!failed);
    assert_eq!(texts.len(), 2, "a notice and the first part");
    assert!(texts.iter().map(String::len).sum::<usize>() <= 65_536);
    let notice: Value = serde_json::from_str(&texts[0]).expect("notice");
    assert_eq!(notice["capped"], true);
    let total = notice["total_bytes"].as_u64().expect("total");
    assert!(total > 65_536);
    assert!(
        notice["next"]
            .as_str()
            .expect("how to get the rest")
            .contains("reply_page"),
        "{notice}"
    );

    let mut text = texts[1].clone();
    let mut next = notice["next_offset"].as_u64();
    while let Some(offset) = next {
        assert_eq!(offset, text.len() as u64);
        let (texts, failed) = wire.call(
            "reply_page",
            json!({ "reply": notice["reply"], "offset": offset }),
        );
        assert!(!failed, "{texts:?}");
        assert!(texts.iter().map(String::len).sum::<usize>() <= 65_536);
        let page: Value = serde_json::from_str(&texts[0]).expect("notice");
        text.push_str(&texts[1]);
        next = page["next_offset"].as_u64();
    }
    assert_eq!(text.len() as u64, total);
    assert_eq!(serde_json::from_str::<Value>(&text).expect("whole reply"), whole);
    assert_eq!(
        *calls.lock().expect("calls"),
        ["scene.serialize"],
        "the call ran once"
    );

    let (texts, failed) = wire.call("reply_page", json!({ "reply": "r999", "offset": 0 }));
    assert!(failed && texts[0].contains("F0003"), "{texts:?}");
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn a_reply_under_the_cap_is_unchanged() {
    let whole = json!({ "ron": "(entities: [])", "entities": 0 });
    let (project, _) = fake_app("mcp-listing-small", whole.clone());
    let mut wire = Wire::start(&project_args(&project));
    let (texts, _) = wire.call("serialize_scene", json!({}));
    assert_eq!(texts, [serde_json::to_string_pretty(&whole).expect("json")]);
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn the_adapters_own_answers_refuse_an_unknown_key() {
    let mut wire = Wire::start(&[]);
    for (tool, arguments) in [
        ("toolsets", json!({ "acton": "list" })),
        ("find_methods", json!({ "query": "shadow", "acton": 1 })),
    ] {
        let answer = wire.request("tools/call", json!({ "name": tool, "arguments": arguments }));
        let error = &answer["error"];
        assert!(
            error["message"].as_str().is_some_and(|m| m.contains("`acton`")),
            "{tool}: {answer}"
        );
        assert_eq!(error["data"]["code"], "F0002", "{tool}");
        assert_eq!(error["data"]["param"], "acton", "{tool}");
    }
}
