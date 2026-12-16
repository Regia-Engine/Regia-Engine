// SPDX-License-Identifier: MPL-2.0
//! The browser facade core: what `window.regiaAgent.call` runs inside the page (spec 141 § 10).
//!
//! Target independent so the native tests drive the same code the wasm export wraps. The browser
//! game host implements [`WebGameHost`] over its real world, renderer and browser services; the
//! facade owns authorization, method discovery, request ids, pending fixed steps / waits /
//! captures and cancellation.
//!
//! Flow per call: [`Facade::handle`] validates the frame (protocol, token, origin, frame,
//! method), then either completes the call at once or registers it as pending. The host calls
//! [`Facade::tick`] once per frame; completed calls queue up for [`Facade::take_completed`], and the
//! wasm export resolves each call's promise with its [`Reply`].

use serde_json::{Value, json};

use crate::error::{
    BridgeError, DenyReason, RATE_LIMITED, WEB_CAPTURE_FAILED, WEB_REQUEST_CANCELLED, WEB_UNSUPPORTED,
};
use crate::methods::{WEB_METHODS, WebMethod, method};
use crate::policy::BridgeToken;
use crate::status::{
    LifecycleStatus, NetworkStatus, PackageStatus, StatusKind, StorageStatus, WebCapabilities,
};
use crate::wire::{BRIDGE_PROTOCOL, FromPage, Reply, ToPage, parse_frame, rpc_err, rpc_ok};

/// The agent protocol version the facade speaks (the native `regia_agent::protocol::PROTOCOL_VERSION`).
pub const AGENT_PROTOCOL: &str = "0.2";

/// Most game frames one `play.step` may ask for (as the native method).
pub const MAX_STEP_FRAMES: u64 = 10_000;

/// Most page frames one `play.wait_until` may wait (`timeout_frames`).
pub const MAX_WAIT_FRAMES: u64 = 10_000;

/// `play.wait_until` budget by the page clock when the caller gives neither `timeout_ms` nor
/// `timeout_frames` (as the native method's default). A wait with only `timeout_frames` has no
/// page-clock budget.
pub const DEFAULT_WAIT_MS: f64 = 10_000.0;
/// Largest `timeout_ms`.
pub const MAX_WAIT_MS: f64 = 120_000.0;

/// Most calls pending at once; more are refused so a caller cannot grow the page's memory.
pub const MAX_PENDING: usize = 64;

/// The result of one condition evaluation.
#[derive(Clone, Debug, PartialEq)]
pub struct ConditionResult {
    /// Whether it holds.
    pub pass: bool,
    /// What was compared (shown to the agent).
    pub detail: Value,
}

/// A screenshot request, already validated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureRequest {
    /// `window`, `offscreen` or `camera`.
    pub target: String,
    /// Camera entity (target `camera`).
    pub entity: Option<u64>,
    /// Size for `offscreen` and `camera`; `None` for `window` (the canvas size).
    pub size: Option<(u32, u32)>,
}

/// A captured image: tightly packed RGBA8 rows, top row first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

/// A started capture the facade polls each frame (GPU readback completes asynchronously).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureTicket(pub u64);

/// What the browser game host provides. Every answer comes from the state the game actually
/// selected and observed; a status the host cannot report is `None`, and its `web.*` method is then
/// absent from discovery and answers `method_not_found`.
pub trait WebGameHost {
    /// The app's name.
    fn app_name(&self) -> String;
    /// `location.origin` of the page the facade runs in.
    fn origin(&self) -> String;
    /// This frame's label (`top`, `id:<devtools id>` or `name:<frame name>`), compared with the
    /// label the adapter stamps on each call.
    fn frame_label(&self) -> String;
    /// Game frames run so far.
    fn game_frame(&self) -> u64;
    /// Whether gameplay time is paused.
    fn paused(&self) -> bool;
    /// Pauses or resumes gameplay time.
    fn set_paused(&mut self, paused: bool);
    /// While paused, run exactly `frames` more game frames on the coming page frames, replacing
    /// any earlier budget (`0` stops stepping at once). The facade owns the count: it sets the sum
    /// of every pending `play.step`, and lowers it when a step is cancelled.
    fn set_step_budget(&mut self, frames: u64);
    /// Queues synthetic input (the `play.inject_input` parameters); answers `{ injected, scheduled }`.
    /// Synthetic input must never be presented to the browser as a user activation.
    fn inject_input(&mut self, params: &Value) -> Result<Value, BridgeError>;
    /// Evaluates one condition against the world now.
    fn evaluate(&mut self, condition: &Value) -> Result<ConditionResult, BridgeError>;
    /// Starts a capture into an explicit render target with a readback.
    fn begin_capture(&mut self, request: &CaptureRequest) -> Result<CaptureTicket, BridgeError>;
    /// The capture's image once its readback finished, or its failure (`web_capture_failed`).
    fn poll_capture(&mut self, ticket: CaptureTicket) -> Option<Result<CapturedImage, BridgeError>>;
    /// `web.capabilities`, if the host reports it.
    fn capabilities(&self) -> Option<WebCapabilities>;
    /// `web.package_status`, if the host reports it.
    fn package_status(&self) -> Option<PackageStatus>;
    /// `web.storage_status`, if the host reports it.
    fn storage_status(&self) -> Option<StorageStatus>;
    /// `web.lifecycle_status`, if the host reports it.
    fn lifecycle_status(&self) -> Option<LifecycleStatus>;
    /// `web.network_status`, if the host reports it.
    fn network_status(&self) -> Option<NetworkStatus>;
}

/// The answer to one frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    /// Answer the evaluation with this frame now.
    Now(FromPage),
    /// The call `seq` was accepted; its evaluation resolves with its [`Reply`] once it completes
    /// (look in [`Facade::take_completed`], possibly at once).
    Later(u64),
}

#[derive(Debug)]
enum Work {
    Step {
        until: u64,
    },
    Wait {
        condition: Value,
        ticks: u64,
        started_ms: Option<f64>,
        frames: Option<u64>,
        ms: Option<f64>,
        last_error: Option<Value>,
    },
    Capture {
        ticket: CaptureTicket,
        target: String,
    },
}

#[derive(Debug)]
struct Pending {
    seq: u64,
    id: Value,
    work: Work,
    lease: Option<Lease>,
}

/// A call's lease (`ToPage::Call::lease_ms`): the page drops the call once `ms` of page clock
/// passed since `start_ms`, the page's first frame after the call arrived. A frame from before
/// the call is not used: a hidden or throttled page may have drawn it long before.
#[derive(Debug)]
struct Lease {
    ms: f64,
    start_ms: Option<f64>,
}

/// The facade state of one page.
#[derive(Debug, Default)]
pub struct Facade {
    token: Option<BridgeToken>,
    pending: Vec<Pending>,
    completed: Vec<Reply>,
}

impl Facade {
    /// A facade with no token: it refuses every call until the adapter authorizes it.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a token has been set.
    #[must_use]
    pub fn is_authorized(&self) -> bool {
        self.token.is_some()
    }

    /// Seqs of calls still pending.
    #[must_use]
    pub fn pending(&self) -> Vec<u64> {
        self.pending.iter().map(|p| p.seq).collect()
    }

    /// Replies completed since the last call.
    pub fn take_completed(&mut self) -> Vec<Reply> {
        std::mem::take(&mut self.completed)
    }

    /// Handles one frame text from the adapter.
    pub fn handle(&mut self, host: &mut dyn WebGameHost, text: &str) -> Answer {
        let _span = tracing::trace_span!("web_bridge_handle").entered();
        let frame: ToPage = match parse_frame(text) {
            Ok(frame) => frame,
            Err(error) => return Answer::Now(FromPage::Refused { error }),
        };
        match self.handle_frame(host, frame) {
            Ok(answer) => answer,
            Err(error) => Answer::Now(FromPage::Refused { error }),
        }
    }

    fn handle_frame(&mut self, host: &mut dyn WebGameHost, frame: ToPage) -> Result<Answer, BridgeError> {
        match frame {
            ToPage::Authorize {
                protocol,
                token,
                origin,
                frame,
            } => {
                check_protocol(&protocol)?;
                // Aimed at this page and frame? Checked before the token binds, so a mis-aimed
                // attach leaves the page free for the run that targets it.
                check_target(host, &origin, &frame, "authorize")?;
                let token = BridgeToken::parse(&token)
                    .map_err(|_| BridgeError::denied(DenyReason::TokenMismatch, "malformed bridge token"))?;
                match &self.token {
                    Some(held) if held.matches(token.expose()) => {}
                    Some(_) => {
                        return Err(BridgeError::denied(
                            DenyReason::TokenAlreadySet,
                            "this page is already bound to another bridge run; reload it to rebind",
                        ));
                    }
                    None => self.token = Some(token),
                }
                Ok(Answer::Now(FromPage::Authorized {
                    origin: host.origin(),
                    frame: host.frame_label(),
                }))
            }
            ToPage::Cancel { protocol, token, seq } => {
                check_protocol(&protocol)?;
                self.check_token(token.as_deref())?;
                let cancelled = self.cancel(host, seq);
                Ok(Answer::Now(FromPage::Cancelled { seq, cancelled }))
            }
            ToPage::Call {
                protocol,
                token,
                seq,
                origin,
                frame,
                request,
                lease_ms,
            } => {
                check_protocol(&protocol)?;
                self.check_token(token.as_deref())?;
                check_target(host, &origin, &frame, "call")?;
                if self.pending.iter().any(|p| p.seq == seq) {
                    return Err(BridgeError::invalid_params(format!(
                        "bridge call {seq} is already pending"
                    )));
                }
                let id = request.get("id").cloned().unwrap_or(Value::Null);
                let response = match self.dispatch(host, seq, &id, &request) {
                    Ok(Some(result)) => Some(rpc_ok(&id, result)),
                    Ok(None) => None,
                    Err(error) => Some(rpc_err(&id, &error)),
                };
                if let Some(response) = response {
                    self.completed.push(Reply { seq, response });
                } else if let Some(ms) = lease_ms.filter(|ms| ms.is_finite() && *ms >= 0.0)
                    && let Some(pending) = self.pending.iter_mut().find(|p| p.seq == seq)
                {
                    pending.lease = Some(Lease { ms, start_ms: None });
                }
                Ok(Answer::Later(seq))
            }
        }
    }

    fn check_token(&self, presented: Option<&str>) -> Result<(), BridgeError> {
        let Some(held) = &self.token else {
            return Err(BridgeError::denied(
                DenyReason::NotAuthorized,
                "the facade has not been authorized for a bridge run",
            ));
        };
        let Some(presented) = presented else {
            return Err(BridgeError::denied(
                DenyReason::TokenMissing,
                "the call carried no bridge token",
            ));
        };
        if held.matches(presented) {
            Ok(())
        } else {
            Err(BridgeError::denied(
                DenyReason::TokenMismatch,
                "the call's bridge token is not this run's",
            ))
        }
    }

    /// Cancels pending call `seq`; its reply is `web_request_cancelled`. Whether it was pending.
    /// A cancelled `play.step` stops counting: the steps queued behind it no longer wait for its
    /// frames, and the host's step budget drops to what the steps still pending need, so a paused
    /// game runs no frame for a call nobody waits for.
    pub fn cancel(&mut self, host: &mut dyn WebGameHost, seq: u64) -> bool {
        self.drop_call(
            host,
            seq,
            format!("bridge call {seq} was cancelled before it completed"),
        )
    }

    /// Removes pending call `seq` as [`cancel`](Self::cancel) does, answering `message`.
    fn drop_call(&mut self, host: &mut dyn WebGameHost, seq: u64, message: String) -> bool {
        let Some(at) = self.pending.iter().position(|p| p.seq == seq) else {
            return false;
        };
        let pending = self.pending.remove(at);
        if let Work::Step { until } = pending.work {
            self.drop_step(host, until);
        }
        let error = BridgeError::new(
            crate::error::RPC_INTERNAL_ERROR,
            WEB_REQUEST_CANCELLED,
            message,
            "the caller gave up or the bridge closed; send the request again if still wanted",
        );
        self.completed.push(Reply {
            seq,
            response: rpc_err(&pending.id, &error),
        });
        true
    }

    /// Drops every call whose lease ran out by `now_ms`, as if the adapter had cancelled it.
    fn expire_leases(&mut self, host: &mut dyn WebGameHost, now_ms: f64) {
        let mut expired = Vec::new();
        for pending in &mut self.pending {
            if let Some(lease) = &mut pending.lease {
                let start_ms = *lease.start_ms.get_or_insert(now_ms);
                if now_ms - start_ms >= lease.ms {
                    expired.push((pending.seq, lease.ms));
                }
            }
        }
        for (seq, ms) in expired {
            self.drop_call(
                host,
                seq,
                format!(
                    "bridge call {seq} outlived its {} ms lease: the adapter's cancel did not arrive",
                    ms.round()
                ),
            );
        }
    }

    /// Cancels every pending call (the bridge closed or the page is unloading).
    pub fn cancel_all(&mut self, host: &mut dyn WebGameHost) {
        for seq in self.pending() {
            self.cancel(host, seq);
        }
    }

    /// Takes a cancelled step (ending at game frame `until`, already removed from `pending`) out of
    /// the step queue. Steps run back to back, so the cancelled one covered the frames from where
    /// the step before it ends (or the current frame, if later) to `until`; every step queued
    /// behind it ends that many frames sooner. Then sets the host's budget to what is left.
    fn drop_step(&mut self, host: &mut dyn WebGameHost, until: u64) {
        let now = host.game_frame();
        let start = self
            .pending
            .iter()
            .filter_map(|p| match p.work {
                Work::Step { until: ends } if ends < until => Some(ends),
                _ => None,
            })
            .max()
            .unwrap_or(now)
            .max(now);
        let unrun = until.saturating_sub(start);
        for pending in &mut self.pending {
            if let Work::Step { until: ends } = &mut pending.work
                && *ends > until
            {
                *ends -= unrun;
            }
        }
        let still_needed = self.steps_outstanding(&*host);
        host.set_step_budget(still_needed);
    }

    /// Game frames the pending `play.step` calls still need: the furthest `until` past the current
    /// game frame.
    fn steps_outstanding(&self, host: &dyn WebGameHost) -> u64 {
        let now = host.game_frame();
        self.pending
            .iter()
            .filter_map(|p| match p.work {
                Work::Step { until } => Some(until.saturating_sub(now)),
                _ => None,
            })
            .max()
            .unwrap_or(0)
    }

    /// Advances pending work by one page frame. `now_ms` is the page clock (`performance.now()`),
    /// used for `timeout_ms` and call leases; `timeout_frames` and steps count frames. A call whose
    /// lease ran out by `now_ms` and did not complete on this frame is then dropped as a cancel would
    /// drop it (a step stops counting).
    pub fn tick(&mut self, host: &mut dyn WebGameHost, now_ms: f64) {
        let _span = tracing::trace_span!("web_bridge_tick", pending = self.pending.len()).entered();
        let mut still = Vec::with_capacity(self.pending.len());
        for mut pending in std::mem::take(&mut self.pending) {
            match advance(host, &mut pending.work, now_ms) {
                Some(Ok(result)) => self.completed.push(Reply {
                    seq: pending.seq,
                    response: rpc_ok(&pending.id, result),
                }),
                Some(Err(error)) => self.completed.push(Reply {
                    seq: pending.seq,
                    response: rpc_err(&pending.id, &error),
                }),
                None => still.push(pending),
            }
        }
        self.pending = still;
        self.expire_leases(host, now_ms);
    }

    fn park(&mut self, seq: u64, id: &Value, work: Work) -> Result<Option<Value>, BridgeError> {
        if self.pending.len() >= MAX_PENDING {
            return Err(BridgeError::new(
                crate::error::RPC_INTERNAL_ERROR,
                RATE_LIMITED,
                format!("{MAX_PENDING} bridge calls are already pending"),
                "wait for pending calls to answer before sending more",
            ));
        }
        self.pending.push(Pending {
            seq,
            id: id.clone(),
            work,
            lease: None,
        });
        Ok(None)
    }

    /// Runs one request: `Ok(Some(result))` completes it now, `Ok(None)` parked it.
    fn dispatch(
        &mut self,
        host: &mut dyn WebGameHost,
        seq: u64,
        id: &Value,
        request: &Value,
    ) -> Result<Option<Value>, BridgeError> {
        if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(BridgeError::invalid_params("the request is not JSON-RPC 2.0"));
        }
        let name = request
            .get("method")
            .and_then(Value::as_str)
            .ok_or_else(|| BridgeError::invalid_params("the request has no method"))?;
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        let Some(method) = method(name).filter(|m| available(&*host, m)) else {
            return Err(BridgeError::method_not_found(name));
        };
        match method.name {
            "agent.hello" => Ok(Some(json!({
                "protocol": AGENT_PROTOCOL,
                "bridge": BRIDGE_PROTOCOL,
                "engine": "regia",
                "platform": "web",
                "app": host.app_name(),
                "origin": host.origin(),
                "frame": host.frame_label(),
                "methods": available_methods(&*host).map(|m| m.name).collect::<Vec<_>>(),
                "capabilities": ["web_bridge", "fixed_step", "wait_until", "expect", "render_target_capture", "synthetic_input"],
                "game_frame": host.game_frame(),
            }))),
            "agent.schema" => Ok(Some(json!({
                "protocol": AGENT_PROTOCOL,
                "bridge": BRIDGE_PROTOCOL,
                "methods": available_methods(&*host).collect::<Vec<_>>(),
            }))),
            "play.pause" | "play.resume" => {
                host.set_paused(method.name == "play.pause");
                Ok(Some(
                    json!({ "paused": host.paused(), "frame": host.game_frame() }),
                ))
            }
            "play.step" => {
                let frames = match params.get("frames") {
                    None | Some(Value::Null) => 1,
                    Some(v) => v
                        .as_u64()
                        .filter(|n| (1..=MAX_STEP_FRAMES).contains(n))
                        .ok_or_else(|| {
                            BridgeError::invalid_params(format!("`frames` must be 1..={MAX_STEP_FRAMES}"))
                        })?,
                };
                if !host.paused() {
                    return Err(BridgeError::invalid_params(
                        "play.step needs a paused game: call play.pause first",
                    ));
                }
                // Steps queue behind the ones still pending; the host's budget is the total.
                let outstanding = self.steps_outstanding(&*host);
                let until = host.game_frame() + outstanding + frames;
                self.park(seq, id, Work::Step { until })?;
                host.set_step_budget(outstanding + frames);
                Ok(None)
            }
            "play.inject_input" => {
                let mut result = host.inject_input(&params)?;
                if let Value::Object(map) = &mut result {
                    map.insert("frame".into(), json!(host.game_frame()));
                    map.insert("trusted".into(), Value::Bool(false));
                    map.insert("user_activation".into(), Value::Bool(false));
                }
                Ok(Some(result))
            }
            "play.wait_until" => {
                let condition = params
                    .get("condition")
                    .filter(|c| c.is_object())
                    .cloned()
                    .ok_or_else(|| BridgeError::invalid_params("`condition` (an object) is required"))?;
                let frames = match params.get("timeout_frames") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        v.as_u64()
                            .filter(|n| (1..=MAX_WAIT_FRAMES).contains(n))
                            .ok_or_else(|| {
                                BridgeError::invalid_params(format!(
                                    "`timeout_frames` must be 1..={MAX_WAIT_FRAMES}"
                                ))
                            })?,
                    ),
                };
                // A page-clock budget only when asked for, or when there is no frame budget: a
                // frame budget alone stays deterministic on a slow or throttled page.
                let ms = match params.get("timeout_ms") {
                    None | Some(Value::Null) => frames.is_none().then_some(DEFAULT_WAIT_MS),
                    Some(v) => Some(
                        v.as_f64()
                            .filter(|ms| *ms > 0.0)
                            .ok_or_else(|| {
                                BridgeError::invalid_params("`timeout_ms` must be a positive number")
                            })?
                            .min(MAX_WAIT_MS),
                    ),
                };
                // Checked now first: a condition that already holds answers without a frame.
                let outcome = host.evaluate(&condition)?;
                if outcome.pass {
                    return Ok(Some(json!({
                        "satisfied": true, "frame": host.game_frame(), "waited_frames": 0,
                        "waited_ms": 0.0, "detail": outcome.detail,
                    })));
                }
                self.park(
                    seq,
                    id,
                    Work::Wait {
                        condition,
                        ticks: 0,
                        started_ms: None,
                        frames,
                        ms,
                        last_error: None,
                    },
                )
            }
            "play.expect" => {
                let assertions = params
                    .get("assertions")
                    .and_then(Value::as_array)
                    .ok_or_else(|| BridgeError::invalid_params("`assertions` (an array) is required"))?;
                let mut results = Vec::with_capacity(assertions.len());
                let mut passed = 0u32;
                for (i, assertion) in assertions.iter().enumerate() {
                    let name = assertion
                        .get("name")
                        .and_then(Value::as_str)
                        .map_or_else(|| format!("assertion {i}"), str::to_string);
                    let entry = match assertion.get("condition").filter(|c| c.is_object()) {
                        None => {
                            json!({ "name": name, "pass": false, "detail": null, "error": "`condition` (an object) is required" })
                        }
                        Some(condition) => match host.evaluate(condition) {
                            Ok(r) => json!({ "name": name, "pass": r.pass, "detail": r.detail }),
                            Err(e) => json!({ "name": name, "pass": false, "detail": null, "error": e }),
                        },
                    };
                    if entry["pass"] == Value::Bool(true) {
                        passed += 1;
                    }
                    results.push(entry);
                }
                let failed = results.len() as u32 - passed;
                Ok(Some(
                    json!({ "results": results, "passed": passed, "failed": failed, "pass": failed == 0 }),
                ))
            }
            "seeing.screenshot" => {
                let request = capture_request(&params)?;
                let ticket = host.begin_capture(&request)?;
                self.park(
                    seq,
                    id,
                    Work::Capture {
                        ticket,
                        target: request.target,
                    },
                )
            }
            "web.capabilities" => status_value(host.capabilities()),
            "web.package_status" => status_value(host.package_status()),
            "web.storage_status" => status_value(host.storage_status()),
            "web.lifecycle_status" => status_value(host.lifecycle_status()),
            "web.network_status" => status_value(host.network_status()),
            other => Err(BridgeError::method_not_found(other)),
        }
    }
}

/// Refuses a frame stamped for another origin (`origin_not_allowed`) or frame (`frame_mismatch`)
/// than the one this facade runs in.
fn check_target(host: &dyn WebGameHost, origin: &str, frame: &str, what: &str) -> Result<(), BridgeError> {
    let stamped = crate::policy::Origin::parse(origin).ok();
    if stamped.is_none() || stamped != crate::policy::Origin::parse(&host.origin()).ok() {
        return Err(BridgeError::denied(
            DenyReason::OriginNotAllowed,
            format!("the {what} was meant for origin `{origin}`, not this page"),
        ));
    }
    let own = host.frame_label();
    if frame != own {
        return Err(BridgeError::denied(
            DenyReason::FrameMismatch,
            format!("the {what} was meant for frame `{frame}`, not `{own}`"),
        ));
    }
    Ok(())
}

fn check_protocol(protocol: &str) -> Result<(), BridgeError> {
    if protocol == BRIDGE_PROTOCOL {
        Ok(())
    } else {
        Err(BridgeError::unsupported(
            WEB_UNSUPPORTED,
            format!("bridge protocol `{protocol}` is not `{BRIDGE_PROTOCOL}`"),
        ))
    }
}

fn status_value<T: serde::Serialize>(status: Option<T>) -> Result<Option<Value>, BridgeError> {
    let status = status
        .ok_or_else(|| BridgeError::unsupported(WEB_UNSUPPORTED, "the host stopped reporting this status"))?;
    serde_json::to_value(status).map(Some).map_err(|e| {
        BridgeError::new(
            crate::error::RPC_INTERNAL_ERROR,
            "F0001",
            format!("status encode: {e}"),
            "report a bug",
        )
    })
}

/// Whether `method` exists on this page: a `web.*` method only when the host reports its status.
fn available(host: &dyn WebGameHost, method: &WebMethod) -> bool {
    match method.status {
        None => true,
        Some(StatusKind::Capabilities) => host.capabilities().is_some(),
        Some(StatusKind::Package) => host.package_status().is_some(),
        Some(StatusKind::Storage) => host.storage_status().is_some(),
        Some(StatusKind::Lifecycle) => host.lifecycle_status().is_some(),
        Some(StatusKind::Network) => host.network_status().is_some(),
    }
}

fn available_methods(host: &dyn WebGameHost) -> impl Iterator<Item = &'static WebMethod> + '_ {
    WEB_METHODS.iter().filter(move |m| available(host, m))
}

fn capture_request(params: &Value) -> Result<CaptureRequest, BridgeError> {
    let target = params
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("window")
        .to_string();
    let dim = |key: &str| -> Result<Option<u32>, BridgeError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_u64()
                .filter(|n| (1..=8192).contains(n))
                .map(|n| Some(n as u32))
                .ok_or_else(|| BridgeError::invalid_params(format!("`{key}` must be 1..=8192"))),
        }
    };
    let (width, height) = (dim("width")?, dim("height")?);
    match target.as_str() {
        "window" => Ok(CaptureRequest {
            target,
            entity: None,
            size: None,
        }),
        "offscreen" | "camera" => {
            let entity = params.get("entity").and_then(Value::as_u64);
            if target == "camera" && entity.is_none() {
                return Err(BridgeError::invalid_params("target \"camera\" needs `entity`"));
            }
            Ok(CaptureRequest {
                target,
                entity,
                size: Some((width.unwrap_or(256), height.unwrap_or(144))),
            })
        }
        other => Err(BridgeError::unsupported(
            WEB_UNSUPPORTED,
            format!(
                "screenshot target `{other}` is not available in a browser game (window, offscreen, camera)"
            ),
        )),
    }
}

fn advance(host: &mut dyn WebGameHost, work: &mut Work, now_ms: f64) -> Option<Result<Value, BridgeError>> {
    match work {
        Work::Step { until } => (host.game_frame() >= *until)
            .then(|| Ok(json!({ "frame": host.game_frame(), "paused": host.paused() }))),
        Work::Wait {
            condition,
            ticks,
            started_ms,
            frames,
            ms,
            last_error,
        } => {
            let start_ms = *started_ms.get_or_insert(now_ms);
            // Page frames waited (a paused game still counts down its budget).
            *ticks += 1;
            let waited_frames = *ticks;
            let waited_ms = (now_ms - start_ms).max(0.0);
            let detail = match host.evaluate(condition) {
                Ok(r) if r.pass => {
                    return Some(Ok(json!({
                        "satisfied": true, "frame": host.game_frame(), "waited_frames": waited_frames,
                        "waited_ms": waited_ms, "detail": r.detail,
                    })));
                }
                Ok(r) => r.detail,
                Err(e) => {
                    *last_error = serde_json::to_value(e).ok();
                    Value::Null
                }
            };
            let out_of_frames = frames.is_some_and(|limit| waited_frames >= limit);
            let out_of_time = ms.is_some_and(|limit| waited_ms >= limit);
            // Out of budget answers the native result shape (`satisfied: false`), not an error.
            (out_of_frames || out_of_time).then(|| {
                Ok(json!({
                    "satisfied": false, "frame": host.game_frame(), "waited_frames": waited_frames,
                    "waited_ms": waited_ms, "last_error": last_error.take(), "detail": detail,
                }))
            })
        }
        Work::Capture { ticket, target } => match host.poll_capture(*ticket)? {
            Err(e) => Some(Err(e)),
            Ok(image) => Some(encode_capture(&image, target)),
        },
    }
}

fn encode_capture(image: &CapturedImage, target: &str) -> Result<Value, BridgeError> {
    let fail = |msg: String| {
        BridgeError::new(
            crate::error::RPC_INTERNAL_ERROR,
            WEB_CAPTURE_FAILED,
            msg,
            "check web.lifecycle_status for a lost context",
        )
    };
    let expected = image.width as usize * image.height as usize * 4;
    if image.width == 0 || image.height == 0 || image.rgba.len() != expected {
        return Err(fail(format!(
            "readback of {} bytes does not match {}x{} RGBA8",
            image.rgba.len(),
            image.width,
            image.height
        )));
    }
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, image.width, image.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| fail(format!("png: {e}")))?;
        writer
            .write_image_data(&image.rgba)
            .map_err(|e| fail(format!("png: {e}")))?;
        writer.finish().map_err(|e| fail(format!("png: {e}")))?;
    }
    Ok(json!({
        "width": image.width,
        "height": image.height,
        "mime": "image/png",
        "png_base64": crate::base64::encode(&png_bytes),
        "target": target,
        "capture": "render_target",
    }))
}
