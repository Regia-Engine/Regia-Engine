// SPDX-License-Identifier: MPL-2.0
//! The agent endpoint never lets a browser page work for a caller that has gone (ADR-12304): the
//! connection answers `F0006` once a request's deadline (`params.timeout_ms` plus 5 s, or 30 s)
//! passes, so `regia_agent::web_bridge` cancels the call in the page before that, counting from
//! when the request arrived.
//!
//! The page is the in-process transport with a fixed 60 Hz page clock, so the adapter's deadline
//! becomes a page-frame count and no test depends on wall-clock speed.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regia_agent::client::{Client, ClientError};
use regia_agent::protocol::{Request, Response};
use regia_agent::server::Inbound;
use regia_agent::web_bridge::bridge::devtools::in_process::{InProcessTransport, SteppedHost};
use regia_agent::web_bridge::bridge::devtools::{DevtoolsTransport, WebBridge};
use regia_agent::web_bridge::bridge::error::BridgeError;
use regia_agent::web_bridge::bridge::facade::{
    CaptureRequest, CaptureTicket, CapturedImage, ConditionResult, WebGameHost,
};
use regia_agent::web_bridge::bridge::status::{
    LifecycleStatus, NetworkStatus, PackageStatus, StorageStatus, WebCapabilities,
};
use regia_agent::web_bridge::bridge::{
    BridgePermission, BridgePolicy, BridgeToken, FrameSelector, OriginAllowlist,
};
use serde_json::{Value, json};

/// What the test reads back from the page while the serve thread owns it.
#[derive(Default)]
struct PageState {
    frame: u64,
    paused: bool,
    steps: u64,
}

#[derive(Clone, Default)]
struct Page(Arc<Mutex<PageState>>);

impl Page {
    fn state(&self) -> std::sync::MutexGuard<'_, PageState> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl WebGameHost for Page {
    fn app_name(&self) -> String {
        "deadline_page".into()
    }
    fn origin(&self) -> String {
        "http://127.0.0.1:8080".into()
    }
    fn frame_label(&self) -> String {
        "top".into()
    }
    fn game_frame(&self) -> u64 {
        self.state().frame
    }
    fn paused(&self) -> bool {
        self.state().paused
    }
    fn set_paused(&mut self, paused: bool) {
        self.state().paused = paused;
    }
    fn set_step_budget(&mut self, frames: u64) {
        self.state().steps = frames;
    }
    fn inject_input(&mut self, _params: &Value) -> Result<Value, BridgeError> {
        Ok(json!({ "injected": 0, "scheduled": 0 }))
    }
    fn evaluate(&mut self, _condition: &Value) -> Result<ConditionResult, BridgeError> {
        Ok(ConditionResult {
            pass: false,
            detail: Value::Null,
        })
    }
    fn begin_capture(&mut self, _request: &CaptureRequest) -> Result<CaptureTicket, BridgeError> {
        Err(BridgeError::invalid_params("no capture in this page"))
    }
    fn poll_capture(&mut self, _ticket: CaptureTicket) -> Option<Result<CapturedImage, BridgeError>> {
        None
    }
    fn capabilities(&self) -> Option<WebCapabilities> {
        None
    }
    fn package_status(&self) -> Option<PackageStatus> {
        None
    }
    fn storage_status(&self) -> Option<StorageStatus> {
        None
    }
    fn lifecycle_status(&self) -> Option<LifecycleStatus> {
        None
    }
    fn network_status(&self) -> Option<NetworkStatus> {
        None
    }
}

impl SteppedHost for Page {
    fn run_frame(&mut self) {
        let mut state = self.state();
        if !state.paused || state.steps > 0 {
            state.steps = state.steps.saturating_sub(1);
            state.frame += 1;
        }
    }
}

fn policy() -> BridgePolicy {
    BridgePolicy {
        token: BridgeToken::generate(),
        origins: OriginAllowlist::new(["http://127.0.0.1:8080"]).expect("allowlist"),
        frame: FrameSelector::Top,
        permissions: BTreeSet::from([BridgePermission::Read, BridgePermission::Play]),
    }
}

fn rpc_code(result: &Result<Value, ClientError>) -> Option<String> {
    match result {
        Err(ClientError::Rpc(err)) => err
            .data
            .as_ref()
            .and_then(|d| d["code"].as_str())
            .map(str::to_string),
        _ => None,
    }
}

/// A `play.step` that cannot finish inside the connection's 30 s default deadline (10000 frames
/// take 167 s at 60 Hz) is cancelled in the page while the caller still waits: the caller gets
/// `web_request_cancelled` instead of `F0006`, and the paused game stops. The adapter's own
/// frame-budget deadline for 10000 frames is 338 s; if it were not capped by the connection's, a
/// real page would keep stepping after the caller got `F0006` (here the in-process page would
/// finish the step and answer a result no caller receives).
#[test]
fn a_step_past_the_connection_deadline_is_cancelled_while_the_caller_waits() {
    let page = Page::default();
    let token = regia_agent::endpoint::new_token();
    let server = regia_agent::server::start(token.clone()).expect("server");
    let url = format!("ws://{}", server.addr);
    let mut bridge = WebBridge::attach(
        policy(),
        InProcessTransport::new(page.clone(), "http://127.0.0.1:8080/index.html"),
    )
    .expect("attach");
    let stop = Arc::new(AtomicBool::new(false));
    let serving = {
        let stop = stop.clone();
        std::thread::spawn(move || regia_agent::web_bridge::serve(&server, &mut bridge, &stop))
    };
    let mut client = Client::connect(&url, &token).expect("connect");
    client.call("play.pause", json!({})).expect("pause");

    let long = client.call("play.step", json!({ "frames": 10_000 }));
    assert_eq!(
        rpc_code(&long).as_deref(),
        Some("web_request_cancelled"),
        "{long:?}"
    );
    let after = {
        let state = page.state();
        assert_eq!(state.steps, 0, "the cancelled step still has frames to run");
        assert!(
            state.frame < 10_000,
            "the step was not cut short: {}",
            state.frame
        );
        state.frame
    };

    // The game did not move on, and the next step runs exactly its own frames.
    let stepped = client.call("play.step", json!({ "frames": 3 })).expect("step");
    assert_eq!(stepped["frame"], json!(after + 3), "{stepped}");

    // With a `timeout_ms` that covers it, the same step finishes.
    let covered = client
        .call("play.step", json!({ "frames": 10_000, "timeout_ms": 400_000 }))
        .expect("covered step");
    assert_eq!(covered["frame"], json!(after + 3 + 10_000), "{covered}");

    stop.store(true, Ordering::Relaxed);
    serving.join().expect("serve thread");
}

/// Records the timeout of every call frame and forwards it to the in-process page.
struct Recording {
    inner: InProcessTransport<Page>,
    call_timeouts: Arc<Mutex<Vec<Duration>>>,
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
            self.call_timeouts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(timeout);
        }
        self.inner.evaluate_call(frame_text, timeout)
    }
    fn trusted_click(&mut self, x: f64, y: f64) -> Result<(), BridgeError> {
        self.inner.trusted_click(x, y)
    }
}

fn inbound(id: u64, method: &str, params: Value) -> (Inbound, crossbeam_channel::Receiver<Response>) {
    let (reply, answers) = crossbeam_channel::bounded(1);
    let request = Request {
        jsonrpc: "2.0".into(),
        id: Some(json!(id)),
        method: method.into(),
        params,
    };
    (Inbound { request, reply }, answers)
}

fn arrived_ago(secs: u64) -> Instant {
    Instant::now()
        .checked_sub(Duration::from_secs(secs))
        .expect("the monotonic clock is older than the test's offsets")
}

/// A request that waited in the inbox (behind a slow call) gets only what is left of its
/// connection deadline, and one with less than the answer margin left never reaches the page.
#[test]
fn a_request_that_waited_in_the_inbox_gets_only_what_is_left() {
    let page = Page::default();
    page.state().paused = true;
    let call_timeouts = Arc::new(Mutex::new(Vec::new()));
    let mut bridge = WebBridge::attach(
        policy(),
        Recording {
            inner: InProcessTransport::new(page.clone(), "http://127.0.0.1:8080/index.html"),
            call_timeouts: call_timeouts.clone(),
        },
    )
    .expect("attach");
    let timeouts = || {
        std::mem::take(
            &mut *call_timeouts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    };

    // Waited 20 s of its 30 s: the page gets at most 30 - 20 - 2 = 8 s.
    let (request, answers) = inbound(1, "play.step", json!({ "frames": 10_000 }));
    regia_agent::web_bridge::answer_since(&mut bridge, request, arrived_ago(20));
    let answer = answers.try_recv().expect("answered");
    let code = answer
        .error
        .as_ref()
        .and_then(|e| e.data.as_ref())
        .map(|d| d["code"].clone());
    assert_eq!(code, Some(json!("web_request_cancelled")), "{answer:?}");
    let seen = timeouts();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0] <= Duration::from_secs(8), "the page waited {:?}", seen[0]);
    assert_eq!(page.state().steps, 0);
    let frame = page.state().frame;

    // Waited 29 s of its 30 s: no time for the page and the cancel; it is not sent.
    let (request, answers) = inbound(2, "play.step", json!({ "frames": 1 }));
    regia_agent::web_bridge::answer_since(&mut bridge, request, arrived_ago(29));
    let answer = answers.try_recv().expect("answered");
    assert_eq!(answer.id, json!(2));
    let code = answer
        .error
        .as_ref()
        .and_then(|e| e.data.as_ref())
        .map(|d| d["code"].clone());
    assert_eq!(code, Some(json!("web_request_cancelled")), "{answer:?}");
    assert!(timeouts().is_empty(), "the call reached the page");
    assert_eq!(page.state().frame, frame, "the game moved");

    // `timeout_ms` sets the connection deadline: 60 s + 5 s, waited 20 s, leaves at most 43 s.
    let (request, answers) = inbound(3, "play.step", json!({ "frames": 10_000, "timeout_ms": 60_000 }));
    regia_agent::web_bridge::answer_since(&mut bridge, request, arrived_ago(20));
    answers.try_recv().expect("answered");
    let seen = timeouts();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0] <= Duration::from_secs(43),
        "the page waited {:?}",
        seen[0]
    );
}

/// The devtools link dies once the page accepted a step: the call and every cancel frame fail.
struct DeadAfterAccept {
    inner: InProcessTransport<Page>,
    dead: bool,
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
        if self.dead {
            return Err(BridgeError::devtools("devtools socket: closed"));
        }
        let frame: Value = serde_json::from_str(frame_text).unwrap_or(Value::Null);
        if frame["kind"] == "call" && frame["request"]["method"] == "play.step" {
            let inner = &mut self.inner;
            inner.facade.handle(&mut inner.host, frame_text);
            self.dead = true;
            return Err(BridgeError::devtools("devtools socket: connection reset"));
        }
        self.inner.evaluate_call(frame_text, timeout)
    }
    fn trusted_click(&mut self, x: f64, y: f64) -> Result<(), BridgeError> {
        self.inner.trusted_click(x, y)
    }
}

/// A bridge whose cancel frame could not reach the page is lost: the caller is told
/// (`bridge_lost`), and `serve` returns by itself (no `stop`), so `advertise_and_serve` withdraws
/// the endpoint instead of routing later requests over the dead link.
#[test]
fn serve_ends_when_the_bridge_is_lost() {
    let page = Page::default();
    let token = regia_agent::endpoint::new_token();
    let server = regia_agent::server::start(token.clone()).expect("server");
    let url = format!("ws://{}", server.addr);
    let mut bridge = WebBridge::attach(
        policy(),
        DeadAfterAccept {
            inner: InProcessTransport::new(page.clone(), "http://127.0.0.1:8080/index.html"),
            dead: false,
        },
    )
    .expect("attach");
    let stop = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = crossbeam_channel::bounded(1);
    let serving = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            regia_agent::web_bridge::serve(&server, &mut bridge, &stop);
            let _ = done_tx.send(bridge.is_lost());
        })
    };
    let mut client = Client::connect(&url, &token).expect("connect");
    client.call("play.pause", json!({})).expect("pause");
    let failed = client.call("play.step", json!({ "frames": 10_000 }));
    assert_eq!(
        rpc_code(&failed).as_deref(),
        Some("web_devtools_failed"),
        "{failed:?}"
    );
    let lost_flag = match &failed {
        Err(ClientError::Rpc(err)) => err.data.as_ref().map(|d| d["bridge_lost"].clone()),
        _ => None,
    };
    assert_eq!(lost_flag, Some(json!(true)), "{failed:?}");

    // `stop` is never set: serving ends on its own. The guard only turns a hang into a failure.
    let ended = done_rx.recv_timeout(Duration::from_secs(60));
    stop.store(true, Ordering::Relaxed);
    assert_eq!(ended, Ok(true), "serve kept running on a lost bridge");
    serving.join().expect("serve thread");
}

/// Ends the page wait a margin before its timeout, as the WebDriver transport's script timeout
/// does (`min(2 s, timeout / 4)` early), then forwards to the in-process page.
struct ScriptMargin {
    inner: InProcessTransport<Page>,
}

impl DevtoolsTransport for ScriptMargin {
    fn kind(&self) -> &'static str {
        "script_margin"
    }
    fn frame_url(&mut self, timeout: Duration) -> Result<String, BridgeError> {
        self.inner.frame_url(timeout)
    }
    fn evaluate_call(&mut self, frame_text: &str, timeout: Duration) -> Result<Option<String>, BridgeError> {
        let script = timeout - Duration::from_secs(2).min(timeout / 4);
        self.inner.evaluate_call(frame_text, script)
    }
    fn trusted_click(&mut self, x: f64, y: f64) -> Result<(), BridgeError> {
        self.inner.trusted_click(x, y)
    }
}

/// A `play.wait_until` through the agent endpoint whose budget ends inside its connection
/// deadline answers `satisfied: false` once the budget is used up: the adapter's cancel reserve
/// does not cut the page's wait short, even with a transport that stops a margin early.
#[test]
fn an_endpoint_wait_until_out_of_budget_answers_satisfied_false() {
    let condition = json!({ "resource": { "name": "Score", "op": "==", "value": 1 } });
    // (params, the page-clock time the wait must have used up, in ms)
    let cases = [
        (json!({ "timeout_ms": 4_000 }), 4_000.0),
        (json!({ "timeout_ms": 8_000 }), 8_000.0),
        (json!({ "timeout_ms": 20_000 }), 20_000.0),
        (json!({ "timeout_ms": 60_000 }), 60_000.0),
        (json!({ "timeout_ms": 120_000 }), 120_000.0),
        // 1500 frames, about 25 s at 60 Hz, inside the 30 s default deadline.
        (json!({ "timeout_frames": 1_500 }), 0.0),
        (json!({}), 10_000.0),
    ];
    for (id, (mut params, used_ms)) in (1u64..).zip(cases) {
        params["condition"] = condition.clone();
        let mut bridge = WebBridge::attach(
            policy(),
            ScriptMargin {
                inner: InProcessTransport::new(Page::default(), "http://127.0.0.1:8080/index.html"),
            },
        )
        .expect("attach");
        let (request, answers) = inbound(id, "play.wait_until", params.clone());
        regia_agent::web_bridge::answer(&mut bridge, request);
        let answer = answers.try_recv().expect("answered");
        let result = answer
            .result
            .unwrap_or_else(|| panic!("{params}: {:?}", answer.error));
        assert_eq!(result["satisfied"], json!(false), "{params}: {result}");
        let waited_ms = result["waited_ms"].as_f64().unwrap_or(-1.0);
        assert!(waited_ms >= used_ms, "{params}: waited {waited_ms} ms");
        if params.get("timeout_frames").is_some() {
            assert_eq!(result["waited_frames"], json!(1_500), "{params}: {result}");
        }
        assert!(!bridge.is_lost(), "{params}");
    }
}

/// How [`LateTransport`] runs out of time on the `play.step` it is sent.
#[derive(Clone, Copy, Debug)]
enum Late {
    /// The call returns unanswered after the caller's deadline (a devtools wait that overshoots).
    CallReturns,
    /// The call fails after the caller's deadline (an HTTP read timeout at the deadline).
    CallFails,
    /// The call returns unanswered in time; each cancel attempt takes all of its time and fails
    /// (a driver that answers late).
    CancelFails,
}

/// A healthy devtools link that is only slow: it never fails while time is left.
struct LateTransport {
    inner: InProcessTransport<Page>,
    late: Late,
    cancels: u32,
}

impl LateTransport {
    /// The simulated slowness: the transport takes at least `wait`.
    fn take(wait: Duration) {
        std::thread::sleep(wait);
    }
}

impl DevtoolsTransport for LateTransport {
    fn kind(&self) -> &'static str {
        "late"
    }
    fn frame_url(&mut self, timeout: Duration) -> Result<String, BridgeError> {
        self.inner.frame_url(timeout)
    }
    fn evaluate_call(&mut self, frame_text: &str, timeout: Duration) -> Result<Option<String>, BridgeError> {
        let frame: Value = serde_json::from_str(frame_text).unwrap_or(Value::Null);
        if frame["kind"] == "cancel" {
            self.cancels += 1;
            if matches!(self.late, Late::CancelFails) {
                Self::take(timeout);
                return Err(BridgeError::devtools("WebDriver execute/async: read timed out"));
            }
            return self.inner.evaluate_call(frame_text, timeout);
        }
        if frame["request"]["method"] != "play.step" {
            return self.inner.evaluate_call(frame_text, timeout);
        }
        let answered = self.inner.evaluate_call(frame_text, timeout);
        // The call's timeout is at least three quarters of what was left, so twice it ends past
        // the caller's deadline.
        match self.late {
            Late::CallReturns => {
                Self::take(timeout * 2);
                answered
            }
            Late::CallFails => {
                Self::take(timeout * 2);
                Err(BridgeError::devtools("WebDriver execute/async: read timed out"))
            }
            Late::CancelFails => answered,
        }
    }
    fn trusted_click(&mut self, x: f64, y: f64) -> Result<(), BridgeError> {
        self.inner.trusted_click(x, y)
    }
}

/// A request with little time left on a healthy but slow link never loses the bridge: running
/// out of time is not a link failure. The caller gets its error without `bridge_lost`, the call's
/// lease ends it in the page, and the endpoint answers the next request.
#[test]
fn a_small_limit_on_a_healthy_transport_never_loses_the_bridge() {
    for late in [Late::CallReturns, Late::CallFails, Late::CancelFails] {
        let page = Page::default();
        page.state().paused = true;
        let mut bridge = WebBridge::attach(
            policy(),
            LateTransport {
                inner: InProcessTransport::new(page.clone(), "http://127.0.0.1:8080/index.html"),
                late,
                cancels: 0,
            },
        )
        .expect("attach");

        // Waited 27.9 s of its 30 s: about 100 ms are left for the call and its cancel.
        let (request, answers) = inbound(1, "play.step", json!({ "frames": 10_000 }));
        let arrived = Instant::now()
            .checked_sub(Duration::from_millis(27_900))
            .expect("the monotonic clock is older than the test's offsets");
        regia_agent::web_bridge::answer_since(&mut bridge, request, arrived);
        let answer = answers.try_recv().expect("answered");
        let data = answer
            .error
            .as_ref()
            .and_then(|e| e.data.clone())
            .unwrap_or(Value::Null);
        assert!(
            data["code"] == json!("web_request_cancelled") || data["code"] == json!("web_devtools_failed"),
            "{late:?}: {answer:?}"
        );
        assert_eq!(data.get("bridge_lost"), None, "{late:?}: {answer:?}");
        assert!(!bridge.is_lost(), "{late:?}: the bridge is lost");
        if matches!(late, Late::CancelFails) {
            assert_eq!(
                bridge.transport_mut().cancels,
                1,
                "{late:?}: one attempt, out of time"
            );
        }

        // The endpoint goes on: the next request is answered by the page.
        let (request, answers) = inbound(2, "play.resume", json!({}));
        regia_agent::web_bridge::answer(&mut bridge, request);
        let answer = answers.try_recv().expect("answered");
        assert!(answer.error.is_none(), "{late:?}: {answer:?}");
    }
}
