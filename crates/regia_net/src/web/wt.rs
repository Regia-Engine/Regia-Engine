// SPDX-License-Identifier: MPL-2.0
//! The gateway's HTTP/3 WebTransport endpoint (feature `web-transport`, native gateway hosts
//! only): the session request check and one QUIC datagram per sealed record (ADR-11331 item 5,
//! ADR-11350).
//!
//! The endpoint runs `wtransport` on its own thread with a single-threaded tokio runtime and hands
//! each accepted session to the caller as a [`WtPeer`]: the hello (the bytes of the session's
//! first bidirectional stream), a bounded inbound datagram queue and a bounded outbound one. The
//! caller drives the [`super::WebGateway`] from its own loop, exactly as with [`super::WssPeer`]; nothing
//! here blocks the caller. TLS is the browser-trusted certificate the operator configures; the
//! sealed Noise session inside the datagrams still runs end to end.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use wtransport::endpoint::IncomingSession;
use wtransport::tls::{Certificate, CertificateChain, PrivateKey};
use wtransport::{Connection, Endpoint, Identity, ServerConfig};

use super::{MAX_GRANT_ROUTE_BYTES, MAX_WEB_HELLO_BYTES, WebNetError};
use crate::addr_block::AddrBlock;
use crate::socket::MAX_DATAGRAM_BYTES;

/// URL path prefix of a WebTransport route: `https://host/regia/<route>` (the same prefix as the
/// WebSocket endpoint's).
const ROUTE_PREFIX: &str = "/regia/";

/// Most connections between their first packet and their hello, over all sources. A connection past
/// it is refused before any TLS work.
const MAX_OPENING_SESSIONS: usize = 2_048;
/// Most of those from one address block (one IPv4 address or one IPv6 /64).
const MAX_OPENING_PER_BLOCK: usize = 256;

/// What the WebTransport endpoint accepts.
///
/// At most 2,048 connections, 256 of them from one IPv4 address or IPv6 /64, may be between their
/// first packet and their hello; one past that is refused.
#[derive(Clone)]
pub struct WtEndpointConfig {
    /// UDP address to bind.
    pub bind: SocketAddr,
    /// Exact page origins allowed (the session request's `Origin`); no wildcards.
    pub allowed_origins: Vec<String>,
    /// The certificate chain the browser trusts, DER, leaf first.
    pub certificate_chain_der: Vec<Vec<u8>>,
    /// The leaf's private key, PKCS#8 DER. `Debug` never prints it.
    pub private_key_pkcs8_der: Vec<u8>,
    /// Datagrams queued each way per session; a full queue drops (inbound) or refuses (outbound).
    pub queue_records: usize,
    /// Accepted sessions waiting for the caller.
    pub pending_sessions: usize,
    /// Seconds a session may take to send its hello stream. Twice this bounds the time from its
    /// first packet to the end of the hello.
    pub hello_timeout_s: u64,
}

impl std::fmt::Debug for WtEndpointConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WtEndpointConfig")
            .field("bind", &self.bind)
            .field("allowed_origins", &self.allowed_origins)
            .field("certificates", &self.certificate_chain_der.len())
            .field("queue_records", &self.queue_records)
            .field("pending_sessions", &self.pending_sessions)
            .field("hello_timeout_s", &self.hello_timeout_s)
            .finish_non_exhaustive()
    }
}

/// Connections that have not sent their hello yet, by address block.
#[derive(Debug, Default)]
struct Opening {
    blocks: Mutex<HashMap<AddrBlock, usize>>,
}

/// One connection's place in [`Opening`]; dropping it frees the place.
struct OpeningSlot {
    opening: Arc<Opening>,
    block: AddrBlock,
}

impl Opening {
    fn take(self: &Arc<Self>, from: SocketAddr) -> Option<OpeningSlot> {
        let block = AddrBlock::of(from.ip());
        let mut blocks = self.blocks.lock().unwrap_or_else(PoisonError::into_inner);
        let all: usize = blocks.values().sum();
        let own = blocks.get(&block).copied().unwrap_or(0);
        if all >= MAX_OPENING_SESSIONS || own >= MAX_OPENING_PER_BLOCK {
            return None;
        }
        blocks.insert(block, own + 1);
        Some(OpeningSlot {
            opening: self.clone(),
            block,
        })
    }
}

impl Drop for OpeningSlot {
    fn drop(&mut self) {
        let mut blocks = self.opening.blocks.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = blocks.get_mut(&self.block) {
            *n -= 1;
            if *n == 0 {
                blocks.remove(&self.block);
            }
        }
    }
}

/// Counters of a [`WtEndpoint`].
#[derive(Debug, Default)]
struct Counters {
    refused_origin: AtomicU64,
    refused_route: AtomicU64,
    no_datagrams: AtomicU64,
    hello_failed: AtomicU64,
    inbound_dropped: AtomicU64,
    oversize: AtomicU64,
    send_failed: AtomicU64,
}

/// A snapshot of a [`WtEndpoint`]'s counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WtEndpointStats {
    /// Session requests refused for their `Origin` (`web_origin_denied`, HTTP 403).
    pub refused_origin: u64,
    /// Session requests refused for their path (`web_route_unknown`, HTTP 404).
    pub refused_route: u64,
    /// Sessions refused because the peer cannot receive datagrams.
    pub no_datagrams: u64,
    /// Sessions closed because no valid hello stream arrived in time.
    pub hello_failed: u64,
    /// Inbound datagrams dropped because the session's queue was full.
    pub inbound_dropped: u64,
    /// Datagrams refused as larger than the record budget, either way.
    pub oversize: u64,
    /// Outbound datagrams the connection refused.
    pub send_failed: u64,
}

/// What an accepted WebTransport session asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WtUpgrade {
    /// The client's address (the QUIC connection's remote), for [`super::AdmissionRequest::peer`].
    pub peer: SocketAddr,
    /// The page origin.
    pub origin: String,
    /// The route from the URL path.
    pub route: String,
}

/// One accepted WebTransport session carrying sealed records as datagrams.
#[derive(Debug)]
pub struct WtPeer {
    hello: Vec<u8>,
    inbound: Receiver<Vec<u8>>,
    outbound: tokio::sync::mpsc::Sender<Vec<u8>>,
    max_datagram: usize,
    closed: Arc<AtomicBool>,
    counters: Arc<Counters>,
}

impl WtPeer {
    /// The session's hello (the bytes of its first bidirectional stream), for
    /// [`super::WebHello::admit`].
    pub fn hello(&self) -> &[u8] {
        &self.hello
    }

    /// The connection's datagram size limit when the session opened (the browser's
    /// `maxDatagramSize`); give it to [`super::WebLinkCaps::new`].
    pub fn max_datagram_size(&self) -> usize {
        self.max_datagram
    }

    /// The next datagram. `Ok(None)` when nothing is waiting; `web_closed` once the session ended
    /// and its queue is empty.
    pub fn read_record(&mut self) -> Result<Option<Vec<u8>>, WebNetError> {
        match self.inbound.try_recv() {
            Ok(record) => Ok(Some(record)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(WebNetError::Closed),
        }
    }

    /// Sends one record as a datagram. A full outbound queue is `web_outbound_full` (datagrams are
    /// unreliable: the session treats it as loss).
    pub fn send_record(&mut self, record: &[u8]) -> Result<(), WebNetError> {
        if record.len() > self.max_datagram {
            self.counters.oversize.fetch_add(1, Ordering::Relaxed);
            return Err(WebNetError::Oversize {
                len: record.len(),
                budget: self.max_datagram,
            });
        }
        match self.outbound.try_send(record.to_vec()) {
            Ok(()) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Err(WebNetError::OutboundFull),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => Err(WebNetError::Closed),
        }
    }

    /// True once the connection closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

/// The WebTransport listener. Dropping it stops the thread and closes every session.
pub struct WtEndpoint {
    local_addr: SocketAddr,
    sessions: Receiver<(WtPeer, WtUpgrade)>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    counters: Arc<Counters>,
}

impl std::fmt::Debug for WtEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WtEndpoint")
            .field("local_addr", &self.local_addr)
            .finish_non_exhaustive()
    }
}

fn route_of(path: &str) -> Option<&str> {
    let route = path.strip_prefix(ROUTE_PREFIX)?;
    let ok = !route.is_empty()
        && route.len() <= MAX_GRANT_ROUTE_BYTES
        && route
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    ok.then_some(route)
}

impl WtEndpoint {
    /// Binds and starts the listener thread. Fails with `web_transport_failed` when the identity
    /// does not parse, the address cannot be bound or the runtime cannot start.
    pub fn start(config: WtEndpointConfig) -> Result<Self, WebNetError> {
        let chain = config
            .certificate_chain_der
            .iter()
            .map(|der| Certificate::from_der(der.clone()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| WebNetError::TransportFailed)?;
        let identity = Identity::new(
            CertificateChain::new(chain),
            PrivateKey::from_der_pkcs8(config.private_key_pkcs8_der.clone()),
        );
        let server_config = ServerConfig::builder()
            .with_bind_address(config.bind)
            .with_identity(identity)
            .keep_alive_interval(Some(Duration::from_secs(5)))
            .build();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| WebNetError::TransportFailed)?;
        let endpoint = {
            let _guard = runtime.enter();
            Endpoint::server(server_config).map_err(|_| WebNetError::TransportFailed)?
        };
        let local_addr = endpoint.local_addr().map_err(|_| WebNetError::TransportFailed)?;
        let (session_tx, sessions) = sync_channel(config.pending_sessions.max(1));
        let (stop, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        let counters = Arc::new(Counters::default());
        let config = Arc::new(config);
        let thread_counters = counters.clone();
        let thread = std::thread::Builder::new()
            .name("regia-web-transport".into())
            .spawn(move || {
                runtime.block_on(async move {
                    let opening = Arc::new(Opening::default());
                    loop {
                        tokio::select! {
                            _ = &mut stop_rx => break,
                            incoming = endpoint.accept() => {
                                let from = incoming.remote_address();
                                let Some(slot) = opening.take(from) else {
                                    tracing::debug!(target: "regia_net", %from, "web transport: too many connections opening");
                                    incoming.refuse();
                                    continue;
                                };
                                // Each session runs as its own task until it ends; nothing awaits it.
                                drop(tokio::spawn(session(
                                    incoming,
                                    slot,
                                    config.clone(),
                                    session_tx.clone(),
                                    thread_counters.clone(),
                                )));
                            }
                        }
                    }
                    endpoint.close(0u32.into(), b"gateway stopped");
                });
            })
            .map_err(|_| WebNetError::TransportFailed)?;
        Ok(Self {
            local_addr,
            sessions,
            stop: Some(stop),
            thread: Some(thread),
            counters,
        })
    }

    /// The bound UDP address.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The next accepted session (origin and route checked, hello read), if one is waiting.
    pub fn try_accept(&self) -> Option<(WtPeer, WtUpgrade)> {
        self.sessions.try_recv().ok()
    }

    /// Counters.
    pub fn stats(&self) -> WtEndpointStats {
        let c = &self.counters;
        WtEndpointStats {
            refused_origin: c.refused_origin.load(Ordering::Relaxed),
            refused_route: c.refused_route.load(Ordering::Relaxed),
            no_datagrams: c.no_datagrams.load(Ordering::Relaxed),
            hello_failed: c.hello_failed.load(Ordering::Relaxed),
            inbound_dropped: c.inbound_dropped.load(Ordering::Relaxed),
            oversize: c.oversize.load(Ordering::Relaxed),
            send_failed: c.send_failed.load(Ordering::Relaxed),
        }
    }
}

impl Drop for WtEndpoint {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Reads the hello: the whole first bidirectional stream, at most [`MAX_WEB_HELLO_BYTES`].
async fn read_hello(connection: &Connection) -> Option<Vec<u8>> {
    let (_send, mut recv) = connection.accept_bi().await.ok()?;
    let mut hello = Vec::new();
    let mut buf = [0u8; 512];
    while let Some(n) = recv.read(&mut buf).await.ok()? {
        hello.extend_from_slice(buf.get(..n)?);
        if hello.len() > MAX_WEB_HELLO_BYTES {
            return None;
        }
    }
    Some(hello)
}

/// A connection whose request was accepted and whose hello is in.
struct Opened {
    connection: Connection,
    origin: String,
    route: String,
    max_datagram: usize,
    hello: Vec<u8>,
}

/// Everything before the hello is in: the QUIC and HTTP/3 handshakes, the request's checks and the
/// hello stream. `None` when the session was refused or ended.
async fn open(incoming: IncomingSession, config: &WtEndpointConfig, counters: &Counters) -> Option<Opened> {
    let request = incoming.await.ok()?;
    let Some(origin) = request
        .origin()
        .filter(|o| config.allowed_origins.iter().any(|a| a == o))
        .map(str::to_owned)
    else {
        counters.refused_origin.fetch_add(1, Ordering::Relaxed);
        request.forbidden().await;
        return None;
    };
    // No query string: grants travel in the hello, never in a URL that access logs keep.
    let Some(route) = (!request.path().contains('?'))
        .then(|| route_of(request.path()).map(str::to_owned))
        .flatten()
    else {
        counters.refused_route.fetch_add(1, Ordering::Relaxed);
        request.not_found().await;
        return None;
    };
    let connection = request.accept().await.ok()?;
    let Some(max_datagram) = connection.max_datagram_size() else {
        counters.no_datagrams.fetch_add(1, Ordering::Relaxed);
        connection.close(1u32.into(), b"datagrams required");
        return None;
    };
    let hello = tokio::time::timeout(
        Duration::from_secs(config.hello_timeout_s),
        read_hello(&connection),
    )
    .await;
    let Ok(Some(hello)) = hello else {
        counters.hello_failed.fetch_add(1, Ordering::Relaxed);
        connection.close(2u32.into(), b"hello required");
        return None;
    };
    Some(Opened {
        connection,
        origin,
        route,
        max_datagram: max_datagram.min(MAX_DATAGRAM_BYTES),
        hello,
    })
}

async fn session(
    incoming: IncomingSession,
    slot: OpeningSlot,
    config: Arc<WtEndpointConfig>,
    sessions: SyncSender<(WtPeer, WtUpgrade)>,
    counters: Arc<Counters>,
) {
    // The hello has its own timeout, with its own close code; twice it bounds the steps before
    // the hello too, which a connection could otherwise hold open for as long as it answers pings.
    let limit = Duration::from_secs(config.hello_timeout_s.saturating_mul(2));
    let opened = tokio::time::timeout(limit, open(incoming, &config, &counters)).await;
    drop(slot);
    let Ok(Some(opened)) = opened else {
        return;
    };
    let Opened {
        connection,
        origin,
        route,
        max_datagram,
        hello,
    } = opened;
    let (in_tx, inbound) = sync_channel(config.queue_records.max(1));
    let (outbound, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(config.queue_records.max(1));
    let closed = Arc::new(AtomicBool::new(false));
    let peer = WtPeer {
        hello,
        inbound,
        outbound,
        max_datagram,
        closed: closed.clone(),
        counters: counters.clone(),
    };
    let upgrade = WtUpgrade {
        peer: connection.remote_address(),
        origin,
        route,
    };
    if sessions.try_send((peer, upgrade)).is_err() {
        connection.close(3u32.into(), b"gateway busy");
        return;
    }
    loop {
        tokio::select! {
            datagram = connection.receive_datagram() => {
                let Ok(datagram) = datagram else { break };
                let payload = datagram.payload();
                if payload.len() > max_datagram {
                    counters.oversize.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                match in_tx.try_send(payload.to_vec()) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        counters.inbound_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(TrySendError::Disconnected(_)) => break,
                }
            }
            record = out_rx.recv() => {
                let Some(record) = record else { break };
                if connection.send_datagram(record).is_err() {
                    counters.send_failed.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
    closed.store(true, Ordering::Relaxed);
    connection.close(0u32.into(), b"session ended");
}

#[cfg(test)]
mod tests {
    use super::route_of;

    #[test]
    fn routes_are_lowercase_names_under_the_prefix() {
        assert_eq!(route_of("/regia/arena"), Some("arena"));
        assert_eq!(route_of("/regia/arena-2_b"), Some("arena-2_b"));
        assert_eq!(route_of("/regia/"), None);
        assert_eq!(route_of("/regia/Arena"), None);
        assert_eq!(route_of("/other/arena"), None);
        assert_eq!(route_of("/regia/a/b"), None);
    }
}
