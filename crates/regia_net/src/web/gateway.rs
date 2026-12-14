// SPDX-License-Identifier: MPL-2.0
//! The native browser gateway's forwarding core: bounded opaque sealed records between browser
//! sessions and a native endpoint.

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use super::{AdmissionTicket, WebLinkCaps, WebNetError};
use crate::crypto::PLAIN_VERSION;
use crate::handshake::{ConnectRequest, PacketKind, split_datagram};
use crate::socket::{DatagramSocket, MAX_DATAGRAM_BYTES};

/// A gateway session id (one WebTransport session or WebSocket).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WebSessionId(pub u64);

/// Bounds of a [`WebGateway`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebGatewayLimits {
    /// Browser sessions at once.
    pub max_sessions: usize,
    /// Records queued toward one browser.
    pub to_browser_records: usize,
    /// Bytes queued toward one browser.
    pub to_browser_bytes: usize,
    /// Records read from one session's native socket per [`WebGateway::pump`].
    pub pump_records_per_session: usize,
}

impl Default for WebGatewayLimits {
    /// 1,024 sessions, 256 records / 256 KiB toward each browser, 64 records per pump.
    fn default() -> Self {
        Self {
            max_sessions: 1024,
            to_browser_records: 256,
            to_browser_bytes: 256 * 1024,
            pump_records_per_session: 64,
        }
    }
}

/// Counters of a [`WebGateway`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayStats {
    /// Sessions opened.
    pub sessions_opened: u64,
    /// Records forwarded browser → server.
    pub to_server: u64,
    /// Records forwarded server → browser.
    pub to_browser: u64,
    /// Plain offers and plain connected packets refused.
    pub plain_refused: u64,
    /// Records that are not Regia traffic.
    pub foreign: u64,
    /// Records over a session's record budget, either way.
    pub oversize: u64,
    /// Records toward a browser dropped because its queue was full.
    pub to_browser_dropped: u64,
    /// Native datagrams from an address other than the server.
    pub stray: u64,
    /// Native sends that failed.
    pub native_send_errors: u64,
}

struct Session<S> {
    native: S,
    ticket: AdmissionTicket,
    caps: WebLinkCaps,
    queue: VecDeque<Vec<u8>>,
    queue_bytes: usize,
}

/// Forwards browser sessions to one native server. Each session has its own native socket (`S`),
/// so the server sees one peer address per browser session; the records themselves are sealed end
/// to end and the gateway holds no session key.
///
/// The gateway enforces what the server cannot see from behind a co-located hop: a browser link is
/// always sealed. A `ConnectRequest` that does not require the suite, and every plain connected
/// packet kind, is refused here, so a server on the same host (whose `CryptoMode::Auto` would
/// leave a loopback peer plain) never receives a plain browser offer.
pub struct WebGateway<S: DatagramSocket> {
    server: SocketAddr,
    limits: WebGatewayLimits,
    sessions: BTreeMap<WebSessionId, Session<S>>,
    next_id: u64,
    stats: GatewayStats,
}

impl<S: DatagramSocket> std::fmt::Debug for WebGateway<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebGateway")
            .field("server", &self.server)
            .field("sessions", &self.sessions.len())
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

/// True for a record a browser may send toward the server: a sealed offer, the Noise first
/// message, a sealed record or a sealed resume.
fn browser_record_allowed(bytes: &[u8]) -> Result<(), WebNetError> {
    let (kind, body) = split_datagram(bytes).ok_or(WebNetError::Foreign)?;
    match kind {
        PacketKind::ConnectRequest => {
            let request = ConnectRequest::decode(body).map_err(|_| WebNetError::Foreign)?;
            if !request.crypto_required || request.crypto_version == PLAIN_VERSION {
                return Err(WebNetError::PlainRefused);
            }
            Ok(())
        }
        PacketKind::KeyInit | PacketKind::Sealed | PacketKind::ResumeInit => Ok(()),
        PacketKind::ChallengeResponse | PacketKind::Payload | PacketKind::Disconnect => {
            Err(WebNetError::PlainRefused)
        }
        PacketKind::Challenge
        | PacketKind::Accept
        | PacketKind::Deny
        | PacketKind::KeyReply
        | PacketKind::ResumeReply
        | PacketKind::ResumeRetry => Err(WebNetError::Foreign),
    }
}

impl<S: DatagramSocket> WebGateway<S> {
    /// A gateway forwarding to the native endpoint at `server`.
    pub fn new(server: SocketAddr, limits: WebGatewayLimits) -> Self {
        Self {
            server,
            limits,
            sessions: BTreeMap::new(),
            next_id: 0,
            stats: GatewayStats::default(),
        }
    }

    /// Opens a session for an admitted browser, forwarding through `native`.
    pub fn open(
        &mut self,
        ticket: AdmissionTicket,
        caps: WebLinkCaps,
        native: S,
    ) -> Result<WebSessionId, WebNetError> {
        if self.sessions.len() >= self.limits.max_sessions {
            return Err(WebNetError::GatewayFull);
        }
        self.next_id += 1;
        let id = WebSessionId(self.next_id);
        self.sessions.insert(
            id,
            Session {
                native,
                ticket,
                caps,
                queue: VecDeque::new(),
                queue_bytes: 0,
            },
        );
        self.stats.sessions_opened += 1;
        Ok(id)
    }

    /// One record from the browser of `id`, forwarded to the server unless refused.
    pub fn from_browser(&mut self, id: WebSessionId, bytes: &[u8]) -> Result<(), WebNetError> {
        let session = self.sessions.get_mut(&id).ok_or(WebNetError::UnknownSession)?;
        if let Err(e) = session.caps.check_record(bytes.len()) {
            self.stats.oversize += 1;
            return Err(e);
        }
        if let Err(e) = browser_record_allowed(bytes) {
            match e {
                WebNetError::PlainRefused => self.stats.plain_refused += 1,
                _ => self.stats.foreign += 1,
            }
            return Err(e);
        }
        match session.native.send_to(bytes, self.server) {
            Ok(()) => {
                self.stats.to_server += 1;
                Ok(())
            }
            Err(_) => {
                self.stats.native_send_errors += 1;
                Err(WebNetError::OutboundFull)
            }
        }
    }

    /// Reads every session's native socket (bounded per session) and queues server records for
    /// the browsers. Returns the records queued.
    pub fn pump(&mut self) -> usize {
        let _span = tracing::trace_span!("web_gateway_pump", sessions = self.sessions.len()).entered();
        let mut queued = 0;
        let mut buf = [0u8; MAX_DATAGRAM_BYTES];
        for session in self.sessions.values_mut() {
            for _ in 0..self.limits.pump_records_per_session {
                let Ok(Some((n, from))) = session.native.recv_from(&mut buf) else {
                    break;
                };
                if from != self.server {
                    self.stats.stray += 1;
                    continue;
                }
                if session.caps.check_record(n).is_err() {
                    self.stats.oversize += 1;
                    continue;
                }
                if session.queue.len() >= self.limits.to_browser_records
                    || session.queue_bytes + n > self.limits.to_browser_bytes
                {
                    self.stats.to_browser_dropped += 1;
                    continue;
                }
                session.queue_bytes += n;
                session.queue.push_back(buf[..n].to_vec());
                self.stats.to_browser += 1;
                queued += 1;
            }
        }
        queued
    }

    /// The next record for the browser of `id`.
    pub fn pop_to_browser(&mut self, id: WebSessionId) -> Option<Vec<u8>> {
        let session = self.sessions.get_mut(&id)?;
        let record = session.queue.pop_front()?;
        session.queue_bytes -= record.len();
        Some(record)
    }

    /// Closes `id`; returns its ticket so the hub can release the quota.
    pub fn close(&mut self, id: WebSessionId) -> Option<AdmissionTicket> {
        self.sessions.remove(&id).map(|s| s.ticket)
    }

    /// Live sessions.
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    /// True when no session is live.
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Counters.
    pub fn stats(&self) -> GatewayStats {
        self.stats
    }
}
