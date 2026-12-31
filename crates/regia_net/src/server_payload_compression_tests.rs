// SPDX-License-Identifier: MPL-2.0
//! Server and client tests for the compression of large server-authored messages (ADR-16964).

use super::*;
use crate::client::{ClientConfig, ClientEnd, ClientEvent, ClientState, NetClient};
use crate::socket::{LoopbackNet, LoopbackSocket};

#[derive(Debug, Clone, Copy)]
struct Game;

/// The message set: state the server authored, and text that carries a client's bytes.
#[derive(Debug, Clone, PartialEq)]
enum Msg {
    State(Vec<u8>),
    Chat(Vec<u8>),
}

impl NetCodec for Msg {
    fn encode(&self, w: &mut WireWriter) {
        let (tag, bytes) = match self {
            Self::State(bytes) => (0, bytes),
            Self::Chat(bytes) => (1, bytes),
        };
        w.u8(tag);
        w.raw(bytes);
    }

    fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let tag = r.u8()?;
        let bytes = r.take(r.remaining())?.to_vec();
        match tag {
            0 => Ok(Self::State(bytes)),
            1 => Ok(Self::Chat(bytes)),
            _ => Err(WireError::Invalid("message tag")),
        }
    }
}

impl NetGame for Game {
    const GAME_ID: &'static str = "regia.test.payload_compression";
    const PROTOCOL_VERSION: u32 = 1;
    type JoinData = ();
    type Input = u8;
    type Message = Msg;

    fn compress_payload(message: &Msg) -> bool {
        matches!(message, Msg::State(_))
    }
}

type Server = NetServer<Game, LoopbackSocket>;
type Client = NetClient<Game, LoopbackSocket>;

const RPC: Channel = Channel::Stream(crate::connection::StreamId::UNORDERED_RPC);

fn server_addr() -> SocketAddr {
    SocketAddr::from(([10, 0, 0, 1], 7000))
}

/// Bytes that shrink to a few percent.
fn state(len: usize) -> Msg {
    Msg::State((0..len).map(|i| (i % 13) as u8).collect())
}

/// Bytes no codec shrinks (xorshift).
fn noise(len: usize) -> Msg {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    Msg::State(
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect(),
    )
}

struct Rig {
    net: LoopbackNet,
    server: Server,
    clients: Vec<Client>,
    got: Vec<Vec<Msg>>,
    now: u64,
}

impl Rig {
    fn new(enabled: bool) -> Self {
        let net = LoopbackNet::new();
        let config = ServerConfig {
            payload_compression: PayloadCompression {
                enabled,
                ..PayloadCompression::default()
            },
            ..ServerConfig::default()
        };
        let server = NetServer::with_secret(net.bind(server_addr()).expect("bind"), config, [5; 32]);
        Self {
            net,
            server,
            clients: Vec::new(),
            got: Vec::new(),
            now: 0,
        }
    }

    fn join(&mut self, legacy: bool) {
        let at = SocketAddr::from(([10, 0, 1, self.clients.len() as u8 + 1], 5000));
        let mut client = Client::connect(
            self.net.bind(at).expect("bind"),
            server_addr(),
            ClientConfig::default(),
            &(),
        )
        .expect("join fits");
        client.legacy_tick_sync = legacy;
        self.clients.push(client);
        self.got.push(Vec::new());
        self.run(2_000);
        assert!(self.clients.last().is_some_and(NetClient::is_connected));
    }

    fn run(&mut self, ms: u64) {
        for _ in 0..ms / 5 {
            self.now += 5;
            for (client, got) in self.clients.iter_mut().zip(&mut self.got) {
                client.receive(self.now);
                while let Some(event) = client.poll_event() {
                    if let ClientEvent::Message { message, .. } = event {
                        got.push(message);
                    }
                }
                client.flush(self.now);
            }
            self.server.receive(self.now);
            while self.server.poll_event().is_some() {}
            self.server.advance_tick(|_, _| {});
            self.server.flush(self.now);
        }
    }

    fn peer(&self, k: usize) -> PeerId {
        self.clients[k].peer_id().expect("connected")
    }

    fn stats(&self, k: usize) -> Option<PayloadCompressionStats> {
        let id = self.peer(k).0;
        self.server
            .peer_rows()
            .into_iter()
            .find(|row| row.id == id)
            .expect("row")
            .compression
    }

    fn total(&self) -> PayloadCompressionStatus {
        self.server
            .status()
            .payload_compression
            .expect("listed while the stage is on")
    }
}

#[test]
fn a_marked_message_arrives_whole_and_costs_fewer_bytes() {
    let mut rig = Rig::new(true);
    rig.join(false);
    let sent = [
        state(511),
        state(40_000),
        noise(40_000),
        Msg::Chat(vec![7; 40_000]),
    ];
    for message in &sent {
        rig.server.send(rig.peer(0), RPC, message).expect("queued");
    }
    rig.run(3_000);
    let mut got = std::mem::take(&mut rig.got[0]);
    got.sort_by_key(|m| sent.iter().position(|s| s == m));
    assert_eq!(got, sent, "each message once, byte for byte");
    let stats = rig.stats(0).expect("the client accepted the offer");
    // 511 bytes and the tag make the smallest message the stage takes; the chat is not marked.
    assert_eq!((stats.compressed, stats.raw_fallback), (2, 1));
    assert_eq!(stats.bytes_in, 513 + 2 * 40_002);
    assert!(stats.bytes_out < 42_000, "{stats:?}");
    let total = rig.total();
    assert_eq!((total.peers, total.stats), (1, stats));
    assert_eq!(total.ratio, stats.ratio());
}

#[test]
fn small_unreliable_and_unmarked_messages_are_left_alone() {
    let mut rig = Rig::new(true);
    rig.join(false);
    let peer = rig.peer(0);
    rig.server.send(peer, RPC, &state(500)).expect("queued");
    rig.server
        .send(peer, Channel::Unreliable, &state(900))
        .expect("queued");
    rig.server
        .send(peer, RPC, &Msg::Chat(vec![0; 5_000]))
        .expect("queued");
    rig.run(1_000);
    assert_eq!(rig.got[0].len(), 3);
    assert_eq!(rig.stats(0), Some(PayloadCompressionStats::default()));
}

#[test]
fn an_old_client_is_never_sent_a_compressed_message() {
    let mut rig = Rig::new(true);
    rig.join(false);
    rig.join(true);
    assert_eq!(rig.total().peers, 1);
    let message = state(30_000);
    assert_eq!(rig.server.broadcast(RPC, &message), Ok(0));
    rig.server.send(rig.peer(1), RPC, &message).expect("queued");
    rig.run(2_000);
    assert_eq!(rig.got[0], vec![message.clone()]);
    assert_eq!(rig.got[1], vec![message.clone(), message]);
    assert_eq!(rig.stats(0).map(|s| s.compressed), Some(1));
    assert_eq!(rig.stats(1), None);
    assert_eq!(
        rig.total().stats.compressed,
        1,
        "one peer took the broadcast compressed"
    );
}

#[test]
fn a_server_with_the_stage_off_offers_nothing() {
    let mut rig = Rig::new(false);
    rig.join(false);
    assert!(!rig.clients[0].compress_accepted);
    assert_eq!(rig.clients[0].status().tick_timeline, None);
    rig.server.send(rig.peer(0), RPC, &state(30_000)).expect("queued");
    rig.run(1_000);
    assert_eq!(rig.got[0].len(), 1);
    assert_eq!(rig.stats(0), None);
    assert_eq!(rig.server.status().payload_compression, None);
}

#[test]
fn the_offer_does_not_move_the_tick_timeline() {
    let mut rig = Rig::new(true);
    rig.join(false);
    assert!(rig.clients[0].compress_accepted);
    assert_eq!(rig.clients[0].status().tick_timeline, None);
    assert_eq!(rig.clients[0].clock_reanchors(), 0);
    rig.server.skip_ticks(30);
    rig.run(500);
    assert_eq!(rig.clients[0].status().tick_timeline, Some(1));
    assert_eq!(rig.clients[0].clock_reanchors(), 1);
}

#[test]
fn a_message_over_the_links_limit_is_refused_as_without_the_stage() {
    let mut rig = Rig::new(true);
    rig.join(false);
    let max = rig.server.config().link.max_reliable_message_bytes;
    let peer = rig.peer(0);
    // Its compressed form would fit, and the client could not decode it within the limit.
    assert!(rig.server.send(peer, RPC, &state(max)).is_err());
    assert_eq!(rig.stats(0), Some(PayloadCompressionStats::default()));
}

/// Queues a raw frame on the server's side of client 0's link.
fn send_frame(rig: &mut Rig, channel: Channel, frame: Vec<u8>) {
    let peer = rig.peer(0);
    rig.server.send_raw(peer, channel, frame).expect("queued");
    rig.run(500);
}

#[test]
fn a_hostile_frame_ends_the_connection() {
    // A length far over the link's limit, no stream behind the length, a stream of noise.
    for body in [
        vec![0xff, 0xff, 0xff, 0xff, 0x0f, 1, 2, 3],
        vec![0x80, 0x10],
        vec![0x80, 0x10, 0xff, 0xfe, 0xfd, 0xfc],
        Vec::new(),
    ] {
        let mut rig = Rig::new(true);
        rig.join(false);
        let mut frame = vec![LANE_GAME_COMPRESSED];
        frame.extend_from_slice(&body);
        send_frame(&mut rig, RPC, frame);
        assert!(rig.got[0].is_empty());
        assert_eq!(
            rig.clients[0].state(),
            &ClientState::Ended(ClientEnd::Disconnected(DisconnectReason::ProtocolError)),
            "{body:?}"
        );
    }
}

#[test]
fn an_unreliable_compressed_frame_is_an_unknown_lane() {
    let mut rig = Rig::new(true);
    rig.join(false);
    let frame = PayloadCompressor::default()
        .pack(LANE_GAME_COMPRESSED, &[0; 4_000])
        .expect("zeros shrink");
    send_frame(&mut rig, Channel::Unreliable, frame);
    assert!(rig.got[0].is_empty());
    assert!(rig.clients[0].is_connected());
    assert_eq!(rig.clients[0].status().totals.malformed, 1);
}

#[test]
fn a_clients_answer_is_exact_and_only_taken_after_an_offer() {
    for (enabled, frame, kind) in [
        (true, vec![LANE_COMPRESS_ACCEPT, 9], RejectKind::MessageMalformed),
        (
            true,
            vec![LANE_COMPRESS_ACCEPT, 1, 0],
            RejectKind::MessageMalformed,
        ),
        (true, vec![LANE_COMPRESS_ACCEPT], RejectKind::MessageMalformed),
        (false, vec![LANE_COMPRESS_ACCEPT, 1], RejectKind::UnknownLane),
        // Only the server compresses: a client's compressed frame is not read.
        (true, vec![LANE_GAME_COMPRESSED, 1, 0], RejectKind::UnknownLane),
    ] {
        let mut rig = Rig::new(enabled);
        rig.join(true);
        rig.clients[0].testing_send_frame(Channel::GAME_RPC, frame.clone());
        let mut kinds = Vec::new();
        for _ in 0..100 {
            rig.now += 5;
            rig.clients[0].receive(rig.now);
            rig.clients[0].flush(rig.now);
            rig.server.receive(rig.now);
            while let Some(event) = rig.server.poll_event() {
                if let ServerEvent::Rejected { kind, .. } = event {
                    kinds.push(kind);
                }
            }
            rig.server.flush(rig.now);
        }
        assert_eq!(kinds, [kind], "{frame:?}");
        assert_eq!(rig.stats(0), None);
    }
}
