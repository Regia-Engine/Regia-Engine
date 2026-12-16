// SPDX-License-Identifier: MPL-2.0
//! Deadlines and cancellation of bridged calls (ADR-12304): a cancelled step releases the steps
//! queued behind it, a `play.step` `timeout_ms` is the caller's deadline (not the wait cap), a
//! caller's own deadline caps the adapter's (`WebBridge::route_within`), and a call the transport
//! failed after the page accepted it is dropped in the page.
//!
//! The caller's deadline bounds the whole call (ADR-12382): the page-URL check, the call and its
//! cancel. A cancel that cannot reach the page marks the bridge lost, and the call's lease ends it
//! in the page by the same deadline.
//!
//! The in-process transport runs fixed page frames (no wall clock): a deadline becomes a frame
//! count at the transport's page rate.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Fixture, ORIGIN, code, policy, req, transport};
use regia_web_bridge::devtools::in_process::{InProcessTransport, SteppedHost};
use regia_web_bridge::devtools::{
    CANCEL_TIMEOUT, DEFAULT_TIMEOUT, DevtoolsTransport, NOT_SENT_KEY, WebBridge, call_deadline, mark_not_sent,
};
use regia_web_bridge::error::BridgeError;
use regia_web_bridge::facade::{Answer, Facade};
use regia_web_bridge::wire::{BRIDGE_PROTOCOL, ToPage};
use regia_web_bridge::{BridgePermission, BridgeToken};
use serde_json::{Value, json};

fn play_policy(token: &BridgeToken) -> regia_web_bridge::BridgePolicy {
    policy(token, &[BridgePermission::Read, BridgePermission::Play])
}

fn authorized_facade(host: &mut Fixture, token: &BridgeToken) -> Facade {
    let mut facade = Facade::new();
    let authorize = serde_json::to_string(&ToPage::Authorize {
        protocol: BRIDGE_PROTOCOL.into(),
        token: token.expose().into(),
        origin: ORIGIN.into(),
        frame: "top".into(),
    })
    .expect("encode");
    facade.handle(host, &authorize);
    assert!(facade.is_authorized());
    facade
}

fn step(facade: &mut Facade, host: &mut Fixture, token: &BridgeToken, seq: u64, frames: u64) {
    let frame = serde_json::to_string(&ToPage::Call {
        protocol: BRIDGE_PROTOCOL.into(),
        token: Some(token.expose().into()),
        seq,
        origin: ORIGIN.into(),
        frame: "top".into(),
        request: req(json!(seq), "play.step", json!({ "frames": frames })),
        lease_ms: None,
    })
    .expect("encode");
    assert!(matches!(facade.handle(host, &frame), Answer::Later(s) if s == seq));
}

fn cancel(facade: &mut Facade, host: &mut Fixture, token: &BridgeToken, seq: u64) {
    let frame = serde_json::to_string(&ToPage::Cancel {
        protocol: BRIDGE_PROTOCOL.into(),
        token: Some(token.expose().into()),
        seq,
    })
    .expect("encode");
    facade.handle(host, &frame);
}

/// Runs `n` page frames; returns the game frame each completed step answered with, by seq.
fn run(facade: &mut Facade, host: &mut Fixture, n: u64) -> Vec<(u64, Value)> {
    let mut done = Vec::new();
    for _ in 0..n {
        host.run_frame();
        let now_ms = host.page_frames as f64 * 16.0;
        facade.tick(host, now_ms);
        for reply in facade.take_completed() {
            done.push((reply.seq, reply.response["result"]["frame"].clone()));
        }
    }
    done
}

/// A cancelled step no longer holds up the steps queued behind it: they end as if it had never
/// been sent, and no game frame runs for the cancelled step's share.
#[test]
fn cancelled_step_releases_the_steps_queued_behind_it() {
    let token = BridgeToken::generate();
    let mut host = Fixture::new();
    host.paused = true;
    let mut facade = authorized_facade(&mut host, &token);

    // Cancelled before it ran a frame: the step behind it runs only its own 3 frames.
    step(&mut facade, &mut host, &token, 1, 5);
    step(&mut facade, &mut host, &token, 2, 3);
    cancel(&mut facade, &mut host, &token, 1);
    facade.take_completed();
    assert_eq!(
        host.steps_left, 3,
        "the host's budget is the remaining step's frames"
    );
    let done = run(&mut facade, &mut host, 20);
    assert_eq!(done, vec![(2, json!(3))], "step 2 ends 3 frames on");
    assert_eq!(host.game_frame, 3);

    // A step in the middle of three, cancelled while the first is running: the first keeps its
    // end, the third ends the cancelled step's frames sooner.
    step(&mut facade, &mut host, &token, 3, 5); // frames 3..8
    step(&mut facade, &mut host, &token, 4, 4); // would be 8..12
    step(&mut facade, &mut host, &token, 5, 2); // would be 12..14
    run(&mut facade, &mut host, 2);
    assert_eq!(host.game_frame, 5);
    cancel(&mut facade, &mut host, &token, 4);
    facade.take_completed();
    let done = run(&mut facade, &mut host, 30);
    assert_eq!(done, vec![(3, json!(8)), (5, json!(10))], "{done:?}");
    assert_eq!(host.game_frame, 10, "no frame ran for the cancelled step");
}

/// `play.step`'s `timeout_ms` is the caller's deadline: a step that needs longer than the
/// `play.wait_until` cap (120 s) gets it: 10000 frames on a 60 Hz page take 167 s, so a 125 s
/// deadline would cancel the documented maximum whatever `timeout_ms` the caller sent.
#[test]
fn step_timeout_ms_is_not_capped_at_the_wait_limit() {
    let step = req(
        json!(1),
        "play.step",
        json!({ "frames": 10_000, "timeout_ms": 400_000 }),
    );
    assert_eq!(call_deadline(&step), Duration::from_secs(405));
    // A wait's page-clock budget ends at 120 s, so its deadline stays 125 s.
    let wait = req(
        json!(2),
        "play.wait_until",
        json!({ "condition": {}, "timeout_ms": 400_000 }),
    );
    assert_eq!(call_deadline(&wait), Duration::from_secs(125));

    let token = BridgeToken::generate();
    let mut bridge = WebBridge::attach(play_policy(&token), transport(Fixture::new())).expect("attach");
    bridge.route(&req(json!(0), "play.pause", json!({})));
    let stepped = bridge.route(&step);
    assert_eq!(stepped["result"]["frame"].as_u64(), Some(10_000), "{stepped}");
}

/// Records the timeout of every call and cancel frame, then lets the in-process page answer it.
struct Recording {
    inner: InProcessTransport<Fixture>,
    call_timeouts: Arc<Mutex<Vec<Duration>>>,
    cancel_timeouts: Vec<Duration>,
    /// When each call or cancel evaluation must have ended: its start plus its timeout.
    ends: Vec<Instant>,
}

impl DevtoolsTransport for Recording {
    fn kind(&self) -> &'static str {
        "recording"
    }

    fn frame_url(&mut self, timeout: Duration) -> Result<String, BridgeError> {
        self.inner.frame_url(timeout)
    }

    fn evaluate_call(&mut self, frame_text: &str, timeout: Duration) -> Result<Option<String>, BridgeError> {
        let frame: Value = serde_json::from_str(frame_text).unwrap_or(Value::Null);
        if frame["kind"] == "call" {
            self.call_timeouts.lock().expect("lock").push(timeout);
        }
        if frame["kind"] == "cancel" {
            self.cancel_timeouts.push(timeout);
        }
        self.ends.push(Instant::now() + timeout);
        self.inner.evaluate_call(frame_text, timeout)
    }

    fn trusted_click(&mut self, x: f64, y: f64) -> Result<(), BridgeError> {
        self.inner.trusted_click(x, y)
    }
}

/// `route_within` waits for the page, and then for the cancel frame, no longer than the caller's
/// own deadline altogether, and a caller with no time left gets `web_request_cancelled` without
/// the call reaching the page.
#[test]
fn route_within_caps_the_page_wait_at_the_callers_deadline() {
    let token = BridgeToken::generate();
    let call_timeouts = Arc::new(Mutex::new(Vec::new()));
    let page = Recording {
        inner: transport(Fixture::new()),
        call_timeouts: call_timeouts.clone(),
        cancel_timeouts: Vec::new(),
        ends: Vec::new(),
    };
    let mut bridge = WebBridge::attach(play_policy(&token), page).expect("attach");
    bridge.route(&req(json!(0), "play.pause", json!({})));
    call_timeouts.lock().expect("lock").clear();
    bridge.transport_mut().ends.clear();

    // 10000 frames alone would get 338 s; the caller waits 3 s (180 page frames at 60 Hz). The
    // call gets the 3 s less what is kept back for its cancel (a quarter), and the cancel gets
    // what is left: each must end by the caller's deadline, which is no later than `limit` after
    // `route_within` returned.
    let limit = Duration::from_secs(3);
    let capped = bridge.route_within(&req(json!(1), "play.step", json!({ "frames": 10_000 })), limit);
    let returned = Instant::now();
    assert_eq!(code(&capped), Some("web_request_cancelled"), "{capped}");
    let calls = call_timeouts.lock().expect("lock").clone();
    let page = bridge.transport_mut();
    let cancels = std::mem::take(&mut page.cancel_timeouts);
    let ends = std::mem::take(&mut page.ends);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert!(
        !calls[0].is_zero() && calls[0] <= limit * 3 / 4,
        "the call waited {:?} of the caller's {limit:?}: nothing was kept for the cancel",
        calls[0]
    );
    assert!(cancels[0] <= CANCEL_TIMEOUT, "{cancels:?}");
    assert!(
        ends.iter().all(|end| *end <= returned + limit),
        "an evaluation could run past the caller's deadline: call {calls:?}, cancel {cancels:?}"
    );
    assert!(!bridge.is_lost());
    let host = &bridge.transport_mut().inner.host;
    assert_eq!(host.steps_left, 0, "the cancelled step stopped counting");
    let frame_after = host.game_frame;
    assert!(frame_after < 10_000, "{frame_after}");

    // No time left: the page never sees the call.
    call_timeouts.lock().expect("lock").clear();
    let late = bridge.route_within(
        &req(json!(2), "play.step", json!({ "frames": 1 })),
        Duration::ZERO,
    );
    assert_eq!(code(&late), Some("web_request_cancelled"), "{late}");
    assert_eq!(late["id"], json!(2), "{late}");
    assert!(
        call_timeouts.lock().expect("lock").is_empty(),
        "the call reached the page"
    );
    assert!(bridge.transport_mut().inner.facade.pending().is_empty());
    assert_eq!(bridge.transport_mut().inner.host.game_frame, frame_after);
}

/// A transport whose devtools connection fails right after the page accepted a call (a dropped
/// socket, an HTTP read timeout): the call is pending in the page, the adapter gets an error.
struct DropsAfterAccept {
    inner: InProcessTransport<Fixture>,
    drop_next_call: bool,
}

impl DevtoolsTransport for DropsAfterAccept {
    fn kind(&self) -> &'static str {
        "drops_after_accept"
    }

    fn frame_url(&mut self, timeout: Duration) -> Result<String, BridgeError> {
        self.inner.frame_url(timeout)
    }

    fn evaluate_call(&mut self, frame_text: &str, timeout: Duration) -> Result<Option<String>, BridgeError> {
        let frame: Value = serde_json::from_str(frame_text).unwrap_or(Value::Null);
        if frame["kind"] == "call" && std::mem::take(&mut self.drop_next_call) {
            let inner = &mut self.inner;
            assert!(matches!(
                inner.facade.handle(&mut inner.host, frame_text),
                Answer::Later(_)
            ));
            return Err(BridgeError::devtools("devtools socket: connection reset"));
        }
        self.inner.evaluate_call(frame_text, timeout)
    }

    fn trusted_click(&mut self, x: f64, y: f64) -> Result<(), BridgeError> {
        self.inner.trusted_click(x, y)
    }
}

/// A call the transport failed after the page accepted it is cancelled in the page: a paused game
/// runs no frame for a step whose caller got an error.
#[test]
fn transport_failure_after_accept_drops_the_call_in_the_page() {
    let token = BridgeToken::generate();
    let page = DropsAfterAccept {
        inner: transport(Fixture::new()),
        drop_next_call: false,
    };
    let mut bridge = WebBridge::attach(play_policy(&token), page).expect("attach");
    bridge.route(&req(json!(0), "play.pause", json!({})));
    bridge.transport_mut().drop_next_call = true;
    let failed = bridge.route(&req(json!(1), "play.step", json!({ "frames": 1000 })));
    assert_eq!(code(&failed), Some("web_devtools_failed"), "{failed}");
    assert!(
        bridge.transport_mut().inner.facade.pending().is_empty(),
        "the page still holds the failed step"
    );
    // 50 more page frames with nothing pending: the paused game stays put.
    let waited = bridge.route(&req(
        json!(2),
        "play.wait_until",
        json!({ "condition": { "resource": { "name": "Score", "op": "==", "value": 999_999u64 } }, "timeout_frames": 50 }),
    ));
    assert_eq!(waited["result"]["satisfied"], json!(false), "{waited}");
    assert_eq!(bridge.transport_mut().inner.host.game_frame, 0);
}

/// The devtools link dies right after the page accepted a call: the call's evaluation and every
/// cancel frame after it fail (a CDP socket that dropped, a WebDriver server that went away). The
/// page keeps running frames on its own.
struct DeadAfterAccept {
    inner: InProcessTransport<Fixture>,
    dead: bool,
    /// Frames sent after the link died, by kind.
    sent_dead: Vec<String>,
    cancel_timeouts: Vec<Duration>,
}

impl DevtoolsTransport for DeadAfterAccept {
    fn kind(&self) -> &'static str {
        "dead_after_accept"
    }

    fn frame_url(&mut self, timeout: Duration) -> Result<String, BridgeError> {
        if self.dead {
            return Err(BridgeError::devtools("devtools socket: closed"));
        }
        self.inner.frame_url(timeout)
    }

    fn evaluate_call(&mut self, frame_text: &str, timeout: Duration) -> Result<Option<String>, BridgeError> {
        let frame: Value = serde_json::from_str(frame_text).unwrap_or(Value::Null);
        let kind = frame["kind"].as_str().unwrap_or_default().to_string();
        if kind == "cancel" {
            self.cancel_timeouts.push(timeout);
        }
        if self.dead {
            self.sent_dead.push(kind);
            return Err(BridgeError::devtools("devtools socket: closed"));
        }
        if kind == "call" && frame["request"]["method"] == "play.step" {
            let inner = &mut self.inner;
            assert!(matches!(
                inner.facade.handle(&mut inner.host, frame_text),
                Answer::Later(_)
            ));
            self.dead = true;
            return Err(BridgeError::devtools("devtools socket: connection reset"));
        }
        self.inner.evaluate_call(frame_text, timeout)
    }

    fn trusted_click(&mut self, x: f64, y: f64) -> Result<(), BridgeError> {
        self.inner.trusted_click(x, y)
    }
}

/// A cancel frame that cannot reach the page does not leave the step counting: the bridge is lost
/// (the caller is told, and no later call touches the dead link), every cancel attempt stays inside
/// the caller's deadline, and the call's lease ends the step in the page by that deadline
/// (180 page frames at 60 Hz for a 3 s caller), however long the page then runs on its own.
#[test]
fn an_unreachable_cancel_loses_the_bridge_and_the_lease_ends_the_step() {
    let token = BridgeToken::generate();
    let page = DeadAfterAccept {
        inner: transport(Fixture::new()),
        dead: false,
        sent_dead: Vec::new(),
        cancel_timeouts: Vec::new(),
    };
    let mut bridge = WebBridge::attach(play_policy(&token), page).expect("attach");
    bridge.route(&req(json!(0), "play.pause", json!({})));

    let limit = Duration::from_secs(3);
    let failed = bridge.route_within(&req(json!(1), "play.step", json!({ "frames": 10_000 })), limit);
    assert_eq!(code(&failed), Some("web_devtools_failed"), "{failed}");
    assert_eq!(failed["error"]["data"]["bridge_lost"], json!(true), "{failed}");
    assert!(bridge.is_lost());
    let page = bridge.transport_mut();
    assert_eq!(page.sent_dead, vec!["cancel", "cancel"], "two cancel attempts");
    assert!(
        page.cancel_timeouts
            .iter()
            .all(|t| *t <= limit && *t <= CANCEL_TIMEOUT),
        "{:?}",
        page.cancel_timeouts
    );
    assert_eq!(page.inner.facade.pending().len(), 1, "the page holds the step");

    // The page runs on with no devtools link: the lease drops the step by the caller's deadline.
    page.inner.run_frames(1_000);
    let host = &page.inner.host;
    assert!(
        host.game_frame <= 181,
        "the step ran {} frames past a 3 s lease",
        host.game_frame
    );
    assert_eq!(host.steps_left, 0, "the step still counts");
    assert!(page.inner.facade.pending().is_empty());
    let dropped = page.inner.late_replies();
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    assert_eq!(
        dropped[0].response["error"]["data"]["code"],
        json!("web_request_cancelled"),
        "{dropped:?}"
    );

    // A lost bridge answers at once and sends nothing more.
    page.sent_dead.clear();
    let after = bridge.route(&req(json!(2), "play.step", json!({ "frames": 1 })));
    assert_eq!(code(&after), Some("web_devtools_failed"), "{after}");
    assert_eq!(after["error"]["data"]["bridge_lost"], json!(true), "{after}");
    assert!(
        bridge.transport_mut().sent_dead.is_empty(),
        "the lost bridge sent a frame"
    );
}

/// A page-URL check whose devtools command hangs: it records the timeout it was given and, when
/// stalled, takes all of it before it fails (as a transport that honours its timeout does).
struct SlowFrameUrl {
    inner: InProcessTransport<Fixture>,
    stall: bool,
    url_timeouts: Vec<Duration>,
    sent: Vec<String>,
    /// `lease_ms` of every call frame.
    leases: Vec<Option<f64>>,
}

impl DevtoolsTransport for SlowFrameUrl {
    fn kind(&self) -> &'static str {
        "slow_frame_url"
    }

    fn frame_url(&mut self, timeout: Duration) -> Result<String, BridgeError> {
        self.url_timeouts.push(timeout);
        if self.stall {
            // The simulated hang: the transport's own timeout ends it.
            std::thread::sleep(timeout);
            return Err(BridgeError::devtools("Page.getFrameTree: timed out"));
        }
        self.inner.frame_url(timeout)
    }

    fn evaluate_call(&mut self, frame_text: &str, timeout: Duration) -> Result<Option<String>, BridgeError> {
        let frame: Value = serde_json::from_str(frame_text).unwrap_or(Value::Null);
        self.sent
            .push(frame["kind"].as_str().unwrap_or_default().to_string());
        if frame["kind"] == "call" {
            self.leases.push(frame["lease_ms"].as_f64());
        }
        self.inner.evaluate_call(frame_text, timeout)
    }

    fn trusted_click(&mut self, x: f64, y: f64) -> Result<(), BridgeError> {
        self.inner.trusted_click(x, y)
    }
}

/// The page-URL check runs inside the caller's deadline: a caller with no time left is refused
/// before it, the check gets no more than the time left, and a check that hangs for all of it
/// ends the call unsent (`web_request_cancelled`), not past the deadline.
#[test]
fn the_page_url_check_runs_inside_the_callers_deadline() {
    let token = BridgeToken::generate();
    let page = SlowFrameUrl {
        inner: transport(Fixture::new()),
        stall: false,
        url_timeouts: Vec::new(),
        sent: Vec::new(),
        leases: Vec::new(),
    };
    let mut bridge = WebBridge::attach(play_policy(&token), page).expect("attach");
    bridge.route(&req(json!(0), "play.pause", json!({})));
    let page = bridge.transport_mut();
    page.url_timeouts.clear();
    page.sent.clear();

    // No time left: the page is not asked for its URL either.
    let late = bridge.route_within(
        &req(json!(1), "play.step", json!({ "frames": 1 })),
        Duration::ZERO,
    );
    assert_eq!(code(&late), Some("web_request_cancelled"), "{late}");
    let page = bridge.transport_mut();
    assert!(page.url_timeouts.is_empty(), "{:?}", page.url_timeouts);
    assert!(page.sent.is_empty(), "{:?}", page.sent);

    // Time left: the check gets no more than it.
    let limit = Duration::from_secs(3);
    let stepped = bridge.route_within(&req(json!(2), "play.step", json!({ "frames": 1 })), limit);
    assert_eq!(stepped["result"]["frame"], json!(1), "{stepped}");
    let page = bridge.transport_mut();
    assert_eq!(page.url_timeouts.len(), 1);
    assert!(page.url_timeouts[0] <= limit, "{:?}", page.url_timeouts);
    page.url_timeouts.clear();
    page.sent.clear();

    // A check that hangs for the whole of a short deadline: the call is never sent.
    page.stall = true;
    let short = Duration::from_millis(50);
    let stalled = bridge.route_within(&req(json!(3), "play.step", json!({ "frames": 1 })), short);
    assert_eq!(code(&stalled), Some("web_request_cancelled"), "{stalled}");
    let page = bridge.transport_mut();
    assert_eq!(page.url_timeouts.len(), 1);
    assert!(page.url_timeouts[0] <= short, "{:?}", page.url_timeouts);
    assert!(page.sent.is_empty(), "the call was sent: {:?}", page.sent);
    assert_eq!(page.inner.host.game_frame, 1);
    assert!(!bridge.is_lost());
}

/// Every call carries a page lease that covers the call and its cancel: inside a caller's
/// deadline, no longer than it; with no caller deadline, the adapter's own deadline plus
/// [`CANCEL_TIMEOUT`]. The page-URL check of an unbounded route still has a finite timeout.
#[test]
fn a_call_carries_a_lease_covering_its_call_and_cancel() {
    let token = BridgeToken::generate();
    let page = SlowFrameUrl {
        inner: transport(Fixture::new()),
        stall: false,
        url_timeouts: Vec::new(),
        sent: Vec::new(),
        leases: Vec::new(),
    };
    let mut bridge = WebBridge::attach(play_policy(&token), page).expect("attach");
    bridge.route(&req(json!(0), "play.pause", json!({})));
    let page = bridge.transport_mut();
    assert!(
        page.url_timeouts.iter().all(|t| *t <= DEFAULT_TIMEOUT),
        "{:?}",
        page.url_timeouts
    );
    page.leases.clear();

    let step = req(json!(1), "play.step", json!({ "frames": 1 }));
    bridge.route(&step);
    let unbounded = (call_deadline(&step) + CANCEL_TIMEOUT).as_secs_f64() * 1000.0;
    assert_eq!(bridge.transport_mut().leases, vec![Some(unbounded)]);
    bridge.transport_mut().leases.clear();

    let limit = Duration::from_secs(3);
    bridge.route_within(&req(json!(2), "play.step", json!({ "frames": 1 })), limit);
    let leases = std::mem::take(&mut bridge.transport_mut().leases);
    assert_eq!(leases.len(), 1);
    let lease = leases[0].expect("a lease");
    assert!(lease > 0.0 && lease <= limit.as_secs_f64() * 1000.0, "{lease} ms");
}

/// A transport that fails a `play.step` call before sending it (no time left for the frame, a
/// failed setup command) and marks the error so; it records every frame kind it did send.
struct FailsUnsent {
    inner: InProcessTransport<Fixture>,
    sent: Vec<String>,
}

impl DevtoolsTransport for FailsUnsent {
    fn kind(&self) -> &'static str {
        "fails_unsent"
    }

    fn frame_url(&mut self, timeout: Duration) -> Result<String, BridgeError> {
        self.inner.frame_url(timeout)
    }

    fn evaluate_call(&mut self, frame_text: &str, timeout: Duration) -> Result<Option<String>, BridgeError> {
        let frame: Value = serde_json::from_str(frame_text).unwrap_or(Value::Null);
        if frame["kind"] == "call" && frame["request"]["method"] == "play.step" {
            return Err(mark_not_sent(BridgeError::devtools(
                "WebDriver /timeouts: connection refused",
            )));
        }
        self.sent
            .push(frame["kind"].as_str().unwrap_or_default().to_string());
        self.inner.evaluate_call(frame_text, timeout)
    }

    fn trusted_click(&mut self, x: f64, y: f64) -> Result<(), BridgeError> {
        self.inner.trusted_click(x, y)
    }
}

/// A call the transport failed before sending gets no cancel frame (the page never had it): the
/// caller gets the transport's error without the internal mark, or `web_request_cancelled` when
/// the deadline has passed, and the bridge stays up.
#[test]
fn a_call_that_was_not_sent_gets_no_cancel() {
    let token = BridgeToken::generate();
    let page = FailsUnsent {
        inner: transport(Fixture::new()),
        sent: Vec::new(),
    };
    let mut bridge = WebBridge::attach(play_policy(&token), page).expect("attach");
    bridge.route(&req(json!(0), "play.pause", json!({})));
    bridge.transport_mut().sent.clear();

    let failed = bridge.route_within(
        &req(json!(1), "play.step", json!({ "frames": 1 })),
        Duration::from_secs(3),
    );
    assert_eq!(code(&failed), Some("web_devtools_failed"), "{failed}");
    assert_eq!(failed["error"]["data"].get(NOT_SENT_KEY), None, "{failed}");
    assert_eq!(failed["error"]["data"].get("bridge_lost"), None, "{failed}");
    assert!(
        bridge.transport_mut().sent.is_empty(),
        "a cancel was sent: {:?}",
        bridge.transport_mut().sent
    );
    assert!(!bridge.is_lost());
}

fn call_with_lease(facade: &mut Facade, host: &mut Fixture, token: &BridgeToken, seq: u64, request: Value) {
    let frame = serde_json::to_string(&ToPage::Call {
        protocol: BRIDGE_PROTOCOL.into(),
        token: Some(token.expose().into()),
        seq,
        origin: ORIGIN.into(),
        frame: "top".into(),
        request,
        lease_ms: Some(25_000.0),
    })
    .expect("encode");
    assert!(matches!(facade.handle(host, &frame), Answer::Later(s) if s == seq));
}

/// A call that reaches a page whose last frame is old (a hidden or throttled tab) has its lease and
/// its `play.wait_until` budget counted from the first frame after it arrived, not from that old
/// frame: a 25 s lease and a 5 s wait both run in full on the page clock.
#[test]
fn leases_and_waits_start_at_the_first_frame_after_the_call() {
    let token = BridgeToken::generate();
    let mut host = Fixture::new();
    host.paused = true;
    let mut facade = authorized_facade(&mut host, &token);
    facade.tick(&mut host, 0.0);

    // Arrive while the page draws no frame; the next frame comes 26 s after the last one.
    call_with_lease(
        &mut facade,
        &mut host,
        &token,
        1,
        req(json!(1), "play.step", json!({ "frames": 10 })),
    );
    let never = json!({ "resource": { "name": "Score", "op": "==", "value": 999 } });
    call_with_lease(
        &mut facade,
        &mut host,
        &token,
        2,
        req(
            json!(2),
            "play.wait_until",
            json!({ "condition": never, "timeout_ms": 5_000 }),
        ),
    );
    facade.tick(&mut host, 26_000.0);
    assert!(
        facade.take_completed().is_empty(),
        "a call ended on its first frame"
    );
    assert_eq!(facade.pending(), vec![1, 2]);

    // The wait ends 5 s of page clock after its first frame; the step's lease 25 s after.
    facade.tick(&mut host, 31_000.0);
    let done = facade.take_completed();
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(done[0].seq, 2);
    assert_eq!(done[0].response["result"]["satisfied"], json!(false), "{done:?}");
    assert_eq!(
        done[0].response["result"]["waited_ms"],
        json!(5_000.0),
        "{done:?}"
    );
    facade.tick(&mut host, 50_999.0);
    assert!(facade.take_completed().is_empty());
    facade.tick(&mut host, 51_000.0);
    let done = facade.take_completed();
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(done[0].seq, 1);
    assert_eq!(
        done[0].response["error"]["data"]["code"],
        json!("web_request_cancelled"),
        "{done:?}"
    );
}
