// SPDX-License-Identifier: MPL-2.0
//! Browser games behind this crate's agent endpoint (spec 141 § 10, ADR-11328).
//!
//! The agent connects to the usual loopback endpoint ([`crate::server::start`]: bearer token, no
//! `Origin` header) and every request is answered by a browser page through
//! `regia_web_bridge::devtools::WebBridge`, which checks the page's origin, frame, token and the
//! method's permission before the request leaves this process. The browser never listens.
//!
//! ```text
//! regia mcp / agent call ── ws://127.0.0.1:<port> (token) ──► server inbox ──► serve() ──► WebBridge ──► page
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::RecvTimeoutError;
use regia_web_bridge::devtools::{DevtoolsTransport, WebBridge};

use crate::protocol::{Response, RpcError};
use crate::server::{Inbound, Server};

pub use regia_web_bridge as bridge;

/// How often [`serve`] looks at its stop flag while the inbox is empty.
const STOP_POLL: Duration = Duration::from_millis(100);

/// Time kept back from the connection's deadline when the adapter waits for the page: the cancel
/// frame and the answer must reach the caller before the connection gives up with `F0006`.
pub const ANSWER_MARGIN: Duration = Duration::from_secs(2);

/// Requests [`serve`] holds with their arrival time while one is in flight. Each connection has at
/// most one request (and a few notifications) queued, so this is never full in practice; when it
/// is, the server's own inbox backs up and answers `F0006` as for a busy app.
const ARRIVED_CAPACITY: usize = 4 * crate::server::MAX_CONNECTIONS * crate::server::MAX_QUEUED_NOTIFICATIONS;

/// Answers one request from the server's inbox through `bridge`, as if it arrived just now (see
/// [`answer_since`]).
pub fn answer<T: DevtoolsTransport>(bridge: &mut WebBridge<T>, inbound: Inbound) {
    answer_since(bridge, inbound, Instant::now());
}

/// Answers one request that reached the server's inbox at `arrived` through `bridge`. A request
/// whose caller already gave up (it answered `F0006` or closed) is skipped, as the in-process
/// dispatcher does; a notification is forwarded and its answer dropped.
///
/// The connection answers `F0006` once the request's deadline (`params.timeout_ms` plus 5 s, or
/// 30 s) has passed since `arrived`, so the adapter waits for the page only for what is left of it
/// less [`ANSWER_MARGIN`]: past that the page is told to drop the call while the caller still
/// waits, and a paused game never steps for a caller that has gone.
pub fn answer_since<T: DevtoolsTransport>(bridge: &mut WebBridge<T>, inbound: Inbound, arrived: Instant) {
    if crate::server::take_abandoned(&inbound.reply) {
        return;
    }
    let _span = tracing::debug_span!("agent_web_bridge", method = %inbound.request.method).entered();
    let id = inbound.request.id.clone();
    let limit = crate::server::timeout_for(&inbound.request)
        .saturating_sub(arrived.elapsed())
        .saturating_sub(ANSWER_MARGIN);
    let routed = match serde_json::to_value(&inbound.request) {
        Ok(request) => bridge.route_within(&request, limit),
        Err(e) => {
            let response = Response::err(
                id.unwrap_or(serde_json::Value::Null),
                RpcError::internal(format!("encode the request for the browser: {e}")),
            );
            let _ = inbound.reply.send(response);
            return;
        }
    };
    let Some(id) = id else { return };
    let response = serde_json::from_value::<Response>(routed).unwrap_or_else(|e| {
        Response::err(
            id,
            RpcError::internal(format!("the browser's answer is not JSON-RPC: {e}")),
        )
    });
    let _ = inbound.reply.send(response);
}

/// Serves `server`'s requests through `bridge` until `stop` is set (checked at least every 100 ms
/// while idle) or the bridge is lost (`WebBridge::is_lost`: a cancel frame could not reach the
/// page, so the endpoint stops taking requests for it). Run it on its own thread; one request is in
/// flight at a time, in arrival order.
///
/// A helper thread takes each request off the inbox as it arrives and notes the time, so a request
/// that waited behind a slow one gets only what is left of its deadline ([`answer_since`]).
pub fn serve<T: DevtoolsTransport>(server: &Server, bridge: &mut WebBridge<T>, stop: &AtomicBool) {
    let (arrived_tx, arrived_rx) = crossbeam_channel::bounded::<(Instant, Inbound)>(ARRIVED_CAPACITY);
    // Set when serving ends for a lost bridge, so the helper thread stops too.
    let ended = AtomicBool::new(false);
    let running = || !stop.load(Ordering::Relaxed) && !ended.load(Ordering::Relaxed);
    std::thread::scope(|scope| {
        let inbox = &server.inbox;
        let stamper = std::thread::Builder::new()
            .name("regia-agent-web-bridge-inbox".into())
            .spawn_scoped(scope, move || {
                while running() {
                    match inbox.recv_timeout(STOP_POLL) {
                        Ok(inbound) => {
                            if arrived_tx.send((Instant::now(), inbound)).is_err() {
                                break;
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
        if let Err(e) = stamper {
            // No helper thread: answer straight from the inbox, timing each request from when it
            // is taken.
            tracing::warn!(target: "regia_agent", "web bridge inbox thread: {e}");
            while running() && !bridge.is_lost() {
                match inbox.recv_timeout(STOP_POLL) {
                    Ok(inbound) => answer(bridge, inbound),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            report_lost(bridge);
            return;
        }
        while running() && !bridge.is_lost() {
            match arrived_rx.recv_timeout(STOP_POLL) {
                Ok((arrived, inbound)) => answer_since(bridge, inbound, arrived),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        report_lost(bridge);
        ended.store(true, Ordering::Relaxed);
        // Unblocks a helper waiting for room, so the scope can join it.
        drop(arrived_rx);
    });
}

/// Logs that serving ended because `bridge` is lost.
fn report_lost<T: DevtoolsTransport>(bridge: &WebBridge<T>) {
    if bridge.is_lost() {
        tracing::error!(
            target: "regia_agent",
            "the web bridge is lost: a cancel frame could not reach the page; the endpoint stops"
        );
    }
}

/// Starts the agent endpoint for a browser page: a loopback server with a fresh token, advertised
/// in `project_dir`'s agent directory (`.regia/agent/endpoint.json` and `token`, as a running app
/// advertises itself), so `regia agent call` and `regia mcp --attach` reach the page. Serves
/// through `bridge` until `stop` is set or the bridge is lost ([`serve`]), then withdraws the
/// advertisement if it is still ours.
/// `on_ready` gets the endpoint URL once it is advertised.
pub fn advertise_and_serve<T: DevtoolsTransport>(
    project_dir: &std::path::Path,
    bridge: &mut WebBridge<T>,
    stop: &AtomicBool,
    on_ready: impl FnOnce(&str),
) -> std::io::Result<()> {
    let token = crate::endpoint::new_token();
    let server = crate::server::start(token.clone())?;
    let dir = crate::endpoint::agent_dir(project_dir);
    let url = format!("ws://{}", server.addr);
    let advertised = crate::protocol::Endpoint {
        url: url.clone(),
        pid: std::process::id(),
        protocol: crate::protocol::PROTOCOL_VERSION.into(),
        token_file: dir.join("token").display().to_string(),
        app: "web-bridge".into(),
    };
    crate::endpoint::write(&dir, &advertised, &token)?;
    on_ready(&url);
    serve(&server, bridge, stop);
    crate::endpoint::remove_if_advertising(&dir, &url);
    Ok(())
}
