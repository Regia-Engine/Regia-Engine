// SPDX-License-Identifier: MPL-2.0
//! Browser game transports: HTTP/3 WebTransport datagrams first, binary WebSocket (`wss`) messages
//! as the fallback, both through a native gateway (spec 141 § 7, ADR-11331).
//!
//! A browser has no UDP socket and cannot listen, so a browser client reaches a native server
//! through a gateway on the relay/hub host. The gateway terminates the browser-trusted TLS of
//! HTTP/3 or WSS and forwards **opaque sealed Regia records** to the native endpoint; the Noise
//! session (ADR-1901) runs end to end between the browser's `NetClient` and the native server, so
//! the gateway never holds a session key. Browser TLS authenticates the gateway; the pinned
//! [`crate::ServerKey`] in the join grant authenticates the end server.
//!
//! This module is transport-independent logic that builds natively and for
//! `wasm32-unknown-unknown`:
//!
//! - [`WebPeerId`] and [`peer_token`]: logical peer ids, with an internal non-loopback address
//!   token for the [`crate::DatagramSocket`] interface. [`crate::CryptoMode::Auto`] requires
//!   encryption for every token, so no browser or relay peer is ever treated as trusted loopback.
//! - [`WebLinkCaps`]: one sealed record per WebTransport datagram or WebSocket message, refused
//!   before send when it exceeds the transport's `maxDatagramSize` or the native payload cap.
//! - [`WebDatagramSocket`]: the bounded, nonblocking queue pair an async browser reader/writer
//!   (or the gateway) feeds; it implements [`crate::DatagramSocket`].
//! - [`StreamSendQueue`]: the WSS send policy. Ordered control is never dropped, unsent snapshots
//!   are coalesced before sealing, events are bounded, and a body is released for sealing only when
//!   the WebSocket `bufferedAmount` cap has room, so no record counter is spent on bytes that were
//!   not admitted.
//! - [`TransportSelector`]: the connection watchdog. WebTransport is tried when the browser has
//!   it; a blocked HTTP/3 path times out after a fixed number of steps and WSS is tried once.
//!   Every attempt has a new generation: a reconnect is a fresh authenticated session.
//! - [`HubAdmission`] and [`JoinGrant`]: origin, route, expiring single-use join grant, content
//!   hash and server identity binding, per-route quotas and a per-origin rate limit.
//! - [`WebHello`]: the first message of a browser session (grant and content hash in the body,
//!   never in a URL or header), checked by [`HubAdmission`] before the gateway opens the session.
//! - [`WebGateway`]: forwards bounded opaque records between browser sessions and the native
//!   endpoint, refuses plain (unsealed) offers and every plain connected packet kind.
//! - [`WebNetStatus`]: what a page host answers to the agent method `web.network_status`
//!   (transport, state, gateway origin, round trip, queue depth, byte counters, last error code).
//!
//! The gateway's endpoints only move bytes in and out of these queues: `accept_wss` and `WssPeer`
//! (feature `web-gateway`, WebSocket behind TLS) and `WtEndpoint` and `WtPeer` (feature
//! `web-transport`, HTTP/3 WebTransport datagrams on `wtransport`), plus the browser's
//! `BrowserWebSocket` on wasm32.

mod admission;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod browser;
#[cfg(all(
    feature = "browser-webtransport",
    target_arch = "wasm32",
    target_os = "unknown"
))]
mod browser_wt;
mod frame;
mod gateway;
mod hello;
mod selector;
mod socket;
mod status;
mod stream_queue;
mod token;
#[cfg(feature = "web-gateway")]
mod wss;
#[cfg(all(feature = "web-transport", not(target_arch = "wasm32")))]
mod wt;

use thiserror::Error;

pub use admission::{
    AdmissionConfig, AdmissionRequest, AdmissionStats, AdmissionTicket, HubAdmission, HubSecret,
    JOIN_GRANT_MAC_BYTES, JOIN_GRANT_VERSION, JoinGrant, MAX_GRANT_ORIGIN_BYTES, MAX_GRANT_ROUTE_BYTES,
    MAX_PREAUTH_PEERS, RouteConfig,
};
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub use browser::{BrowserLinkState, BrowserWebSocket};
#[cfg(all(
    feature = "browser-webtransport",
    target_arch = "wasm32",
    target_os = "unknown"
))]
pub use browser_wt::{BrowserWebTransport, webtransport_available};
pub use frame::{MIN_WEB_RECORD_BYTES, WebLinkCaps, WebTransportKind};
pub use gateway::{GatewayStats, WebGateway, WebGatewayLimits, WebSessionId};
pub use hello::{MAX_HELLO_GRANT_BYTES, MAX_WEB_HELLO_BYTES, WEB_HELLO_MAGIC, WEB_HELLO_VERSION, WebHello};
pub use selector::{FallbackPolicy, SelectorAction, SelectorConfig, SelectorState, TransportSelector};
pub use socket::{WebDatagramSocket, WebQueueLimits, WebQueueStats};
pub use status::{WebConnectionState, WebNetStatus, endpoint_origin};
pub use stream_queue::{StreamAdmit, StreamQueueLimits, StreamQueueStats, StreamSendQueue, WebSendClass};
pub use token::{WEB_PEER_TOKEN_PORT, WEB_SERVER_TOKEN, WebPeerId, WebPeerTokens, peer_token, token_peer};
#[cfg(feature = "web-gateway")]
pub use wss::{WEB_ROUTE_PREFIX, WssEndpointConfig, WssPeer, WssUpgrade, accept_wss};
#[cfg(all(feature = "web-transport", not(target_arch = "wasm32")))]
pub use wt::{WtEndpoint, WtEndpointConfig, WtEndpointStats, WtPeer, WtUpgrade};

/// Why a browser transport operation was refused. [`WebNetError::code`] is the stable lowercase
/// code for logs and the agent protocol; no variant carries a key, grant MAC or hub secret.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WebNetError {
    /// A record is larger than the transport's record budget.
    #[error("record of {len} bytes exceeds the {budget}-byte web record budget")]
    Oversize {
        /// Record length in bytes.
        len: usize,
        /// The budget it exceeded.
        budget: usize,
    },
    /// The transport's datagram/message limit is too small for the connection protocol.
    #[error("web transport limit of {limit} bytes is below the {min}-byte protocol minimum")]
    LimitTooSmall {
        /// The transport's limit.
        limit: usize,
        /// [`MIN_WEB_RECORD_BYTES`].
        min: usize,
    },
    /// The inbound queue was full; the record was dropped.
    #[error("inbound web queue full")]
    InboundFull,
    /// The outbound queue was full; the record was not admitted.
    #[error("outbound web queue full")]
    OutboundFull,
    /// Ordered control data exceeded its backlog cap: the session must close.
    #[error("web control backlog over its cap")]
    ControlBacklog,
    /// The bounded event queue was full; the event was not admitted.
    #[error("web event queue full")]
    EventQueueFull,
    /// The session or socket was closed.
    #[error("web session closed")]
    Closed,
    /// A record that is not Regia traffic.
    #[error("not a Regia record")]
    Foreign,
    /// A browser offered a plain (unsealed) connection or sent a plain connected packet.
    #[error("plain web traffic refused: browser links are always sealed")]
    PlainRefused,
    /// No such gateway session.
    #[error("unknown web session")]
    UnknownSession,
    /// The gateway is at its session cap.
    #[error("web gateway full")]
    GatewayFull,
    /// The page origin is not allowed.
    #[error("origin not allowed")]
    OriginDenied,
    /// The route is not configured.
    #[error("unknown route")]
    UnknownRoute,
    /// The join grant failed authentication or did not parse.
    #[error("join grant invalid")]
    GrantInvalid,
    /// The join grant expired, or its lifetime exceeds the hub's maximum.
    #[error("join grant expired")]
    GrantExpired,
    /// The join grant was already used.
    #[error("join grant already used")]
    GrantReused,
    /// The grant's route, origin, content hash or server key does not match.
    #[error("join grant binding mismatch")]
    BindingMismatch,
    /// The route is at its session quota.
    #[error("route full")]
    RouteFull,
    /// The origin exceeded its admission rate.
    #[error("admission rate limited")]
    RateLimited,
    /// WebTransport failed and the game refuses the reliable-only fallback.
    #[error("datagram transport unavailable and fallback refused")]
    FallbackRefused,
    /// Both transports failed.
    #[error("no web transport could connect")]
    NoTransport,
    /// A browser transport URL that is not `wss://` (or `https://` for WebTransport).
    #[error("web transport URL must use TLS")]
    InsecureUrl,
    /// An attempt did not open within the watchdog's steps (a blocked HTTP/3 path never errors).
    #[error("web transport attempt timed out before it opened")]
    OpenTimeout,
    /// An attempt errored or closed before it opened.
    #[error("web transport attempt failed before it opened")]
    TransportFailed,
    /// An open session's connection was lost.
    #[error("web connection lost")]
    ConnectionLost,
}

impl WebNetError {
    /// Stable lowercase code (agent protocol, logs).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Oversize { .. } => "web_record_oversize",
            Self::LimitTooSmall { .. } => "web_limit_too_small",
            Self::InboundFull => "web_inbound_full",
            Self::OutboundFull => "web_outbound_full",
            Self::ControlBacklog => "web_control_backlog",
            Self::EventQueueFull => "web_event_queue_full",
            Self::Closed => "web_closed",
            Self::Foreign => "web_foreign_record",
            Self::PlainRefused => "web_plain_refused",
            Self::UnknownSession => "web_unknown_session",
            Self::GatewayFull => "web_gateway_full",
            Self::OriginDenied => "web_origin_denied",
            Self::UnknownRoute => "web_route_unknown",
            Self::GrantInvalid => "web_grant_invalid",
            Self::GrantExpired => "web_grant_expired",
            Self::GrantReused => "web_grant_reused",
            Self::BindingMismatch => "web_binding_mismatch",
            Self::RouteFull => "web_route_full",
            Self::RateLimited => "web_rate_limited",
            Self::FallbackRefused => "web_fallback_refused",
            Self::NoTransport => "web_no_transport",
            Self::InsecureUrl => "web_insecure_url",
            Self::OpenTimeout => "web_open_timeout",
            Self::TransportFailed => "web_transport_failed",
            Self::ConnectionLost => "web_connection_lost",
        }
    }
}
