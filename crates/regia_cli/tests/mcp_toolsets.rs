// SPDX-License-Identifier: MPL-2.0
//! Wire acceptance for schema-derived MCP toolsets.
use serde_json::{Value, json};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

struct Wire {
    child: tokio::process::Child,
    input: tokio::process::ChildStdin,
    output: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
}
impl Wire {
    async fn start(args: &[&str]) -> Self {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_regia"))
            .arg("mcp")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("MCP child");
        let input = child.stdin.take().expect("stdin");
        let output = BufReader::new(child.stdout.take().expect("stdout")).lines();
        Self { child, input, output }
    }
    async fn send(&mut self, value: Value) {
        self.input
            .write_all(format!("{value}\n").as_bytes())
            .await
            .expect("write");
        self.input.flush().await.expect("flush");
    }
    async fn read(&mut self) -> Value {
        serde_json::from_str(&self.output.next_line().await.expect("read").expect("response")).expect("JSON")
    }
    async fn initialize(&mut self) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"toolset-test","version":"1"}}})).await;
        let response = self.read().await;
        if response.get("result").is_some() {
            self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                .await;
        }
        response
    }
    async fn list(&mut self) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .await;
        self.read().await["result"].clone()
    }
    async fn stop(mut self) {
        if self.child.try_wait().expect("child state").is_none() {
            self.child.kill().await.expect("kill");
        }
        self.child.wait().await.expect("wait");
    }
}
#[tokio::test]
async fn mcp_tools_list_core_is_small() {
    let mut full = Wire::start(&[]).await;
    assert!(full.initialize().await.get("result").is_some());
    let all = full.list().await;
    let mut core = Wire::start(&["--toolsets", "core"]).await;
    assert!(core.initialize().await.get("result").is_some());
    let small = core.list().await;
    let count = small["tools"].as_array().expect("tools").len();
    let small_bytes = serde_json::to_vec(&small).expect("json").len();
    let all_bytes = serde_json::to_vec(&all).expect("json").len();
    eprintln!(
        "core {count} tools, {small_bytes} bytes; full {} tools, {all_bytes} bytes",
        all["tools"].as_array().expect("tools").len()
    );
    for required in [
        "hello",
        "guide",
        "schema",
        "toolsets",
        "find_methods",
        "screenshot",
        "wait_until",
        "expect",
    ] {
        assert!(
            small["tools"]
                .as_array()
                .expect("tools")
                .iter()
                .any(|tool| tool["name"].as_str() == Some(required)),
            "core is missing {required}"
        );
    }
    assert!(count <= 80);
    assert!(small_bytes * 20 <= all_bytes);
    core.stop().await;
    full.stop().await;
}
#[tokio::test]
async fn mcp_toolset_enable_sends_list_changed() {
    let mut wire = Wire::start(&["--toolsets", "core"]).await;
    assert!(wire.initialize().await.get("result").is_some());
    wire.send(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"toolsets","arguments":{"action":"enable","names":["rendering"]}}})).await;
    let a = wire.read().await;
    let b = wire.read().await;
    assert_eq!(
        [&a, &b]
            .iter()
            .filter(|v| v["method"] == "notifications/tools/list_changed")
            .count(),
        1
    );
    assert!(
        [&a, &b]
            .iter()
            .any(|v| v["id"] == 3 && v["result"]["isError"] != true)
    );
    let list = wire.list().await;
    assert!(
        list["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|v| v["name"].as_str().is_some_and(|n| n.starts_with("render_")))
    );
    wire.stop().await;
}
#[tokio::test]
async fn mcp_tool_prefix_applies() {
    let mut wire = Wire::start(&["--toolsets", "core", "--tool-prefix", "game_"]).await;
    let initialized = wire.initialize().await;
    assert!(initialized.get("result").is_some());
    assert!(
        initialized["result"]["instructions"]
            .as_str()
            .expect("server instructions")
            .contains("game_hello")
    );
    assert!(
        wire.list().await["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .all(|v| v["name"].as_str().expect("name").starts_with("game_"))
    );
    wire.send(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"game_toolsets","arguments":{"action":"list"}}})).await;
    let response = wire.read().await;
    assert_eq!(response["id"], 4);
    assert!(response.get("result").is_some(), "{response}");
    assert!(response.get("error").is_none(), "{response}");
    assert_ne!(response["result"]["isError"], true);
    let listed: Value = serde_json::from_str(
        response["result"]["content"][0]["text"]
            .as_str()
            .expect("toolset result"),
    )
    .expect("toolset JSON");
    assert!(
        listed["toolsets"]
            .as_array()
            .expect("toolsets")
            .iter()
            .any(|row| row["name"] == "core" && row["enabled"] == true)
    );
    wire.stop().await;
}
#[tokio::test]
async fn mcp_max_protocol_version_refuses_newer() {
    let mut wire = Wire::start(&["--max-protocol-version", "2024-11-05"]).await;
    assert!(wire.initialize().await.get("error").is_some());
    wire.stop().await;

    let mut capped = Wire::start(&["--max-protocol-version", "2025-06-18"]).await;
    capped.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-01-01","capabilities":{},"clientInfo":{"name":"old-version-test","version":"1"}}})).await;
    let fallback = capped.read().await;
    assert_eq!(fallback["result"]["protocolVersion"], "2025-06-18", "{fallback}");
    capped
        .send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .await;
    capped.stop().await;
}

#[tokio::test]
async fn mcp_disabled_tool_call_is_refused() {
    let project = regia_test_utils::unique_temp_dir("mcp-disabled-toolset");
    let agent_dir = regia_agent::endpoint::agent_dir(&project);
    let token = "toolset-test-private-token";
    let server = regia_agent::server::start(token.into()).expect("host");
    let endpoint = regia_agent::protocol::Endpoint {
        url: format!("ws://{}", server.addr),
        pid: std::process::id(),
        protocol: regia_agent::protocol::PROTOCOL_VERSION.into(),
        token_file: agent_dir.join("token").display().to_string(),
        app: "toolset-test".into(),
    };
    regia_agent::endpoint::write(&agent_dir, &endpoint, token).expect("endpoint");
    regia_agent::endpoint::write_owner_only(&agent_dir, "assistant-token", token.as_bytes())
        .expect("assistant fixture credential");
    let worker = std::thread::spawn(move || {
        while let Ok(inbound) = server.inbox.recv() {
            let method = inbound.request.method;
            let final_call = method == "render.set_contact_shadows";
            let value = if method == "agent.schema" {
                regia_agent::schema::schema_json()
            } else {
                json!({"method":method})
            };
            let _ = inbound.reply.send(regia_agent::protocol::Response::ok(
                inbound.request.id.unwrap_or(Value::Null),
                value,
            ));
            if final_call {
                break;
            }
        }
    });
    let mut wire = Wire::start(&["--project", project.to_str().expect("path"), "--toolsets", "core"]).await;
    assert!(wire.initialize().await.get("result").is_some());
    wire.send(json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"render_set_contact_shadows","arguments":{"enabled":true}}})).await;
    let result = wire.read().await;
    assert_eq!(result["result"]["isError"], true);
    let text = result.to_string();
    assert!(
        text.contains("toolset_disabled") && text.contains("rendering"),
        "{text}"
    );
    let error: Value = serde_json::from_str(
        result["result"]["content"][0]["text"]
            .as_str()
            .expect("error text"),
    )
    .expect("machine-readable error");
    assert_eq!(error["code"], "toolset_disabled");
    assert_eq!(error["toolset"], "rendering");
    let url = endpoint.url;
    let response = tokio::task::spawn_blocking(move || {
        let mut client = regia_agent::client::Client::connect(&url, token).expect("WebSocket");
        client
            .call("render.set_contact_shadows", json!({"enabled":true}))
            .expect("unfiltered call")
    })
    .await
    .expect("join");
    assert_eq!(response["method"], "render.set_contact_shadows");
    wire.stop().await;
    worker.join().expect("host worker ended after the WebSocket call");
    std::fs::remove_dir_all(project).expect("cleanup");
}

#[test]
fn new_project_core_mcp_entry_requires_explicit_flag() {
    let root = regia_test_utils::unique_temp_dir("new-core-mcp");
    std::fs::create_dir_all(&root).expect("parent");
    for (name, opt_in) in [("Default Tools", false), ("Core Tools", true)] {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_regia"));
        command
            .args(["new", name, "--template", "quick", "--no-fetch", "--path"])
            .arg(&root);
        if opt_in {
            command.arg("--mcp-core-toolsets");
        }
        let out = command.output().expect("new");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let project = root.join(regia_cli::new_project::crate_name_for(name).expect("name"));
        assert_eq!(project.join(".mcp.json").exists(), opt_in);
        if opt_in {
            let config: Value =
                serde_json::from_str(&std::fs::read_to_string(project.join(".mcp.json")).expect("config"))
                    .expect("JSON");
            let args = config["mcpServers"]["regia"]["args"].as_array().expect("args");
            assert!(
                args.windows(2)
                    .any(|pair| pair == [json!("--toolsets"), json!("core")])
            );
        }
    }
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[tokio::test]
async fn mcp_discovery_respects_read_permission_without_a_host() {
    let project = regia_test_utils::unique_temp_dir("mcp-discovery-denied");
    let state = project.join(".regia");
    std::fs::create_dir_all(&state).expect("settings directory");
    let settings = state.join("agent.toml");
    std::fs::write(settings.with_extension("pending"), "permissions = []\n").expect("settings");
    std::fs::rename(settings.with_extension("pending"), settings).expect("publish settings");
    let mut wire = Wire::start(&["--project", project.to_str().expect("path")]).await;
    assert!(wire.initialize().await.get("result").is_some());
    for (name, arguments) in [
        ("toolsets", json!({"action":"enable","names":["rendering"]})),
        ("find_methods", json!({"query":"shadow"})),
    ] {
        wire.send(json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":name,"arguments":arguments}})).await;
        let response = wire.read().await;
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert!(response.to_string().contains("F0012"), "{response}");
    }
    wire.stop().await;
    std::fs::remove_dir_all(project).expect("cleanup");
}

#[tokio::test]
async fn mcp_tools_list_ignores_unknown_toolset_and_reports_it() {
    let mut wire = Wire::start(&["--toolsets", "core,rendering,rendring"]).await;
    assert!(wire.initialize().await.get("result").is_some());
    wire.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
        .await;
    let response = wire.read().await;
    assert!(
        response.get("error").is_none(),
        "unknown toolset must not fail tools/list: {response}"
    );
    let result = &response["result"];
    let tools = result["tools"].as_array().expect("tools array");
    for required in ["hello", "toolsets", "find_methods"] {
        assert!(
            tools.iter().any(|t| t["name"].as_str() == Some(required)),
            "known core tool {required} must still be listed: {result}"
        );
    }
    assert!(
        tools
            .iter()
            .any(|t| t["name"].as_str().is_some_and(|n| n.starts_with("render_"))),
        "known rendering tools must still be listed"
    );
    assert_eq!(
        result["_meta"]["unknown_toolsets"],
        json!(["rendring"]),
        "unknown toolset names must be reported without failing: {result}"
    );
    wire.stop().await;

    // A not-yet-registered live host namespace does not block tools/list before the host
    // registers it, and becomes active (with no unknown warning) once the host provides it.
    let project = regia_test_utils::unique_temp_dir("mcp-unknown-live-ns");
    let agent_dir = regia_agent::endpoint::agent_dir(&project);
    let token = "toolset-live-ns-token";
    let server = regia_agent::server::start(token.into()).expect("host");
    let endpoint = regia_agent::protocol::Endpoint {
        url: format!("ws://{}", server.addr),
        pid: std::process::id(),
        protocol: regia_agent::protocol::PROTOCOL_VERSION.into(),
        token_file: agent_dir.join("token").display().to_string(),
        app: "toolset-live-ns".into(),
    };
    regia_agent::endpoint::write(&agent_dir, &endpoint, token).expect("endpoint");
    regia_agent::endpoint::write_owner_only(&agent_dir, "assistant-token", token.as_bytes())
        .expect("assistant fixture credential");
    let register_plugin = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&register_plugin);
    let worker = std::thread::spawn(move || {
        while let Ok(inbound) = server.inbox.recv() {
            let registered = flag.load(std::sync::atomic::Ordering::Acquire);
            let is_schema = inbound.request.method == "agent.schema";
            let value = if is_schema {
                let mut methods = regia_agent::schema::schema_json()["methods"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if registered {
                    methods.push(json!({
                        "name": "myplugin.ping",
                        "tool": "myplugin_ping",
                        "description": "Plugin ping."
                    }));
                }
                json!({"protocol": regia_agent::protocol::PROTOCOL_VERSION, "methods": methods})
            } else {
                json!({"ok": true})
            };
            let _ = inbound.reply.send(regia_agent::protocol::Response::ok(
                inbound.request.id.unwrap_or(Value::Null),
                value,
            ));
            if is_schema && registered {
                break;
            }
        }
    });
    let mut live = Wire::start(&[
        "--project",
        project.to_str().expect("path"),
        "--toolsets",
        "core,myplugin",
    ])
    .await;
    assert!(live.initialize().await.get("result").is_some());
    live.send(json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}))
        .await;
    let before = live.read().await;
    assert!(before.get("error").is_none(), "{before}");
    assert_eq!(before["result"]["_meta"]["unknown_toolsets"], json!(["myplugin"]));
    assert!(
        before["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|t| t["name"].as_str() == Some("hello"))
    );
    register_plugin.store(true, std::sync::atomic::Ordering::Release);
    live.send(json!({"jsonrpc":"2.0","id":4,"method":"tools/list"}))
        .await;
    let after = live.read().await;
    assert!(after.get("error").is_none(), "{after}");
    assert!(
        after["result"].get("_meta").is_none(),
        "once registered, no unknown toolsets remain: {after}"
    );
    assert!(
        after["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|t| t["name"].as_str() == Some("myplugin_ping")),
        "newly registered live namespace tool is listed: {after}"
    );
    live.stop().await;
    worker.join().expect("host worker ended");
    std::fs::remove_dir_all(project).expect("cleanup");
}
