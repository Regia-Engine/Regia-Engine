// SPDX-License-Identifier: MPL-2.0
//! The record budget of one WebTransport datagram or WebSocket message.

use serde::{Deserialize, Serialize};

use super::WebNetError;
use crate::crypto::SEALED_RESERVED_HEADER_BYTES;
use crate::socket::MAX_DATAGRAM_BYTES;

/// The smallest record budget the connection protocol works with (the
/// [`crate::DatagramSocket::max_datagram_size`] floor).
pub const MIN_WEB_RECORD_BYTES: usize = 256;

/// Which browser transport carries a link. Serialized in snake case (`web_transport`,
/// `web_socket`), the codes of the agent method `web.network_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebTransportKind {
    /// HTTP/3 WebTransport datagrams: unreliable, unordered, like UDP.
    WebTransport,
    /// Binary WebSocket messages over TLS: reliable and ordered, with head-of-line delay.
    WebSocket,
}

impl WebTransportKind {
    /// Lowercase name (agent protocol, logs); the same code serde writes.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WebTransport => "web_transport",
            Self::WebSocket => "web_socket",
        }
    }
}

/// What one browser link can carry: its kind and the largest datagram or message it accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebLinkCaps {
    /// The transport.
    pub kind: WebTransportKind,
    /// The transport's limit in bytes: WebTransport's `datagrams.maxDatagramSize`, or the
    /// gateway's WebSocket message cap.
    pub transport_limit: usize,
}

impl WebLinkCaps {
    /// Caps for `kind` with `transport_limit`; refused below [`MIN_WEB_RECORD_BYTES`].
    pub fn new(kind: WebTransportKind, transport_limit: usize) -> Result<Self, WebNetError> {
        if transport_limit < MIN_WEB_RECORD_BYTES {
            return Err(WebNetError::LimitTooSmall {
                limit: transport_limit,
                min: MIN_WEB_RECORD_BYTES,
            });
        }
        Ok(Self {
            kind,
            transport_limit,
        })
    }

    /// True for a transport without an unreliable lane (WSS): session policy sees `reliable_only`.
    pub fn reliable_only(&self) -> bool {
        self.kind == WebTransportKind::WebSocket
    }

    /// The largest whole sealed record this link sends: the transport limit, capped by the native
    /// protocol's datagram cap.
    pub fn record_budget(&self) -> usize {
        self.transport_limit.min(MAX_DATAGRAM_BYTES)
    }

    /// The largest connection payload that fits a sealed record (endpoint header, counter, inner
    /// kind and tag subtracted).
    pub fn max_sealed_payload(&self) -> usize {
        self.record_budget().saturating_sub(SEALED_RESERVED_HEADER_BYTES)
    }

    /// Refuses a record longer than [`Self::record_budget`], before anything is sent.
    pub fn check_record(&self, len: usize) -> Result<(), WebNetError> {
        let budget = self.record_budget();
        if len > budget {
            return Err(WebNetError::Oversize { len, budget });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_is_the_smaller_of_transport_and_native_caps() {
        let wt = WebLinkCaps::new(WebTransportKind::WebTransport, 1200).expect("caps");
        assert_eq!(wt.record_budget(), 1200);
        assert!(!wt.reliable_only());
        assert_eq!(wt.max_sealed_payload(), 1200 - SEALED_RESERVED_HEADER_BYTES);
        assert!(wt.check_record(1200).is_ok());
        assert_eq!(
            wt.check_record(1201),
            Err(WebNetError::Oversize {
                len: 1201,
                budget: 1200
            })
        );
        let ws = WebLinkCaps::new(WebTransportKind::WebSocket, 1 << 20).expect("caps");
        assert_eq!(ws.record_budget(), MAX_DATAGRAM_BYTES);
        assert!(ws.reliable_only());
        assert!(WebLinkCaps::new(WebTransportKind::WebTransport, 255).is_err());
    }
}
