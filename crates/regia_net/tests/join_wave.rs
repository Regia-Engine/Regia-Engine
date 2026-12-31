// SPDX-License-Identifier: MPL-2.0
//! Simultaneous admission and replication on a populated server. All endpoint clocks use
//! fixed ticks. Only server work is timed, and only packet counts and state are assertions.
//! Set REGIA_JOIN_TRACE=1 for a separate run with inclusive server span timings.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use glam::Vec3;
use regia_net::external_replication::{
    ExternalAck, ExternalClass, ExternalConfig, ExternalInterpolator, ExternalReplication, ExternalSource,
};
use regia_net::interest::RelevanceShape;
use regia_net::prelude::*;
use regia_net::relay::{
    RelayConfig, RelayCore, RelayReply, RelayServer, encode_allocate, encode_lookup, encode_register,
    encode_register_with_cookie,
};
use regia_net::{CryptoMode, FieldDef, FieldKind, FieldValue, NetTick, SnapshotSchema};
use tracing::span::Id;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

const SEATS: u32 = 40;
const ENTITIES: u32 = 384;
const WORDS: u32 = 56;
const WAVE: u32 = 240;
const STEADY: u32 = 120;
const SEND_EVERY: u32 = 3;

struct Game;

impl NetGame for Game {
    type Message = Vec<u8>;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.join_wave";
    const PROTOCOL_VERSION: u32 = 1;
}

/// 84 KiB of exact fields before packet headers. The first forty objects move, then settle.
struct Map(u32);

impl ExternalSource<u32> for Map {
    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        let step = if key < SEATS { self.0 } else { 0 };
        out.push(FieldValue::U32(key + step));
        for field in 1..WORDS {
            out.push(FieldValue::U32((key * WORDS + field).wrapping_mul(0x9e37_79b9)));
        }
    }

    fn priority(&self, key: u32, _: PeerId, _: Option<f32>) -> f32 {
        if key < SEATS { 4.0 } else { 1.0 }
    }
}

fn schema() -> SnapshotSchema {
    SnapshotSchema::new(
        (0..WORDS)
            .map(|i| FieldDef::new(format!("word{i}"), FieldKind::U32))
            .collect(),
    )
    .expect("schema")
}

fn populated() -> ExternalReplication<u32> {
    let config = ExternalConfig {
        send_every_ticks: SEND_EVERY,
        max_packet_bytes: 1_024,
        classes: vec![ExternalClass {
            relevance: RelevanceShape::World,
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut replication = ExternalReplication::new(schema(), config).expect("replication");
    for key in 0..ENTITIES {
        replication.upsert(key, Vec3::X * key as f32, 0).expect("index");
    }
    replication
}

type SpanTotals = BTreeMap<&'static str, (usize, Duration)>;

#[derive(Clone, Default)]
struct Spans(Arc<Mutex<SpanTotals>>);

impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> tracing_subscriber::Layer<S> for Spans {
    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        ctx.span(id)
            .expect("span")
            .extensions_mut()
            .insert(Instant::now());
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        let span = ctx.span(id).expect("span");
        let elapsed = span
            .extensions_mut()
            .remove::<Instant>()
            .expect("start")
            .elapsed();
        let mut data = self.0.lock().expect("span totals");
        let row = data.entry(span.name()).or_default();
        row.0 += 1;
        row.1 += elapsed;
    }
}

/// Keeps one test's span capture independent of the threads the other tests run on. Every test
/// calls it before it enters engine code.
///
/// A capture is scoped to its thread, but tracing caches each callsite's interest for the whole
/// process. While at most one dispatcher is registered, a new callsite takes its interest from
/// the thread that reaches it first. A test thread without a subscriber then disables the span
/// for the capturing thread too. Two registered dispatchers that are never dropped rule that
/// out: every callsite asks all live dispatchers, under the lock that a new capture takes to
/// refresh the cache.
fn share_callsites() {
    static KEEP: LazyLock<[tracing::Dispatch; 2]> = LazyLock::new(|| {
        [(); 2].map(|()| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()))
    });
    LazyLock::force(&KEEP);
}

/// The thread that reaches a span first has no subscriber; the capture must still see the span.
#[test]
fn capture_sees_a_span_that_another_thread_registered() {
    fn probe() {
        let _span = tracing::trace_span!("join_wave_probe").entered();
    }
    share_callsites();
    let spans = Spans::default();
    tracing::subscriber::with_default(tracing_subscriber::registry().with(spans.clone()), || {
        std::thread::spawn(probe).join().expect("probe thread");
        probe();
    });
    let data = spans.0.lock().expect("span totals");
    assert_eq!(data.get("join_wave_probe").map(|row| row.0), Some(1));
}

/// The same view and budget on every peer. Count real encoder entries, including work that
/// would be invisible to a test that only compared bytes on the wire.
#[test]
fn identical_first_views_bound_full_encodes() {
    share_callsites();
    let mut replication = populated();
    for id in 1..=SEATS {
        replication.add_client(PeerId(id)).expect("client");
    }
    let spans = Spans::default();
    let mut packets = Vec::new();
    tracing::subscriber::with_default(tracing_subscriber::registry().with(spans.clone()), || {
        replication
            .send_tick(NetTick(0), &Map(0), &mut packets)
            .expect("send");
    });
    assert!(!packets.is_empty());
    assert_eq!(packets.len(), SEATS as usize);
    assert!(packets.iter().all(|p| p.bytes == packets[0].bytes));
    let wave = replication.stats().join_wave;
    assert_eq!(wave.joiners_pending, SEATS as usize);
    assert_eq!(wave.full_snapshots_encoded, 1);
    assert_eq!(wave.pacing_delay_ticks, 0);
    let data = spans.0.lock().expect("span totals");
    let encodes = data["regia_net::snapshot_encode"].0;
    assert!(
        encodes <= 8,
        "{encodes} independent full encodes in a single send"
    );
    assert_eq!(encodes, 1);
}

#[test]
fn budget_wait_is_counted_in_ticks_and_resets_after_service() {
    share_callsites();
    let mut replication = populated();
    let peer = PeerId(1);
    replication.add_client(peer).expect("peer");
    replication.charge_bytes(peer, 3_000).expect("debit");
    for (send, delay) in [SEND_EVERY, SEND_EVERY, 0].into_iter().enumerate() {
        let mut packets = Vec::new();
        replication
            .send_tick(NetTick(send as u32 * SEND_EVERY), &Map(0), &mut packets)
            .expect("send");
        assert_eq!(replication.stats().join_wave.pacing_delay_ticks, u64::from(delay));
        assert_eq!(packets.is_empty(), send == 0);
    }
}

/// A reused seat starts its own stream, even if the world, peer id and lack of an
/// acknowledgment look just like the previous connection. Other peers keep their sequence.
#[test]
fn staggered_join_and_seat_reuse_keep_independent_sequences() {
    share_callsites();
    let mut replication = populated();
    replication.add_client(PeerId(1)).expect("solo");
    for (step, (sequences, encodes)) in [
        (&[1][..], 1),
        (&[2, 1, 1][..], 2),
        (&[3, 2, 2][..], 2),
        (&[4, 1, 3][..], 3),
    ]
    .into_iter()
    .enumerate()
    {
        if step == 1 {
            replication.add_client(PeerId(2)).expect("second");
            replication.add_client(PeerId(3)).expect("third");
        }
        if step == 3 {
            assert!(replication.remove_client(PeerId(2)));
            replication.add_client(PeerId(2)).expect("replacement");
        }
        let mut packets = Vec::new();
        replication
            .send_tick(NetTick(step as u32 * SEND_EVERY), &Map(0), &mut packets)
            .expect("send");
        assert_eq!(packets.len(), sequences.len());
        for (packet, &seq) in packets.iter().zip(sequences) {
            assert_eq!(packet.seq.0, seq, "step {step}, peer {:?}", packet.peer);
        }
        assert_eq!(replication.stats().join_wave.full_snapshots_encoded, encodes);
    }
}

fn report(label: &str, mut times: Vec<Duration>) {
    times.sort_unstable();
    let percentile = |p: usize| times[(times.len() * p).div_ceil(100) - 1].as_secs_f64() * 1e3;
    eprintln!(
        "{label}: n={} p50={:.3} ms p99={:.3} ms max={:.3} ms",
        times.len(),
        percentile(50),
        percentile(99),
        percentile(100),
    );
}

fn client_addr(i: u32) -> SocketAddr {
    SocketAddr::from(([10, 1, 0, i as u8], 8080))
}

/// Establish the relay allocations before measuring the game server's connection wave.
/// Each seat has its own allocation port on the same relay address.
fn relay_routes(
    net: &LoopbackNet,
    host: SocketAddr,
) -> (RelayServer<regia_net::LoopbackSocket>, Vec<SocketAddr>) {
    let addr = |port| SocketAddr::from(([10, 2, 0, 1], port));
    let ports = (0..SEATS)
        .map(|i| net.bind(addr(9000 + i as u16)).expect("port"))
        .collect();
    let config = RelayConfig {
        allocation_ports: SEATS as u16,
        max_clients_per_host: SEATS,
        ..Default::default()
    };
    let mut relay = RelayServer::from_core(
        net.bind(addr(7800)).expect("control"),
        ports,
        RelayCore::with_config(7, [3; 32], config),
    );
    let mut ask = |from, bytes: Vec<u8>| {
        relay
            .core_mut()
            .handle(from, &bytes, 0)
            .into_iter()
            .filter(|(_, dest)| *dest == from)
            .find_map(|(reply, _)| RelayReply::decode(&reply).ok().flatten())
            .expect("relay response")
    };
    let RelayReply::RegisterChallenge(cookie) = ask(host, encode_register(60, b"").expect("register")) else {
        panic!("register challenge");
    };
    let RelayReply::JoinCode(code) = ask(
        host,
        encode_register_with_cookie(60, b"", &cookie).expect("registration"),
    ) else {
        panic!("join code");
    };
    let RelayReply::HostInfo { bind_key, .. } = ask(client_addr(1), encode_lookup(&code).expect("lookup"))
    else {
        panic!("host info");
    };
    let mut routes = Vec::new();
    for id in 1..=SEATS {
        let client = client_addr(id);
        let key = u128::from(id).to_le_bytes();
        let RelayReply::Challenge(cookie) = ask(client, encode_allocate(host, &bind_key, &key, None)) else {
            panic!("allocation challenge");
        };
        let RelayReply::Allocated { port, .. } =
            ask(client, encode_allocate(host, &bind_key, &key, Some(&cookie)))
        else {
            panic!("allocation");
        };
        routes.push(addr(port));
    }
    (relay, routes)
}

fn run(crypto: CryptoMode, relayed: bool) {
    share_callsites();
    let net = LoopbackNet::new();
    let addr = SocketAddr::from(([10, 0, 0, 1], 7777));
    let mut relay = relayed.then(|| relay_routes(&net, addr));
    let mut config = ServerConfig {
        max_peers: SEATS as usize,
        tick_rate_hz: 60,
        crypto,
        ..Default::default()
    };
    if relayed {
        config.max_peers_per_ip = SEATS as usize;
    }
    let mut server = NetServer::<Game, _>::with_secret(net.bind(addr).expect("server"), config, [7; 32]);
    let mut replication = populated();
    let mut clients: Vec<_> = (1..=SEATS)
        .map(|i| {
            let local = client_addr(i);
            let dest = relay.as_ref().map_or(addr, |(_, routes)| routes[i as usize - 1]);
            let config = ClientConfig {
                name: format!("seat{i}"),
                crypto,
                ..Default::default()
            };
            let client = NetClient::<Game, _>::connect(net.bind(local).expect("bind"), dest, config, &())
                .expect("connect");
            (
                client,
                ExternalInterpolator::<u32>::new(schema(), Default::default()),
            )
        })
        .collect();
    let mut joined = 0;
    let mut peak_joins = 0;
    let mut packets = Vec::new();
    let mut wave = Vec::new();
    let mut steady = Vec::new();
    let mut send_ticks = Vec::new();
    let mut relay_ticks = Vec::new();
    let spans = Spans::default();
    let trace = std::env::var_os("REGIA_JOIN_TRACE")
        .map(|_| tracing::Dispatch::new(tracing_subscriber::registry().with(spans.clone())));
    let mut map = Map(0);
    for tick in 1..=WAVE + STEADY {
        let now = u64::from(tick) * 1_000 / 60;
        for (client, view) in &mut clients {
            client.receive(now);
            let mut received = false;
            while let Some(event) = client.poll_event() {
                if let ClientEvent::Message { message, .. } = event {
                    view.receive(&message).expect("decode");
                    received = true;
                }
            }
            if received {
                let ack = view.ack().expect("applied").to_bytes().to_vec();
                client.send(Channel::Unreliable, &ack).expect("ack");
            }
            client.flush(now);
        }
        let _trace = trace
            .as_ref()
            .filter(|_| tick <= WAVE)
            .map(tracing::dispatcher::set_default);
        let upstream = relay.as_mut().map(|(pool, _)| {
            let start = Instant::now();
            pool.update(now);
            start.elapsed()
        });
        let start = Instant::now();
        server.receive(now);
        let before = joined;
        while let Some(event) = server.poll_event() {
            match event {
                ServerEvent::PeerJoined { peer, .. } => {
                    replication.add_client(peer).expect("join");
                    replication.set_multi_datagram(peer, true).expect("siblings");
                    joined += 1;
                }
                ServerEvent::Message { peer, message, .. } => {
                    replication
                        .ack(peer, ExternalAck::from_bytes(&message).expect("ack"))
                        .expect("peer");
                }
                _ => {}
            }
        }
        peak_joins = peak_joins.max(joined - before);
        server.advance_tick(|_, _| map.0 = tick.min(WAVE + STEADY - 12));
        replication
            .send_tick(NetTick(tick), &map, &mut packets)
            .expect("send");
        for packet in packets.drain(..) {
            server
                .send(packet.peer, Channel::Unreliable, &packet.bytes)
                .expect("queue");
        }
        server.flush(now);
        let elapsed = start.elapsed();
        if let Some((pool, _)) = &mut relay {
            let start = Instant::now();
            pool.update(now);
            if tick <= WAVE {
                relay_ticks.push(upstream.unwrap_or_default() + start.elapsed());
            }
        }
        if tick == WAVE {
            assert_eq!(joined, SEATS);
            assert!(
                replication
                    .clients()
                    .all(|p| replication.is_joining(p) == Some(false))
            );
        }
        if tick <= WAVE {
            wave.push(elapsed);
            if tick.is_multiple_of(SEND_EVERY) {
                send_ticks.push(elapsed);
            }
        } else {
            steady.push(elapsed);
        }
    }
    eprintln!("crypto={crypto:?} relay={relayed} admitted={joined} peak_admissions={peak_joins}");
    report("join", wave);
    report("join sends", send_ticks);
    report("steady", steady);
    if relayed {
        report("relay forwarding", relay_ticks);
    }
    for (name, (n, total)) in spans.0.lock().expect("span totals").iter() {
        eprintln!("{name}: calls={n} total={total:?}");
    }
    assert_eq!(joined, SEATS);
    if crypto == CryptoMode::Off {
        assert_eq!(peak_joins, SEATS);
    }
    assert!(
        replication
            .clients()
            .all(|p| replication.is_joining(p) == Some(false))
    );
    let mut expected = Vec::new();
    let mut actual = Vec::new();
    for (client, view) in &clients {
        assert!(client.is_connected());
        assert_eq!(view.keys().count(), ENTITIES as usize);
        for key in 0..ENTITIES {
            expected.clear();
            map.record(key, &mut expected);
            assert!(view.latest(key, &mut actual).is_some());
            assert_eq!(actual, expected, "seat {:?}, key {key}", client.peer_id());
        }
    }
}

#[test]
fn simultaneous_loopback_join_converges() {
    run(CryptoMode::Off, false);
}

#[test]
fn encrypted_loopback_join_converges() {
    run(CryptoMode::Required, false);
}

#[test]
fn relayed_loopback_join_converges() {
    run(CryptoMode::Required, true);
}

/// An opaque session snapshot can have private records even when every peer loads the same
/// map. The rules apply hook must still run before admission, once for every peer.
#[test]
fn simultaneous_level_ready_bounds_snapshot_work_and_delivers_rules() {
    use regia_net::session::{
        ClientSessionEvent, ContentManifest, Hello, HostOptions, JoinSnapshot, RulesApplyResult,
        RulesPayload, SessionHub, SessionSettings, rules_bytes_hash,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    share_callsites();
    let manifest = ContentManifest::build("1", "1", 1, 3, &[]);
    let mut hub = SessionHub::new(
        SessionSettings {
            max_handshaking: SEATS,
            ..Default::default()
        },
        HostOptions {
            max_players: SEATS,
            level: "arena".into(),
            ..Default::default()
        },
        manifest.clone(),
    );
    let rules = RulesPayload::from_bytes(vec![23; 64 * 1024]);
    hub.server.set_rules_payload(Some(rules.clone())).expect("rules");
    let calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    hub.server.set_join_source(Box::new(move |peer| {
        count.fetch_add(1, Ordering::Relaxed);
        JoinSnapshot {
            removed: vec![1, 2],
            records: (0..ENTITIES)
                .map(|key| [peer.0.to_le_bytes(), key.to_le_bytes()].concat())
                .collect(),
            tick: 7,
        }
    }));
    for i in 0..SEATS {
        hub.add_client(Hello {
            protocol_version: 1,
            protocol_hash: 3,
            manifest: manifest.clone(),
            player_names: vec![format!("seat{i}")],
            password: None,
            auth: None,
            client_rate_bytes: 0,
            reconnect_token: None,
        });
    }
    let mut peak = 0;
    let mut served = 0;
    let mut max_wait = 0;
    let mut cursor = vec![0; SEATS as usize];
    let spans = Spans::default();
    let _trace = std::env::var_os("REGIA_JOIN_TRACE")
        .map(|_| tracing::subscriber::set_default(tracing_subscriber::registry().with(spans.clone())));
    for _ in 0..120 {
        hub.step();
        let dispatched = calls.swap(0, Ordering::Relaxed);
        let wave = hub.server.join_wave();
        assert_eq!(wave.full_snapshots_encoded, dispatched);
        served += dispatched;
        if served != 0 {
            assert_eq!(wave.joiners_pending, SEATS as usize - served);
        }
        peak = peak.max(dispatched);
        max_wait = max_wait.max(wave.pacing_delay_ticks);
        for (i, seen) in cursor.iter_mut().enumerate() {
            let client = hub.clients.client_mut(i);
            for event in &client.log[*seen..] {
                if let ClientSessionEvent::RulesReceived {
                    transfer_id, bytes, ..
                } = event
                {
                    assert_eq!(bytes, &rules.bytes);
                    assert!(!client.in_game());
                    client.core.complete_rules_apply(
                        *transfer_id,
                        RulesApplyResult::Applied {
                            local_hash: rules_bytes_hash(bytes),
                        },
                    );
                }
            }
            *seen = client.log.len();
        }
    }
    for (name, (n, total)) in spans.0.lock().expect("span totals").iter() {
        eprintln!("{name}: calls={n} total={total:?}");
    }
    for client in hub.clients.clients() {
        assert!(client.in_game(), "{:?}", client.state());
        let peer = client.core.peer_id().expect("seat");
        assert_eq!(hub.server.peer_rules_synced_hash(peer), Some(rules.rules_hash));
        let records = client.log.iter().filter_map(|event| match event {
            ClientSessionEvent::JoinRecords(record) => Some(record.as_slice()),
            _ => None,
        });
        assert!(records.eq((0..ENTITIES).map(|key| [peer.0.to_le_bytes(), key.to_le_bytes()].concat())));
    }
    assert!(peak <= 8, "{peak} session snapshots in one tick");
    assert_eq!(peak, 4, "four rules transfers cross the byte threshold");
    assert_eq!(served, SEATS as usize);
    assert_eq!(max_wait, 9);
    assert_eq!(hub.server.join_wave(), Default::default());
}

/// The profiled sender must account for the bits of every client through its own encoder.
/// Use it as a wire oracle when initially equal histories separate and later views match again.
#[test]
fn shared_join_matches_independent_encoders_after_loss_and_view_changes() {
    share_callsites();
    let mut shared = populated();
    let mut independent = populated();
    independent.set_byte_profile(Some(16)).expect("profile");
    shared.set_send_workers(4);
    let mut views: Vec<_> = (1..=6)
        .map(|id| {
            let peer = PeerId(id);
            for rep in [&mut shared, &mut independent] {
                rep.add_client(peer).expect("peer");
                rep.set_multi_datagram(peer, id != 6).expect("siblings");
            }
            ExternalInterpolator::<u32>::new(schema(), Default::default())
        })
        .collect();
    for step in 0..20 {
        let tick = NetTick(step * SEND_EVERY);
        let map = Map(step);
        for rep in [&mut shared, &mut independent] {
            if step == 2 {
                assert!(rep.set_entity_mask(0, 1));
                rep.set_client_mask(PeerId(4), 2).expect("hide");
                rep.set_declared_rate(PeerId(5), Some(16_384)).expect("rate");
            }
            if step == 5 {
                rep.set_client_mask(PeerId(4), u64::MAX).expect("show");
                rep.set_declared_rate(PeerId(5), None).expect("reset");
                assert!(rep.remove(3));
            }
            if step == 7 {
                rep.upsert(3, Vec3::ZERO, 0).expect("return");
            }
        }
        let mut actual = Vec::new();
        let mut expected = Vec::new();
        shared
            .send_tick_parallel(tick, &map, &mut actual)
            .expect("shared");
        independent
            .send_tick(tick, &map, &mut expected)
            .expect("independent");
        assert_eq!(actual, expected, "wire at step {step}");
        assert_eq!(shared.stats().clients, independent.stats().clients);
        let mut dropped = false;
        for packet in &actual {
            if step == 1 && packet.peer == PeerId(3) && !dropped {
                dropped = true;
                continue;
            }
            let view = &mut views[packet.peer.0 as usize - 1];
            view.receive(&packet.bytes).expect("apply");
        }
        for (index, view) in views.iter().enumerate() {
            let peer = PeerId(index as u32 + 1);
            let ack = view.ack().expect("applied");
            shared.ack(peer, ack).expect("shared ack");
            independent.ack(peer, ack).expect("independent ack");
        }
    }
}
