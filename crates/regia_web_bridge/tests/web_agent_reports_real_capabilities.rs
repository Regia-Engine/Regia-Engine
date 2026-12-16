// SPDX-License-Identifier: MPL-2.0
//! `web_agent_reports_real_capabilities` (spec 141 W09), facade half: every `web.*` answer is
//! exactly what the host reports (backend, disabled passes, worker/isolation choice, cache, saves,
//! audio, transport), a status the host does not report is absent from discovery and answers
//! `method_not_found` (no placeholder), and no answer carries the token or a credential. That the
//! browser host fills these from the real backend is proven in a browser run
//! (`tests/web_agent_browser.rs`, `browser-tests`).

mod common;

use common::{Fixture, code, policy, req, transport};
use regia_web_bridge::devtools::WebBridge;
use regia_web_bridge::{BridgePermission, BridgeToken};
use serde_json::{Value, json};

const STATUS_METHODS: [&str; 5] = [
    "web.capabilities",
    "web.package_status",
    "web.storage_status",
    "web.lifecycle_status",
    "web.network_status",
];

#[test]
fn web_agent_reports_real_capabilities() {
    let token = BridgeToken::generate();
    let fixture = Fixture::new().with_statuses();
    let expected_caps = serde_json::to_value(fixture.capabilities.clone()).expect("caps");
    let expected_pkg = serde_json::to_value(fixture.package.clone()).expect("pkg");
    let expected_storage = serde_json::to_value(fixture.storage.clone()).expect("storage");
    let expected_net = serde_json::to_value(fixture.network.clone()).expect("net");
    let mut bridge = WebBridge::attach(
        policy(&token, &[BridgePermission::Read, BridgePermission::Play]),
        transport(fixture),
    )
    .expect("attach");

    let caps = bridge.route(&req(json!(1), "web.capabilities", json!({})));
    assert_eq!(caps["result"], expected_caps, "{caps}");
    let c = &caps["result"];
    assert_eq!(c["backend"], "webgl2");
    assert_eq!(
        c["disabled_passes"][0],
        json!({ "pass": "ssgi", "reason": "backend_lacks_compute" })
    );
    assert_eq!(c["workers"], json!({ "mode": "single_thread" }));
    assert_eq!(c["cross_origin_isolated"], json!(false));
    assert_eq!(c["audio"], "locked");
    assert_eq!(c["dev_bridge"], json!(true));
    assert_eq!(
        c["unavailable"][1],
        json!({ "feature": "web_transport", "code": "web_transport_unavailable" })
    );

    assert_eq!(
        bridge.route(&req(json!(2), "web.package_status", json!({})))["result"],
        expected_pkg
    );
    assert_eq!(
        bridge.route(&req(json!(3), "web.storage_status", json!({})))["result"],
        expected_storage
    );
    assert_eq!(
        bridge.route(&req(json!(4), "web.network_status", json!({})))["result"],
        expected_net
    );

    // Lifecycle reflects the frames actually run: drive 10 frames and look again.
    let before = bridge.route(&req(json!(5), "web.lifecycle_status", json!({})));
    let frames = before["result"]["frames"].as_u64().expect("frames");
    bridge.route(&req(json!(6), "play.pause", json!({})));
    bridge.route(&req(json!(7), "play.step", json!({ "frames": 10 })));
    let after = bridge.route(&req(json!(8), "web.lifecycle_status", json!({})));
    assert_eq!(after["result"]["frames"].as_u64(), Some(frames + 10), "{after}");

    // The host changes state (a save commits, the transport drops): the next answer follows.
    {
        let host = &mut bridge.transport_mut().host;
        if let Some(storage) = host.storage.as_mut() {
            storage.committed[0].generation = 4;
            storage.last_error = Some("web_storage_quota".into());
        }
        if let Some(net) = host.network.as_mut() {
            net.state = regia_web_bridge::status::ConnectionState::Failed;
            net.last_error = Some("web_transport_unavailable".into());
        }
    }
    let storage = bridge.route(&req(json!(9), "web.storage_status", json!({})));
    assert_eq!(storage["result"]["committed"][0]["generation"], json!(4));
    assert_eq!(storage["result"]["last_error"], "web_storage_quota");
    let net = bridge.route(&req(json!(10), "web.network_status", json!({})));
    assert_eq!(net["result"]["state"], "failed");

    // No answer carries the token, a token field or credential-looking keys.
    let mut all = String::new();
    for (i, method) in STATUS_METHODS.iter().enumerate() {
        let r = bridge.route(&req(json!(100 + i), method, json!({})));
        assert!(r.get("result").is_some(), "{method}: {r}");
        all.push_str(&r.to_string());
    }
    all.push_str(
        &bridge
            .route(&req(json!(200), "agent.hello", json!({})))
            .to_string(),
    );
    all.push_str(
        &bridge
            .route(&req(json!(201), "agent.schema", json!({})))
            .to_string(),
    );
    assert!(!all.contains(token.expose()), "the token leaked into an answer");
    for key in ["\"token\"", "password", "secret", "cookie", "authorization"] {
        assert!(!all.to_ascii_lowercase().contains(key), "{key} in an answer");
    }
}

#[test]
fn unreported_status_is_absent_not_a_placeholder() {
    let token = BridgeToken::generate();
    // A host that reports only capabilities (no package, storage or network subsystem yet).
    let mut fixture = Fixture::new().with_statuses();
    fixture.package = None;
    fixture.storage = None;
    fixture.network = None;
    let mut bridge =
        WebBridge::attach(policy(&token, &[BridgePermission::Read]), transport(fixture)).expect("attach");
    let hello = bridge.route(&req(json!(1), "agent.hello", json!({})));
    let methods: Vec<&str> = hello["result"]["methods"]
        .as_array()
        .expect("methods")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(methods.contains(&"web.capabilities"));
    assert!(methods.contains(&"web.lifecycle_status"));
    for absent in ["web.package_status", "web.storage_status", "web.network_status"] {
        assert!(!methods.contains(&absent), "{absent} listed without a status");
        let r = bridge.route(&req(json!(2), absent, json!({})));
        assert_eq!(code(&r), Some("method_not_found"), "{absent}: {r}");
    }
    // A host with no capabilities at all lists no web.* method.
    let mut bare = WebBridge::attach(
        policy(&token, &[BridgePermission::Read]),
        transport(Fixture::new()),
    )
    .expect("attach");
    let hello = bare.route(&req(json!(3), "agent.hello", json!({})));
    assert!(
        hello["result"]["methods"]
            .as_array()
            .expect("methods")
            .iter()
            .all(|m| !m.as_str().unwrap_or("").starts_with("web.")),
        "{hello}"
    );
}
