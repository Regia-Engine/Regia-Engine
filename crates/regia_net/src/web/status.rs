// SPDX-License-Identifier: MPL-2.0
//! The browser network status a page host reports to the agent method `web.network_status`
//! (book/agents/web-games.md).

use serde::{Deserialize, Serialize};

use super::{SelectorState, TransportSelector, WebDatagramSocket, WebTransportKind};

/// Connection state in [`WebNetStatus`]. Serialized in snake case (`disconnected`, `connecting`,
/// `connected`, `failed`), the codes of the agent method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebConnectionState {
    /// No attempt has started.
    Disconnected,
    /// An attempt is opening (including a reconnect after a lost session).
    Connecting,
    /// A session runs.
    Connected,
    /// No transport is left to try (`last_error` says why).
    Failed,
}

/// The answer of `web.network_status`: the same field names and codes as the web bridge's
/// `NetworkStatus` (spec 141 § 7), so a page host serializes this value and hands it to the
/// bridge as it is. It carries no key, grant, MAC, URL path, query or credential: the endpoint is
/// an origin only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebNetStatus {
    /// The transport of the current attempt or session (`web_transport`, `web_socket`).
    pub transport: Option<WebTransportKind>,
    /// Connection state.
    pub state: WebConnectionState,
    /// The gateway's origin (`wss://host:port`), never a path, query or credential.
    pub endpoint_origin: Option<String>,
    /// Smoothed round trip in milliseconds, once the session measured one.
    pub rtt_ms: Option<f32>,
    /// Records queued for the transport's writer.
    pub queued_messages: u32,
    /// Bytes handed to the transport's writer.
    pub bytes_sent: u64,
    /// Bytes the endpoint read from the transport.
    pub bytes_received: u64,
    /// The last transport error code ([`super::WebNetError::code`]), if any.
    pub last_error: Option<String>,
}

/// The origin of a `wss://` or `https://` URL: scheme, host and port only. `None` for any other
/// scheme, an empty host, or a URL with user information (credentials never reach the status).
pub fn endpoint_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme != "wss" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

impl WebNetStatus {
    /// The status of a browser client: `selector` says which transport and state, `link` (the
    /// current attempt's queue pair, if one is open) gives the queue depth and byte counters,
    /// `endpoint_url` is reduced to its origin, and `rtt_ms` is the session's smoothed round trip.
    pub fn observe(
        selector: &TransportSelector,
        link: Option<&WebDatagramSocket>,
        endpoint_url: &str,
        rtt_ms: Option<f32>,
    ) -> Self {
        let (transport, state) = match selector.state() {
            SelectorState::Idle => (None, WebConnectionState::Disconnected),
            SelectorState::Opening { kind, .. } => (Some(*kind), WebConnectionState::Connecting),
            SelectorState::Open { kind, .. } => (Some(*kind), WebConnectionState::Connected),
            SelectorState::Failed(_) => (None, WebConnectionState::Failed),
        };
        let (queued, sent, received) = link.map_or((0, 0, 0), |link| {
            let stats = link.stats();
            (link.outbound_backlog().0, stats.bytes_sent, stats.bytes_received)
        });
        Self {
            transport,
            state,
            endpoint_origin: endpoint_origin(endpoint_url),
            rtt_ms: rtt_ms.filter(|_| state == WebConnectionState::Connected),
            queued_messages: u32::try_from(queued).unwrap_or(u32::MAX),
            bytes_sent: sent,
            bytes_received: received,
            last_error: selector.last_error().map(|e| e.code().to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_origin_keeps_scheme_host_and_port_only() {
        assert_eq!(
            endpoint_origin("wss://gw.example:8443/regia/arena?x=1#y").as_deref(),
            Some("wss://gw.example:8443")
        );
        assert_eq!(
            endpoint_origin("https://gw.example/wt").as_deref(),
            Some("https://gw.example")
        );
        assert_eq!(endpoint_origin("ws://gw.example/regia/arena"), None);
        assert_eq!(endpoint_origin("wss://user:pw@gw.example/"), None);
        assert_eq!(endpoint_origin("wss:///regia"), None);
        assert_eq!(endpoint_origin("gw.example"), None);
    }
}
