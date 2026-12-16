// SPDX-License-Identifier: MPL-2.0
//! Regression tests for the bridge's deadline, cancellation, redaction and result-shape rules (ADR-11836):
//! a cancelled `play.step` stops the game, the largest step fits the adapter's deadline, a wait with
//! only `timeout_frames` ignores the page clock, no answer carries the run's token even when a page
//! script throws or returns the bridge frame, a wait that runs out answers the native
//! `satisfied: false` result, and `rate_limited` is a listed, documented code.
//!
//! Each test drives the public API only (the in-process transport with fixed page frames, no wall
//! clock), so it runs unchanged against the code before and after the fixes.

mod common;

use common::{Fixture, ORIGIN, code, policy, req, transport};
use regia_web_bridge::devtools::in_process::InProcessTransport;
use regia_web_bridge::devtools::{DevtoolsTransport, WebBridge};
use regia_web_bridge::error::{ALL_CODES, BridgeError};
use regia_web_bridge::facade::{Answer, Facade};
use regia_web_bridge::wire::{BRIDGE_PROTOCOL, FromPage, ToPage};
use regia_web_bridge::{BridgePermission, BridgeToken};
use serde_json::{Value, json};

fn attach(fixture: Fixture) -> WebBridge<InProcessTransport<Fixture>> {
    let token = BridgeToken::generate();
    WebBridge::attach(
        policy(&token, &[BridgePermission::Read, BridgePermission::Play]),
        transport(fixture),
    )
    .expect("attach")
}

/// A condition the counter fixture never meets in these tests.
fn never() -> Value {
    json!({ "resource": { "name": "Score", "op": "==", "value": 999_999_999u64 } })
}

/// A `play.step` the adapter cancels stops counting in the page; later steps are exact.
#[test]
fn cancelled_step_stops_the_game() {
    let mut bridge = attach(Fixture::new());
    bridge.route(&req(json!(1), "play.pause", json!({})));
    // `timeout_ms: 1` plus the 5 s grace is about 300 page frames at 60 Hz: the step is cancelled.
    let cancelled = bridge.route(&req(
        json!(2),
        "play.step",
        json!({ "frames": 1000, "timeout_ms": 1 }),
    ));
    assert_eq!(code(&cancelled), Some("web_request_cancelled"), "{cancelled}");
    let after_cancel = bridge.transport_mut().host.game_frame;
    assert!(after_cancel < 1000, "the step was cut short: {after_cancel}");

    // 100 more page frames with no step pending: a paused game must not move.
    let waited = bridge.route(&req(
        json!(3),
        "play.wait_until",
        json!({ "condition": never(), "timeout_frames": 100 }),
    ));
    assert_eq!(waited["id"], json!(3), "{waited}");
    let t = bridge.transport_mut();
    assert_eq!(
        t.host.game_frame,
        after_cancel,
        "the paused game ran {} frames for a cancelled step",
        t.host.game_frame - after_cancel
    );

    // The next step runs exactly its own frames.
    let stepped = bridge.route(&req(json!(4), "play.step", json!({ "frames": 5 })));
    assert_eq!(
        stepped["result"]["frame"].as_u64(),
        Some(after_cancel + 5),
        "{stepped}"
    );
    let waited = bridge.route(&req(
        json!(5),
        "play.wait_until",
        json!({ "condition": never(), "timeout_frames": 20 }),
    ));
    assert_eq!(waited["id"], json!(5), "{waited}");
    assert_eq!(bridge.transport_mut().host.game_frame, after_cancel + 5);
}

/// An authorized facade over the fixture and a frame builder for its calls.
fn authorized_facade(host: &mut Fixture, token: &BridgeToken) -> Facade {
    let mut facade = Facade::new();
    let authorize = serde_json::to_string(&ToPage::Authorize {
        protocol: BRIDGE_PROTOCOL.into(),
        token: token.expose().into(),
        origin: ORIGIN.into(),
        frame: "top".into(),
    })
    .expect("encode");
    assert!(matches!(
        facade.handle(host, &authorize),
        Answer::Now(FromPage::Authorized { .. })
    ));
    facade
}

fn call_frame(token: &BridgeToken, seq: u64, method: &str, params: Value) -> String {
    serde_json::to_string(&ToPage::Call {
        protocol: BRIDGE_PROTOCOL.into(),
        token: Some(token.expose().into()),
        seq,
        origin: ORIGIN.into(),
        frame: "top".into(),
        request: req(json!(seq), method, params),
        lease_ms: None,
    })
    .expect("encode")
}

fn cancel_frame(token: &BridgeToken, seq: u64) -> String {
    serde_json::to_string(&ToPage::Cancel {
        protocol: BRIDGE_PROTOCOL.into(),
        token: Some(token.expose().into()),
        seq,
    })
    .expect("encode")
}

/// Queued steps: two steps pending at once run one after the other; cancelling the
/// later one stops the game where the earlier one ends; cancelling the last stops it at once.
#[test]
fn queued_steps_share_one_budget() {
    use regia_web_bridge::devtools::in_process::SteppedHost;
    let mut host = Fixture::new();
    let token = BridgeToken::generate();
    let mut facade = authorized_facade(&mut host, &token);
    host.paused = true;
    let frame = |facade: &mut Facade, host: &mut Fixture, n: u64| {
        for _ in 0..n {
            host.run_frame();
            let now = host.page_frames as f64 * 16.0;
            facade.tick(host, now);
        }
    };
    assert!(matches!(
        facade.handle(
            &mut host,
            &call_frame(&token, 1, "play.step", json!({ "frames": 5 }))
        ),
        Answer::Later(1)
    ));
    assert!(matches!(
        facade.handle(
            &mut host,
            &call_frame(&token, 2, "play.step", json!({ "frames": 5 }))
        ),
        Answer::Later(2)
    ));
    frame(&mut facade, &mut host, 5);
    let done: Vec<_> = facade.take_completed();
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(done[0].seq, 1);
    assert_eq!(done[0].response["result"]["frame"].as_u64(), Some(5), "{done:?}");
    assert_eq!(facade.pending(), vec![2], "the second step runs after the first");
    frame(&mut facade, &mut host, 2);
    assert_eq!(host.game_frame, 7);
    facade.handle(&mut host, &cancel_frame(&token, 2));
    frame(&mut facade, &mut host, 20);
    assert_eq!(host.game_frame, 7, "a cancelled step ran on");

    // Two pending again; cancelling the later one leaves exactly the earlier one's frames.
    facade.handle(
        &mut host,
        &call_frame(&token, 3, "play.step", json!({ "frames": 4 })),
    );
    facade.handle(
        &mut host,
        &call_frame(&token, 4, "play.step", json!({ "frames": 50 })),
    );
    facade.handle(&mut host, &cancel_frame(&token, 4));
    frame(&mut facade, &mut host, 30);
    assert_eq!(host.game_frame, 11, "only the first step's 4 frames ran");
    let done = facade.take_completed();
    assert!(
        done.iter()
            .any(|r| r.seq == 3 && r.response["result"]["frame"] == json!(11)),
        "{done:?}"
    );
}

/// Deadline: the largest `play.step` the facade accepts finishes inside the adapter's
/// default deadline on a 60 Hz page and on a 30 Hz page.
#[test]
fn max_step_finishes_within_the_adapter_deadline() {
    for hz in [60.0, 30.0] {
        let mut fixture_transport = transport(Fixture::new());
        fixture_transport.frame_ms = 1000.0 / hz;
        let token = BridgeToken::generate();
        let mut bridge = WebBridge::attach(
            policy(&token, &[BridgePermission::Read, BridgePermission::Play]),
            fixture_transport,
        )
        .expect("attach");
        bridge.route(&req(json!(1), "play.pause", json!({})));
        let stepped = bridge.route(&req(json!(2), "play.step", json!({ "frames": 10_000 })));
        assert_eq!(
            stepped["result"]["frame"].as_u64(),
            Some(10_000),
            "{hz} Hz page: {stepped}"
        );
        assert_eq!(bridge.transport_mut().host.game_frame, 10_000);
    }
}

/// A wait with only `timeout_frames` is a frame budget; the page clock (here a slow
/// 20 Hz page, 20 s for 400 frames) does not end it.
#[test]
fn frame_budget_wait_ignores_the_page_clock() {
    let mut slow = transport(Fixture::new());
    slow.frame_ms = 50.0;
    let token = BridgeToken::generate();
    let mut bridge = WebBridge::attach(
        policy(&token, &[BridgePermission::Read, BridgePermission::Play]),
        slow,
    )
    .expect("attach");
    let start = bridge.transport_mut().host.score;
    let waited = bridge.route(&req(
        json!("w"),
        "play.wait_until",
        json!({ "condition": { "resource": { "name": "Score", "op": ">=", "value": start + 400 } }, "timeout_frames": 1000 }),
    ));
    assert_eq!(waited["result"]["satisfied"], json!(true), "{waited}");
    assert_eq!(waited["result"]["waited_frames"].as_u64(), Some(400), "{waited}");
}

/// How the stand-in page misbehaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Echo {
    /// The authorize evaluation throws the frame (the CDP transport's exception path).
    AttachThrows,
    /// Call evaluations throw the frame (the CDP transport's exception path).
    CallThrows,
    /// Call evaluations resolve a refusal whose message is the frame (the WebDriver script's path).
    CallRefusesWithFrame,
    /// Call evaluations resolve a reply whose result is the frame.
    CallReturnsFrame,
}

/// A page whose script replaced `window.regiaAgent.call` after the facade was authorized.
struct EchoingPage {
    inner: InProcessTransport<Fixture>,
    echo: Echo,
}

impl DevtoolsTransport for EchoingPage {
    fn kind(&self) -> &'static str {
        "echoing"
    }

    fn frame_url(&mut self, timeout: std::time::Duration) -> Result<String, BridgeError> {
        self.inner.frame_url(timeout)
    }

    fn evaluate_call(
        &mut self,
        frame_text: &str,
        timeout: std::time::Duration,
    ) -> Result<Option<String>, BridgeError> {
        let frame: Value = serde_json::from_str(frame_text).unwrap_or(Value::Null);
        let kind = frame["kind"].as_str().unwrap_or_default();
        match (self.echo, kind) {
            (Echo::AttachThrows, "authorize") | (Echo::CallThrows, "call") => Err(BridgeError::devtools(
                format!("the page threw: Error: {frame_text}"),
            )),
            (Echo::CallRefusesWithFrame, "call") => Ok(Some(
                json!({ "kind": "refused", "error": { "code": -32603, "message": format!("Error: {frame_text}"),
                    "data": { "code": "web_devtools_failed", "hint": "the page threw" } } })
                .to_string(),
            )),
            (Echo::CallReturnsFrame, "call") => {
                // The frame both as a value and as a key.
                let mut result = serde_json::Map::new();
                result.insert("echo".into(), Value::String(frame_text.into()));
                result.insert(frame_text.into(), json!(1));
                Ok(Some(
                    json!({ "kind": "reply", "seq": frame["seq"], "response": {
                        "jsonrpc": "2.0", "id": frame["request"]["id"], "result": result } })
                    .to_string(),
                ))
            }
            _ => self.inner.evaluate_call(frame_text, timeout),
        }
    }

    fn trusted_click(&mut self, x: f64, y: f64) -> Result<(), BridgeError> {
        self.inner.trusted_click(x, y)
    }
}

/// No answer, error or attach failure carries the run's token, whatever the page throws
/// or returns; the WebDriver script does not forward the page's exception text.
#[test]
fn page_exception_never_returns_the_token() {
    for echo in [
        Echo::AttachThrows,
        Echo::CallThrows,
        Echo::CallRefusesWithFrame,
        Echo::CallReturnsFrame,
    ] {
        let token = BridgeToken::generate();
        let secret = token.expose().to_string();
        let page = EchoingPage {
            inner: transport(Fixture::new()),
            echo,
        };
        let attached = WebBridge::attach(policy(&token, &[BridgePermission::Read]), page);
        let mut bridge = match attached {
            Ok(bridge) => bridge,
            Err(err) => {
                assert_eq!(echo, Echo::AttachThrows, "{err}");
                let text = format!(
                    "{err} {err:?} {}",
                    serde_json::to_string(&err).unwrap_or_default()
                );
                assert!(
                    !text.contains(&secret),
                    "{echo:?}: attach error carries the token: {text}"
                );
                continue;
            }
        };
        let response = bridge.route(&req(json!(1), "agent.hello", json!({})));
        let text = response.to_string();
        assert!(
            !text.contains(&secret),
            "{echo:?}: answer carries the token: {text}"
        );
        assert_eq!(response["id"], json!(1), "{echo:?}: {text}");
    }
    assert!(
        !regia_web_bridge::devtools::webdriver::ASYNC_CALL_SCRIPT.contains("String(e)"),
        "the WebDriver script forwards the page's exception text"
    );
}

/// A wait that runs out of budget answers the native result shape, not an error.
#[test]
fn wait_timeout_answers_the_native_result() {
    let mut bridge = attach(Fixture::new());
    bridge.route(&req(json!(1), "play.pause", json!({})));
    let response = bridge.route(&req(
        json!("t"),
        "play.wait_until",
        json!({ "condition": never(), "timeout_frames": 4 }),
    ));
    assert!(response.get("error").is_none(), "{response}");
    let result = &response["result"];
    assert_eq!(result["satisfied"], json!(false), "{response}");
    assert_eq!(result["waited_frames"].as_u64(), Some(4), "{response}");
    assert!(result.get("frame").is_some_and(Value::is_u64), "{response}");
    assert!(
        result.get("waited_ms").is_some_and(Value::is_number),
        "{response}"
    );
    assert!(result.get("last_error").is_some(), "{response}");
    assert_eq!(result["detail"]["want"].as_u64(), Some(999_999_999), "{response}");
}

/// The code a 65th pending call answers is in `ALL_CODES` and the book's error table.
#[test]
fn rate_limited_is_a_documented_code() {
    let mut host = Fixture::new();
    let token = BridgeToken::generate();
    let mut facade = authorized_facade(&mut host, &token);
    let mut refused = None;
    for seq in 1..=65u64 {
        let call = call_frame(
            &token,
            seq,
            "play.wait_until",
            json!({ "condition": never(), "timeout_frames": 1000 }),
        );
        assert!(matches!(facade.handle(&mut host, &call), Answer::Later(s) if s == seq));
        if let Some(reply) = facade.take_completed().pop() {
            refused = Some((seq, reply.response));
        }
    }
    let (seq, response) = refused.expect("the 65th call is refused");
    assert_eq!(seq, 65, "{response}");
    let rate_code = code(&response).expect("a data.code").to_string();
    assert!(
        ALL_CODES.contains(&rate_code.as_str()),
        "`{rate_code}` is not in ALL_CODES"
    );
    let book = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../book/agents/web-games.md"
    ))
    .expect("book page");
    for listed in ALL_CODES {
        assert!(
            book.contains(&format!("| `{listed}` |")),
            "`{listed}` is not in the book's error table"
        );
    }
}
