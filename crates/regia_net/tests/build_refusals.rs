// SPDX-License-Identifier: MPL-2.0
//! Typed refusals at the handshake (ADR-16185): an old client, a new client, another replicated
//! schema and another build are each refused with a reason the client can show, directly and
//! through a relay allocation; a server's compatible-build list admits a hotfix's older build; a
//! matching build joins as before; and a peer that predates the version extension gets a deny it
//! parses.
//!
//! Direct tests run over the in-memory loopback network; relay tests over real UDP on 127.0.0.1.
//! Time is a step counter; nothing sleeps and no assertion reads the wall clock.

use std::cell::RefCell;
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;

use regia_net::build_check::{EXTENSION_BYTES, VersionExtension};
use regia_net::handshake::{
    CONNECT_REQUEST_BYTES, ConnectRequest, Deny, MAX_EXTENDED_DENY_BYTES, split_datagram,
};
use regia_net::payload::protocol_id;
use regia_net::prelude::*;
use regia_net::relay::{
    RelayConfig, RelayCore, RelayReply, RelayServer, encode_allocate, encode_lookup, encode_register,
    encode_register_with_cookie,
};
use regia_net::version_probe::{MAX_GAME_VERSION_BYTES, VersionStamp};
use regia_net::{CryptoMode, LoopbackSocket, RefusalReason};

const STEP_MS: u64 = 10;
const STEPS: u64 = 300;

#[derive(Debug, Clone, PartialEq)]
struct Bytes(Vec<u8>);

impl NetCodec for Bytes {
    fn encode(&self, w: &mut WireWriter) {
        self.0.encode(w);
    }
    fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(Self(Vec::<u8>::decode(r)?))
    }
}

/// The game as release 1.2.0 shipped it.
#[derive(Debug)]
struct Old;
impl NetGame for Old {
    type Message = Bytes;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "build-refusal-tests";
    const PROTOCOL_VERSION: u32 = 4;
    const GAME_VERSION: &'static str = "1.2.0";
}

/// Release 1.3.0, with a new protocol.
#[derive(Debug)]
struct New;
impl NetGame for New {
    type Message = Bytes;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "build-refusal-tests";
    const PROTOCOL_VERSION: u32 = 5;
    const GAME_VERSION: &'static str = "1.3.0";
}

fn addr(last: u8, port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, last], port))
}

/// What one side runs: its build id and replicated-schema hash (`0` = none declared).
#[derive(Clone, Default)]
struct Side {
    build: &'static str,
    compatible: Vec<String>,
    schema: Option<u64>,
}

fn server_config(side: &Side, crypto: CryptoMode) -> ServerConfig {
    ServerConfig {
        build: side.build.to_owned(),
        compatible_builds: side.compatible.clone(),
        crypto,
        max_peers_per_ip: 0,
        handshakes_per_ip_per_s: 0,
        ..ServerConfig::default()
    }
}

fn client_config(side: &Side, crypto: CryptoMode) -> ClientConfig {
    ClientConfig {
        build: side.build.to_owned(),
        crypto,
        ..ClientConfig::default()
    }
}

/// How a join ended.
#[derive(Debug)]
struct Outcome {
    connected: bool,
    end: Option<ClientEnd>,
    refusal: Option<RefusalReason>,
    status_refusal: Option<RefusalReason>,
    server_refusal: Option<RefusalReason>,
}

fn outcome<S: NetGame, C: NetGame, SS: DatagramSocket, CS: DatagramSocket>(
    server: &NetServer<S, SS>,
    client: &NetClient<C, CS>,
    end: Option<ClientEnd>,
) -> Outcome {
    Outcome {
        connected: client.is_connected(),
        end,
        refusal: client.refusal(),
        status_refusal: client.status().refusal,
        server_refusal: server.status().refusal,
    }
}

fn ended<G: NetGame>(events: &[ClientEvent<G>]) -> Option<ClientEnd> {
    events.iter().find_map(|e| match e {
        ClientEvent::Ended(end) => Some(end.clone()),
        _ => None,
    })
}

/// Joins a `C` client to an `S` server over the loopback network and runs until it connects or
/// its refusal is typed.
fn direct<S: NetGame, C: NetGame<JoinData = ()>>(server_side: &Side, client_side: &Side) -> Outcome {
    let net = LoopbackNet::new();
    let mut s = NetServer::<S, LoopbackSocket>::with_secret(
        net.bind(addr(1, 7777)).expect("bind"),
        server_config(server_side, CryptoMode::default()),
        [3; 32],
    );
    if let Some(schema) = server_side.schema {
        s.set_schema_hash(schema);
    }
    let mut c = NetClient::<C, LoopbackSocket>::connect(
        net.bind(addr(1, 0)).expect("bind"),
        addr(1, 7777),
        client_config(client_side, CryptoMode::default()),
        &(),
    )
    .expect("join fits");
    if let Some(schema) = client_side.schema {
        c.set_schema_hash(schema);
    }
    let mut events = Vec::new();
    for i in 1..=STEPS {
        let now = i * STEP_MS;
        c.update(now);
        s.update(now);
        events.extend(std::iter::from_fn(|| c.poll_event()));
        if c.is_connected() || c.refusal().is_some() {
            break;
        }
    }
    outcome(&s, &c, ended(&events))
}

fn assert_refused(out: &Outcome, deny: DenyReason, refusal: RefusalReason) {
    assert!(!out.connected, "{out:?}");
    assert!(
        matches!(&out.end, Some(ClientEnd::Denied { reason, .. }) if *reason == deny),
        "{out:?}"
    );
    assert_eq!(out.refusal, Some(refusal), "{out:?}");
    assert_eq!(out.status_refusal, Some(refusal), "net.status shows it: {out:?}");
    assert_eq!(
        out.server_refusal,
        Some(refusal),
        "the server's status names it: {out:?}"
    );
}

fn build(build: &'static str) -> Side {
    Side {
        build,
        ..Side::default()
    }
}

fn schema(schema: u64) -> Side {
    Side {
        schema: Some(schema),
        ..Side::default()
    }
}

#[test]
fn an_old_client_is_refused_as_old_client() {
    let out = direct::<New, Old>(&Side::default(), &Side::default());
    assert_refused(&out, DenyReason::ProtocolMismatch, RefusalReason::OldClient);
    assert_eq!(RefusalReason::OldClient.advice(), "update your game");
}

#[test]
fn a_new_client_is_refused_as_new_client() {
    let out = direct::<Old, New>(&Side::default(), &Side::default());
    assert_refused(&out, DenyReason::ProtocolMismatch, RefusalReason::NewClient);
}

#[test]
fn another_replicated_schema_is_refused_as_schema_mismatch() {
    let out = direct::<New, New>(&schema(0x51), &schema(0x52));
    assert_refused(&out, DenyReason::ProtocolMismatch, RefusalReason::SchemaMismatch);
}

#[test]
fn an_undeclared_client_schema_is_not_compared() {
    let out = direct::<New, New>(&schema(0x51), &Side::default());
    assert!(out.connected, "{out:?}");
    assert_eq!(out.refusal, None);
}

#[test]
fn another_build_is_refused_as_build_mismatch() {
    let out = direct::<New, New>(&build("1.3.0+2"), &build("1.3.0+1"));
    assert_refused(&out, DenyReason::BuildMismatch, RefusalReason::BuildMismatch);
    let Some(ClientEnd::Denied { detail, .. }) = &out.end else {
        unreachable!("checked above")
    };
    assert!(
        detail.contains("1.3.0+2") && detail.contains("1.3.0+1"),
        "{detail}"
    );
}

#[test]
fn a_build_on_the_compatible_list_joins() {
    let server = Side {
        build: "1.3.0+2",
        compatible: vec!["1.3.0+1".to_owned()],
        schema: Some(0x51),
    };
    let client = Side {
        build: "1.3.0+1",
        compatible: Vec::new(),
        schema: Some(0x51),
    };
    let out = direct::<New, New>(&server, &client);
    assert!(out.connected, "{out:?}");
    assert_eq!((out.refusal, out.server_refusal), (None, None));
    // A build the list does not name is still refused.
    let out = direct::<New, New>(&server, &build("1.3.0+0"));
    assert_refused(&out, DenyReason::BuildMismatch, RefusalReason::BuildMismatch);
}

#[test]
fn a_matching_build_joins_as_before() {
    let side = Side {
        build: "1.3.0+2",
        compatible: Vec::new(),
        schema: Some(0x51),
    };
    let out = direct::<New, New>(&side, &side);
    assert!(out.connected, "{out:?}");
    assert_eq!(out.end, None);
    assert_eq!(
        (out.refusal, out.status_refusal, out.server_refusal),
        (None, None, None)
    );
    // No checks configured at all: the join is the one every build made before.
    let out = direct::<New, New>(&Side::default(), &Side::default());
    assert!(out.connected, "{out:?}");
    assert_eq!(out.refusal, None);
}

/// Sends `request` to a `New` server from a raw socket and returns the deny body it answers.
fn raw_deny(request: &[u8]) -> Vec<u8> {
    let net = LoopbackNet::new();
    let mut s = NetServer::<New, LoopbackSocket>::with_secret(
        net.bind(addr(1, 7777)).expect("bind"),
        ServerConfig::default(),
        [3; 32],
    );
    s.set_schema_hash(0x51);
    let mut old = net.bind(addr(1, 4000)).expect("bind");
    old.send_to(request, addr(1, 7777)).expect("send");
    s.update(STEP_MS);
    let mut buf = [0u8; 512];
    let (n, _) = old.recv_from(&mut buf).expect("io").expect("a deny");
    assert!(
        n <= request.len(),
        "the answer is no larger than the request ({n})"
    );
    let (_, body) = split_datagram(&buf[..n]).expect("regia traffic");
    body.to_vec()
}

fn old_request() -> ConnectRequest {
    ConnectRequest {
        protocol_id: protocol_id::<Old>(),
        client_nonce: 99,
        crypto_version: 0,
        crypto_required: false,
    }
}

/// A build that predates stamps sends a bare request: it gets a deny its strict decoder reads.
#[test]
fn a_peer_that_predates_stamps_gets_a_deny_it_parses() {
    let body = raw_deny(&old_request().to_datagram());
    let deny = Deny::decode(&body).expect("strict decode of a pre-stamp build");
    assert_eq!(deny.reason, DenyReason::ProtocolMismatch);
    assert_eq!(deny.client_nonce, 99);
}

/// A build that sends a stamp but no extension gets the stamped deny it knows, with nothing after
/// the stamp.
#[test]
fn a_peer_that_predates_the_extension_gets_a_stamped_deny_and_nothing_after() {
    let stamp = VersionStamp::of::<Old>();
    let body = raw_deny(&old_request().to_datagram_with_stamp(&stamp));
    let (deny, server_stamp, ext) = Deny::decode_extended(&body).expect("decodes");
    assert_eq!(ext, None, "no extension to a peer that sent none");
    let server_stamp = server_stamp.expect("the stamped peer gets a stamp");
    let mut expected = deny.to_datagram_with_stamp(&server_stamp);
    expected.drain(..5);
    assert_eq!(body, expected, "the bytes end with the stamp");
    assert_eq!(deny.reason, DenyReason::ProtocolMismatch);
}

/// A build that reads stamps but predates the extension reads an extended deny: the extension
/// after the stamp is skipped like padding.
#[test]
fn a_stamp_reader_reads_an_extended_deny() {
    let stamp = VersionStamp::of::<Old>();
    let ext = VersionExtension::new(0x77, "1.2.0+9");
    let body = raw_deny(&old_request().to_datagram_extended(&stamp, &ext));
    let (deny, server_stamp) = Deny::decode_with_stamp(&body).expect("a stamp-era decode reads it");
    assert_eq!(deny.reason, DenyReason::ProtocolMismatch);
    assert_eq!(server_stamp, Some(VersionStamp::of::<New>()));
    let (_, _, server_ext) = Deny::decode_extended(&body).expect("decodes");
    let server_ext = server_ext.expect("an extended peer gets the server's extension");
    assert_eq!(server_ext.refusal, Some(RefusalReason::OldClient));
    assert_eq!(server_ext.schema_hash, 0x51);
}

#[test]
fn the_longest_extended_deny_is_smaller_than_the_request() {
    let deny = Deny {
        client_nonce: 1,
        reason: DenyReason::ProtocolMismatch,
        detail: "x".repeat(500),
    };
    let stamp = VersionStamp::new(u32::MAX, &"9".repeat(MAX_GAME_VERSION_BYTES + 8), 1, 2);
    let ext = VersionExtension::new(3, "b");
    let bytes = deny.to_datagram_extended(&stamp, &ext);
    assert_eq!(bytes.len(), MAX_EXTENDED_DENY_BYTES);
    assert!(bytes.len() <= CONNECT_REQUEST_BYTES);
    let request = old_request().to_datagram_extended(&stamp, &ext);
    assert_eq!(request.len(), CONNECT_REQUEST_BYTES);
    assert_eq!(ConnectRequest::extension_of(&request[5..]), Some(ext));
    const { assert!(EXTENSION_BYTES < CONNECT_REQUEST_BYTES) };
}

// ---- Through a relay allocation (spec 120 § 10.6): the relay forwards the handshake opaquely, so
// the typed reason reaches the client unchanged.

fn localhost() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

/// The host's game socket; relay control datagrams that arrive on it are dropped instead of
/// reaching the game server.
#[derive(Clone)]
struct HostSocket {
    inner: Rc<RefCell<UdpTransport>>,
    relay: SocketAddr,
}

impl DatagramSocket for HostSocket {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> io::Result<()> {
        self.inner.borrow_mut().send_to(bytes, dest)
    }
    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        loop {
            match self.inner.borrow_mut().recv_from(buf)? {
                Some((_, from)) if from == self.relay => {}
                other => return Ok(other),
            }
        }
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.borrow().local_addr()
    }
}

/// Sends `request` from `socket`, runs the relay at `now` and returns its first reply. Callers
/// move `now` on between requests: every socket is on 127.0.0.1 and the relay limits control
/// requests per source IP.
fn ask(
    relay: &mut RelayServer<UdpTransport>,
    socket: &mut dyn DatagramSocket,
    to: SocketAddr,
    request: &[u8],
    now: u64,
) -> RelayReply {
    socket.send_to(request, to).expect("send");
    let mut buf = [0u8; 2048];
    for _ in 0..200 {
        relay.update(now);
        if let Some((n, _)) = socket.recv_from(&mut buf).expect("io") {
            return RelayReply::decode(&buf[..n])
                .expect("valid")
                .expect("relay reply");
        }
    }
    panic!("the relay did not answer");
}

/// Joins a sealed `C` client to a sealed `S` host through a relay allocation.
fn relayed<S: NetGame, C: NetGame<JoinData = ()>>(server_side: &Side, client_side: &Side) -> Outcome {
    let relay_socket = UdpTransport::bind(localhost()).expect("bind relay");
    let relay_addr = relay_socket.local_addr().expect("relay address");
    let pool = (0..2)
        .map(|_| UdpTransport::bind(localhost()).expect("bind allocation port"))
        .collect();
    let mut relay = RelayServer::from_core(
        relay_socket,
        pool,
        RelayCore::with_config(11, [9; 32], RelayConfig::default()),
    );
    let host = HostSocket {
        inner: Rc::new(RefCell::new(UdpTransport::bind(localhost()).expect("bind host"))),
        relay: relay_addr,
    };
    let host_addr = host.local_addr().expect("host address");
    let mut raw = host.inner.borrow_mut();
    let RelayReply::RegisterChallenge(cookie) = ask(
        &mut relay,
        &mut *raw,
        relay_addr,
        &encode_register(3600, b"t").expect("fits"),
        0,
    ) else {
        panic!("expected a register challenge");
    };
    let RelayReply::JoinCode(code) = ask(
        &mut relay,
        &mut *raw,
        relay_addr,
        &encode_register_with_cookie(3600, b"t", &cookie).expect("fits"),
        100,
    ) else {
        panic!("expected a join code");
    };
    drop(raw);
    let mut socket = UdpTransport::bind(localhost()).expect("bind client");
    let RelayReply::HostInfo { bind_key, .. } = ask(
        &mut relay,
        &mut socket,
        relay_addr,
        &encode_lookup(&code).expect("code"),
        200,
    ) else {
        panic!("expected host info");
    };
    let key = [0xC1; 16];
    let first = encode_allocate(host_addr, &bind_key, &key, None);
    let reply = match ask(&mut relay, &mut socket, relay_addr, &first, 300) {
        RelayReply::Challenge(cookie) => ask(
            &mut relay,
            &mut socket,
            relay_addr,
            &encode_allocate(host_addr, &bind_key, &key, Some(&cookie)),
            400,
        ),
        other => other,
    };
    let RelayReply::Allocated { port, .. } = reply else {
        panic!("expected an allocation, got {reply:?}");
    };
    let via = SocketAddr::new(relay_addr.ip(), port);

    let mut s = NetServer::<S, HostSocket>::with_secret(
        host,
        server_config(server_side, CryptoMode::Required),
        [3; 32],
    );
    if let Some(schema) = server_side.schema {
        s.set_schema_hash(schema);
    }
    let mut c = NetClient::<C, UdpTransport>::connect(
        socket,
        via,
        client_config(client_side, CryptoMode::Required),
        &(),
    )
    .expect("join fits");
    if let Some(schema) = client_side.schema {
        c.set_schema_hash(schema);
    }
    let mut events = Vec::new();
    for i in 1..=(STEPS * 2) {
        let now = 1_000 + i * STEP_MS;
        c.update(now);
        relay.update(now);
        s.update(now);
        relay.update(now);
        events.extend(std::iter::from_fn(|| c.poll_event()));
        if c.is_connected() || c.refusal().is_some() {
            break;
        }
    }
    assert!(
        relay.status().forwarded > 0,
        "the handshake went through the relay"
    );
    outcome(&s, &c, ended(&events))
}

#[test]
fn relayed_an_old_client_is_refused_as_old_client() {
    let out = relayed::<New, Old>(&Side::default(), &Side::default());
    assert_refused(&out, DenyReason::ProtocolMismatch, RefusalReason::OldClient);
}

#[test]
fn relayed_a_new_client_is_refused_as_new_client() {
    let out = relayed::<Old, New>(&Side::default(), &Side::default());
    assert_refused(&out, DenyReason::ProtocolMismatch, RefusalReason::NewClient);
}

#[test]
fn relayed_another_schema_is_refused_as_schema_mismatch() {
    let out = relayed::<New, New>(&schema(0x51), &schema(0x52));
    assert_refused(&out, DenyReason::ProtocolMismatch, RefusalReason::SchemaMismatch);
}

/// The build refusal travels sealed on an encrypted link; the relay forwards the sealed record.
#[test]
fn relayed_another_build_is_refused_as_build_mismatch() {
    let out = relayed::<New, New>(&build("1.3.0+2"), &build("1.3.0+1"));
    assert_refused(&out, DenyReason::BuildMismatch, RefusalReason::BuildMismatch);
}

#[test]
fn relayed_a_compatible_build_joins_and_a_matching_build_joins() {
    let server = Side {
        build: "1.3.0+2",
        compatible: vec!["1.3.0+1".to_owned()],
        schema: Some(0x51),
    };
    let client = Side {
        build: "1.3.0+1",
        compatible: Vec::new(),
        schema: Some(0x51),
    };
    let out = relayed::<New, New>(&server, &client);
    assert!(out.connected, "{out:?}");
    assert_eq!(out.refusal, None);
    let out = relayed::<New, New>(&server, &server.clone());
    assert!(out.connected, "{out:?}");
    assert_eq!(out.refusal, None);
}
