// SPDX-License-Identifier: MPL-2.0
//! The serve side of the local transport (spec 23 § 2): the bearer handshake and the
//! per-connection JSON-RPC loop. Only platforms with a local transport run this (Linux, macOS,
//! Windows); Android has no local connections to serve.

use std::cell::Cell;
use std::io::{self, Write};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded};
use serde::Deserialize;

use crate::frame_watch::FrameWatch;
use crate::local::{
    HANDSHAKE_ACCEPTED, HANDSHAKE_REFUSED, MAX_FRAME_BYTES, MAX_HANDSHAKE_BYTES, over_cap_answer,
    read_frame_before, read_frame_phased, write_frame,
};
use crate::platform::LocalStream;
use crate::protocol::Response;
use crate::render_out::RenderOutBoard;
use crate::server::{self, Inbound};
use crate::transport::{
    Expired, FAREWELL_TIMEOUT, ListenerRules, TransportLimits, deadline_after, is_timeout, time_left,
};

/// The client's bearer-token handshake: the first frame of every local connection must be
/// exactly this object, with the token the endpoint's `token` file holds, in at most
/// `MAX_HANDSHAKE_BYTES`. The server answers [`HANDSHAKE_ACCEPTED`] or, the way the WebSocket
/// handshake answers 401, [`HANDSHAKE_REFUSED`] and closes (ADR-5878).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BearerHandshake {
    bearer: String,
}

/// Serves one local connection with the default fast-quit policy. Only the Unix-socket tests
/// in `local::tests` call it, so it carries their cfg: on Windows it would be dead code.
#[cfg(all(test, any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
pub(crate) fn serve_connection(
    stream: LocalStream,
    token: &str,
    inbox: &Sender<Inbound>,
    board: Option<&RenderOutBoard>,
) {
    let rules = ListenerRules::new(TransportLimits::default(), true);
    serve_connection_with_rules(stream, token, inbox, board, &rules);
}

/// Answers the handshake of a client over the cap with the reason, whatever token it presents,
/// then closes. The handshake is read first: a socket closed with unread bytes drops the answer.
pub(crate) fn refuse_over_cap(mut stream: LocalStream, why: &str) {
    let deadline = deadline_after(Instant::now(), FAREWELL_TIMEOUT);
    if let Ok(Some(_)) = read_frame_before(&mut stream, MAX_HANDSHAKE_BYTES, deadline) {
        // Best effort: the peer may be gone already.
        let _ = write_frame_within(&mut stream, over_cap_answer(why).as_bytes(), FAREWELL_TIMEOUT);
    }
}

/// Writes one frame within `limit` in total, however many writes it takes; a peer that does not
/// take it in time is [`io::ErrorKind::TimedOut`].
fn write_frame_within(stream: &mut LocalStream, payload: &[u8], limit: Duration) -> io::Result<()> {
    struct Within<'a> {
        stream: &'a mut LocalStream,
        deadline: Instant,
    }
    impl Write for Within<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let left = time_left(self.deadline, Instant::now())?;
            self.stream.set_write_timeout(Some(left))?;
            match self.stream.write(buf) {
                Err(err) if is_timeout(&err) => Err(io::ErrorKind::TimedOut.into()),
                other => other,
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            self.stream.flush()
        }
    }
    let deadline = deadline_after(Instant::now(), limit);
    write_frame(&mut Within { stream, deadline }, payload)
}

/// What the wait for the next request came to.
enum Incoming {
    Request(String),
    /// The client idled past the limit, or stopped inside a request.
    Expired(Expired),
    /// A clean close or a violation.
    Ended,
}

/// Reads the next request: the idle limit until its first byte, then the request's own deadline.
fn read_request(stream: &mut LocalStream, limits: &TransportLimits) -> Incoming {
    let phase = Cell::new(Expired::Idle);
    let started = || {
        phase.set(Expired::Request);
        Some(deadline_after(Instant::now(), limits.request_read))
    };
    let idle = deadline_after(Instant::now(), limits.idle);
    match read_frame_phased(stream, MAX_FRAME_BYTES, Some(idle), started, Instant::now) {
        Ok(Some(text)) => Incoming::Request(text),
        Err(err) if is_timeout(&err) => Incoming::Expired(phase.get()),
        Ok(None) | Err(_) => Incoming::Ended,
    }
}

/// Ends a connection whose client ran out of time. A half-sent request is answered with a
/// JSON-RPC error without an id; an idle client just finds the connection closed, since a frame it
/// did not ask for would be read as the answer to its next request.
fn close_expired(stream: &mut LocalStream, rules: &ListenerRules, expired: Expired) {
    rules.stats.expired(expired, "local");
    if expired == Expired::Request {
        let error = crate::protocol::RpcError::new(
            crate::protocol::INVALID_REQUEST,
            expired.code(),
            expired.why(),
            "send each request whole; the connection is closed",
        );
        if let Ok(text) = serde_json::to_string(&Response::err(serde_json::Value::Null, error)) {
            // Best effort: the peer may be gone already.
            let _ = write_frame_within(stream, text.as_bytes(), FAREWELL_TIMEOUT);
        }
    }
}

/// Serves one local connection: the bearer-token handshake, then JSON-RPC frames until the
/// peer disconnects or a violation ends the connection. Mirrors `server::serve_connection_with_rules`:
/// requests queue for the world with the request's own timeout, notifications are bounded by
/// `server::MAX_QUEUED_NOTIFICATIONS`, a request the world does not take in time is
/// answered F0006 and marked abandoned so the world skips it later, and an unanswered
/// `quit.request { mode: "fast" }` ends the process with exit code 5 when `allow_fast_quit` is
/// set and the app thread has neither claimed it nor begun a deliberate exit (ADR-14183, ADR-14627).
/// A queued `render.out_cancel` or `agent.job_cancel` wakes an app thread waiting on a stalled
/// render-out output (ADR-2396), as it does over the WebSocket.
///
/// Every wait on the peer is bounded by the rules' [`TransportLimits`] (ADR-16022): the handshake
/// and each request must arrive whole within their deadline in total (each read gets only the time
/// left), a reply must be taken within its own, and a connection without a request ends at the idle
/// limit, so a silent or trickling peer cannot hold a connection slot.
pub(crate) fn serve_connection_with_rules(
    mut stream: LocalStream,
    token: &str,
    inbox: &Sender<Inbound>,
    board: Option<&RenderOutBoard>,
    rules: &ListenerRules,
) {
    let limits = &rules.limits;
    let deadline = deadline_after(Instant::now(), limits.handshake);
    let handshake = match read_frame_before(&mut stream, MAX_HANDSHAKE_BYTES, deadline) {
        Ok(Some(frame)) => Some(frame),
        // A clean close before any frame (a liveness probe): nothing to answer.
        Ok(None) => return,
        Err(_) => None,
    };
    let accepted = handshake.as_deref().is_some_and(|frame| {
        serde_json::from_str::<BearerHandshake>(frame)
            .is_ok_and(|hello| server::constant_time_eq(hello.bearer.as_bytes(), token.as_bytes()))
    });
    if !accepted {
        tracing::warn!(target: "regia_agent", "rejected unauthorized local connection");
        // Best effort: the peer may be gone already.
        let _ = write_frame_within(&mut stream, HANDSHAKE_REFUSED.as_bytes(), FAREWELL_TIMEOUT);
        return;
    }
    if write_frame_within(&mut stream, HANDSHAKE_ACCEPTED.as_bytes(), limits.reply_write).is_err() {
        return;
    }
    let mut connection = server::ConnectionGuard::new();
    if connection.local_stream(&stream).is_err() {
        return;
    }
    if rules.assistant {
        connection.assistant();
        let (reply, _answer) = crossbeam_channel::bounded(1);
        let request = crate::protocol::Request {
            jsonrpc: "2.0".into(),
            id: None,
            method: "project.seat".into(),
            params: serde_json::json!({}),
        };
        if !connection.track(&reply, &request.method) {
            return;
        }
        let tracked = reply.clone();
        if inbox
            .send_timeout(Inbound { request, reply }, server::HANDSHAKE_TIMEOUT)
            .is_err()
        {
            server::take_connection(&tracked);
            return;
        }
        server::wake_app();
    }
    let mut queued_notes: std::collections::VecDeque<Receiver<Response>> = std::collections::VecDeque::new();
    while connection.next_request() {
        let text = match read_request(&mut stream, limits) {
            Incoming::Request(text) => text,
            Incoming::Expired(expired) => {
                close_expired(&mut stream, rules, expired);
                break;
            }
            Incoming::Ended => break,
        };
        if !connection.is_open() {
            break;
        }
        let request = match server::parse_request(&text) {
            Ok(request) => request,
            Err(response) => {
                if send_response(&mut stream, rules, &response).is_err() {
                    break;
                }
                continue;
            }
        };
        let id = request.id.clone();
        let timeout = server::timeout_for(&request);
        let fast_quit = rules.allow_fast_quit && server::is_fast_quit(&request);
        // A request that may cancel a render-out also wakes an app thread waiting on a stalled
        // render-out output, once it is queued, as on the WebSocket path (ADR-2396).
        let wakes = server::may_cancel(&request.method);
        let board_params = board
            .filter(|_| request.method == "render.out_progress" && request.jsonrpc == "2.0")
            .filter(|_| {
                matches!(
                    request.id,
                    Some(serde_json::Value::String(_) | serde_json::Value::Number(_))
                )
            })
            .map(|board| (board, request.params.clone()));
        let watch = FrameWatch::new(
            board.map(RenderOutBoard::frames),
            &request.method,
            &request.params,
            false,
            std::time::Instant::now(),
        );
        let method = watch.as_ref().map(|_| request.method.clone());
        let (reply_tx, reply_rx) = bounded(1);
        let kept = id.as_ref().map(|_| reply_tx.clone());
        if fast_quit {
            server::track_fast_quit(&reply_tx);
        }
        let tracked = connection.track(&reply_tx, &request.method);
        let tracked_reply = reply_tx.clone();
        let forwarded = if tracked {
            server::queue_within(
                inbox,
                Inbound {
                    request,
                    reply: reply_tx,
                },
                board,
            )
        } else {
            server::Forwarded::Busy(server::connection_capacity_error())
        };
        if !matches!(forwarded, server::Forwarded::Sent) {
            server::take_connection(&tracked_reply);
            if fast_quit {
                server::clear_fast_quit(&tracked_reply);
            }
        }
        drop(tracked_reply);
        match forwarded {
            server::Forwarded::Sent => {
                if wakes {
                    crate::render_out::note_cancel_request();
                }
            }
            server::Forwarded::Refused(error) => {
                if send_response(
                    &mut stream,
                    rules,
                    &Response::err(id.unwrap_or(serde_json::Value::Null), error),
                )
                .is_err()
                {
                    break;
                }
                break;
            }
            server::Forwarded::Busy(error) => {
                // A notification gets no answer; a request gets the error, or a poll the
                // board's answer (the inbox is full of what a long step has not drained).
                if let Some(id) = id {
                    let board_answer = board_params
                        .as_ref()
                        .and_then(|(board, params)| board.answer(params));
                    let response = match board_answer {
                        Some(answer) => Response::ok(id, answer),
                        None => Response::err(id, error),
                    };
                    if send_response(&mut stream, rules, &response).is_err() {
                        break;
                    }
                }
                continue;
            }
            server::Forwarded::Closed => break,
        }
        let Some(id) = id else {
            // Notification: no response, but no more than `MAX_QUEUED_NOTIFICATIONS` in flight.
            queued_notes.push_back(reply_rx);
            queued_notes
                .retain(|rx| !matches!(rx.try_recv(), Err(crossbeam_channel::TryRecvError::Disconnected)));
            while queued_notes.len() > server::MAX_QUEUED_NOTIFICATIONS {
                if let Some(oldest) = queued_notes.pop_front() {
                    let _ = oldest.recv_timeout(timeout);
                }
            }
            continue;
        };
        let answered = match &board_params {
            Some((board, params)) => server::await_progress(&reply_rx, board, params, timeout, kept.as_ref())
                .ok_or(server::NoAnswer::TimedOut),
            None => server::await_answer(&reply_rx, timeout, kept.as_ref(), watch.as_ref())
                .map(server::ProgressAnswer::App),
        };
        if let Some(kept) = &kept {
            server::take_connection(kept);
        }
        let mut ends_process = false;
        let response = match answered {
            Ok(answer) => {
                if fast_quit && let Some(kept) = &kept {
                    server::clear_fast_quit(kept);
                }
                answer.with_id(&id)
            }
            Err(server::NoAnswer::NoFrame(stall)) => {
                Response::err(id.clone(), stall.error(method.as_deref().unwrap_or_default()))
            }
            Err(server::NoAnswer::TimedOut) => {
                ends_process = if fast_quit {
                    kept.is_some_and(server::abandon_fast_quit_timeout)
                } else {
                    if let Some(kept) = kept {
                        server::abandon(kept);
                    }
                    false
                };
                let error = if ends_process {
                    server::unanswered_fast_quit_error(timeout)
                } else {
                    crate::protocol::RpcError::new(
                        crate::protocol::TIMEOUT,
                        "F0006",
                        format!("no answer within {} ms", timeout.as_millis()),
                        "the app may be paused by the OS or blocked; pass params.timeout_ms for long operations",
                    )
                };
                Response::err(id.clone(), error)
            }
        };
        let sent = send_response(&mut stream, rules, &response);
        if ends_process {
            server::end_unanswered_fast_quit(timeout);
        }
        if sent.is_err() {
            break;
        }
    }
}

fn send_response(stream: &mut LocalStream, rules: &ListenerRules, response: &Response) -> Result<(), ()> {
    let text = serde_json::to_string(response).map_err(|_| ())?;
    write_frame_within(stream, text.as_bytes(), rules.limits.reply_write).map_err(|err| {
        if is_timeout(&err) {
            rules.stats.expired(Expired::Reply, "local");
        }
    })
}
