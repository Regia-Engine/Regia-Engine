// SPDX-License-Identifier: MPL-2.0
//! Acceptance for the HTTP extension, georeferenced terrain and model-provider workflows.

use regia_agent::extension::AgentExtension;
use regia_ecs::prelude::*;
use serde_json::json;

#[test]
fn http_endpoint_is_opt_in_and_empty_grants_are_refused() {
    let mut world = World::new();
    regia_editor::agent_ext::install(&mut world);
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method("editor.extension_http")
        .expect("HTTP control method");
    let status = handler(&mut world, &json!({})).expect("status");
    assert_eq!(status["running"], false);
    let refused = handler(&mut world, &json!({"action":"start", "methods":[]}));
    assert_eq!(
        refused.expect_err("empty grant refused").data.expect("present")["code"],
        "http_bad_capabilities"
    );
}

fn call(world: &mut World, params: serde_json::Value) -> serde_json::Value {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension.method("editor.extension_http").expect("registered");
    handler(world, &params).expect("HTTP control")
}

fn send(
    world: &mut World,
    endpoint: &serde_json::Value,
    method: &str,
    token: &str,
    host: &str,
    origin: Option<&str>,
) -> (u16, serde_json::Value) {
    use std::io::{Read, Write};
    let address = endpoint["url"]
        .as_str()
        .expect("present")
        .strip_prefix("http://")
        .expect("present")
        .strip_suffix("/extension")
        .expect("present");
    let mut stream = std::net::TcpStream::connect(address).expect("connect");
    let body = json!({"jsonrpc":"2.0","id":"extension-7","method":method,"params":{}}).to_string();
    let origin = origin.map(|o| format!("Origin: {o}\r\n")).unwrap_or_default();
    stream.write_all(format!("POST /extension HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n{origin}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len()).as_bytes()).expect("write");
    stream.set_nonblocking(true).expect("nonblocking");
    let mut output = vec![];
    for _ in 0..10000 {
        regia_editor::extension_http::tick(world);
        let mut bytes = [0; 8192];
        match stream.read(&mut bytes) {
            Ok(0) => break,
            Ok(n) => output.extend_from_slice(&bytes[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::yield_now(),
            Err(e) => panic!("read: {e}"),
        }
    }
    let output = String::from_utf8(output).expect("UTF-8");
    let (head, body) = output.split_once("\r\n\r\n").expect("complete response");
    let status = head
        .split_whitespace()
        .nth(1)
        .expect("present")
        .parse()
        .expect("present");
    (status, serde_json::from_str(body).expect("JSON reply"))
}

#[test]
fn real_http_dispatch_authentication_grants_and_revocation() {
    let mut world = World::new();
    regia_editor::agent_ext::install(&mut world);
    let endpoint = call(
        &mut world,
        json!({"action":"start","methods":["editor.get_selection"]}),
    );
    let token = endpoint["token"].as_str().expect("present");
    let status = call(&mut world, json!({}));
    assert!(status.get("token").is_none());
    assert_eq!(
        send(
            &mut world,
            &endpoint,
            "editor.get_selection",
            "wrong",
            "localhost",
            None
        )
        .0,
        401
    );
    assert_eq!(
        send(
            &mut world,
            &endpoint,
            "editor.get_selection",
            token,
            "rebound.example",
            None
        )
        .0,
        403
    );
    assert_eq!(
        send(
            &mut world,
            &endpoint,
            "editor.get_selection",
            token,
            "localhost",
            Some("https://evil.example")
        )
        .0,
        403
    );
    let (status, reply) = send(&mut world, &endpoint, "editor.select", token, "localhost", None);
    assert_eq!(status, 200);
    assert_eq!(reply["error"]["data"]["code"], "http_capability_denied");
    let (status, reply) = send(
        &mut world,
        &endpoint,
        "editor.get_selection",
        token,
        "localhost",
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(reply["id"], "extension-7");
    assert!(reply.get("result").is_some(), "{reply}");
    assert_eq!(call(&mut world, json!({"action":"stop"}))["running"], false);
    let next = call(
        &mut world,
        json!({"action":"start","methods":["editor.get_selection"]}),
    );
    assert_ne!(next["token"], endpoint["token"]);
    assert_eq!(
        send(
            &mut world,
            &next,
            "editor.get_selection",
            token,
            "localhost",
            None
        )
        .0,
        401
    );
}

#[test]
fn georeference_preview_exposes_the_wgs84_local_frame() {
    let mut world = World::new();
    regia_editor::agent_ext::install(&mut world);
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method("editor.terrain_georeference")
        .expect("georeference preview");
    let frame = handler(
        &mut world,
        &json!({"georeference":{"latitude_deg":0.0,"longitude_deg":0.0,"altitude_m":0.0}}),
    )
    .expect("frame");
    assert_eq!(frame["ecef_m"], json!([6378137.0, 0.0, 0.0]));
    assert_eq!(frame["east"], json!([0.0, 1.0, 0.0]));
    assert_eq!(frame["up"], json!([1.0, 0.0, 0.0]));
    assert_eq!(frame["south"], json!([0.0, 0.0, -1.0]));
    let invalid = handler(
        &mut world,
        &json!({"georeference":{"latitude_deg":91.0,"longitude_deg":0.0,"altitude_m":0.0}}),
    );
    assert_eq!(
        invalid.expect_err("latitude").data.expect("present")["code"],
        "terrain_georeference_bad_params"
    );
}

#[test]
fn generative_assets_require_a_user_configured_provider() {
    let mut world = World::new();
    regia_editor::agent_ext::install(&mut world);
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method("editor.generative_asset")
        .expect("generative workflow");
    let status = handler(&mut world, &json!({})).expect("status");
    assert_eq!(status["state"], "idle");
    assert_eq!(status["configured"], false);
    let error = handler(&mut world, &json!({"action":"start","prompt":"A stone texture"}))
        .expect_err("configure first");
    assert_eq!(error.data.expect("present")["code"], "generative_no_provider");
}

#[test]
fn http_routes_active_native_extension_methods_through_the_registry() {
    use regia_app::prelude::{App, MinimalPlugins};
    use regia_framework::extension::ExtensionPlugin;
    use regia_framework::extension::prelude::*;
    use std::sync::Arc;

    struct HttpFixture;
    impl RegiaExtension for HttpFixture {
        fn id(&self) -> &str {
            "http_fixture"
        }
        fn build(&self, context: &mut ExtensionContext<'_>) -> Result<(), ExtensionError> {
            context.register_agent_method(AgentMethodDesc {
                name: "http_fixture.hello".into(),
                summary: "HTTP registry fixture.".into(),
                access: MethodAccess::Read,
                params_schema: json!({"type":"object"}),
                result_schema: json!({"type":"object"}),
                handler: Arc::new(|_world: &mut World, _params: serde_json::Value| Ok(json!({"hello":true}))),
            })
        }
    }
    let root = regia_test_utils::TempDir::new("http_native_extension");
    std::fs::write(root.join("Regia.toml"),"[project]\nname=\"http\"\n[extensions]\nenabled=[\"http_fixture\"]\n[extensions.grants]\nhttp_fixture=[\"agent_method\"]\n").expect("project");
    let folder = root.join("extensions/http_fixture");
    std::fs::create_dir_all(&folder).expect("extension folder");
    std::fs::write(folder.join("regia-plugin.toml"),"format_version=1\nid=\"http_fixture\"\nversion=\"1.0.0\"\ncapabilities=[\"agent_method\"]\n[[code]]\ncrate=\"fixture\"\naudience=[\"game\"]\n").expect("manifest");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(ExtensionPlugin::for_project(
        root.to_path_buf(),
        vec![Arc::new(HttpFixture)],
    ));
    app.update();
    app.init_resource::<regia_agent::AuditLog>();
    regia_editor::agent_ext::install(app.world_mut());
    let endpoint = call(
        app.world_mut(),
        json!({"action":"start","methods":["http_fixture.hello"]}),
    );
    let (status, reply) = send(
        app.world_mut(),
        &endpoint,
        "http_fixture.hello",
        endpoint["token"].as_str().expect("token"),
        "localhost",
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(reply["result"]["hello"], true, "{reply}");
}
