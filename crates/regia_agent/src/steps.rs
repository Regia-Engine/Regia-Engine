// SPDX-License-Identifier: MPL-2.0
//! `agent.steps` (ADR-16282): an ordered list of method calls run in one call.
//!
//! The work is split between the two sides of the protocol. The world checks the whole list
//! first ([`check`]): its shape, that no step is another `agent.steps`, that every method
//! exists, and that the session (and a scoped token) holds every permission the steps need. A
//! read-only session refuses a list with an edit in it before any step runs. The connection
//! thread then forwards the steps one at a time, each through the normal dispatcher path (scope,
//! permission, contract, rate limit, audit), and waits for each answer before it sends the
//! next ([`serve`]). Waiting on the connection thread means a step that answers in a later
//! frame (a `wait_until`, a `play.step`, a window screenshot) blocks the list, not the app. One
//! overall deadline (the call's `timeout_ms`) covers the check and every step.

use std::time::Instant;

use crossbeam_channel::{Sender, bounded};
use regia_app::prelude::*;
use serde_json::{Value, json};

use crate::frame_watch::{FrameClock, FrameWatch};
use crate::protocol::{self, Request, Response, RpcError};
use crate::schema::{self, Permission};
use crate::server::{ConnectionGuard, Forwarded, NoAnswer};

/// The method name.
pub const METHOD: &str = "agent.steps";

/// Most steps in one list.
pub const MAX_STEPS: usize = 64;

/// Reply channels of `agent.steps` checks a WebSocket connection queued and will run. A check
/// that arrives any other way (the in-process and hosted transports, which answer one method per
/// call) finds no entry and is refused, so a caller never receives a plan in place of results.
/// Matched by channel identity, as the abandoned-request list in `server`.
static CONNECTION_RUNS: std::sync::Mutex<Vec<Sender<Response>>> = std::sync::Mutex::new(Vec::new());

/// Most connection runs remembered at once (one per connection is the normal case).
const MAX_CONNECTION_RUNS: usize = 256;

fn mark_connection_run(reply: &Sender<Response>) {
    let mut runs = CONNECTION_RUNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if runs.len() >= MAX_CONNECTION_RUNS {
        runs.remove(0);
    }
    runs.push(reply.clone());
}

fn take_connection_run(reply: &Sender<Response>) -> bool {
    let mut runs = CONNECTION_RUNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match runs.iter().position(|kept| kept.same_channel(reply)) {
        Some(at) => {
            runs.swap_remove(at);
            true
        }
        None => false,
    }
}

/// One parsed step.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Step {
    /// The method to call.
    pub method: String,
    /// Its parameters (an object; `{}` when the step gave none).
    pub params: Value,
}

/// Parses `params.steps`: 1..=[`MAX_STEPS`] objects, each with a nonempty string `method` and an
/// optional object `params`. A step naming `agent.steps` (directly, or as an `agent.call_tool`
/// target) is refused: lists do not nest.
pub(crate) fn parse(params: &Value) -> Result<Vec<Step>, RpcError> {
    let list = params
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::invalid_params("`steps` must be an array of { method, params } objects"))?;
    if list.is_empty() || list.len() > MAX_STEPS {
        return Err(RpcError::invalid_params(format!(
            "`steps` must hold 1..={MAX_STEPS} steps (got {})",
            list.len()
        )));
    }
    let mut steps = Vec::with_capacity(list.len());
    for (index, entry) in list.iter().enumerate() {
        let no_method = || {
            step_error(
                index,
                RpcError::invalid_params("each step needs a nonempty string `method`"),
            )
        };
        let method = entry
            .get("method")
            .and_then(Value::as_str)
            .ok_or_else(no_method)?;
        if method.trim().is_empty() {
            return Err(no_method());
        }
        let params = match entry.get("params") {
            None | Some(Value::Null) => json!({}),
            Some(value) if value.is_object() => value.clone(),
            Some(_) => {
                return Err(step_error(
                    index,
                    RpcError::invalid_params("a step's `params` must be an object"),
                ));
            }
        };
        let nested = method == METHOD
            || (method == "agent.call_tool"
                && crate::agent_tools::resolve_call_target(&params)
                    .is_ok_and(|(target, _)| target == METHOD));
        if nested {
            return Err(step_error(
                index,
                RpcError::invalid_params("a step cannot be another agent.steps call"),
            ));
        }
        steps.push(Step {
            method: method.to_string(),
            params,
        });
    }
    Ok(steps)
}

/// Orders the permission classes from least to most power, for naming the list's highest class.
pub(crate) fn rank(permission: Permission) -> u8 {
    match permission {
        Permission::Read => 0,
        Permission::Play => 1,
        Permission::Assets => 2,
        Permission::EditScene => 3,
        Permission::Tools => 4,
        Permission::Build => 5,
        Permission::Review => 6,
    }
}

/// Names the failing step in an error: `step <i> (<method>): <message>`, plus `data.step`.
fn step_error(index: usize, mut error: RpcError) -> RpcError {
    error.message = format!("step {index}: {}", error.message);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("step".into(), json!(index));
    } else {
        error.data = Some(json!({ "step": index }));
    }
    error
}

/// The method a step really calls: an `agent.call_tool` step is its target.
fn target_of(step: &Step) -> Result<String, RpcError> {
    if step.method == "agent.call_tool" {
        return crate::agent_tools::resolve_call_target(&step.params).map(|(target, _)| target);
    }
    Ok(step.method.clone())
}

/// The world side of `agent.steps`: checks the whole list against this session before any step
/// runs, and answers the plan the connection then runs. See the module docs.
pub(crate) fn check(world: &mut World, params: &Value, reply: &Sender<Response>) -> Result<Value, RpcError> {
    if !take_connection_run(reply) {
        return Err(RpcError::new(
            protocol::UNSUPPORTED,
            "F0004",
            "agent.steps runs over a WebSocket connection",
            "connect with `regia agent`, `regia mcp` or a WebSocket client; this transport runs one method per call",
        ));
    }
    let steps = parse(params)?;
    let permissions = world
        .get_resource_or_insert_with::<crate::safety::AgentPermissions>(Default::default)
        .clone();
    let scope = crate::scope::current_caller(world);
    let mut needed: Vec<Permission> = Vec::new();
    let mut methods = Vec::with_capacity(steps.len());
    for (index, step) in steps.iter().enumerate() {
        let mut target = target_of(step).map_err(|e| step_error(index, e))?;
        if let Some(method) = crate::agent_tools::alias_target(world, &target) {
            target = method.to_owned();
        }
        let mut row = schema::method(&target).cloned();
        if row.is_none() {
            row = world
                .get_resource::<crate::extension::AgentExtension>()
                .and_then(|ext| ext.method_schema(&target).cloned());
        }
        if row.is_none() {
            row = crate::plugins::extension_schema(world, &target);
        }
        let Some(row) = row else {
            return Err(step_error(
                index,
                RpcError::not_found(
                    format!("no method {target}"),
                    "agent.find_tool lists every method",
                ),
            ));
        };
        if let Some(scope) = &scope
            && (!scope.allows_method(row.name) || !scope.allows_permission(row.permission))
        {
            return Err(step_error(index, scope.denied_error(row.name, row.permission)));
        }
        if !permissions.allows(row.permission) {
            return Err(step_error(index, permissions.denied_error(row.permission)));
        }
        if !needed.contains(&row.permission) {
            needed.push(row.permission);
        }
        methods.push(step.method.clone());
    }
    needed.sort_by_key(|p| rank(*p));
    let highest = needed.last().copied().unwrap_or(Permission::Read);
    Ok(json!({
        "steps": steps.len(),
        "methods": methods,
        "permission": highest.name(),
        "permissions": needed.iter().map(|p| p.name()).collect::<Vec<_>>(),
    }))
}

/// How one forwarded call ended.
enum CallEnd {
    /// The world answered (or the call was refused, busy or timed out: an error answer).
    Answer(Result<Value, RpcError>),
    /// The connection must close (the app is shutting down, or the request was refused outright).
    Close(Option<RpcError>),
}

fn timeout_error(deadline_ms: u128) -> RpcError {
    RpcError::new(
        protocol::TIMEOUT,
        "F0006",
        format!("agent.steps: no answer within its {deadline_ms} ms overall timeout"),
        "pass a larger params.timeout_ms for lists that wait",
    )
}

/// Forwards one request and waits for its answer until `deadline`. An unanswered request is
/// marked abandoned so the world never runs it late. A step that needs a frame ends early when the
/// app draws none (ADR-16903), unless `patient` and a frame is in progress.
#[allow(clippy::too_many_arguments)]
fn forward_one<C>(
    caller: &C,
    request: Request,
    deadline: Instant,
    total_ms: u128,
    connection: &mut ConnectionGuard,
    frames: Option<&FrameClock>,
    patient: bool,
    forward: &mut impl FnMut(&C, Request, Sender<Response>) -> Forwarded,
    mark_check: bool,
) -> CallEnd {
    let (reply_tx, reply_rx) = bounded(1);
    let kept = reply_tx.clone();
    let wakes = crate::server::may_cancel(&request.method);
    let watch = FrameWatch::new(frames, &request.method, &request.params, patient, Instant::now());
    let method = watch.as_ref().map(|_| request.method.clone());
    if mark_check {
        mark_connection_run(&reply_tx);
    }
    let forwarded = if connection.track(&reply_tx, &request.method) {
        forward(caller, request, reply_tx)
    } else {
        Forwarded::Busy(crate::server::connection_capacity_error())
    };
    match forwarded {
        Forwarded::Sent => {
            if wakes {
                crate::render_out::note_cancel_request();
            }
        }
        Forwarded::Refused(error) => {
            crate::server::take_connection(&kept);
            take_connection_run(&kept);
            return CallEnd::Close(Some(error));
        }
        Forwarded::Busy(error) => {
            crate::server::take_connection(&kept);
            take_connection_run(&kept);
            return CallEnd::Answer(Err(error));
        }
        Forwarded::Closed => {
            crate::server::take_connection(&kept);
            take_connection_run(&kept);
            return CallEnd::Close(None);
        }
    }
    let left = deadline.saturating_duration_since(Instant::now());
    let answered = crate::server::await_answer(&reply_rx, left, Some(&kept), watch.as_ref());
    crate::server::take_connection(&kept);
    match answered {
        Ok(response) => CallEnd::Answer(match response.error {
            Some(error) => Err(error),
            None => Ok(response.result.unwrap_or(Value::Null)),
        }),
        Err(NoAnswer::NoFrame(stall)) => {
            take_connection_run(&kept);
            CallEnd::Answer(Err(stall.error(method.as_deref().unwrap_or_default())))
        }
        Err(NoAnswer::TimedOut) => {
            take_connection_run(&kept);
            crate::server::abandon(kept);
            CallEnd::Answer(Err(timeout_error(total_ms)))
        }
    }
}

/// How a served list ends for the connection.
pub(crate) enum Served {
    /// The list's answer; the connection carries on.
    Answer(Response),
    /// The connection must close, after sending this error first when there is one.
    Close(Option<Response>),
}

/// The connection side of `agent.steps`: checks the list in the world, then runs each step in
/// order and stops at the first error. Answers `{ ok, completed, failed_step, permission,
/// results }`.
pub(crate) fn serve<C>(
    caller: &C,
    request: Request,
    connection: &mut ConnectionGuard,
    frames: Option<&FrameClock>,
    forward: &mut impl FnMut(&C, Request, Sender<Response>) -> Forwarded,
) -> Served {
    let id = request.id.clone().unwrap_or(Value::Null);
    let timeout = crate::server::timeout_for(&request);
    let total_ms = timeout.as_millis();
    let deadline = Instant::now() + timeout;
    let params = request.params.clone();
    let patient = crate::frame_watch::asks_for_more_time(&params);
    let plan = match forward_one(
        caller, request, deadline, total_ms, connection, frames, patient, forward, true,
    ) {
        CallEnd::Answer(Ok(plan)) => plan,
        CallEnd::Answer(Err(error)) => return Served::Answer(Response::err(id, error)),
        CallEnd::Close(error) => return Served::Close(error.map(|e| Response::err(id, e))),
    };
    let steps = match parse(&params) {
        Ok(steps) => steps,
        Err(error) => return Served::Answer(Response::err(id, error)),
    };
    let mut results = Vec::with_capacity(steps.len());
    let mut failed = None;
    for (index, step) in steps.into_iter().enumerate() {
        let sub = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(format!("{}#{index}", id_text(&id)))),
            method: step.method.clone(),
            params: step.params,
        };
        let end = if Instant::now() >= deadline {
            CallEnd::Answer(Err(timeout_error(total_ms)))
        } else {
            forward_one(
                caller, sub, deadline, total_ms, connection, frames, patient, forward, false,
            )
        };
        match end {
            CallEnd::Answer(Ok(value)) => {
                results.push(json!({ "step": index, "method": step.method, "result": value }));
            }
            CallEnd::Answer(Err(error)) => {
                results.push(json!({ "step": index, "method": step.method, "error": error }));
                failed = Some(index);
                break;
            }
            CallEnd::Close(error) => return Served::Close(error.map(|e| Response::err(id, e))),
        }
    }
    let completed = results.len() - usize::from(failed.is_some());
    Served::Answer(Response::ok(
        id,
        json!({
            "ok": failed.is_none(),
            "completed": completed,
            "failed_step": failed,
            "permission": plan.get("permission").cloned().unwrap_or(Value::Null),
            "results": results,
        }),
    ))
}

/// The outer id as text, for the steps' own ids (`<id>#<index>`).
fn id_text(id: &Value) -> String {
    match id {
        Value::String(text) => text.chars().take(64).collect(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_parsed_and_bounded() {
        let ok = parse(&json!({"steps": [
            {"method": "play.start"},
            {"method": "play.step", "params": {"frames": 5}},
        ]}))
        .expect("parses");
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[0].params, json!({}));
        assert_eq!(ok[1].params, json!({"frames": 5}));
        for bad in [
            json!({}),
            json!({"steps": []}),
            json!({"steps": "play.start"}),
            json!({"steps": [{"params": {}}]}),
            json!({"steps": [{"method": ""}]}),
            json!({"steps": [{"method": "play.start", "params": [1]}]}),
            json!({"steps": vec![json!({"method": "agent.hello"}); MAX_STEPS + 1]}),
        ] {
            let error = parse(&bad).expect_err("refused");
            assert_eq!(error.code, protocol::INVALID_PARAMS, "{bad}");
        }
    }

    #[test]
    fn lists_do_not_nest() {
        let direct = parse(&json!({"steps": [
            {"method": "agent.hello"},
            {"method": "agent.steps", "params": {"steps": [{"method": "agent.hello"}]}},
        ]}))
        .expect_err("nested");
        assert!(direct.message.starts_with("step 1:"), "{}", direct.message);
        assert_eq!(direct.data.as_ref().and_then(|d| d.get("step")), Some(&json!(1)));
        let through_call_tool = parse(&json!({"steps": [
            {"method": "agent.call_tool", "params": {"name": "agent.steps", "params": {}}},
        ]}))
        .expect_err("nested through call_tool");
        assert!(
            through_call_tool
                .message
                .contains("cannot be another agent.steps")
        );
    }

    #[test]
    fn permission_ranks_order_the_classes() {
        let all = [
            Permission::Review,
            Permission::Read,
            Permission::EditScene,
            Permission::Play,
            Permission::Build,
            Permission::Assets,
            Permission::Tools,
        ];
        let mut sorted = all;
        sorted.sort_by_key(|p| rank(*p));
        assert_eq!(sorted[0], Permission::Read);
        assert_eq!(sorted[6], Permission::Review);
        assert!(rank(Permission::EditScene) > rank(Permission::Play));
    }

    #[test]
    fn a_check_without_a_connection_run_is_refused() {
        let mut world = World::new();
        let (reply, _rx) = bounded(1);
        let error = check(&mut world, &json!({"steps": [{"method": "agent.hello"}]}), &reply)
            .expect_err("no connection run");
        assert_eq!(error.code, protocol::UNSUPPORTED);
        mark_connection_run(&reply);
        let plan = check(&mut world, &json!({"steps": [{"method": "agent.hello"}]}), &reply).expect("plan");
        assert_eq!(plan["permission"], "read");
        assert_eq!(plan["steps"], 1);
    }
}
