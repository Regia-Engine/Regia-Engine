// SPDX-License-Identifier: MPL-2.0
//! Browser game transports (spec 141 § 7, ADR-11331), native halves of the W08 acceptance rows.
//!
//! A real sealed `NetClient` runs on a [`WebDatagramSocket`] (the queue pair a browser's
//! WebTransport/WebSocket reader and writer feed), through the [`WebGateway`] forwarding core, to
//! a `NetServer` on a **loopback** hop: the co-located gateway case where the server's
//! `CryptoMode::Auto` alone would leave a peer plain. An optional hook between the browser and the
//! gateway plays the untrusted network/relay (tamper, replay, downgrade). Time is a step counter;
//! nothing sleeps.
//!
//! The browser-executed halves (headless Chrome or Firefox running `examples/web_net_browser.rs`
//! against a TLS WSS gateway in this process: sealed interop and the wasm crypto vector, denied
//! `crypto.getRandomValues`, a refused Origin / spent grant / full route, a stalled reader under a
//! flood, and the WebTransport to WSS fallback over a black-holed HTTP/3 port) are the
//! `*_in_browser` tests. They need `--features web-gateway`, a browser (`REGIA_WEB_NET_CHROME`, or
//! `REGIA_WEB_NET_FIREFOX` with NSS `certutil`; see tests/common/web_page.rs), `REGIA_WEB_NET_PKG` (and
//! `REGIA_WEB_NET_PKG_WT`, the probe built with `browser-webtransport`, for the fallback row); with
//! `REGIA_WEB_GAMES_REQUIRE_BROWSER=1` they fail when those are missing, otherwise they print that
//! they did not run.

mod common;
#[cfg(feature = "web-gateway")]
#[path = "common/web_page.rs"]
mod web_page;
#[path = "common/web_vector.rs"]
mod web_vector;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use common::{Duel, DuelMsg, Team};
use regia_net::crypto::{
    CRYPTO_VERSION, CryptoMode, PLAIN_VERSION, SealedHeader, SealedKind, ServerIdentity, ServerKey,
    fixture_link_pair, is_loopback,
};
use regia_net::handshake::{Challenge, ConnectRequest, PacketKind, split_datagram};
use regia_net::prelude::*;
use regia_net::web::{
    AdmissionConfig, AdmissionRequest, FallbackPolicy, HubAdmission, HubSecret, JoinGrant, RouteConfig,
    SelectorAction, SelectorConfig, StreamAdmit, StreamQueueLimits, StreamSendQueue, TransportSelector,
    WEB_SERVER_TOKEN, WebConnectionState, WebDatagramSocket, WebGateway, WebGatewayLimits, WebHello,
    WebLinkCaps, WebNetError, WebNetStatus, WebPeerId, WebQueueLimits, WebSendClass, WebSessionId,
    WebTransportKind, peer_token,
};
use regia_net::{DatagramSocket, LoopbackNet, LoopbackSocket};

const STEP_MS: u64 = 10;
const ORIGIN: &str = "https://game.test";
const ROUTE: &str = "arena";
/// The client address the native rows admit from (the loopback browser or test client).
const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const CONTENT: [u8; 32] = [0xC7; 32];
/// A typical Chromium WebTransport `maxDatagramSize` is a little under the QUIC path MTU.
const WT_LIMIT: usize = 1200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    ToServer,
    ToBrowser,
}

type Hook = Box<dyn FnMut(Dir, Vec<u8>) -> Vec<Vec<u8>>>;

fn hub(key: ServerKey) -> HubAdmission {
    HubAdmission::new(
        AdmissionConfig {
            allowed_origins: vec![ORIGIN.into()],
            routes: vec![RouteConfig {
                name: ROUTE.into(),
                content_hash: CONTENT,
                server_key: key,
                max_sessions: 2,
            }],
            opens_burst: 3,
            refill_s: 10,
            peer_failures_burst: 3,
            peer_failure_refill_s: 10,
            max_grant_lifetime_s: 120,
        },
        HubSecret::from_bytes([7; 32]),
    )
}

fn grant(key: ServerKey, id: u64, not_after_s: u64) -> JoinGrant {
    JoinGrant {
        route: ROUTE.into(),
        origin: ORIGIN.into(),
        content_hash: CONTENT,
        server_key: key,
        not_after_s,
        grant_id: id,
    }
}

/// Browser client → gateway → loopback server.
struct Rig {
    net: LoopbackNet,
    server_addr: SocketAddr,
    key: ServerKey,
    server: NetServer<Duel, LoopbackSocket>,
    hub: HubAdmission,
    gateway: WebGateway<LoopbackSocket>,
    session: WebSessionId,
    client: NetClient<Duel, WebDatagramSocket>,
    link: WebDatagramSocket,
    hook: Option<Hook>,
    refused: Vec<WebNetError>,
    to_server: Vec<Vec<u8>>,
    now: u64,
}

fn rig(kind: WebTransportKind, pin: Option<ServerKey>) -> Rig {
    let net = LoopbackNet::new();
    let server_addr = SocketAddr::from(([127, 0, 0, 1], 7777));
    let identity = ServerIdentity::generate().expect("os entropy");
    let key = identity.public();
    let server = NetServer::new(
        net.bind(server_addr).expect("bind"),
        ServerConfig {
            identity: Some(identity),
            ..ServerConfig::default()
        },
    );
    assert_eq!(ServerConfig::default().crypto, CryptoMode::Auto);
    let mut hub = hub(key);
    let sealed = hub.mint(&grant(key, 1, 100)).expect("grant fits");
    // The browser's first message on the new session: the hello with grant and content hash.
    let hello = WebHello {
        content_hash: CONTENT,
        grant: sealed,
    }
    .encode()
    .expect("hello fits");
    let ticket = WebHello::admit(&mut hub, CLIENT, ORIGIN, ROUTE, &hello, 10).expect("admitted");
    let pin = pin.unwrap_or(ticket.server_key);
    let caps = WebLinkCaps::new(kind, WT_LIMIT).expect("caps");
    let mut gateway = WebGateway::new(server_addr, WebGatewayLimits::default());
    let session = gateway
        .open(
            ticket,
            caps,
            net.bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind"),
        )
        .expect("open");
    let link = WebDatagramSocket::browser_client(caps, WebQueueLimits::default());
    let client = NetClient::connect(
        link.clone(),
        WEB_SERVER_TOKEN,
        ClientConfig {
            server_key: Some(pin),
            ..ClientConfig::default()
        },
        &Team(1),
    )
    .expect("fits");
    Rig {
        net,
        server_addr,
        key,
        server,
        hub,
        gateway,
        session,
        client,
        link,
        hook: None,
        refused: Vec::new(),
        to_server: Vec::new(),
        now: 0,
    }
}

impl Rig {
    fn apply(&mut self, dir: Dir, record: Vec<u8>) -> Vec<Vec<u8>> {
        match &mut self.hook {
            Some(hook) => hook(dir, record),
            None => vec![record],
        }
    }

    fn step(&mut self) {
        self.now += STEP_MS;
        self.client.update(self.now);
        while let Some(record) = self.link.pop_outbound() {
            for r in self.apply(Dir::ToServer, record) {
                match self.gateway.from_browser(self.session, &r) {
                    Ok(()) => self.to_server.push(r),
                    Err(e) => self.refused.push(e),
                }
            }
        }
        self.server.update(self.now);
        self.gateway.pump();
        while let Some(record) = self.gateway.pop_to_browser(self.session) {
            for r in self.apply(Dir::ToBrowser, record) {
                assert!(r.len() <= WT_LIMIT, "the gateway never queues an oversize record");
                let _ = self.link.push_inbound(&r);
            }
        }
    }

    fn run(&mut self, steps: usize) {
        for _ in 0..steps {
            self.step();
        }
    }

    fn server_messages(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(event) = self.server.poll_event() {
            if let ServerEvent::Message {
                message: DuelMsg::Chat(text),
                ..
            } = event
            {
                out.push(text);
            }
        }
        out
    }

    fn client_messages(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(event) = self.client.poll_event() {
            if let ClientEvent::Message {
                message: DuelMsg::Chat(text),
                ..
            } = event
            {
                out.push(text);
            }
        }
        out
    }

    fn joined_peer(&mut self) -> Option<PeerId> {
        let mut peer = None;
        while let Some(event) = self.server.poll_event() {
            if let ServerEvent::PeerJoined { peer: p, join, .. } = event {
                assert_eq!(join, Team(1));
                peer = Some(p);
            }
        }
        peer
    }
}

fn kind_of(record: &[u8]) -> Option<PacketKind> {
    split_datagram(record).map(|(k, _)| k)
}

// ---------------------------------------------------------------------------------------------
// web_net_native_interop
// ---------------------------------------------------------------------------------------------

fn interop(kind: WebTransportKind) {
    let mut r = rig(kind, None);
    r.run(100);
    assert!(
        r.client.is_connected(),
        "browser client connects through the gateway"
    );
    assert!(r.client.is_sealed(), "the browser link is sealed end to end");
    let peer = r
        .joined_peer()
        .expect("the native server admits the browser peer");
    let first = r.to_server.first().expect("the client sent its offer");
    let (k, body) = split_datagram(first).expect("regia record");
    assert_eq!(k, PacketKind::ConnectRequest);
    let offer = ConnectRequest::decode(body).expect("offer");
    assert!(
        offer.crypto_required,
        "a peer token is never loopback: Auto requires the suite"
    );
    assert_eq!(offer.crypto_version, CRYPTO_VERSION);
    r.client
        .send(Channel::GAME_RPC, &DuelMsg::Chat("ping".into()))
        .expect("send");
    r.server
        .send(peer, Channel::GAME_RPC, &DuelMsg::Chat("pong".into()))
        .expect("send");
    r.run(30);
    assert_eq!(r.server_messages(), vec!["ping".to_string()]);
    assert_eq!(r.client_messages(), vec!["pong".to_string()]);
    let stats = r.gateway.stats();
    assert_eq!(stats.plain_refused, 0);
    assert_eq!(stats.oversize, 0);
    assert!(stats.to_server > 3 && stats.to_browser > 3, "{stats:?}");
    assert!(
        r.to_server.iter().all(|rec| matches!(
            kind_of(rec),
            Some(PacketKind::ConnectRequest | PacketKind::KeyInit | PacketKind::Sealed)
        )),
        "after the offer, only sealed traffic crosses the gateway"
    );
    assert_eq!(r.link.caps().reliable_only(), kind == WebTransportKind::WebSocket);
}

#[test]
fn web_net_native_interop_sealed_session_over_webtransport_records() {
    interop(WebTransportKind::WebTransport);
}

#[test]
fn web_net_native_interop_sealed_session_over_websocket_messages() {
    interop(WebTransportKind::WebSocket);
}

#[test]
fn web_net_native_interop_hub_quota_released_on_close() {
    let mut r = rig(WebTransportKind::WebTransport, None);
    r.run(60);
    assert!(r.client.is_connected());
    assert_eq!(r.hub.sessions(ROUTE), 1);
    let ticket = r.gateway.close(r.session).expect("live session");
    r.hub.release(&ticket);
    assert_eq!(r.hub.sessions(ROUTE), 0);
    assert!(r.gateway.is_empty());
    assert_eq!(
        r.gateway.from_browser(r.session, b"RGN1"),
        Err(WebNetError::UnknownSession)
    );
    // The server address and the loopback network stay private to the gateway host.
    assert!(is_loopback(r.server_addr));
    assert_eq!(r.net.counters().1, 0, "nothing was sent to an unbound address");
}

fn require_browser(row: &str) {
    if std::env::var("REGIA_WEB_GAMES_REQUIRE_BROWSER").as_deref() == Ok("1") {
        panic!(
            "{row}: REGIA_WEB_GAMES_REQUIRE_BROWSER=1, but no browser runner is configured: build with \
             --features web-gateway and set REGIA_WEB_NET_CHROME (optionally REGIA_WEB_NET_CHROME_LIBS) or \
             REGIA_WEB_NET_FIREFOX (optionally REGIA_WEB_NET_FIREFOX_LIBS, REGIA_WEB_NET_CERTUTIL), and \
             REGIA_WEB_NET_PKG (wasm-bindgen output of examples/web_net_browser.rs; REGIA_WEB_NET_PKG_WT, \
             built with browser-webtransport, for the fallback row)"
        );
    }
    eprintln!("{row}: browser half NOT RUN (set REGIA_WEB_GAMES_REQUIRE_BROWSER=1 to require it)");
}

#[test]
fn web_net_native_interop_in_browser() {
    #[cfg(feature = "web-gateway")]
    if let Some(env) = wss::BrowserEnv::from_env() {
        let run = wss::browser_run(&env, &wss::Scenario::default());
        eprintln!(
            "web_net_native_interop_in_browser [{}]: {run:?}",
            env.browser_name()
        );
        let expected = format!(
            "ok sealed=true vector={}",
            web_vector::digest(&crypto_vector_records())
        );
        assert_eq!(
            run.result.as_deref(),
            Some(expected.as_str()),
            "the browser client sealed a session, got the native pong and computed the native vector"
        );
        assert!(run.admitted && run.joined && run.got_ping, "{run:?}");
        assert_eq!(run.gateway.plain_refused, 0);
        return;
    }
    require_browser("web_net_native_interop");
}

// ---------------------------------------------------------------------------------------------
// web_net_wss_backpressure
// ---------------------------------------------------------------------------------------------

#[test]
fn web_net_wss_backpressure_preserves_control_coalesces_snapshots_and_bounds_memory() {
    let limits = StreamQueueLimits {
        max_buffered_amount: 4096,
        max_control_bytes: 2048,
        max_events: 8,
        max_event_bytes: 1024,
        record_overhead: 34,
    };
    let mut q = StreamSendQueue::new(limits);
    assert!(q.reliable_only());
    assert_eq!(q.snapshot_interval_ticks(1), 2, "WSS lowers the snapshot rate");
    // A stalled socket (bufferedAmount at the cap) while the game keeps producing.
    let mut control_sent = 0u32;
    for tick in 0..10_000u32 {
        if tick.is_multiple_of(50) && control_sent < 20 {
            q.push(WebSendClass::Control, control_sent.to_le_bytes().to_vec())
                .expect("control fits");
            control_sent += 1;
        }
        let admit = q
            .push(WebSendClass::Snapshot, vec![tick as u8; 200])
            .expect("snapshot");
        assert_eq!(admit == StreamAdmit::Coalesced, tick > 0);
        let _ = q.push(WebSendClass::Event, vec![1; 100]);
        assert!(q.queued_bytes() <= 2048 + 200 + 1024, "bounded memory");
        assert_eq!(q.release(4096), None, "a full socket releases nothing");
    }
    let stats = q.stats();
    assert_eq!(stats.snapshots_coalesced, 9_999);
    assert_eq!(stats.events_admitted, 8);
    assert_eq!(stats.events_refused, 10_000 - 8);
    assert_eq!(stats.control_refused, 0);
    assert_eq!(stats.released, 0);
    // The socket drains: control first, in order, then the newest snapshot, then events.
    let mut order = Vec::new();
    while let Some((class, body)) = q.release(0) {
        order.push((class, body));
    }
    let controls: Vec<u32> = order
        .iter()
        .take_while(|(c, _)| *c == WebSendClass::Control)
        .map(|(_, b)| u32::from_le_bytes(b[..4].try_into().expect("4 bytes")))
        .collect();
    assert_eq!(controls, (0..20).collect::<Vec<_>>());
    assert_eq!(order[20].0, WebSendClass::Snapshot);
    assert_eq!(
        order[20].1,
        vec![(9_999u32) as u8; 200],
        "the newest snapshot only"
    );
    assert_eq!(order.len(), 20 + 1 + 8);
    assert_eq!(q.queued_bytes(), 0);
    // Control over its backlog closes the session instead of dropping ordered data.
    let mut q = StreamSendQueue::new(limits);
    for _ in 0..2 {
        q.push(WebSendClass::Control, vec![0; 1000]).expect("fits");
    }
    assert_eq!(
        q.push(WebSendClass::Control, vec![0; 100]),
        Err(WebNetError::ControlBacklog)
    );
    assert_eq!(q.stats().control_refused, 1);
}

#[test]
fn web_net_wss_backpressure_seals_only_admitted_bytes_with_contiguous_counters() {
    let (mut sender, mut receiver) = fixture_link_pair(&[0x42; 32], 0xA1B2_C3D4).expect("fixture keys");
    let limits = StreamQueueLimits {
        max_buffered_amount: 1000,
        ..StreamQueueLimits::default()
    };
    let mut q = StreamSendQueue::new(limits);
    let mut buffered = 0usize;
    let mut socket: Vec<Vec<u8>> = Vec::new();
    let mut opened = Vec::new();
    for tick in 0..200u32 {
        q.push(WebSendClass::Snapshot, tick.to_le_bytes().repeat(30))
            .expect("snapshot");
        if tick.is_multiple_of(7) {
            q.push(WebSendClass::Control, vec![tick as u8; 16])
                .expect("control");
        }
        // The page's WebSocket: bufferedAmount drains 150 bytes per tick.
        buffered = buffered.saturating_sub(150);
        while let Some((_, body)) = q.release(buffered) {
            let record = sender.seal(SealedKind::Payload, &body).expect("seal");
            assert!(
                buffered + record.len() <= 1000 + 64,
                "released records fit the cap"
            );
            buffered += record.len();
            socket.push(record);
        }
    }
    let stats = q.stats();
    assert!(stats.paced > 0, "the cap held records back");
    assert!(stats.snapshots_coalesced > 0, "unsent snapshots were coalesced");
    assert_eq!(socket.len() as u64, stats.released);
    for (i, record) in socket.iter().enumerate() {
        let (kind, body) = split_datagram(record).expect("record");
        assert_eq!(kind, PacketKind::Sealed);
        let header = SealedHeader::parse(body).expect("header");
        opened.push(header.record_counter());
        assert!(receiver.open(header).is_ok(), "record {i} opens");
    }
    let expected: Vec<u64> = (0..opened.len() as u64).collect();
    let base = opened[0];
    let relative: Vec<u64> = opened.iter().map(|c| c - base).collect();
    assert_eq!(
        relative, expected,
        "no counter was spent on a body that never left"
    );
}

#[test]
fn web_net_wss_backpressure_link_reports_reliable_only_and_refuses_over_its_queue() {
    let caps = WebLinkCaps::new(WebTransportKind::WebSocket, 64 * 1024).expect("caps");
    assert!(caps.reliable_only());
    let link = WebDatagramSocket::browser_client(
        caps,
        WebQueueLimits {
            outbound_records: 4,
            ..WebQueueLimits::default()
        },
    );
    let mut writer = link.clone();
    for _ in 0..4 {
        writer.send_to(&[0; 100], WEB_SERVER_TOKEN).expect("fits");
    }
    let err = writer.send_to(&[0; 100], WEB_SERVER_TOKEN).expect_err("full");
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(link.stats().outbound_full, 1);
    assert_eq!(link.outbound_backlog(), (4, 400));
}

/// The `key=value` fields of a probe result line.
#[cfg(feature = "web-gateway")]
fn result_field(result: &str, key: &str) -> Option<u64> {
    result
        .split_whitespace()
        .find_map(|f| f.strip_prefix(key)?.strip_prefix('='))
        .and_then(|v| v.parse().ok())
}

#[test]
fn web_net_wss_backpressure_in_browser() {
    #[cfg(feature = "web-gateway")]
    if let Some(env) = wss::BrowserEnv::from_env() {
        let run = wss::browser_run(
            &env,
            &wss::Scenario {
                flood: true,
                ..wss::Scenario::default()
            },
        );
        eprintln!(
            "web_net_wss_backpressure_in_browser [{}]: {run:?}",
            env.browser_name()
        );
        let result = run.result.clone().unwrap_or_default();
        let expected = format!(
            "ok sealed=true vector={} ",
            web_vector::digest(&crypto_vector_records())
        );
        assert!(
            result.starts_with(&expected),
            "the flooded browser client stayed sealed and got the pong: {run:?}"
        );
        let field = |key: &str| result_field(&result, key).unwrap_or_else(|| panic!("{key} in {result}"));
        // The reader really stopped for the whole window, and the ping crossed only after it.
        assert_eq!(run.stalled_steps, wss::FLOOD_STALL_STEPS, "{run:?}");
        let (stall_end, ping) = (run.stall_end_step.expect("stall"), run.ping_step.expect("ping"));
        assert!(ping >= stall_end, "ping/pong completed after the stall: {run:?}");
        // The page socket backed up to its cap and no further than one record past it.
        let (cap, record) = (field("cap"), field("record"));
        assert!(
            field("max_buffered") >= cap && field("max_buffered") <= cap + record,
            "bufferedAmount held at the cap (+ one record): {result}"
        );
        // Behind the cap the bounded link refused records instead of growing.
        assert!(
            field("outbound_full") > 0 && field("flood_refused") > 0,
            "{result}"
        );
        assert!(
            field("peak_outbound_bytes") <= field("outbound_bytes_limit"),
            "link queue never above its bytes limit: {result}"
        );
        assert_eq!(
            field("outbound_bytes_limit"),
            WebQueueLimits::default().outbound_bytes as u64
        );
        // Every marked record the gateway host read was one the page queued, each read once;
        // none reached the gateway.
        assert!(run.flood_received > 0, "{run:?}");
        assert!(
            run.flood_received <= field("flood_records") && run.flood_bytes_received <= field("flood_bytes"),
            "{run:?}"
        );
        assert_eq!(run.gateway.plain_refused, 0);
        assert!(run.admitted && run.joined && run.got_ping, "{run:?}");
        return;
    }
    require_browser("web_net_wss_backpressure");
}

// ---------------------------------------------------------------------------------------------
// web_net_crypto_fail_closed
// ---------------------------------------------------------------------------------------------

/// BLAKE3 of the records [`crypto_vector_records`] seals with fixed keys. The wasm build of
/// regia_net must produce the same bytes (the browser half of this row).
/// Pinned digest of the fixture; the browser half compares its digest with the native one.
const CRYPTO_VECTOR_BLAKE3: &str = "44ae965a3f61540951b57795a249dd2112e61ead9c5719869ecf8327d4af2ed3";

/// Records sealed by the fixture link with fixed keys: the cross-target vector.
fn crypto_vector_records() -> Vec<Vec<u8>> {
    let records = web_vector::records();
    assert_eq!(records.len(), 16, "the fixture link sealed every vector record");
    records
}

#[test]
fn web_net_crypto_fail_closed_native_vectors_are_pinned() {
    let records = crypto_vector_records();
    assert_eq!(
        web_vector::digest(&records),
        CRYPTO_VECTOR_BLAKE3,
        "sealed record vector moved"
    );
    // Both directions open with the peer's link.
    let (mut client, mut server) = fixture_link_pair(&[0x5A; 32], 0x1234_5678).expect("fixture keys");
    for (i, r) in records.iter().enumerate() {
        let (_, body) = split_datagram(r).expect("record");
        let header = SealedHeader::parse(body).expect("header");
        let opener = if i.is_multiple_of(2) {
            &mut server
        } else {
            &mut client
        };
        assert!(opener.open(header).is_ok());
    }
}

#[test]
fn web_net_crypto_fail_closed_bad_pinned_identity() {
    let wrong = ServerIdentity::generate().expect("os entropy").public();
    let mut r = rig(WebTransportKind::WebTransport, Some(wrong));
    r.run(200);
    assert!(!r.client.is_connected());
    assert!(!r.client.is_sealed());
    assert!(
        matches!(r.client.state(), ClientState::Ended(ClientEnd::ServerKeyMismatch)),
        "{:?}",
        r.client.state()
    );
    assert_eq!(r.joined_peer(), None);
}

#[test]
fn web_net_crypto_fail_closed_tampered_and_replayed_records() {
    let mut r = rig(WebTransportKind::WebTransport, None);
    r.run(60);
    assert!(r.client.is_connected() && r.client.is_sealed());
    let peer = r.joined_peer().expect("joined");
    r.hook = Some(Box::new(move |dir, record| {
        if dir != Dir::ToServer || kind_of(&record) != Some(PacketKind::Sealed) {
            return vec![record];
        }
        let mut tampered = record.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        // A forged copy, the original, and a replay of the original.
        vec![tampered, record.clone(), record]
    }));
    for i in 0..5 {
        r.client
            .send(Channel::GAME_RPC, &DuelMsg::Chat(format!("m{i}")))
            .expect("send");
        r.run(5);
    }
    r.run(30);
    assert_eq!(
        r.server_messages(),
        (0..5).map(|i| format!("m{i}")).collect::<Vec<_>>(),
        "each message exactly once: forgeries and replays are dropped"
    );
    assert!(r.client.is_connected(), "forgeries leave the session usable");
    r.server
        .send(peer, Channel::GAME_RPC, &DuelMsg::Chat("still here".into()))
        .expect("send");
    r.run(20);
    assert_eq!(r.client_messages(), vec!["still here".to_string()]);
}

#[test]
fn web_net_crypto_fail_closed_plain_offer_downgrade_is_refused_at_the_gateway() {
    let mut r = rig(WebTransportKind::WebTransport, None);
    r.hook = Some(Box::new(|dir, record| {
        let Some((PacketKind::ConnectRequest, body)) = split_datagram(&record) else {
            return vec![record];
        };
        assert_eq!(dir, Dir::ToServer);
        let mut offer = ConnectRequest::decode(body).expect("offer");
        offer.crypto_required = false;
        offer.crypto_version = PLAIN_VERSION;
        vec![offer.to_datagram()]
    }));
    r.run(200);
    assert!(!r.client.is_connected());
    assert!(r.refused.contains(&WebNetError::PlainRefused));
    assert_eq!(
        r.joined_peer(),
        None,
        "the loopback server never saw a plain browser offer"
    );
    assert!(r.gateway.stats().plain_refused > 0);
}

#[test]
fn web_net_crypto_fail_closed_plain_challenge_downgrade_is_refused_by_the_client() {
    let mut r = rig(WebTransportKind::WebTransport, None);
    r.hook = Some(Box::new(|dir, record| {
        let Some((PacketKind::Challenge, body)) = split_datagram(&record) else {
            return vec![record];
        };
        assert_eq!(dir, Dir::ToBrowser);
        let mut challenge = Challenge::decode(body).expect("challenge");
        challenge.crypto_version = PLAIN_VERSION;
        vec![challenge.to_datagram()]
    }));
    r.run(200);
    assert!(
        !r.client.is_connected(),
        "a plain answer to a required offer never connects"
    );
    assert!(!r.client.is_sealed());
}

#[test]
fn web_net_crypto_fail_closed_internal_tokens_never_get_the_loopback_bypass() {
    for v in (0..2_000u64).chain([u64::MAX, u64::MAX / 3]) {
        let token = peer_token(WebPeerId(v));
        assert!(!is_loopback(token));
        assert!(CryptoMode::Auto.requires(token), "token {token}");
    }
    assert!(CryptoMode::Auto.requires(WEB_SERVER_TOKEN));
    // Crafted plain traffic is refused even though the server hop is loopback.
    let mut r = rig(WebTransportKind::WebTransport, None);
    let plain = ConnectRequest {
        protocol_id: regia_net::protocol_id::<Duel>(),
        client_nonce: 9,
        crypto_version: CRYPTO_VERSION,
        crypto_required: false,
    };
    assert_eq!(
        r.gateway.from_browser(r.session, &plain.to_datagram()),
        Err(WebNetError::PlainRefused)
    );
    let mut payload = regia_net::handshake::connected_header(PacketKind::Payload, 1).to_vec();
    payload.extend_from_slice(&[0; 32]);
    assert_eq!(
        r.gateway.from_browser(r.session, &payload),
        Err(WebNetError::PlainRefused)
    );
    assert_eq!(
        r.gateway.from_browser(r.session, b"GET / HTTP/1.1"),
        Err(WebNetError::Foreign)
    );
    r.server.update(10);
    assert_eq!(r.joined_peer(), None);
    assert_eq!(r.gateway.stats().to_server, 0);
}

#[test]
fn web_net_crypto_fail_closed_in_browser() {
    // wasm vectors equal the native ones (checked in web_net_native_interop_in_browser's result);
    // a page whose crypto.getRandomValues throws gets no session: getrandom's wasm_js backend
    // errors and never falls back, so the Noise handshake cannot draw its ephemeral key.
    #[cfg(feature = "web-gateway")]
    if let Some(env) = wss::BrowserEnv::from_env() {
        let run = wss::browser_run(
            &env,
            &wss::Scenario {
                mode: wss::PageMode::DenyEntropy,
                ..wss::Scenario::default()
            },
        );
        eprintln!(
            "web_net_crypto_fail_closed_in_browser [{}]: {run:?}",
            env.browser_name()
        );
        let result = run.result.as_deref().unwrap_or("none");
        assert!(
            result.starts_with("error"),
            "denied entropy must not connect: {result}"
        );
        assert!(
            !run.joined && !run.got_ping,
            "no session reached the server: {run:?}"
        );
        return;
    }
    require_browser("web_net_crypto_fail_closed");
}

// ---------------------------------------------------------------------------------------------
// web_net_fallback_fresh_session
// ---------------------------------------------------------------------------------------------

#[test]
fn web_net_fallback_fresh_session_blocked_http3_falls_back_to_wss_once() {
    let config = SelectorConfig {
        open_timeout_steps: 5,
        policy: FallbackPolicy::AllowWebSocket,
    };
    let mut s = TransportSelector::new(config, true);
    assert_eq!(
        s.start(),
        SelectorAction::Open {
            kind: WebTransportKind::WebTransport,
            generation: 1
        }
    );
    // A blocked UDP path: the WebTransport promise never settles.
    for _ in 0..5 {
        assert!(s.step().is_empty());
    }
    assert_eq!(
        s.step(),
        vec![
            SelectorAction::Abandon { generation: 1 },
            SelectorAction::Open {
                kind: WebTransportKind::WebSocket,
                generation: 2
            }
        ]
    );
    // The abandoned attempt opening late is closed and changes nothing.
    assert_eq!(s.opened(1), Some(SelectorAction::Abandon { generation: 1 }));
    assert_eq!(s.opened(2), None);
    assert_eq!(s.fallbacks(), 1);
    // A lost WSS session reconnects on WSS with a new generation (fresh keys and counters).
    assert_eq!(
        s.lost(2),
        Some(SelectorAction::Open {
            kind: WebTransportKind::WebSocket,
            generation: 3
        })
    );
    assert_eq!(s.lost(2), None, "a stale generation is ignored");
    // WSS failing too gives up; it never cycles back to WebTransport.
    assert_eq!(s.errored(3), Some(SelectorAction::Fail(WebNetError::NoTransport)));
    assert_eq!(s.fallbacks(), 1, "fallback happened exactly once");
    // A game that needs datagrams refuses instead.
    let mut strict = TransportSelector::new(
        SelectorConfig {
            open_timeout_steps: 2,
            policy: FallbackPolicy::RequireDatagrams,
        },
        true,
    );
    strict.start();
    strict.step();
    strict.step();
    assert_eq!(
        strict.step(),
        vec![
            SelectorAction::Abandon { generation: 1 },
            SelectorAction::Fail(WebNetError::FallbackRefused)
        ]
    );
}

/// `web.network_status` along the fallback path: the page host's answer names the transport, the
/// state, the gateway origin only, and why the client is on WSS; the JSON matches `WebNetStatus`'s
/// field names and codes.
#[test]
fn web_net_fallback_fresh_session_network_status_reports_why_and_leaks_nothing() {
    let url = "wss://gw.game.test:8443/regia/arena";
    let mut s = TransportSelector::new(
        SelectorConfig {
            open_timeout_steps: 1,
            policy: FallbackPolicy::AllowWebSocket,
        },
        true,
    );
    let idle = WebNetStatus::observe(&s, None, url, None);
    assert_eq!(
        (idle.transport, idle.state),
        (None, WebConnectionState::Disconnected)
    );
    assert_eq!(idle.last_error, None);
    s.start();
    let opening = WebNetStatus::observe(&s, None, url, Some(30.0));
    assert_eq!(
        (opening.transport, opening.state, opening.rtt_ms),
        (
            Some(WebTransportKind::WebTransport),
            WebConnectionState::Connecting,
            None
        ),
        "no round trip before a session runs"
    );
    s.step();
    s.step();
    assert_eq!(s.opened(2), None);
    let caps = WebLinkCaps::new(WebTransportKind::WebSocket, 2048).expect("caps");
    let mut link = WebDatagramSocket::browser_client(caps, WebQueueLimits::default());
    link.send_to(&[7; 100], WEB_SERVER_TOKEN).expect("queued");
    link.send_to(&[7; 50], WEB_SERVER_TOKEN).expect("queued");
    assert!(link.pop_outbound().is_some());
    link.push_inbound(&[9; 40]).expect("inbound");
    let mut buf = [0u8; 64];
    assert!(link.recv_from(&mut buf).expect("io").is_some());
    let open = WebNetStatus::observe(&s, Some(&link), url, Some(42.5));
    assert_eq!(open.transport, Some(WebTransportKind::WebSocket));
    assert_eq!(open.state, WebConnectionState::Connected);
    assert_eq!(open.endpoint_origin.as_deref(), Some("wss://gw.game.test:8443"));
    assert_eq!(open.rtt_ms, Some(42.5));
    assert_eq!(
        (open.queued_messages, open.bytes_sent, open.bytes_received),
        (1, 100, 40)
    );
    assert_eq!(
        open.last_error.as_deref(),
        Some("web_open_timeout"),
        "why the client is on WSS"
    );
    let json = serde_json::to_value(&open).expect("json");
    let keys: Vec<&str> = json
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys.iter().copied().collect::<std::collections::BTreeSet<_>>(),
        [
            "transport",
            "state",
            "endpoint_origin",
            "rtt_ms",
            "queued_messages",
            "bytes_sent",
            "bytes_received",
            "last_error"
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(json["transport"], "web_socket");
    assert_eq!(json["state"], "connected");
    let text = json.to_string();
    assert!(
        !text.contains("/regia/") && !text.contains("arena"),
        "no path in the status: {text}"
    );
    // Losing the session reconnects (connecting, `web_connection_lost`); WSS failing too ends it.
    s.lost(2);
    let lost = WebNetStatus::observe(&s, None, url, Some(42.5));
    assert_eq!(lost.state, WebConnectionState::Connecting);
    assert_eq!(lost.last_error.as_deref(), Some("web_connection_lost"));
    s.errored(3);
    let failed = WebNetStatus::observe(&s, None, url, None);
    assert_eq!(
        (failed.transport, failed.state),
        (None, WebConnectionState::Failed)
    );
    assert_eq!(failed.last_error.as_deref(), Some("web_no_transport"));
    assert_eq!(serde_json::to_value(&failed).expect("json")["state"], "failed");
}

/// Every refusal code is a protocol code: lowercase ASCII, digits and `_`, `web_` prefixed and
/// unique.
#[test]
fn web_net_error_codes_are_protocol_codes() {
    let all = [
        WebNetError::Oversize { len: 1, budget: 0 },
        WebNetError::LimitTooSmall { limit: 0, min: 1 },
        WebNetError::InboundFull,
        WebNetError::OutboundFull,
        WebNetError::ControlBacklog,
        WebNetError::EventQueueFull,
        WebNetError::Closed,
        WebNetError::Foreign,
        WebNetError::PlainRefused,
        WebNetError::UnknownSession,
        WebNetError::GatewayFull,
        WebNetError::OriginDenied,
        WebNetError::UnknownRoute,
        WebNetError::GrantInvalid,
        WebNetError::GrantExpired,
        WebNetError::GrantReused,
        WebNetError::BindingMismatch,
        WebNetError::RouteFull,
        WebNetError::RateLimited,
        WebNetError::FallbackRefused,
        WebNetError::NoTransport,
        WebNetError::InsecureUrl,
        WebNetError::OpenTimeout,
        WebNetError::TransportFailed,
        WebNetError::ConnectionLost,
    ];
    let mut seen = std::collections::BTreeSet::new();
    for e in &all {
        let code = e.code();
        assert!(code.starts_with("web_"), "{code}");
        assert!(
            code.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "{code}"
        );
        assert!(seen.insert(code), "duplicate {code}");
    }
}

#[test]
fn web_net_fallback_fresh_session_reconnect_uses_fresh_keys_and_counters() {
    // Session 1 over WebTransport records, captured.
    let mut a = rig(WebTransportKind::WebTransport, None);
    a.run(60);
    assert!(a.client.is_connected() && a.client.is_sealed());
    a.client
        .send(Channel::GAME_RPC, &DuelMsg::Chat("old".into()))
        .expect("send");
    a.run(10);
    assert_eq!(a.server_messages(), vec!["old".to_string()]);
    let old_sealed: Vec<Vec<u8>> = a
        .to_server
        .iter()
        .filter(|r| kind_of(r) == Some(PacketKind::Sealed))
        .cloned()
        .collect();
    let old_header = SealedHeader::parse(&old_sealed[0][5..]).expect("header");
    let (old_token, old_first_counter) = (old_header.token, old_header.record_counter());
    // The fallback connection: a new gateway session and a new client on the same server.
    let caps = WebLinkCaps::new(WebTransportKind::WebSocket, 64 * 1024).expect("caps");
    let key = a.hub.mint(&grant(a.key, 2, 100)).expect("grant");
    let ticket = a
        .hub
        .admit(
            &AdmissionRequest {
                peer: CLIENT,
                origin: ORIGIN,
                route: ROUTE,
                grant: &key,
                content_hash: CONTENT,
            },
            11,
        )
        .expect("second grant admitted");
    let pin = ticket.server_key;
    let session = a
        .gateway
        .open(
            ticket,
            caps,
            a.net.bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind"),
        )
        .expect("open");
    let link = WebDatagramSocket::browser_client(caps, WebQueueLimits::default());
    let mut client: NetClient<Duel, WebDatagramSocket> = NetClient::connect(
        link.clone(),
        WEB_SERVER_TOKEN,
        ClientConfig {
            server_key: Some(pin),
            ..ClientConfig::default()
        },
        &Team(1),
    )
    .expect("fits");
    let mut new_records = Vec::new();
    let mut step = |a: &mut Rig, client: &mut NetClient<Duel, WebDatagramSocket>, inject: &[Vec<u8>]| {
        a.now += STEP_MS;
        client.update(a.now);
        while let Some(r) = link.pop_outbound() {
            if a.gateway.from_browser(session, &r).is_ok() {
                new_records.push(r);
            }
        }
        for r in inject {
            let _ = a.gateway.from_browser(session, r);
        }
        a.server.update(a.now);
        a.gateway.pump();
        while let Some(r) = a.gateway.pop_to_browser(session) {
            let _ = link.push_inbound(&r);
        }
        while a.gateway.pop_to_browser(a.session).is_some() {}
    };
    for _ in 0..60 {
        step(&mut a, &mut client, &[]);
    }
    assert!(
        client.is_connected() && client.is_sealed(),
        "the fallback session is sealed"
    );
    // Replaying the old session's records into the new connection delivers nothing.
    for _ in 0..10 {
        step(&mut a, &mut client, &old_sealed);
    }
    assert!(
        a.server_messages().iter().all(|m| m != "old"),
        "old-session records never open on the new connection"
    );
    let new_sealed: Vec<&Vec<u8>> = new_records
        .iter()
        .filter(|r| kind_of(r) == Some(PacketKind::Sealed))
        .collect();
    let new_header = SealedHeader::parse(&new_sealed[0][5..]).expect("header");
    assert_ne!(new_header.token, old_token, "a new session token");
    assert_eq!(
        new_header.record_counter(),
        old_first_counter,
        "counters start again under fresh keys"
    );
    assert!(client.is_connected());
}

#[test]
fn web_net_fallback_fresh_session_oversize_is_refused_before_send() {
    let caps = WebLinkCaps::new(WebTransportKind::WebTransport, 300).expect("caps");
    assert_eq!(
        caps.max_sealed_payload(),
        300 - regia_net::crypto::SEALED_RESERVED_HEADER_BYTES
    );
    let mut link = WebDatagramSocket::browser_client(caps, WebQueueLimits::default());
    let err = link.send_to(&[0; 301], WEB_SERVER_TOKEN).expect_err("oversize");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(link.outbound_backlog(), (0, 0), "nothing reached the writer");
    assert!(link.max_datagram_size(WEB_SERVER_TOKEN) < 301);
    // The gateway refuses an oversize browser record before forwarding it.
    let mut r = rig(WebTransportKind::WebTransport, None);
    assert_eq!(
        r.gateway.from_browser(r.session, &vec![0; WT_LIMIT + 1]),
        Err(WebNetError::Oversize {
            len: WT_LIMIT + 1,
            budget: WT_LIMIT
        })
    );
    assert_eq!(r.gateway.stats().oversize, 1);
    // A sealed client on a 1200-byte link sends a large reliable message without any record
    // over the limit (the endpoint frames to max_datagram_size).
    r.run(60);
    assert!(r.client.is_connected());
    let big = "x".repeat(3000);
    let sent = r.client.send(Channel::GAME_RPC, &DuelMsg::Chat(big.clone()));
    r.run(40);
    assert!(r.to_server.iter().all(|rec| rec.len() <= WT_LIMIT));
    assert_eq!(
        r.link.stats().outbound_oversize,
        0,
        "no record was built over the budget"
    );
    if sent.is_ok() {
        assert_eq!(r.server_messages(), vec![big]);
    }
}

#[test]
fn web_net_fallback_fresh_session_in_browser() {
    // The page's TransportSelector tries WebTransport first; the HTTP/3 path is black-holed (a UDP
    // port that swallows every datagram, the usual blocked-UDP network), so only the watchdog (or
    // Chrome's own QUIC give-up) moves it to WSS, exactly once, with a fresh session: a new link and
    // a new NetClient (generation 2). The native server sees exactly one peer, sealed.
    #[cfg(feature = "web-gateway")]
    if let Some(env) = wss::BrowserEnv::from_env_wt() {
        let run = wss::browser_run(
            &env,
            &wss::Scenario {
                blocked_webtransport: true,
                ..wss::Scenario::default()
            },
        );
        eprintln!(
            "web_net_fallback_fresh_session_in_browser [{}]: {run:?}",
            env.browser_name()
        );
        let result = run.result.as_deref().unwrap_or("none");
        let expected = format!(
            "ok sealed=true vector={} transport=ws fallbacks=1 generation=2 last=",
            web_vector::digest(&crypto_vector_records())
        );
        let last = result.strip_prefix(expected.as_str()).unwrap_or_else(|| {
            panic!("the page fell back to WSS once with a fresh sealed session: {result}")
        });
        assert!(
            last == "web_open_timeout" || last == "web_transport_failed",
            "why WebTransport was abandoned: {last}"
        );
        assert!(
            run.blackholed > 0,
            "the browser really tried HTTP/3 first: {run:?}"
        );
        assert!(run.admitted && run.got_ping, "{run:?}");
        assert_eq!(
            run.joins, 1,
            "one session reached the server: the abandoned attempt sent nothing there"
        );
        assert_eq!(run.gateway.plain_refused, 0);
        return;
    }
    require_browser("web_net_fallback_fresh_session");
}

// ---------------------------------------------------------------------------------------------
// web_net_hub_admission
// ---------------------------------------------------------------------------------------------

#[test]
fn web_net_hub_admission_refuses_forged_expired_mismatched_and_oversubscribed() {
    let key = ServerIdentity::generate().expect("os entropy").public();
    let other_key = ServerIdentity::generate().expect("os entropy").public();
    let mut hub = hub(key);
    let ok = hub.mint(&grant(key, 1, 100)).expect("grant");
    let req = |grant: &'static [u8]| AdmissionRequest {
        peer: CLIENT,
        origin: ORIGIN,
        route: ROUTE,
        grant,
        content_hash: CONTENT,
    };
    let leak = |g: Vec<u8>| -> &'static [u8] { Box::leak(g.into_boxed_slice()) };
    let ok: &'static [u8] = leak(ok);
    // Origin.
    let bad_origin = AdmissionRequest {
        origin: "https://evil.test",
        ..req(ok)
    };
    assert_eq!(hub.admit(&bad_origin, 10), Err(WebNetError::OriginDenied));
    // Forged MAC (one bit), truncated, and a grant minted with another hub's secret.
    let mut forged = ok.to_vec();
    forged[3] ^= 1;
    assert_eq!(hub.admit(&req(leak(forged)), 10), Err(WebNetError::GrantInvalid));
    assert_eq!(hub.admit(&req(&ok[..10]), 11), Err(WebNetError::GrantInvalid));
    let foreign = HubAdmission::new(AdmissionConfig::default(), HubSecret::from_bytes([8; 32]));
    let foreign_grant = leak(foreign.mint(&grant(key, 5, 100)).expect("grant"));
    assert_eq!(hub.admit(&req(foreign_grant), 12), Err(WebNetError::GrantInvalid));
    // The peer's failure budget (3, one more every 10 s) is spent: even a valid grant from this
    // peer is refused before the MAC runs (and stays unspent).
    assert_eq!(hub.admit(&req(ok), 13), Err(WebNetError::RateLimited));
    // Route.
    let bad_route = AdmissionRequest {
        route: "secret-admin",
        ..req(ok)
    };
    assert_eq!(hub.admit(&bad_route, 22), Err(WebNetError::UnknownRoute));
    // Content and server binding.
    let wrong_content = AdmissionRequest {
        content_hash: [0; 32],
        ..req(ok)
    };
    assert_eq!(hub.admit(&wrong_content, 32), Err(WebNetError::BindingMismatch));
    let wrong_key = leak(hub.mint(&grant(other_key, 6, 100)).expect("grant"));
    assert_eq!(hub.admit(&req(wrong_key), 42), Err(WebNetError::BindingMismatch));
    let other_origin = leak(
        hub.mint(&JoinGrant {
            origin: "https://evil.test".into(),
            ..grant(key, 7, 100)
        })
        .expect("grant"),
    );
    assert_eq!(
        hub.admit(&req(other_origin), 52),
        Err(WebNetError::BindingMismatch)
    );
    // Expiry, and a lifetime beyond the hub's maximum.
    let expired = leak(hub.mint(&grant(key, 11, 50)).expect("grant"));
    assert_eq!(hub.admit(&req(expired), 62), Err(WebNetError::GrantExpired));
    let too_long = leak(hub.mint(&grant(key, 8, 10_000)).expect("grant"));
    assert_eq!(hub.admit(&req(too_long), 72), Err(WebNetError::GrantExpired));
    // A valid grant once; its reuse is refused; quota 2 per route.
    assert!(hub.admit(&req(ok), 82).is_ok());
    assert_eq!(hub.admit(&req(ok), 92), Err(WebNetError::GrantReused));
    let second = leak(hub.mint(&grant(key, 9, 150)).expect("grant"));
    let ticket = hub.admit(&req(second), 102).expect("second session");
    let third = leak(hub.mint(&grant(key, 10, 150)).expect("grant"));
    assert_eq!(hub.admit(&req(third), 112), Err(WebNetError::RouteFull));
    hub.release(&ticket);
    assert!(hub.admit(&req(third), 122).is_ok(), "released quota admits again");
    // A session whose first message is not a hello is refused before any grant check.
    assert_eq!(
        WebHello::admit(&mut hub, CLIENT, ORIGIN, ROUTE, b"RGN1 not a hello", 132),
        Err(WebNetError::GrantInvalid)
    );
    let stats = hub.stats();
    assert_eq!(stats.admitted, 3);
    assert_eq!(stats.origin_denied, 1);
    assert_eq!(stats.rate_limited, 1);
    assert_eq!(stats.peer_rate_limited, 1);
    assert_eq!(stats.grant_invalid, 3, "the hello refusal never reached the hub");
    assert_eq!(stats.binding_mismatch, 3);
    assert_eq!(stats.grant_expired, 2);
    assert_eq!(stats.grant_reused, 1);
    assert_eq!(stats.route_full, 1);
    assert_eq!(stats.unknown_route, 1);
}

#[test]
fn web_net_hub_admission_flood_is_rate_limited_and_leaks_no_secret() {
    let key = ServerIdentity::generate().expect("os entropy").public();
    let mut hub = hub(key);
    let mut refusals = std::collections::BTreeMap::<&'static str, u32>::new();
    for i in 0..10_000u32 {
        let mut garbage = vec![0u8; 120];
        garbage[..4].copy_from_slice(&i.to_le_bytes());
        let err = hub
            .admit(
                &AdmissionRequest {
                    peer: CLIENT,
                    origin: ORIGIN,
                    route: ROUTE,
                    grant: &garbage,
                    content_hash: CONTENT,
                },
                1_000 + u64::from(i / 100),
            )
            .expect_err("forged");
        *refusals.entry(err.code()).or_default() += 1;
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains("HubSecret") && shown.len() < 200, "{shown}");
    }
    // Hub seconds 1000..=1099 at one failure per 10 s (9 refills) plus the peer's burst of 3: the
    // MAC ran 12 times for 10,000 forged requests from one client.
    assert_eq!(refusals.get("web_grant_invalid"), Some(&12));
    assert_eq!(refusals.get("web_rate_limited"), Some(&(10_000 - 12)));
    assert_eq!(format!("{:?}", HubSecret::from_bytes([1; 32])), "HubSecret(..)");
    for code in refusals.keys() {
        assert!(code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
    }
}

/// ADR-11806: `Origin` is only a header, so a native client can send the game's
/// public origin with forged grants. Its failures spend its own peer budget (the MAC stays
/// bounded), never the origin's admission bucket: real players from other addresses join during
/// and after the flood, and only valid grants spend the origin bucket.
#[test]
fn web_net_hub_admission_forged_flood_cannot_lock_out_real_players() {
    let key = ServerIdentity::generate().expect("os entropy").public();
    let mut hub = hub(key);
    let attacker = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9));
    let player = |n: u8| IpAddr::V4(Ipv4Addr::new(198, 51, 100, n));
    let join = |hub: &mut HubAdmission, peer: IpAddr, id: u64, now_s: u64| {
        let sealed = hub.mint(&grant(key, id, now_s + 60)).expect("grant");
        hub.admit(
            &AdmissionRequest {
                peer,
                origin: ORIGIN,
                route: ROUTE,
                grant: &sealed,
                content_hash: CONTENT,
            },
            now_s,
        )
    };
    let mut joined = 0;
    for i in 0..10_000u32 {
        let now_s = 1_000 + u64::from(i / 100);
        let mut garbage = vec![0u8; 120];
        garbage[..4].copy_from_slice(&i.to_le_bytes());
        let forged = AdmissionRequest {
            peer: attacker,
            origin: ORIGIN,
            route: ROUTE,
            grant: &garbage,
            content_hash: CONTENT,
        };
        assert!(hub.admit(&forged, now_s).is_err());
        // A real player joins every 2,500 forged requests, mid-flood, and leaves again.
        if i % 2_500 == 2_499 {
            let ticket = join(&mut hub, player(1), u64::from(i), now_s)
                .unwrap_or_else(|e| panic!("real join refused mid-flood at {now_s}: {}", e.code()));
            hub.release(&ticket);
            joined += 1;
        }
    }
    assert_eq!(joined, 4);
    let stats = hub.stats();
    assert_eq!(
        stats.grant_invalid, 12,
        "the MAC stays bounded by the attacker's peer budget"
    );
    assert_eq!(stats.peer_rate_limited, 10_000 - 12);
    assert_eq!(
        stats.rate_limited, stats.peer_rate_limited,
        "the origin bucket was never empty"
    );
    // A spoofed IPv4-mapped IPv6 form of the attacker is the same peer.
    let mapped = IpAddr::V6(Ipv4Addr::new(203, 0, 113, 9).to_ipv6_mapped());
    let forged = AdmissionRequest {
        peer: mapped,
        origin: ORIGIN,
        route: ROUTE,
        grant: &[0; 120],
        content_hash: CONTENT,
    };
    assert_eq!(hub.admit(&forged, 1_099), Err(WebNetError::RateLimited));
    assert_eq!(hub.stats().grant_invalid, 12);
    // Valid grants spend the origin bucket (burst 3): the fourth at one second is refused, and
    // that refusal leaves its grant unspent for a retry.
    for n in 0..3u8 {
        let ticket = join(&mut hub, player(10 + n), 100 + u64::from(n), 2_000).expect("burst");
        hub.release(&ticket);
    }
    let late = hub.mint(&grant(key, 200, 2_050)).expect("grant");
    let request = AdmissionRequest {
        peer: player(20),
        origin: ORIGIN,
        route: ROUTE,
        grant: &late,
        content_hash: CONTENT,
    };
    assert_eq!(hub.admit(&request, 2_000), Err(WebNetError::RateLimited));
    assert_eq!(
        hub.stats().peer_rate_limited,
        10_000 - 12 + 1,
        "only the origin bucket refused it"
    );
    assert!(
        hub.admit(&request, 2_010).is_ok(),
        "the refused grant was not spent"
    );
}

/// ADR-11806: the peer table is bounded. A flood from more addresses than it holds moves new
/// addresses onto one shared overflow budget; once their budgets refill, the idle peers are pruned
/// and a new address gets its own budget again.
#[test]
fn web_net_hub_admission_peer_table_is_bounded() {
    use regia_net::web::MAX_PREAUTH_PEERS;
    let key = ServerIdentity::generate().expect("os entropy").public();
    let mut hub = hub(key);
    let addr = |n: u32| IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + n));
    for n in 0..10_000u32 {
        let forged = AdmissionRequest {
            peer: addr(n),
            origin: ORIGIN,
            route: ROUTE,
            grant: &[1; 120],
            content_hash: CONTENT,
        };
        assert!(hub.admit(&forged, 500).is_err());
    }
    assert!(
        hub.tracked_peers() <= MAX_PREAUTH_PEERS + 1,
        "{}",
        hub.tracked_peers()
    );
    let stats = hub.stats();
    // One MAC per address that got its own budget, plus the overflow budget's burst of 3.
    let own = u64::try_from(MAX_PREAUTH_PEERS).expect("fits");
    assert_eq!(stats.grant_invalid, own + 3);
    assert_eq!(stats.peer_rate_limited, 10_000 - own - 3);
    // IPv6 addresses in one /64 share a budget.
    let v6 = |low: u16| IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, low));
    // Two refills later every budget is full again: the idle peers are pruned and a real player
    // from a new address joins with its own budget.
    let sealed = hub.mint(&grant(key, 1, 560)).expect("grant");
    let ticket = hub
        .admit(
            &AdmissionRequest {
                peer: v6(1),
                origin: ORIGIN,
                route: ROUTE,
                grant: &sealed,
                content_hash: CONTENT,
            },
            520,
        )
        .expect("a new address after the prune");
    hub.release(&ticket);
    assert!(hub.tracked_peers() <= 2, "{}", hub.tracked_peers());
    for low in 2..10u16 {
        let forged = AdmissionRequest {
            peer: v6(low),
            origin: ORIGIN,
            route: ROUTE,
            grant: &[1; 120],
            content_hash: CONTENT,
        };
        let _ = hub.admit(&forged, 520);
    }
    assert_eq!(
        hub.stats().grant_invalid,
        own + 3 + 3,
        "the /64 shares one burst of 3"
    );
}

#[test]
fn web_net_hub_admission_in_browser() {
    // A real page against the TLS WSS gateway: the browser's own Origin header is refused at the
    // upgrade; a spent grant and a full route are refused by HubAdmission on the hello. No refused
    // page ever reaches the native server.
    #[cfg(feature = "web-gateway")]
    if let Some(env) = wss::BrowserEnv::from_env() {
        let run = wss::browser_run(
            &env,
            &wss::Scenario {
                foreign_origin: true,
                ..wss::Scenario::default()
            },
        );
        eprintln!(
            "web_net_hub_admission_in_browser (origin) [{}]: {run:?}",
            env.browser_name()
        );
        assert_eq!(
            run.result.as_deref(),
            Some("error web_transport_failed"),
            "{run:?}"
        );
        assert!(run.upgrade_refused >= 1, "the upgrade was refused: {run:?}");
        assert!(
            run.refusal.is_none() && !run.admitted && run.joins == 0,
            "{run:?}"
        );

        let run = wss::browser_run(
            &env,
            &wss::Scenario {
                grant_spent: true,
                ..wss::Scenario::default()
            },
        );
        eprintln!(
            "web_net_hub_admission_in_browser (reused grant) [{}]: {run:?}",
            env.browser_name()
        );
        assert_eq!(run.refusal, Some(WebNetError::GrantReused), "{run:?}");
        assert_eq!(
            run.result.as_deref(),
            Some("error web_connection_lost"),
            "{run:?}"
        );
        assert!(!run.admitted && run.joins == 0, "{run:?}");

        let run = wss::browser_run(
            &env,
            &wss::Scenario {
                route_full: true,
                ..wss::Scenario::default()
            },
        );
        eprintln!(
            "web_net_hub_admission_in_browser (route full) [{}]: {run:?}",
            env.browser_name()
        );
        assert_eq!(run.refusal, Some(WebNetError::RouteFull), "{run:?}");
        assert_eq!(
            run.result.as_deref(),
            Some("error web_connection_lost"),
            "{run:?}"
        );
        assert!(!run.admitted && run.joins == 0, "{run:?}");
        return;
    }
    require_browser("web_net_hub_admission");
}

// ---------------------------------------------------------------------------------------------
// The WebSocket endpoint over real loopback TCP (feature `web-gateway`). TLS is terminated in
// front of the endpoint in production; this proves the upgrade checks, the hello admission and
// one sealed record per binary message end to end with a real WebSocket client.
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "web-gateway")]
mod wss {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;

    use regia_net::web::{GatewayStats, WssEndpointConfig, WssPeer, WssUpgrade, accept_wss};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
    use tungstenite::client::IntoClientRequest;

    use super::web_page::{Browser, hex, page_host};
    use super::*;

    /// The server half's accept outcome and the client's WebSocket, when its upgrade succeeded.
    type Upgraded<S, C> = (
        Result<(WssPeer<S>, WssUpgrade), WebNetError>,
        Option<tungstenite::WebSocket<C>>,
    );

    fn endpoint() -> WssEndpointConfig {
        WssEndpointConfig {
            allowed_origins: vec![ORIGIN.into()],
            max_message_bytes: 2048,
        }
    }

    /// Upgrades one connection: the server half on a thread, the client half here.
    fn upgrade(path: &str, origin: &str) -> Upgraded<TcpStream, TcpStream> {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            // Small records must not wait for Nagle and delayed ACKs (a gateway sets this too).
            stream.set_nodelay(true).expect("nodelay");
            accept_wss(stream, &endpoint())
        });
        let mut request = format!("ws://{addr}{path}")
            .into_client_request()
            .expect("request");
        request
            .headers_mut()
            .insert("Origin", origin.parse().expect("header"));
        let stream = TcpStream::connect(addr).expect("connect");
        stream.set_nodelay(true).expect("nodelay");
        let client = tungstenite::client(request, stream).ok().map(|(ws, _)| ws);
        (server.join().expect("server thread"), client)
    }

    #[test]
    fn web_net_hub_admission_wss_upgrade_refuses_origin_route_and_query() {
        let (server, client) = upgrade("/regia/arena", "https://evil.test");
        assert_eq!(server.err(), Some(WebNetError::OriginDenied));
        assert!(client.is_none(), "the browser sees a refused upgrade");
        let (server, client) = upgrade("/regia/Not%20A%20Route", ORIGIN);
        assert_eq!(server.err(), Some(WebNetError::UnknownRoute));
        assert!(client.is_none());
        let (server, client) = upgrade("/regia/arena?grant=leaked", ORIGIN);
        assert_eq!(server.err(), Some(WebNetError::Foreign));
        assert!(client.is_none(), "grants never travel in a URL");
        let (server, client) = upgrade("/regia/arena", ORIGIN);
        let (_, up) = server.expect("accepted");
        assert_eq!((up.origin.as_str(), up.route.as_str()), (ORIGIN, ROUTE));
        assert!(client.is_some());
    }

    /// A browser that stops reading fills a bounded buffer, not the gateway's memory: the send is
    /// refused as `web_outbound_full` once the socket and 1 MiB behind it are full.
    #[test]
    fn a_stalled_browser_is_outbound_full_not_unbounded_memory() {
        let (server, client) = upgrade("/regia/arena", ORIGIN);
        let (mut peer, _) = server.expect("accepted");
        let client = client.expect("upgraded");
        peer.stream_mut().set_nonblocking(true).expect("nonblocking");
        let record = [0u8; 1024];
        let mut taken = 0usize;
        // 32 MiB is far past what loopback socket buffers and the write buffer hold together.
        let refused = (0..32 * 1024).find_map(|_| match peer.send_record(&record) {
            Ok(()) => {
                taken += 1;
                None
            }
            Err(e) => Some(e),
        });
        assert_eq!(refused, Some(WebNetError::OutboundFull), "{taken} KiB taken");
        assert!(taken >= 1024, "a healthy backlog is not refused: {taken} KiB");
        drop(client);
    }

    /// Runs one sealed session through an accepted WebSocket: hello admission, gateway, native
    /// server, a ping and a pong. `nonblocking` switches both streams after the (blocking) hello.
    fn drive<S: Read + Write, C: Read + Write>(
        mut peer: WssPeer<S>,
        up: WssUpgrade,
        mut client_ws: tungstenite::WebSocket<C>,
        nonblocking: impl FnOnce(&mut S, &mut C),
    ) -> (WssPeer<S>, tungstenite::WebSocket<C>) {
        // Native server on a loopback hop, as in the in-memory rig.
        let net = LoopbackNet::new();
        let server_addr = SocketAddr::from(([127, 0, 0, 1], 7777));
        let identity = ServerIdentity::generate().expect("os entropy");
        let key = identity.public();
        let mut server: NetServer<Duel, LoopbackSocket> = NetServer::new(
            net.bind(server_addr).expect("bind"),
            ServerConfig {
                identity: Some(identity),
                ..ServerConfig::default()
            },
        );
        let mut hub = hub(key);
        // Browser: hello first, as a binary message.
        let hello = WebHello {
            content_hash: CONTENT,
            grant: hub.mint(&grant(key, 1, 100)).expect("grant"),
        }
        .encode()
        .expect("hello");
        client_ws
            .send(tungstenite::Message::Binary(hello.into()))
            .expect("send hello");
        let first = loop {
            if let Some(r) = peer.read_record().expect("hello read") {
                break r;
            }
        };
        let ticket = WebHello::admit(&mut hub, CLIENT, &up.origin, &up.route, &first, 10).expect("admitted");
        let caps = WebLinkCaps::new(WebTransportKind::WebSocket, 2048).expect("caps");
        let mut gateway = WebGateway::new(server_addr, WebGatewayLimits::default());
        let session = gateway
            .open(
                ticket,
                caps,
                net.bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind"),
            )
            .expect("open");
        // Nonblocking from here: one thread drives everything in fixed steps.
        nonblocking(peer.stream_mut(), client_ws.get_mut());
        let link = WebDatagramSocket::browser_client(caps, WebQueueLimits::default());
        let mut client: NetClient<Duel, WebDatagramSocket> = NetClient::connect(
            link.clone(),
            WEB_SERVER_TOKEN,
            ClientConfig {
                server_key: Some(key),
                ..ClientConfig::default()
            },
            &Team(1),
        )
        .expect("fits");
        let mut peer_id = None;
        let mut got_ping = false;
        let mut got_pong = false;
        let mut sent = false;
        for step in 1..=2_000u64 {
            let now = step * STEP_MS;
            client.update(now);
            while let Some(r) = link.pop_outbound() {
                let _ = client_ws.send(tungstenite::Message::Binary(r.into()));
            }
            let _ = client_ws.flush();
            while let Ok(Some(r)) = peer.read_record() {
                gateway
                    .from_browser(session, &r)
                    .expect("sealed record forwarded");
            }
            server.update(now);
            while let Some(event) = server.poll_event() {
                match event {
                    ServerEvent::PeerJoined { peer, .. } => peer_id = Some(peer),
                    ServerEvent::Message {
                        message: DuelMsg::Chat(t),
                        ..
                    } if t == "ping" => got_ping = true,
                    _ => {}
                }
            }
            gateway.pump();
            while let Some(r) = gateway.pop_to_browser(session) {
                peer.send_record(&r).expect("send");
            }
            let _ = peer.flush();
            loop {
                match client_ws.read() {
                    Ok(tungstenite::Message::Binary(b)) => {
                        let _ = link.push_inbound(&b);
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            while let Some(event) = client.poll_event() {
                if let ClientEvent::Message {
                    message: DuelMsg::Chat(t),
                    ..
                } = event
                {
                    got_pong |= t == "pong";
                }
            }
            if let (false, Some(p)) = (sent, peer_id)
                && client.is_connected()
            {
                client
                    .send(Channel::GAME_RPC, &DuelMsg::Chat("ping".into()))
                    .expect("send");
                server
                    .send(p, Channel::GAME_RPC, &DuelMsg::Chat("pong".into()))
                    .expect("send");
                sent = true;
            }
            if got_ping && got_pong {
                break;
            }
        }
        assert!(
            client.is_connected() && client.is_sealed(),
            "sealed over a real WebSocket"
        );
        assert!(
            got_ping && got_pong,
            "native replies reach the browser client and back"
        );
        assert_eq!(gateway.stats().plain_refused, 0);
        assert!(
            gateway.stats().to_server > 0 && gateway.stats().to_browser > 0,
            "records crossed the gateway both ways"
        );
        (peer, client_ws)
    }

    #[test]
    fn web_net_native_interop_sealed_session_over_a_real_websocket() {
        let (server, client) = upgrade("/regia/arena", ORIGIN);
        let (peer, up) = server.expect("accepted");
        drive(peer, up, client.expect("client"), |s, c| {
            s.set_nonblocking(true).expect("nonblocking");
            c.set_nonblocking(true).expect("nonblocking");
        });
    }

    // -----------------------------------------------------------------------------------------
    // The production shape: browser-trusted TLS terminated in front of the endpoint. The client
    // validates the gateway certificate against a root store holding only the test's own
    // self-signed certificate (validation is never disabled); the Noise session inside still runs
    // end to end, so the TLS-terminating hop forwards records it cannot read.
    // -----------------------------------------------------------------------------------------

    type TlsServer = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;
    type TlsClient = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

    /// A self-signed `localhost` certificate and its key, valid only for this test.
    fn self_signed() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
        let c = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).expect("self-signed cert");
        (
            c.cert.der().clone(),
            PrivatePkcs8KeyDer::from(c.signing_key.serialize_der()).into(),
        )
    }

    fn provider() -> Arc<rustls::crypto::CryptoProvider> {
        Arc::new(rustls::crypto::ring::default_provider())
    }

    /// Upgrades one TLS connection: the gateway presents `cert`, the client trusts only `root`.
    fn upgrade_tls(
        path: &str,
        origin: &str,
        cert: (CertificateDer<'static>, PrivateKeyDer<'static>),
        root: CertificateDer<'static>,
    ) -> Upgraded<TlsServer, TlsClient> {
        let server_config = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .expect("protocols")
                .with_no_client_auth()
                .with_single_cert(vec![cert.0], cert.1)
                .expect("server config"),
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            stream.set_nodelay(true).expect("nodelay");
            let conn = rustls::ServerConnection::new(server_config).map_err(|_| WebNetError::Closed)?;
            accept_wss(rustls::StreamOwned::new(conn, stream), &endpoint())
        });
        let mut roots = rustls::RootCertStore::empty();
        roots.add(root).expect("root");
        let client_config = Arc::new(
            rustls::ClientConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .expect("protocols")
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let name = ServerName::try_from("localhost").expect("name");
        let conn = rustls::ClientConnection::new(client_config, name).expect("client conn");
        let stream = TcpStream::connect(addr).expect("connect");
        stream.set_nodelay(true).expect("nodelay");
        let tls = rustls::StreamOwned::new(conn, stream);
        let mut request = format!("wss://localhost:{}{path}", addr.port())
            .into_client_request()
            .expect("request");
        request
            .headers_mut()
            .insert("Origin", origin.parse().expect("header"));
        let client = tungstenite::client(request, tls).ok().map(|(ws, _)| ws);
        (server.join().expect("server thread"), client)
    }

    #[test]
    fn web_net_native_interop_sealed_session_over_tls_terminated_wss() {
        let gateway_cert = self_signed();
        let root = gateway_cert.0.clone();
        let (server, client) = upgrade_tls("/regia/arena", ORIGIN, gateway_cert, root);
        let (peer, up) = server.expect("accepted over TLS");
        let (mut peer, client_ws) = drive(peer, up, client.expect("client"), |s, c| {
            s.sock.set_nonblocking(true).expect("nonblocking");
            c.sock.set_nonblocking(true).expect("nonblocking");
        });
        assert!(
            client_ws.get_ref().conn.negotiated_cipher_suite().is_some(),
            "the browser side ran real TLS"
        );
        assert!(
            peer.stream_mut().conn.protocol_version().is_some(),
            "the gateway terminated TLS"
        );
    }

    #[test]
    fn web_net_crypto_fail_closed_wss_client_refuses_an_untrusted_gateway_certificate() {
        // The gateway presents a certificate the client does not trust: the TLS handshake fails,
        // no upgrade happens and no record is ever exchanged.
        let gateway_cert = self_signed();
        let other_root = self_signed().0;
        let (server, client) = upgrade_tls("/regia/arena", ORIGIN, gateway_cert, other_root);
        assert!(client.is_none(), "the client refused the unknown certificate");
        assert_eq!(server.err(), Some(WebNetError::Closed));
    }

    // -----------------------------------------------------------------------------------------
    // The browser-executed halves: headless Chrome or Firefox runs examples/web_net_browser.rs
    // (wasm32, wasm-bindgen --target web) against this process: an HTTP page host, the
    // TLS-terminated WSS endpoint, hub admission, the gateway and a native sealed server. Chrome
    // trusts the test certificate through `--ignore-certificate-errors-spki-list` (exactly that
    // key), Firefox through a throwaway CA in its throwaway profile (tests/common/web_page.rs);
    // validation is never switched off.
    // -----------------------------------------------------------------------------------------

    /// Where the browser run's pieces are: the browser ([`Browser::from_env`]: Chrome or
    /// Firefox) and `REGIA_WEB_NET_PKG` (the wasm-bindgen output of `examples/web_net_browser.rs`).
    pub(super) struct BrowserEnv {
        browser: Browser,
        pkg: std::path::PathBuf,
    }

    impl BrowserEnv {
        /// The browser plus the WSS-only probe package (`REGIA_WEB_NET_PKG`).
        pub(super) fn from_env() -> Option<Self> {
            Self::with_pkg("REGIA_WEB_NET_PKG")
        }

        /// The browser plus the probe built with `browser-webtransport` (`REGIA_WEB_NET_PKG_WT`): the
        /// only package whose `auto` mode tries WebTransport before WSS.
        pub(super) fn from_env_wt() -> Option<Self> {
            Self::with_pkg("REGIA_WEB_NET_PKG_WT")
        }

        fn with_pkg(var: &str) -> Option<Self> {
            Some(Self {
                browser: Browser::from_env()?,
                pkg: std::env::var_os(var)?.into(),
            })
        }

        /// The browser's name, for messages.
        pub(super) fn browser_name(&self) -> &'static str {
            self.browser.name()
        }
    }

    /// Whether the page lets the wasm module draw entropy.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(super) enum PageMode {
        /// A normal page.
        #[default]
        Normal,
        /// `crypto.getRandomValues` throws before the module loads.
        DenyEntropy,
    }

    /// One browser run's setup. The default is the plain interop run.
    #[derive(Debug, Clone, Copy, Default)]
    pub(super) struct Scenario {
        /// Entropy on the page.
        pub(super) mode: PageMode,
        /// The gateway and hub allow only another origin than the page's.
        pub(super) foreign_origin: bool,
        /// The hello's grant was already spent by an earlier session.
        pub(super) grant_spent: bool,
        /// The route's only session slot is held by another session.
        pub(super) route_full: bool,
        /// The page runs the probe's `auto` mode: WebTransport first, to a UDP port that swallows
        /// every datagram (a blocked HTTP/3 path), then WSS. Needs [`BrowserEnv::from_env_wt`].
        pub(super) blocked_webtransport: bool,
        /// The page runs the probe's `flood` mode, and the gateway host stops reading the browser's
        /// socket for [`FLOOD_STALL_STEPS`] once the peer joined: the page `WebSocket` backs up.
        /// Marked flood records are counted and dropped before the gateway.
        pub(super) flood: bool,
    }

    /// Loop steps (5 ms of server time each) the `flood` scenario leaves the browser's socket
    /// unread: 6 s, well inside the server's 20 s peer timeout.
    pub(super) const FLOOD_STALL_STEPS: u64 = 1_200;

    /// First bytes of a flood record of `examples/web_net_browser.rs`.
    const FLOOD_MARK: &[u8; 4] = b"RFLD";

    /// What one browser run saw.
    #[derive(Debug)]
    pub(super) struct BrowserOutcome {
        /// `globalThis.REGIA_PROBE_RESULT` (or the page's trap report), `None` when the page never
        /// reported.
        pub(super) result: Option<String>,
        /// The native server saw the browser peer join.
        pub(super) joined: bool,
        /// The native server got the browser's ping.
        pub(super) got_ping: bool,
        /// Gateway counters.
        pub(super) gateway: GatewayStats,
        /// The hello was admitted by the hub.
        pub(super) admitted: bool,
        /// Why the hub refused a hello, when it did.
        pub(super) refusal: Option<WebNetError>,
        /// WSS upgrades the endpoint refused (Origin, route, TLS).
        pub(super) upgrade_refused: u32,
        /// Browser peers the native server saw join.
        pub(super) joins: u32,
        /// Datagrams that reached the black-holed WebTransport port (`blocked_webtransport`).
        pub(super) blackholed: u32,
        /// Loop steps the browser's socket went unread (`flood`).
        pub(super) stalled_steps: u64,
        /// Marked flood records read from the browser and dropped before the gateway (`flood`).
        pub(super) flood_received: u64,
        /// Their bytes.
        pub(super) flood_bytes_received: u64,
        /// The loop step of the browser's ping, when it arrived.
        pub(super) ping_step: Option<u64>,
        /// The loop step the stall ended at (`flood`).
        pub(super) stall_end_step: Option<u64>,
    }

    const PAGE: &str = r#"<!doctype html><meta charset="utf-8"><title>regia web_net probe</title>
<script type="module">
import init from './web_net_browser.js';
let sent = false;
const done = (t) => { if (!sent) { sent = true; fetch('/result?' + encodeURIComponent(t)); } };
window.addEventListener('error', (e) => done('error trap ' + e.message));
window.addEventListener('unhandledrejection', (e) => done('error trap ' + e.reason));
__DENY__
globalThis.REGIA_PROBE = { gw: '__GW__', wt: '__WT__', key: '__KEY__', hello: '__HELLO__', transport: '__TRANSPORT__' };
const poll = setInterval(() => { if (globalThis.REGIA_PROBE_RESULT) { clearInterval(poll); done(globalThis.REGIA_PROBE_RESULT); } }, 20);
try { await init(); } catch (e) { done('error trap ' + e); }
</script>
"#;

    const DENY_ENTROPY: &str = "crypto.getRandomValues = () => { throw new DOMException('denied by the test page', 'NotAllowedError'); };";

    /// One headless browser run of the probe page in `scenario`.
    pub(super) fn browser_run(env: &BrowserEnv, scenario: &Scenario) -> BrowserOutcome {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;

        // Native server behind the gateway, on a loopback hop.
        let net = LoopbackNet::new();
        let server_addr = SocketAddr::from(([127, 0, 0, 1], 7777));
        let identity = ServerIdentity::generate().expect("os entropy");
        let key = identity.public();
        let mut server: NetServer<Duel, LoopbackSocket> = NetServer::new(
            net.bind(server_addr).expect("bind"),
            ServerConfig {
                identity: Some(identity),
                ..ServerConfig::default()
            },
        );
        // The page host and the TLS endpoint on loopback ports.
        let page_listener = TcpListener::bind("127.0.0.1:0").expect("bind page host");
        let page_origin = format!("http://{}", page_listener.local_addr().expect("addr"));
        let tls_listener = TcpListener::bind("127.0.0.1:0").expect("bind gateway");
        let gw_url = format!(
            "wss://127.0.0.1:{}/regia/{ROUTE}",
            tls_listener.local_addr().expect("addr").port()
        );
        // The origin the gateway and hub accept: the page's, or another one.
        let allowed_origin = if scenario.foreign_origin {
            ORIGIN.to_string()
        } else {
            page_origin.clone()
        };
        let mut hub = HubAdmission::new(
            AdmissionConfig {
                allowed_origins: vec![allowed_origin.clone()],
                routes: vec![RouteConfig {
                    name: ROUTE.into(),
                    content_hash: CONTENT,
                    server_key: key,
                    max_sessions: 1,
                }],
                ..AdmissionConfig::default()
            },
            HubSecret::from_bytes([9; 32]),
        );
        let grant_for = |hub: &HubAdmission, grant_id: u64| {
            WebHello {
                content_hash: CONTENT,
                grant: hub
                    .mint(&JoinGrant {
                        route: ROUTE.into(),
                        origin: page_origin.clone(),
                        content_hash: CONTENT,
                        server_key: key,
                        not_after_s: 100,
                        grant_id,
                    })
                    .expect("grant"),
            }
            .encode()
            .expect("hello")
        };
        let hello = grant_for(&hub, 1);
        if scenario.grant_spent {
            // Another tab already joined with this grant and left again.
            let ticket =
                WebHello::admit(&mut hub, CLIENT, &page_origin, ROUTE, &hello, 5).expect("first use");
            hub.release(&ticket);
        }
        // Another session holds the route's only slot for the whole run.
        let second = grant_for(&hub, 2);
        let _held = scenario
            .route_full
            .then(|| WebHello::admit(&mut hub, CLIENT, &page_origin, ROUTE, &second, 5).expect("held"));
        // A blocked HTTP/3 path: a UDP port that reads nothing and answers nothing.
        let blackhole = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind black hole");
        let wt_url = format!(
            "https://127.0.0.1:{}/regia/{ROUTE}",
            blackhole.local_addr().expect("addr").port()
        );
        // Certificate for 127.0.0.1 the browser trusts (its key for Chrome, its test CA for
        // Firefox).
        let certificate = env.browser.test_certificate();
        let server_config = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .expect("protocols")
                .with_no_client_auth()
                .with_single_cert(
                    certificate
                        .chain_der
                        .iter()
                        .map(|der| CertificateDer::from(der.clone()))
                        .collect(),
                    PrivatePkcs8KeyDer::from(certificate.key_pkcs8_der.clone()).into(),
                )
                .expect("server config"),
        );
        let endpoint_config = WssEndpointConfig {
            allowed_origins: vec![allowed_origin],
            max_message_bytes: 2048,
        };
        let (accepted_tx, accepted_rx) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in tls_listener.incoming() {
                let Ok(stream) = stream else { continue };
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                let Ok(conn) = rustls::ServerConnection::new(server_config.clone()) else {
                    continue;
                };
                let outcome = accept_wss(rustls::StreamOwned::new(conn, stream), &endpoint_config);
                if accepted_tx.send(outcome).is_err() {
                    break;
                }
            }
        });
        let page = PAGE
            .replace(
                "__DENY__",
                if scenario.mode == PageMode::DenyEntropy {
                    DENY_ENTROPY
                } else {
                    ""
                },
            )
            .replace(
                "__TRANSPORT__",
                if scenario.blocked_webtransport {
                    "auto"
                } else if scenario.flood {
                    "flood"
                } else {
                    "ws"
                },
            )
            .replace("__WT__", &wt_url)
            .replace("__GW__", &gw_url)
            .replace("__KEY__", &hex(&key.0))
            .replace("__HELLO__", &hex(&hello));
        let result = Arc::new(std::sync::Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let host = {
            let (result, stop, pkg) = (result.clone(), stop.clone(), env.pkg.clone());
            std::thread::spawn(move || page_host(page_listener, page, pkg, result, stop))
        };
        let profile = regia_test_utils::unique_temp_dir("web_net_browser");
        let mut extra = Vec::new();
        if scenario.blocked_webtransport {
            // Chrome only: HTTP/3 straight to the black hole (no Alt-Svc discovery on a bare UDP
            // port). Firefox's WebTransport dials HTTP/3 without it.
            extra.push(format!(
                "--origin-to-force-quic-on=127.0.0.1:{}",
                blackhole.local_addr().expect("addr").port()
            ));
        }
        let mut command = env
            .browser
            .command(&certificate, &profile, &extra, &format!("{page_origin}/"))
            .expect("browser profile");
        let mut browser = command.spawn().expect("start browser");

        let mut gateway = WebGateway::new(server_addr, WebGatewayLimits::default());
        let mut session: Option<(WebSessionId, WssPeer<TlsServer>)> = None;
        let (mut admitted, mut joined, mut got_ping) = (false, false, false);
        let (mut refusal, mut upgrade_refused, mut joins) = (None, 0u32, 0u32);
        let (mut stalled_steps, mut flood_received, mut flood_bytes_received) = (0u64, 0u64, 0u64);
        let (mut ping_step, mut stall_end_step) = (None, None);
        // Real time paces the loop (the browser runs on its own clock); the outcome is decided by
        // what arrived, never by how long it took. 8,000 steps of 5 ms bound the run, past the
        // page's own 3,000-tick give-up, so the page always reports first.
        for step in 1..=8_000u64 {
            let now = step * 5;
            let accepted = if session.is_none() {
                accepted_rx.try_recv().ok()
            } else {
                None
            };
            if let Some(Err(_)) = &accepted {
                upgrade_refused += 1;
            }
            if let Some(Ok((mut peer, up))) = accepted {
                // The hello is the first binary message: blocking reads with the 10 s timeout, at
                // most three (a control frame or a timeout reads as nothing).
                let mut first = None;
                for _ in 0..3 {
                    match peer.read_record() {
                        Ok(Some(r)) => {
                            first = Some(r);
                            break;
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
                let admission =
                    first.map(|f| WebHello::admit(&mut hub, CLIENT, &up.origin, &up.route, &f, 10));
                if let Some(Err(e)) = &admission {
                    // The peer drops here: the page sees its open socket close.
                    refusal = Some(e.clone());
                }
                if let Some(Ok(ticket)) = admission {
                    admitted = true;
                    let caps = WebLinkCaps::new(WebTransportKind::WebSocket, 2048).expect("caps");
                    let id = gateway
                        .open(
                            ticket,
                            caps,
                            net.bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind"),
                        )
                        .expect("open");
                    peer.stream_mut().sock.set_nonblocking(true).expect("nonblocking");
                    session = Some((id, peer));
                }
            }
            // `flood`: nothing is read from the browser's socket for the stall window after the
            // join, so its TCP window closes and the page `WebSocket`'s `bufferedAmount` climbs.
            let stalled = scenario.flood && stall_end_step.is_some_and(|end| step < end);
            if stalled {
                stalled_steps += 1;
            }
            if let (Some((id, peer)), false) = (session.as_mut(), stalled) {
                while let Ok(Some(r)) = peer.read_record() {
                    if r.starts_with(FLOOD_MARK) {
                        flood_received += 1;
                        flood_bytes_received += r.len() as u64;
                        continue;
                    }
                    let _ = gateway.from_browser(*id, &r);
                }
            }
            server.update(now);
            while let Some(event) = server.poll_event() {
                match event {
                    ServerEvent::PeerJoined { .. } => {
                        joined = true;
                        joins += 1;
                        if scenario.flood && stall_end_step.is_none() {
                            // The next `FLOOD_STALL_STEPS` steps read nothing.
                            stall_end_step = Some(step + 1 + FLOOD_STALL_STEPS);
                        }
                    }
                    // The pong answers the ping, so a reported result implies the ping arrived.
                    ServerEvent::Message {
                        peer,
                        message: DuelMsg::Chat(t),
                        ..
                    } if t == "ping" => {
                        got_ping = true;
                        ping_step.get_or_insert(step);
                        let _ = server.send(peer, Channel::GAME_RPC, &DuelMsg::Chat("pong".into()));
                    }
                    _ => {}
                }
            }
            gateway.pump();
            if let Some((id, peer)) = session.as_mut() {
                while let Some(r) = gateway.pop_to_browser(*id) {
                    let _ = peer.send_record(&r);
                }
                let _ = peer.flush();
            }
            if result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
            {
                break;
            }
            if let Ok(Some(_)) = browser.try_wait() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let _ = browser.kill();
        let _ = browser.wait();
        stop.store(true, Ordering::Relaxed);
        let _ = host.join();
        let _ = std::fs::remove_dir_all(&profile);
        let result = result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let mut blackholed = 0u32;
        if blackhole.set_nonblocking(true).is_ok() {
            let mut buf = [0u8; 2048];
            while blackhole.recv(&mut buf).is_ok() {
                blackholed += 1;
            }
        }
        BrowserOutcome {
            result,
            joined,
            got_ping,
            gateway: gateway.stats(),
            admitted,
            refusal,
            upgrade_refused,
            joins,
            blackholed,
            stalled_steps,
            flood_received,
            flood_bytes_received,
            ping_step,
            stall_end_step,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The HTTP/3 WebTransport endpoint over real QUIC on loopback (feature `web-transport`). A
// `wtransport` client plays the browser: it validates the gateway certificate against a root store
// holding only the test's own self-signed certificate, sends the hello on the first bidirectional
// stream and carries one sealed record per datagram. Real time paces the loops (two runtimes and a
// real UDP path); the outcome is decided by what arrived, never by how long it took.
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "web-transport")]
mod wt {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use regia_net::web::{WtEndpoint, WtEndpointConfig};

    use super::*;

    fn certificate() -> (Vec<u8>, Vec<u8>) {
        let c = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string(), "localhost".to_string()])
            .expect("self-signed cert");
        (c.cert.der().to_vec(), c.signing_key.serialize_der())
    }

    fn endpoint(cert: &(Vec<u8>, Vec<u8>)) -> WtEndpoint {
        WtEndpoint::start(WtEndpointConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            allowed_origins: vec![ORIGIN.into()],
            certificate_chain_der: vec![cert.0.clone()],
            private_key_pkcs8_der: cert.1.clone(),
            queue_records: 256,
            pending_sessions: 4,
            hello_timeout_s: 10,
        })
        .expect("endpoint starts")
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    type ClientEndpoint = wtransport::Endpoint<wtransport::endpoint::endpoint_side::Client>;

    /// Connects a client that trusts only `root`, with `origin`, to `path`. The endpoint is
    /// returned with the connection so it lives as long as the session.
    async fn connect(
        root: &[u8],
        port: u16,
        path: &str,
        origin: &str,
    ) -> Result<(ClientEndpoint, wtransport::Connection), wtransport::error::ConnectingError> {
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(root.to_vec()))
            .expect("root");
        let tls = wtransport::tls::client::build_default_tls_config(Arc::new(roots), None);
        let config = wtransport::ClientConfig::builder()
            .with_bind_address(SocketAddr::from(([127, 0, 0, 1], 0)))
            .with_custom_tls(tls)
            .build();
        let client = wtransport::Endpoint::client(config).expect("client endpoint");
        let options =
            wtransport::endpoint::ConnectOptions::builder(format!("https://127.0.0.1:{port}{path}"))
                .add_header("origin", origin)
                .build();
        let connection = client.connect(options).await?;
        Ok((client, connection))
    }

    #[test]
    fn web_net_hub_admission_webtransport_refuses_origin_route_and_untrusted_certificate() {
        let cert = certificate();
        let gw = endpoint(&cert);
        let port = gw.local_addr().port();
        let rt = runtime();
        // Wrong origin and an unknown route: the session request is refused (403 / 404).
        assert!(
            rt.block_on(connect(&cert.0, port, "/regia/arena", "https://evil.test"))
                .is_err()
        );
        assert!(
            rt.block_on(connect(&cert.0, port, "/regia/Not_A_Route", ORIGIN))
                .is_err()
        );
        assert!(
            rt.block_on(connect(&cert.0, port, "/regia/arena?grant=leaked", ORIGIN))
                .is_err()
        );
        // A client that does not trust the gateway's certificate never opens a session.
        let other = certificate();
        assert!(
            rt.block_on(connect(&other.0, port, "/regia/arena", ORIGIN))
                .is_err()
        );
        let stats = gw.stats();
        assert_eq!((stats.refused_origin, stats.refused_route), (1, 2), "{stats:?}");
        assert!(
            gw.try_accept().is_none(),
            "no refused session reaches the gateway"
        );
    }

    /// One address holds a bounded number of sessions that never send their hello; the ones past
    /// it are refused at once, and a place is free again when its connection goes.
    #[test]
    fn sessions_with_no_hello_are_bounded_per_address() {
        const SHARE: usize = 256;
        let cert = certificate();
        let gw = WtEndpoint::start(WtEndpointConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            allowed_origins: vec![ORIGIN.into()],
            certificate_chain_der: vec![cert.0.clone()],
            private_key_pkcs8_der: cert.1.clone(),
            queue_records: 4,
            pending_sessions: 4,
            hello_timeout_s: 120,
        })
        .expect("endpoint starts");
        let port = gw.local_addr().port();
        runtime().block_on(async {
            let mut held = Vec::new();
            for _ in 0..SHARE {
                held.push(
                    connect(&cert.0, port, "/regia/arena", ORIGIN)
                        .await
                        .expect("inside the share"),
                );
            }
            assert!(
                connect(&cert.0, port, "/regia/arena", ORIGIN).await.is_err(),
                "a connection past the share is refused"
            );
            let (endpoint, connection) = held.pop().expect("one");
            connection.close(0u32.into(), b"gone");
            endpoint.wait_idle().await;
            // The gateway frees the place when it handles the close, on its own thread.
            let mut back = None;
            for _ in 0..200 {
                if let Ok(c) = connect(&cert.0, port, "/regia/arena", ORIGIN).await {
                    back = Some(c);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(back.is_some(), "the freed place is taken again");
        });
    }

    #[test]
    fn web_net_native_interop_sealed_session_over_webtransport_datagrams() {
        let cert = certificate();
        let gw = endpoint(&cert);
        let port = gw.local_addr().port();
        // Native server on a loopback hop behind the gateway.
        let net = LoopbackNet::new();
        let server_addr = SocketAddr::from(([127, 0, 0, 1], 7777));
        let identity = ServerIdentity::generate().expect("os entropy");
        let key = identity.public();
        let mut server: NetServer<Duel, LoopbackSocket> = NetServer::new(
            net.bind(server_addr).expect("bind"),
            ServerConfig {
                identity: Some(identity),
                ..ServerConfig::default()
            },
        );
        let mut hub = hub(key);
        let hello = WebHello {
            content_hash: CONTENT,
            grant: hub.mint(&grant(key, 1, 100)).expect("grant"),
        }
        .encode()
        .expect("hello");
        // The "browser": a wtransport client driving a sealed NetClient on its own thread.
        let result: Arc<Mutex<Option<(bool, usize)>>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let browser = {
            let (result, stop, root) = (result.clone(), stop.clone(), cert.0.clone());
            std::thread::spawn(move || {
                runtime().block_on(async move {
                    let (_client, conn) = connect(&root, port, "/regia/arena", ORIGIN)
                        .await
                        .expect("session opens");
                    let (mut send, _recv) = conn.open_bi().await.expect("open").await.expect("stream");
                    send.write_all(&hello).await.expect("hello");
                    send.finish().await.expect("finish");
                    let limit = conn.max_datagram_size().expect("datagrams");
                    let caps = WebLinkCaps::new(WebTransportKind::WebTransport, limit).expect("caps");
                    let link = WebDatagramSocket::browser_client(caps, WebQueueLimits::default());
                    let mut client: NetClient<Duel, WebDatagramSocket> = NetClient::connect(
                        link.clone(),
                        WEB_SERVER_TOKEN,
                        ClientConfig {
                            server_key: Some(key),
                            ..ClientConfig::default()
                        },
                        &Team(1),
                    )
                    .expect("fits");
                    let start = Instant::now();
                    let mut sent = false;
                    for _ in 0..15_000u32 {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        client.update(start.elapsed().as_millis() as u64);
                        while let Some(r) = link.pop_outbound() {
                            let _ = conn.send_datagram(r);
                        }
                        while let Some(event) = client.poll_event() {
                            if let ClientEvent::Message {
                                message: DuelMsg::Chat(t),
                                ..
                            } = event
                                && t == "pong"
                            {
                                *result.lock().unwrap_or_else(PoisonError::into_inner) =
                                    Some((client.is_sealed(), limit));
                            }
                        }
                        if !sent && client.is_connected() {
                            sent = client
                                .send(Channel::GAME_RPC, &DuelMsg::Chat("ping".into()))
                                .is_ok();
                        }
                        if let Ok(Ok(d)) =
                            tokio::time::timeout(Duration::from_millis(2), conn.receive_datagram()).await
                        {
                            let _ = link.push_inbound(&d.payload());
                        }
                    }
                });
            })
        };
        let start = Instant::now();
        let mut session = None;
        let mut got_ping = false;
        for _ in 0..15_000u32 {
            if session.is_none()
                && let Some((peer, up)) = gw.try_accept()
            {
                assert_eq!((up.origin.as_str(), up.route.as_str()), (ORIGIN, ROUTE));
                let ticket = WebHello::admit(&mut hub, up.peer.ip(), &up.origin, &up.route, peer.hello(), 10)
                    .expect("admitted");
                let caps =
                    WebLinkCaps::new(WebTransportKind::WebTransport, peer.max_datagram_size()).expect("caps");
                let mut gateway = WebGateway::new(server_addr, WebGatewayLimits::default());
                let id = gateway
                    .open(
                        ticket,
                        caps,
                        net.bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind"),
                    )
                    .expect("open");
                session = Some((gateway, id, peer));
            }
            if let Some((gateway, id, peer)) = session.as_mut() {
                while let Ok(Some(r)) = peer.read_record() {
                    gateway.from_browser(*id, &r).expect("sealed record forwarded");
                }
            }
            server.update(start.elapsed().as_millis() as u64);
            while let Some(event) = server.poll_event() {
                if let ServerEvent::Message {
                    peer,
                    message: DuelMsg::Chat(t),
                    ..
                } = event
                    && t == "ping"
                {
                    got_ping = true;
                    server
                        .send(peer, Channel::GAME_RPC, &DuelMsg::Chat("pong".into()))
                        .expect("send");
                }
            }
            if let Some((gateway, id, peer)) = session.as_mut() {
                gateway.pump();
                while let Some(r) = gateway.pop_to_browser(*id) {
                    let _ = peer.send_record(&r);
                }
            }
            if result.lock().unwrap_or_else(PoisonError::into_inner).is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        stop.store(true, Ordering::Relaxed);
        browser.join().expect("browser thread");
        let outcome = result.lock().unwrap_or_else(PoisonError::into_inner).take();
        let (sealed, limit) = outcome.expect("the browser client got the native pong over WebTransport");
        assert!(
            sealed,
            "sealed end to end through the TLS-terminating HTTP/3 gateway"
        );
        assert!(got_ping);
        assert!(limit >= 1000, "QUIC datagram budget {limit}");
        let (gateway, _, _) = session.expect("session");
        assert_eq!(gateway.stats().plain_refused, 0);
        assert!(gateway.stats().to_server > 0 && gateway.stats().to_browser > 0);
    }
}
