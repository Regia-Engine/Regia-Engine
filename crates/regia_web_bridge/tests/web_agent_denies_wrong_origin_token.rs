// SPDX-License-Identifier: MPL-2.0
//! `web_agent_denies_wrong_origin_token` (spec 141 W09): wrong or missing token, another origin or
//! frame, a remote listener or devtools endpoint and a missing method permission are all refused
//! with `web_bridge_denied` and a documented `data.reason`, on the native side and in the page.

mod common;

use std::net::TcpListener;

use common::{Fixture, ORIGIN, PAGE, code, policy, reason, req, transport};
use regia_web_bridge::devtools::cdp::{CdpTransport, PageSelector};
use regia_web_bridge::devtools::webdriver::WebDriverTransport;
use regia_web_bridge::devtools::{DevtoolsTransport, WebBridge};
use regia_web_bridge::facade::{Answer, Facade};
use regia_web_bridge::policy::{ensure_loopback, ensure_loopback_url};
use regia_web_bridge::wire::{BRIDGE_PROTOCOL, FromPage, ToPage};
use regia_web_bridge::{BridgePermission, BridgeToken, FrameSelector};
use serde_json::{Value, json};

fn frame(token: Option<&str>, origin: &str, frame: &str) -> String {
    serde_json::to_string(&ToPage::Call {
        protocol: BRIDGE_PROTOCOL.into(),
        token: token.map(str::to_string),
        seq: 1,
        origin: origin.into(),
        frame: frame.into(),
        request: req(json!(1), "agent.hello", json!({})),
        lease_ms: None,
    })
    .expect("encode")
}

fn authorize(token: &BridgeToken) -> String {
    authorize_at(token, ORIGIN, "top")
}

fn authorize_at(token: &BridgeToken, origin: &str, frame: &str) -> String {
    serde_json::to_string(&ToPage::Authorize {
        protocol: BRIDGE_PROTOCOL.into(),
        token: token.expose().into(),
        origin: origin.into(),
        frame: frame.into(),
    })
    .expect("encode")
}

fn refused_reason(answer: Answer) -> String {
    match answer {
        Answer::Now(FromPage::Refused { error }) => {
            assert_eq!(error.regia_code(), Some("web_bridge_denied"), "{error:?}");
            error.reason().unwrap_or_default().to_string()
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn web_agent_denies_wrong_origin_token() {
    // --- In the page: the facade refuses everything that is not this run's, here. ---
    let mut host = Fixture::new();
    let mut facade = Facade::new();
    let token = BridgeToken::generate();
    // Before authorization nothing is answered, even with a plausible token.
    assert_eq!(
        refused_reason(facade.handle(&mut host, &frame(Some(token.expose()), ORIGIN, "top"))),
        "not_authorized"
    );
    // An authorize aimed at another frame or origin is refused and binds nothing: the page stays
    // free for the run that targets it correctly.
    let stray = BridgeToken::generate();
    assert_eq!(
        refused_reason(facade.handle(&mut host, &authorize_at(&stray, ORIGIN, "name:ads"))),
        "frame_mismatch"
    );
    assert_eq!(
        refused_reason(facade.handle(&mut host, &authorize_at(&stray, "http://127.0.0.1:9999", "top"))),
        "origin_not_allowed"
    );
    assert!(matches!(
        facade.handle(&mut host, &authorize(&token)),
        Answer::Now(FromPage::Authorized { .. })
    ));
    // A second run cannot take over a bound page.
    let other = BridgeToken::generate();
    assert_eq!(
        refused_reason(facade.handle(&mut host, &authorize(&other))),
        "token_already_set"
    );
    assert_eq!(
        refused_reason(facade.handle(&mut host, &frame(None, ORIGIN, "top"))),
        "token_missing"
    );
    assert_eq!(
        refused_reason(facade.handle(&mut host, &frame(Some(other.expose()), ORIGIN, "top"))),
        "token_mismatch"
    );
    assert_eq!(
        refused_reason(facade.handle(
            &mut host,
            &frame(Some(token.expose()), "http://127.0.0.1:9999", "top")
        )),
        "origin_not_allowed"
    );
    assert_eq!(
        refused_reason(facade.handle(&mut host, &frame(Some(token.expose()), ORIGIN, "name:ads"))),
        "frame_mismatch"
    );
    // The right token, origin and frame works.
    assert!(matches!(
        facade.handle(&mut host, &frame(Some(token.expose()), ORIGIN, "top")),
        Answer::Later(1)
    ));
    let replies = facade.take_completed();
    assert_eq!(replies.len(), 1);
    assert!(replies[0].response.get("result").is_some());

    // --- Native side: attach refuses a page off the allowlist or a facade in another frame. ---
    let mut t = transport(Fixture::new());
    t.url = "http://127.0.0.1:8081/index.html".into();
    let err = WebBridge::attach(policy(&token, &[BridgePermission::Read]), t).expect_err("other origin");
    assert_eq!(
        (err.regia_code(), err.reason()),
        (Some("web_bridge_denied"), Some("origin_not_allowed"))
    );

    let mut sub = Fixture::new();
    sub.frame_label = "name:game".into();
    let err = WebBridge::attach(policy(&token, &[BridgePermission::Read]), transport(sub))
        .expect_err("other frame");
    assert_eq!(err.reason(), Some("frame_mismatch"));

    // --- Permission: a read-only bridge cannot drive the game; unbridged methods are refused. ---
    let mut bridge = WebBridge::attach(
        policy(&token, &[BridgePermission::Read]),
        transport(Fixture::new()),
    )
    .expect("attach");
    let r = bridge.route(&req(json!("p"), "play.step", json!({})));
    assert_eq!(
        (code(&r), reason(&r)),
        (Some("web_bridge_denied"), Some("permission")),
        "{r}"
    );
    assert_eq!(r["id"], json!("p"));
    assert_eq!(r["error"]["data"]["permission"], json!("play"));
    for method in [
        "scene.spawn",
        "editor.save_level",
        "plugin.enable",
        "review.accept",
    ] {
        let r = bridge.route(&req(json!(1), method, json!({})));
        assert_eq!(reason(&r), Some("method_not_bridged"), "{method}: {r}");
    }
    // Read methods still work.
    let ok = bridge.route(&req(json!(2), "agent.hello", json!({})));
    assert!(ok.get("result").is_some(), "{ok}");

    // --- Navigation: the page moved to another origin after attach. ---
    bridge.transport_mut().url = "https://evil.test/".into();
    let r = bridge.route(&req(json!(3), "agent.hello", json!({})));
    assert_eq!(reason(&r), Some("origin_not_allowed"), "{r}");
    // Even to another allowlisted-looking path on another port.
    bridge.transport_mut().url = "http://127.0.0.1:8081/".into();
    assert_eq!(
        reason(&bridge.route(&req(json!(4), "agent.hello", json!({})))),
        Some("origin_not_allowed")
    );
    bridge.transport_mut().url = PAGE.into();
    assert!(
        bridge
            .route(&req(json!(5), "agent.hello", json!({})))
            .get("result")
            .is_some()
    );

    // --- Remote listeners and endpoints are refused before any connection. ---
    assert_eq!(
        ensure_loopback(&"0.0.0.0:7000".parse().expect("addr"))
            .expect_err("any")
            .reason(),
        Some("not_loopback")
    );
    assert_eq!(
        ensure_loopback(&"192.0.2.75:7000".parse().expect("addr"))
            .expect_err("lan")
            .reason(),
        Some("not_loopback")
    );
    let local = TcpListener::bind("127.0.0.1:0").expect("bind");
    assert!(ensure_loopback(&local.local_addr().expect("addr")).is_ok());
    let err = CdpTransport::connect(
        "http://192.0.2.75:9222",
        &PageSelector::Url(PAGE.into()),
        &FrameSelector::Top,
    )
    .expect_err("remote cdp");
    assert_eq!(err.reason(), Some("not_loopback"));
    let err = CdpTransport::connect_ws("ws://10.0.0.5:9222/devtools/page/X", &FrameSelector::Top)
        .expect_err("remote ws");
    assert_eq!(err.reason(), Some("not_loopback"));
    let err = WebDriverTransport::attach("http://192.0.2.75:4444", "s", &FrameSelector::Top)
        .expect_err("remote webdriver");
    assert_eq!(err.reason(), Some("not_loopback"));
    assert!(ensure_loopback_url("http://localhost.evil.test:9222").is_err());
}

#[test]
fn a_page_without_the_bridge_answers_nothing_useful() {
    // A shipping page has no facade: the CDP/WebDriver call expression rejects instead of hanging.
    let expr = regia_web_bridge::devtools::cdp::call_expression("{}");
    assert!(expr.contains("typeof window.regiaAgent"));
    assert!(regia_web_bridge::devtools::webdriver::ASYNC_CALL_SCRIPT.contains("no Regia development bridge"));
    // The facade never learns the token from anything but an authorize frame.
    let mut host = Fixture::new();
    let mut facade = Facade::new();
    let call: Value = serde_json::from_str(&frame(Some(&"a".repeat(64)), ORIGIN, "top")).expect("json");
    assert_eq!(call["kind"], "call");
    assert_eq!(
        refused_reason(facade.handle(&mut host, &call.to_string())),
        "not_authorized"
    );
    assert!(!facade.is_authorized());
    let _ = transport(Fixture::new()).frame_url(std::time::Duration::from_secs(1));
}
