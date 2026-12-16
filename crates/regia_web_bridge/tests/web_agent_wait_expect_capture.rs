// SPDX-License-Identifier: MPL-2.0
//! `web_agent_wait_expect_capture` (spec 141 W09), in-process half: the native adapter drives the
//! facade over the bridge envelope with fixed page frames: discovery, fixed steps, wait_until,
//! expect, synthetic input, an explicit render-target screenshot, request ids and cancellation.
//! The real-browser half (CDP/WebDriver against a wasm development package) is
//! `tests/web_agent_browser.rs` behind the `browser-tests` feature.

mod common;

use common::{Fixture, code, policy, req, transport};
use regia_web_bridge::devtools::{DevtoolsTransport, WebBridge};
use regia_web_bridge::{BridgePermission, BridgeToken};
use serde_json::{Value, json};

fn attach(
    fixture: Fixture,
) -> WebBridge<regia_web_bridge::devtools::in_process::InProcessTransport<Fixture>> {
    let token = BridgeToken::generate();
    WebBridge::attach(
        policy(&token, &[BridgePermission::Read, BridgePermission::Play]),
        transport(fixture),
    )
    .expect("attach")
}

#[test]
fn web_agent_wait_expect_capture() {
    let mut bridge = attach(Fixture::new().with_statuses());

    // Discovery: hello and schema list exactly the methods this page answers; ids come back as sent.
    let hello = bridge.route(&req(json!("hello-1"), "agent.hello", json!({ "client": "test" })));
    assert_eq!(hello["id"], json!("hello-1"));
    let result = &hello["result"];
    assert_eq!(result["platform"], "web");
    assert_eq!(result["origin"], common::ORIGIN);
    assert_eq!(result["frame"], "top");
    let methods: Vec<&str> = result["methods"]
        .as_array()
        .expect("methods")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for want in [
        "play.step",
        "play.wait_until",
        "play.expect",
        "play.inject_input",
        "seeing.screenshot",
        "web.capabilities",
    ] {
        assert!(methods.contains(&want), "{want} missing from {methods:?}");
    }
    let schema = bridge.route(&req(json!(2), "agent.schema", json!({})));
    assert_eq!(schema["id"], json!(2));
    let names: Vec<&str> = schema["result"]["methods"]
        .as_array()
        .expect("schema")
        .iter()
        .filter_map(|m| m["name"].as_str())
        .collect();
    assert_eq!(names, methods, "schema and hello agree");

    // Fixed steps: pause, then exactly 5 game frames.
    let paused = bridge.route(&req(json!(3), "play.pause", json!({})));
    assert_eq!(paused["result"]["paused"], json!(true));
    let start = paused["result"]["frame"].as_u64().expect("frame");
    let stepped = bridge.route(&req(json!(4), "play.step", json!({ "frames": 5 })));
    assert_eq!(stepped["id"], json!(4));
    assert_eq!(stepped["result"]["frame"].as_u64(), Some(start + 5), "{stepped}");
    assert_eq!(bridge.transport_mut().host.score, start + 5);

    // Stepping while running is refused (as natively).
    bridge.route(&req(json!(5), "play.resume", json!({})));
    let refused = bridge.route(&req(json!(6), "play.step", json!({})));
    assert_eq!(code(&refused), Some("F0002"), "{refused}");

    // wait_until: completes on the frame the condition first holds.
    let target = bridge.transport_mut().host.score + 30;
    let waited = bridge.route(&req(
        json!("w"),
        "play.wait_until",
        json!({ "condition": { "resource": { "name": "Score", "op": ">=", "value": target } }, "timeout_frames": 100 }),
    ));
    assert_eq!(waited["id"], json!("w"));
    assert_eq!(waited["result"]["satisfied"], json!(true), "{waited}");
    assert_eq!(waited["result"]["waited_frames"].as_u64(), Some(30));
    assert_eq!(
        bridge.transport_mut().host.score,
        target,
        "answered on the first frame it held"
    );

    // wait_until that never holds returns the native `satisfied: false` result (not an error)
    // after exactly its frame budget.
    bridge.route(&req(json!(7), "play.pause", json!({})));
    let before = bridge.transport_mut().host.page_frames;
    let timed_out = bridge.route(&req(
        json!(8),
        "play.wait_until",
        json!({ "condition": { "resource": { "name": "Score", "op": "==", "value": 0 } }, "timeout_frames": 3 }),
    ));
    assert!(timed_out.get("error").is_none(), "{timed_out}");
    assert_eq!(timed_out["result"]["satisfied"], json!(false), "{timed_out}");
    // The budget counts page frames, so a paused game still times out after exactly 3.
    assert_eq!(bridge.transport_mut().host.page_frames - before, 3);
    assert_eq!(timed_out["result"]["waited_frames"].as_u64(), Some(3));
    bridge.route(&req(json!(9), "play.resume", json!({})));

    // expect: a passing and a failing assertion, and a malformed one, in one report.
    let score = bridge.transport_mut().host.score;
    let expect = bridge.route(&req(
        json!(10),
        "play.expect",
        json!({ "assertions": [
            { "name": "score reached", "condition": { "resource": { "name": "Score", "op": ">=", "value": score } } },
            { "name": "score zero", "condition": { "resource": { "name": "Score", "op": "==", "value": 0 } } },
            { "name": "no condition" },
        ] }),
    ));
    let r = &expect["result"];
    assert_eq!(
        (r["passed"].as_u64(), r["failed"].as_u64(), r["pass"].as_bool()),
        (Some(1), Some(2), Some(false)),
        "{expect}"
    );
    assert_eq!(r["results"][0]["detail"]["Score"].as_u64(), Some(score));

    // Synthetic input reaches the host and never claims a user activation.
    let input = bridge.route(&req(
        json!(11),
        "play.inject_input",
        json!({ "events": [{ "type": "key", "key": "Space", "pressed": true }], "actions": [{ "action": "jump", "value": 1 }] }),
    ));
    assert_eq!(input["result"]["injected"], json!(1), "{input}");
    assert_eq!(input["result"]["scheduled"], json!(1));
    assert_eq!(input["result"]["trusted"], json!(false));
    assert_eq!(input["result"]["user_activation"], json!(false));
    assert_eq!(bridge.transport_mut().host.injected.len(), 1);
    let lifecycle = bridge.route(&req(json!(12), "web.lifecycle_status", json!({})));
    assert_eq!(
        lifecycle["result"]["user_activation"],
        json!(false),
        "bridge input is not an activation"
    );

    // Screenshot through an explicit offscreen render target: a PNG of the requested size,
    // answered when the (two-frame) readback completes.
    let shot = bridge.route(&req(
        json!("shot"),
        "seeing.screenshot",
        json!({ "target": "offscreen", "width": 8, "height": 4 }),
    ));
    assert_eq!(shot["id"], json!("shot"));
    let s = &shot["result"];
    assert_eq!(
        (s["width"].as_u64(), s["height"].as_u64()),
        (Some(8), Some(4)),
        "{shot}"
    );
    assert_eq!(s["capture"], "render_target");
    assert_eq!(s["mime"], "image/png");
    let b64 = s["png_base64"].as_str().expect("png");
    assert!(
        b64.starts_with("iVBORw0KGgo"),
        "PNG signature in base64: {}",
        &b64[..12.min(b64.len())]
    );
    let unsupported = bridge.route(&req(json!(13), "seeing.screenshot", json!({ "target": "asset" })));
    assert_eq!(code(&unsupported), Some("web_unsupported"));

    // A lost context during readback answers web_capture_failed, not a blank image.
    bridge.transport_mut().host.fail_capture = true;
    let failed = bridge.route(&req(json!(14), "seeing.screenshot", json!({})));
    assert_eq!(code(&failed), Some("web_capture_failed"), "{failed}");
}

#[test]
fn a_call_that_outlives_its_deadline_is_cancelled_in_the_page() {
    let mut bridge = attach(Fixture::new());
    bridge.route(&req(json!(1), "play.pause", json!({})));
    // `timeout_ms: 1` plus the adapter's 5 s grace is about 300 page frames at 60 Hz: a
    // 1000-frame step cannot finish in it.
    let response = bridge.route(&req(
        json!("slow"),
        "play.step",
        json!({ "frames": 1000, "timeout_ms": 1 }),
    ));
    assert_eq!(response["id"], json!("slow"));
    assert_eq!(code(&response), Some("web_request_cancelled"), "{response}");
    // The page answered the original call with web_request_cancelled too, and holds nothing.
    let t = bridge.transport_mut();
    assert!(t.facade.pending().is_empty());
    let late = t.late_replies();
    assert_eq!(late.len(), 1, "{late:?}");
    assert_eq!(late[0].response["id"], json!("slow"));
    assert_eq!(
        late[0].response["error"]["data"]["code"],
        json!("web_request_cancelled")
    );
    // A fresh call afterwards works and keeps its own id.
    let ok = bridge.route(&req(json!(99), "agent.hello", json!({})));
    assert_eq!(ok["id"], json!(99));
    assert!(ok.get("result").is_some());
}

#[test]
fn trusted_input_is_a_separate_transport_action() {
    let mut bridge = attach(Fixture::new());
    // Not reachable through any agent method.
    let r = bridge.route(&req(
        json!(1),
        "devtools.trusted_click",
        json!({ "x": 1, "y": 1 }),
    ));
    assert_eq!(code(&r), Some("web_bridge_denied"));
    // The in-process transport has no browser, so it refuses rather than pretending.
    let err = bridge
        .transport_mut()
        .trusted_click(10.0, 10.0)
        .expect_err("no browser");
    assert_eq!(err.regia_code(), Some("web_unsupported"));
}
