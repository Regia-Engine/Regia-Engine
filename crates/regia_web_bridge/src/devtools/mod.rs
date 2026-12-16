// SPDX-License-Identifier: MPL-2.0
//! The native devtools adapter (spec 141 § 10, ADR-11328): routes agent requests to the selected
//! browser page/frame through Chromium's DevTools Protocol ([`cdp`]) or WebDriver ([`webdriver`]),
//! with the checks of [`crate::policy`] on every call. Native only: the browser never listens.

pub mod cdp;
pub mod http;
pub mod in_process;
pub mod webdriver;

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::error::{BridgeError, DenyReason, RPC_INTERNAL_ERROR, WEB_REQUEST_CANCELLED};
use crate::facade::{DEFAULT_WAIT_MS, MAX_STEP_FRAMES, MAX_WAIT_FRAMES, MAX_WAIT_MS};
use crate::methods::method;
use crate::policy::{BridgePolicy, BridgeToken, Origin};
use crate::wire::{BRIDGE_PROTOCOL, FromPage, ToPage, parse_frame, rpc_err};

/// Default answer deadline (as the native agent server's `DEFAULT_TIMEOUT`).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Extra time past a request's own `timeout_ms` before the adapter gives up and cancels it.
pub const TIMEOUT_GRACE: Duration = Duration::from_secs(5);

/// Longest time the adapter spends on a cancel frame (both attempts, see
/// [`WebBridge::route_within`]); never past the caller's own deadline.
pub const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

/// What the adapter keeps back for the cancel frame out of `left`, the time left of the caller's
/// deadline when the call is sent: a quarter of it, at most [`CANCEL_TIMEOUT`].
#[must_use]
pub fn cancel_reserve(left: Duration) -> Duration {
    CANCEL_TIMEOUT.min(left / 4)
}

/// Time kept between the page's own answer to a call that ends on its own ([`page_answers_within`])
/// and the end of the adapter's wait for it: a transport needs it to carry the answer back (the
/// WebDriver script timeout ends up to 2 s before the wait does).
pub const PAGE_ANSWER_SLACK: Duration = Duration::from_millis(2500);

/// Least time the adapter keeps back for the cancel frame of a call that ends on its own: when the
/// caller's deadline leaves no more, the page's answer and the cancel share what is left.
pub const MIN_CANCEL_RESERVE: Duration = Duration::from_millis(250);

/// Page frame rate assumed when a `play.wait_until` `timeout_frames` budget is turned into time.
const NOMINAL_FRAME_HZ: f64 = 60.0;

/// When the page answers `request` on its own, out of budget, if no frame of it is late: a
/// `play.wait_until` answers `satisfied: false` once its `timeout_ms` (default 10 s) or its
/// `timeout_frames` (counted at a nominal 60 Hz) runs out. `None` for any other method.
#[must_use]
pub fn page_answers_within(request: &Value) -> Option<Duration> {
    if request.get("method").and_then(Value::as_str) != Some("play.wait_until") {
        return None;
    }
    let params = request.get("params");
    let ms = params
        .and_then(|p| p.get("timeout_ms"))
        .and_then(Value::as_f64)
        .filter(|ms| ms.is_finite() && *ms > 0.0)
        .map(|ms| ms.min(MAX_WAIT_MS));
    let frames_ms = params
        .and_then(|p| p.get("timeout_frames"))
        .and_then(Value::as_u64)
        .filter(|frames| (1..=MAX_WAIT_FRAMES).contains(frames))
        .map(|frames| frames as f64 * 1000.0 / NOMINAL_FRAME_HZ);
    let ms = match (ms, frames_ms) {
        (Some(ms), Some(frames_ms)) => ms.min(frames_ms),
        (Some(ms), None) => ms,
        (None, Some(frames_ms)) => frames_ms,
        (None, None) => DEFAULT_WAIT_MS,
    };
    Some(Duration::from_secs_f64(ms / 1000.0))
}

/// What the adapter keeps back for `request`'s cancel frame out of `left`, the time left of the
/// caller's deadline when the call is sent. [`cancel_reserve`], except for a call the page answers
/// on its own before `left` runs out ([`page_answers_within`]): its reserve comes out of the time
/// past that answer and [`PAGE_ANSWER_SLACK`], down to [`MIN_CANCEL_RESERVE`], so the page's own
/// answer is not cut short.
#[must_use]
pub fn cancel_reserve_for(request: &Value, left: Duration) -> Duration {
    let reserve = cancel_reserve(left);
    match page_answers_within(request) {
        Some(answer) if answer < left => reserve.min(
            left.saturating_sub(answer)
                .saturating_sub(PAGE_ANSWER_SLACK)
                .max(MIN_CANCEL_RESERVE),
        ),
        _ => reserve,
    }
}

/// The data key a transport sets on an [`DevtoolsTransport::evaluate_call`] error raised before the
/// frame was sent (see [`mark_not_sent`]).
pub const NOT_SENT_KEY: &str = "frame_not_sent";

/// Marks an [`DevtoolsTransport::evaluate_call`] error as raised before the frame was sent: the
/// page never got it, so the adapter sends no cancel frame for it.
#[must_use]
pub fn mark_not_sent(mut error: BridgeError) -> BridgeError {
    error.insert(NOT_SENT_KEY, Value::Bool(true));
    error
}

/// Whether `error` carries the [`mark_not_sent`] mark, which is removed.
fn take_not_sent(error: &mut BridgeError) -> bool {
    let Some(Value::Object(data)) = error.data.as_mut() else {
        return false;
    };
    data.remove(NOT_SENT_KEY) == Some(Value::Bool(true))
}

/// Time left until `end` (`None`: no deadline).
fn left_until(end: Option<Instant>) -> Duration {
    end.map_or(Duration::MAX, |end| end.saturating_duration_since(Instant::now()))
}

/// The answer to a call the caller's deadline left no time to send.
fn not_sent() -> BridgeError {
    BridgeError::new(
        RPC_INTERNAL_ERROR,
        WEB_REQUEST_CANCELLED,
        "the caller's deadline passed before the call reached the page; it was not sent",
        "raise params.timeout_ms, or send fewer calls at once",
    )
}

/// How a cancel frame ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cancel {
    /// The page had the call pending and dropped it.
    Dropped,
    /// The page answered, without the call pending (it had completed, or never arrived).
    NotPending,
    /// The page took the cancel frame but did not answer in time (a hidden page runs no frame):
    /// it handles the frame before its next frame.
    Unanswered,
    /// No attempt reached the page before the caller's deadline, and the link did not fail twice
    /// while time was left: the bridge stays up and the call's lease ends it in the page.
    OutOfTime,
    /// Both attempts failed with time left; the bridge is lost.
    Unreached,
}

/// The slowest page frame rate the deadline of a frame budget (`play.step` `frames`,
/// `play.wait_until` `timeout_frames`) allows for: the largest budget, 10000 frames, gets 333 s.
pub const FRAME_BUDGET_FLOOR_HZ: f64 = 30.0;

/// What replaces the run's token in any text the adapter answers.
pub const REDACTED: &str = "<redacted>";

/// Largest `params.timeout_ms` the adapter honors for a call other than `play.wait_until` (24 h, as
/// the native agent server's `MAX_REQUEST_TIMEOUT`). A `play.step` has no page-clock budget of its
/// own, so its `timeout_ms` is the caller's deadline and may exceed [`MAX_WAIT_MS`].
pub const MAX_CALL_TIMEOUT_MS: f64 = 86_400_000.0;

/// How long the adapter waits for `request`'s answer before it cancels the call in the page.
///
/// `params.timeout_ms` plus [`TIMEOUT_GRACE`] when the caller gives it, capped at [`MAX_WAIT_MS`]
/// for `play.wait_until` (whose page-clock budget ends there) and at [`MAX_CALL_TIMEOUT_MS`]
/// otherwise. Without it a frame budget gets the time it needs at [`FRAME_BUDGET_FLOOR_HZ`] plus
/// the grace, and never less than [`DEFAULT_TIMEOUT`]; anything else gets [`DEFAULT_TIMEOUT`].
/// [`WebBridge::route_within`] lowers it to the caller's own deadline.
#[must_use]
pub fn call_deadline(request: &Value) -> Duration {
    let params = request.get("params");
    let method = request.get("method").and_then(Value::as_str);
    if let Some(ms) = params
        .and_then(|p| p.get("timeout_ms"))
        .and_then(Value::as_f64)
        .filter(|ms| ms.is_finite() && *ms > 0.0)
    {
        let cap = if method == Some("play.wait_until") {
            MAX_WAIT_MS
        } else {
            MAX_CALL_TIMEOUT_MS
        };
        return Duration::from_secs_f64(ms.min(cap) / 1000.0) + TIMEOUT_GRACE;
    }
    let budget = |key: &str, max: u64| {
        params
            .and_then(|p| p.get(key))
            .and_then(Value::as_u64)
            .map(|frames| frames.min(max))
    };
    let frames = match method {
        Some("play.step") => budget("frames", MAX_STEP_FRAMES),
        Some("play.wait_until") => budget("timeout_frames", MAX_WAIT_FRAMES),
        _ => None,
    };
    frames.map_or(DEFAULT_TIMEOUT, |frames| {
        DEFAULT_TIMEOUT.max(Duration::from_secs_f64(frames as f64 / FRAME_BUDGET_FLOOR_HZ) + TIMEOUT_GRACE)
    })
}

/// Replaces every occurrence of `token` in `value`'s strings and object keys with [`REDACTED`]: a
/// page script can echo the bridge frame (which carries the token) in an exception or a result,
/// and no answer may carry it.
pub fn redact(value: &mut Value, token: &BridgeToken) {
    let secret = token.expose();
    match value {
        Value::String(text) if text.contains(secret) => *text = text.replace(secret, REDACTED),
        Value::Array(items) => items.iter_mut().for_each(|item| redact(item, token)),
        Value::Object(map) => {
            if map.keys().any(|k| k.contains(secret)) {
                let old = std::mem::take(map);
                for (key, item) in old {
                    map.insert(key.replace(secret, REDACTED), item);
                }
            }
            map.values_mut().for_each(|item| redact(item, token));
        }
        _ => {}
    }
}

/// [`redact`] for an error.
fn redact_error(mut error: BridgeError, token: &BridgeToken) -> BridgeError {
    let secret = token.expose();
    if error.message.contains(secret) {
        error.message = error.message.replace(secret, REDACTED);
    }
    if let Some(data) = error.data.as_mut() {
        redact(data, token);
    }
    error
}

/// What the adapter drives: one page frame through one devtools protocol.
pub trait DevtoolsTransport {
    /// The transport's kind (`cdp`, `webdriver`, `in_process`), for logs and `web_bridge` status.
    fn kind(&self) -> &'static str;
    /// The selected frame's current URL, as the browser reports it now. Returns within `timeout`
    /// (an error once it passes): the adapter gives it what is left of the caller's deadline.
    fn frame_url(&mut self, timeout: Duration) -> Result<String, BridgeError>;
    /// Evaluates `window.regiaAgent.call(frame_text)` in the selected frame and waits up to
    /// `timeout` for its promise, returning within `timeout` either way. `Ok(None)`: it did not
    /// resolve in time (the adapter then sends a cancel frame; a late answer to the first
    /// evaluation must be discarded). An error means the frame may or may not have reached the
    /// page, unless it carries [`mark_not_sent`]: a transport that fails before sending the frame
    /// (no time left for it, a failed setup command) marks the error so, and then no cancel frame
    /// follows.
    fn evaluate_call(&mut self, frame_text: &str, timeout: Duration) -> Result<Option<String>, BridgeError>;
    /// A trusted devtools pointer click at CSS pixel `(x, y)` of the page. Browsers treat it as a
    /// real user activation, so it is the only way a test unlocks audio or pointer lock. It is not
    /// reachable through any agent method: a test calls it directly and records it as trusted.
    fn trusted_click(&mut self, x: f64, y: f64) -> Result<(), BridgeError>;
}

/// The adapter: one authorized page frame behind a policy.
pub struct WebBridge<T: DevtoolsTransport> {
    policy: BridgePolicy,
    transport: T,
    origin: Origin,
    next_seq: u64,
    lost: bool,
}

impl<T: DevtoolsTransport> std::fmt::Debug for WebBridge<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebBridge")
            .field("transport", &self.transport.kind())
            .field("origin", &self.origin)
            .field("frame", &self.policy.frame)
            .field("next_seq", &self.next_seq)
            .field("lost", &self.lost)
            .finish_non_exhaustive()
    }
}

impl<T: DevtoolsTransport> WebBridge<T> {
    /// Checks the selected frame's origin against the allowlist, then authorizes the page's facade
    /// with this run's token. Refuses (`web_bridge_denied`) a page that is not allowlisted, a facade
    /// in another frame or origin, or one already bound to another run.
    pub fn attach(policy: BridgePolicy, transport: T) -> Result<Self, BridgeError> {
        let _span = tracing::debug_span!("web_bridge_attach", transport = transport.kind()).entered();
        let token = policy.token.clone();
        Self::authorize(policy, transport).map_err(|e| redact_error(e, &token))
    }

    fn authorize(policy: BridgePolicy, mut transport: T) -> Result<Self, BridgeError> {
        let origin = policy.check_origin(&transport.frame_url(DEFAULT_TIMEOUT)?)?;
        let frame = serde_json::to_string(&ToPage::Authorize {
            protocol: BRIDGE_PROTOCOL.into(),
            token: policy.token.expose().into(),
            origin: origin.as_str().into(),
            frame: policy.frame.label(),
        })
        .map_err(|e| BridgeError::devtools(format!("encode authorize: {e}")))?;
        let text = transport
            .evaluate_call(&frame, DEFAULT_TIMEOUT)?
            .ok_or_else(|| BridgeError::devtools("the page did not answer the authorize frame"))?;
        match parse_frame::<FromPage>(&text)? {
            FromPage::Authorized {
                origin: page_origin,
                frame: page_frame,
            } => {
                if Origin::parse(&page_origin).ok().as_ref() != Some(&origin) {
                    return Err(BridgeError::denied(
                        DenyReason::OriginNotAllowed,
                        format!(
                            "the facade answered from `{page_origin}`, not `{}`",
                            origin.as_str()
                        ),
                    ));
                }
                if page_frame != policy.frame.label() {
                    return Err(BridgeError::denied(
                        DenyReason::FrameMismatch,
                        format!(
                            "the facade answered from frame `{page_frame}`, not `{}`",
                            policy.frame.label()
                        ),
                    ));
                }
            }
            FromPage::Refused { error } => return Err(error),
            other => {
                return Err(BridgeError::devtools(format!(
                    "unexpected answer to authorize: {other:?}"
                )));
            }
        }
        Ok(Self {
            policy,
            transport,
            origin,
            next_seq: 1,
            lost: false,
        })
    }

    /// The transport, for trusted devtools actions ([`DevtoolsTransport::trusted_click`]).
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// The verified page origin.
    #[must_use]
    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// Whether the bridge is lost: a cancel frame could not reach the page (the devtools link
    /// failed twice). A lost bridge answers every request `web_devtools_failed` without touching
    /// the transport; the page drops the calls it still holds when their leases run out. Attach
    /// again to continue.
    #[must_use]
    pub fn is_lost(&self) -> bool {
        self.lost
    }

    /// Routes one JSON-RPC request text and returns the response text.
    pub fn route_text(&mut self, request_text: &str) -> String {
        let response = match serde_json::from_str::<Value>(request_text) {
            Ok(request) => self.route(&request),
            Err(e) => rpc_err(
                &Value::Null,
                &BridgeError::new(
                    -32700,
                    "F0002",
                    format!("parse error: {e}"),
                    "send one JSON-RPC 2.0 object",
                ),
            ),
        };
        response.to_string()
    }

    /// Routes one JSON-RPC request and returns its response; the response `id` is always the
    /// request's. The run's token never appears in it (see [`redact`]).
    pub fn route(&mut self, request: &Value) -> Value {
        self.route_within(request, Duration::MAX)
    }

    /// [`route`](Self::route) for a caller that stops waiting after `limit`; nothing the adapter
    /// does for the request runs past it. A zero `limit` answers `web_request_cancelled` without
    /// touching the transport. The page's URL check gets what is left of `limit`; if that leaves
    /// nothing, the call is not sent either. The call then waits for the page the shorter of
    /// [`call_deadline`] and what is left less [`cancel_reserve_for`], so the cancel frame (a step
    /// stops counting) reaches the page while the caller still waits, and the call carries a lease
    /// of both, after which the page drops it on its own. A `play.wait_until` that runs out of
    /// budget inside `limit` answers `satisfied: false`: its reserve comes out of the time past its
    /// budget, not out of the budget.
    ///
    /// The cancel frame gets the reserve, at most [`CANCEL_TIMEOUT`] and never past `limit`, for
    /// two attempts; none follows a call the transport did not send ([`mark_not_sent`]). If both
    /// attempts fail with time left the bridge is lost ([`is_lost`](Self::is_lost)); running out
    /// of time is not a link failure, and the call's lease ends it in the page.
    pub fn route_within(&mut self, request: &Value, limit: Duration) -> Value {
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let mut response = match self.try_route(request, &id, limit) {
            Ok(response) => response,
            Err(error) => rpc_err(&id, &error),
        };
        redact(&mut response, &self.policy.token);
        response
    }

    fn try_route(&mut self, request: &Value, id: &Value, limit: Duration) -> Result<Value, BridgeError> {
        let end = Instant::now().checked_add(limit);
        let name = request
            .get("method")
            .and_then(Value::as_str)
            .ok_or_else(|| BridgeError::invalid_params("the request has no method"))?;
        let _span = tracing::debug_span!("web_bridge_route", method = name).entered();
        let Some(bridged) = method(name) else {
            let mut err = BridgeError::denied(
                DenyReason::MethodNotBridged,
                format!("`{name}` is not reachable through the browser bridge"),
            );
            err.insert("method", Value::String(name.into()));
            return Err(err);
        };
        self.policy.check_permission(name, bridged.permission)?;
        if self.lost {
            let mut err = BridgeError::devtools(
                "the bridge is lost: an earlier cancel frame could not reach the page; attach again",
            );
            err.insert("bridge_lost", Value::Bool(true));
            return Err(err);
        }
        if left_until(end).is_zero() {
            return Err(not_sent());
        }
        // The page may have navigated since attach: check its origin on every call, inside the
        // caller's deadline.
        let now = match self.transport.frame_url(left_until(end).min(DEFAULT_TIMEOUT)) {
            Ok(url) => url,
            Err(_) if left_until(end).is_zero() => return Err(not_sent()),
            Err(error) => return Err(error),
        };
        let origin = self.policy.check_origin(&now)?;
        if origin != self.origin {
            return Err(BridgeError::denied(
                DenyReason::OriginNotAllowed,
                format!(
                    "the page moved from `{}` to `{}`",
                    self.origin.as_str(),
                    origin.as_str()
                ),
            ));
        }
        let left = left_until(end);
        let reserve = cancel_reserve_for(request, left);
        let timeout = call_deadline(request).min(left.saturating_sub(reserve));
        if timeout.is_zero() {
            return Err(not_sent());
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        let frame = serde_json::to_string(&ToPage::Call {
            protocol: BRIDGE_PROTOCOL.into(),
            token: Some(self.policy.token.expose().into()),
            seq,
            origin: self.origin.as_str().into(),
            frame: self.policy.frame.label(),
            request: request.clone(),
            lease_ms: Some((timeout + reserve).as_secs_f64() * 1000.0),
        })
        .map_err(|e| BridgeError::devtools(format!("encode call: {e}")))?;
        let answered = match self.transport.evaluate_call(&frame, timeout) {
            Ok(answered) => answered,
            Err(mut error) => {
                if take_not_sent(&mut error) {
                    // The page never got the frame: there is nothing to cancel.
                    return Err(if left_until(end).is_zero() {
                        not_sent()
                    } else {
                        error
                    });
                }
                // The page may have accepted the call before the transport failed (a dropped
                // devtools socket, an HTTP read timeout): tell it to drop the call so a step stops
                // counting. A page that never accepted it answers `cancelled: false`.
                if self.cancel_by(seq, end) == Cancel::Unreached {
                    error.insert("bridge_lost", Value::Bool(true));
                }
                return Err(error);
            }
        };
        match answered {
            Some(text) => self.reply_for(seq, id, &text),
            None => {
                let lost = self.cancel_by(seq, end) == Cancel::Unreached;
                let mut err = BridgeError::new(
                    RPC_INTERNAL_ERROR,
                    WEB_REQUEST_CANCELLED,
                    format!(
                        "no answer from the page within {} ms; the call was cancelled",
                        timeout.as_millis()
                    ),
                    "raise params.timeout_ms, or check web.lifecycle_status for a hidden or suspended page",
                );
                err.insert("seq", json!(seq));
                if lost {
                    err.insert("bridge_lost", Value::Bool(true));
                }
                Err(err)
            }
        }
    }

    fn reply_for(&self, seq: u64, id: &Value, text: &str) -> Result<Value, BridgeError> {
        match parse_frame::<FromPage>(text)? {
            FromPage::Reply(reply) if reply.seq == seq => {
                if reply.response.get("id") != Some(id) {
                    return Err(BridgeError::devtools(format!(
                        "the page answered call {seq} with another request id"
                    )));
                }
                Ok(reply.response)
            }
            FromPage::Reply(reply) => Err(BridgeError::devtools(format!(
                "the page answered call {} for call {seq}",
                reply.seq
            ))),
            FromPage::Refused { error } => Err(error),
            other => Err(BridgeError::devtools(format!(
                "unexpected answer to a call: {other:?}"
            ))),
        }
    }

    /// Sends a cancel frame for `seq` within [`CANCEL_TIMEOUT`], trying twice if the transport
    /// fails; if both attempts fail with time left the bridge is lost ([`is_lost`](Self::is_lost)).
    /// Whether the page still had the call pending.
    pub fn cancel(&mut self, seq: u64) -> bool {
        self.cancel_by(seq, None) == Cancel::Dropped
    }

    /// [`cancel`](Self::cancel), never past `end`. A second attempt follows a transport failure
    /// (a WebDriver command opens a new connection; a dead CDP socket fails again at once). Only a
    /// failure with time still left counts against the link: when the time runs out first (no
    /// time for an attempt, or an attempt that failed at its deadline) the cancel is out of time,
    /// the bridge stays up, and the page may hold the call until its lease ends it.
    fn cancel_by(&mut self, seq: u64, end: Option<Instant>) -> Cancel {
        let _span = tracing::debug_span!("web_bridge_cancel", seq).entered();
        let Ok(frame) = serde_json::to_string(&ToPage::Cancel {
            protocol: BRIDGE_PROTOCOL.into(),
            token: Some(self.policy.token.expose().into()),
            seq,
        }) else {
            return Cancel::NotPending;
        };
        let stop = Instant::now().checked_add(CANCEL_TIMEOUT);
        let stop = match (stop, end) {
            (Some(stop), Some(end)) => Some(stop.min(end)),
            (stop, end) => stop.or(end),
        };
        let mut link_failures = 0;
        for _attempt in 0..2 {
            let left = left_until(stop);
            if left.is_zero() {
                break;
            }
            match self.transport.evaluate_call(&frame, left) {
                Ok(Some(text)) => {
                    return match parse_frame::<FromPage>(&text) {
                        Ok(FromPage::Cancelled { cancelled: true, .. }) => Cancel::Dropped,
                        _ => Cancel::NotPending,
                    };
                }
                Ok(None) => return Cancel::Unanswered,
                Err(error) => {
                    // The code only: a transport's message may repeat page text.
                    let code = error.regia_code().unwrap_or("unknown");
                    tracing::warn!(seq, code, "the cancel frame did not reach the page");
                    // An attempt that failed at its deadline says nothing about the link.
                    if left_until(stop).is_zero() {
                        break;
                    }
                    link_failures += 1;
                }
            }
        }
        if link_failures < 2 {
            tracing::warn!(
                seq,
                "no time left for the cancel frame; the call's lease ends it in the page"
            );
            return Cancel::OutOfTime;
        }
        tracing::warn!(seq, "the bridge is lost: no cancel frame reached the page");
        self.lost = true;
        Cancel::Unreached
    }
}
