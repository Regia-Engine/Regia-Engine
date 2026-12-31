// SPDX-License-Identifier: MPL-2.0
//! The gateway's WebSocket endpoint (feature `web-gateway`): the upgrade check and one binary
//! message per sealed record.
//!
//! `S` is the byte stream after TLS: the gateway terminates browser-trusted TLS (WSS) in front of
//! this and hands the decrypted stream in. The stream should be blocking with a read timeout set by
//! the caller for the upgrade; after it, either mode works ([`WssPeer::read_record`] treats
//! `WouldBlock` and `TimedOut` as "nothing yet").

use std::cell::RefCell;
use std::io::{ErrorKind, Read, Write};

use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::StatusCode;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::protocol::frame::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, WebSocket, accept_hdr_with_config};

use super::{MAX_GRANT_ROUTE_BYTES, WebNetError};
use crate::socket::MAX_DATAGRAM_BYTES;

/// URL path prefix of a gateway route: `wss://host/regia/<route>`.
pub const WEB_ROUTE_PREFIX: &str = "/regia/";

/// What the WebSocket endpoint accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WssEndpointConfig {
    /// Exact page origins allowed (the `Origin` header); no wildcards.
    pub allowed_origins: Vec<String>,
    /// Largest message and frame accepted, in bytes (at most the native datagram cap is useful).
    pub max_message_bytes: usize,
}

/// Bytes written but not yet taken by a socket that one [`WssPeer`] buffers, past which
/// [`WssPeer::send_record`] refuses with `web_outbound_full` (a stalled browser): 1 MiB, about 16 s
/// of a 64 KiB/s session. A message cap over 64 KiB raises it to 16 messages.
const MAX_WRITE_BUFFER_BYTES: usize = 1024 * 1024;

impl Default for WssEndpointConfig {
    /// No origins (accepts nothing); messages up to the native datagram cap.
    fn default() -> Self {
        Self {
            allowed_origins: Vec::new(),
            max_message_bytes: MAX_DATAGRAM_BYTES,
        }
    }
}

/// What an accepted upgrade asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WssUpgrade {
    /// The page origin.
    pub origin: String,
    /// The route from the URL path.
    pub route: String,
}

fn route_ok(route: &str) -> bool {
    !route.is_empty()
        && route.len() <= MAX_GRANT_ROUTE_BYTES
        && route
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Checks an upgrade request: an allowed `Origin`, a `/regia/<route>` path, and no query string
/// (grants travel in the [`super::WebHello`], never in a URL that access logs keep).
fn check_upgrade(req: &Request, config: &WssEndpointConfig) -> Result<WssUpgrade, (StatusCode, WebNetError)> {
    let origin = req
        .headers()
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .filter(|o| config.allowed_origins.iter().any(|a| a == o))
        .ok_or((StatusCode::FORBIDDEN, WebNetError::OriginDenied))?;
    if req.uri().query().is_some() {
        return Err((StatusCode::BAD_REQUEST, WebNetError::Foreign));
    }
    let route = req
        .uri()
        .path()
        .strip_prefix(WEB_ROUTE_PREFIX)
        .filter(|r| route_ok(r))
        .ok_or((StatusCode::NOT_FOUND, WebNetError::UnknownRoute))?;
    Ok(WssUpgrade {
        origin: origin.to_owned(),
        route: route.to_owned(),
    })
}

fn reject(status: StatusCode, code: &str) -> ErrorResponse {
    let mut response = ErrorResponse::new(Some(code.to_owned()));
    *response.status_mut() = status;
    response
}

/// Accepts a WebSocket upgrade on `stream`. A refused upgrade answers the HTTP status with the
/// refusal code as body (no detail) and returns that code.
///
/// `stream` is whatever the caller accepted (usually TLS over TCP), so two things are the
/// caller's: set `TCP_NODELAY` on the TCP socket before the TLS handshake (`accept_wss` never sees
/// it; without it Nagle's algorithm holds small records back for tens of milliseconds), and pass
/// the TCP peer's address as [`super::AdmissionRequest::peer`] when the hello arrives (behind a
/// reverse proxy, the client address the trusted proxy reports, never one the client supplies).
// tungstenite fixes the handshake callback's error type (an HTTP response), hence the large Err
// (the same allow as regia_agent's server; ADR-11350).
#[allow(clippy::result_large_err)]
pub fn accept_wss<S: Read + Write>(
    stream: S,
    config: &WssEndpointConfig,
) -> Result<(WssPeer<S>, WssUpgrade), WebNetError> {
    // Shared borrows only: the handshake (and a failed handshake's error) owns the callback.
    let upgrade: RefCell<Option<WssUpgrade>> = RefCell::new(None);
    let refusal: RefCell<Option<WebNetError>> = RefCell::new(None);
    let callback = |req: &Request, response: Response| match check_upgrade(req, config) {
        Ok(u) => {
            *upgrade.borrow_mut() = Some(u);
            Ok(response)
        }
        Err((status, error)) => {
            let response = reject(status, error.code());
            *refusal.borrow_mut() = Some(error);
            Err(response)
        }
    };
    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(config.max_message_bytes))
        .max_frame_size(Some(config.max_message_bytes))
        .max_write_buffer_size(MAX_WRITE_BUFFER_BYTES.max(config.max_message_bytes.saturating_mul(16)));
    let ws = accept_hdr_with_config(stream, callback, Some(ws_config)).ok();
    let accepted = upgrade.borrow_mut().take();
    match (ws, accepted) {
        (Some(ws), Some(upgrade)) => Ok((
            WssPeer {
                ws,
                budget: config.max_message_bytes,
            },
            upgrade,
        )),
        _ => Err(refusal.borrow_mut().take().unwrap_or(WebNetError::Closed)),
    }
}

/// One accepted WebSocket carrying sealed records as binary messages.
#[derive(Debug)]
pub struct WssPeer<S: Read + Write> {
    ws: WebSocket<S>,
    budget: usize,
}

impl<S: Read + Write> WssPeer<S> {
    /// The underlying stream (to set nonblocking mode or timeouts).
    pub fn stream_mut(&mut self) -> &mut S {
        self.ws.get_mut()
    }

    /// The next binary message. `Ok(None)` when nothing is waiting (or a control frame was
    /// handled). A text message closes the connection (`web_foreign_record`, close code 1003); an
    /// oversize one is refused by the message cap; a close or a transport error is `web_closed`.
    pub fn read_record(&mut self) -> Result<Option<Vec<u8>>, WebNetError> {
        match self.ws.read() {
            Ok(Message::Binary(bytes)) if bytes.len() <= self.budget => Ok(Some(bytes.to_vec())),
            Ok(Message::Binary(bytes)) => {
                self.close(CloseCode::Size);
                Err(WebNetError::Oversize {
                    len: bytes.len(),
                    budget: self.budget,
                })
            }
            Ok(Message::Text(_)) => {
                self.close(CloseCode::Unsupported);
                Err(WebNetError::Foreign)
            }
            Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => Ok(None),
            Ok(Message::Close(_)) => Err(WebNetError::Closed),
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                Ok(None)
            }
            Err(tungstenite::Error::Capacity(_)) => {
                self.close(CloseCode::Size);
                Err(WebNetError::Oversize {
                    len: self.budget + 1,
                    budget: self.budget,
                })
            }
            Err(_) => Err(WebNetError::Closed),
        }
    }

    /// Sends one record as a binary message. A message the socket buffered but could not flush yet
    /// is sent; a full write buffer (1 MiB the browser has not taken) is `web_outbound_full`.
    pub fn send_record(&mut self, record: &[u8]) -> Result<(), WebNetError> {
        if record.len() > self.budget {
            return Err(WebNetError::Oversize {
                len: record.len(),
                budget: self.budget,
            });
        }
        match self.ws.send(Message::Binary(record.to_vec().into())) {
            Ok(()) => Ok(()),
            Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => Ok(()),
            Err(tungstenite::Error::WriteBufferFull(_)) => Err(WebNetError::OutboundFull),
            Err(_) => Err(WebNetError::Closed),
        }
    }

    /// Flushes buffered messages; `WouldBlock` is not an error.
    pub fn flush(&mut self) -> Result<(), WebNetError> {
        match self.ws.flush() {
            Ok(()) => Ok(()),
            Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => Ok(()),
            Err(_) => Err(WebNetError::Closed),
        }
    }

    fn close(&mut self, code: CloseCode) {
        let _ = self.ws.close(Some(CloseFrame {
            code,
            reason: "".into(),
        }));
        let _ = self.ws.flush();
    }
}
