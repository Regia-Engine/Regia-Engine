// SPDX-License-Identifier: MPL-2.0
//! A listen server's in-process player (`NetServer::enable_local_seat`) and the hybrid
//! in-process + remote socket (`HybridSocket`), ADR-16182. No `ecs` needed: these run with
//! `--no-default-features` too. Time is a step counter; nothing sleeps.

use std::net::SocketAddr;

#[path = "../examples/net_core_listen.rs"]
mod net_core_listen;

use regia_net::connection::StreamId;
use regia_net::migration::{JournalConfig, JournalHost};
use regia_net::prelude::*;
use regia_net::{HybridSocket, LOCAL_SEAT_ADDR, LocalSeatError, LoopbackSocket, SendError, is_hybrid_local};

const STEP_MS: u64 = 10;

#[derive(Debug)]
struct Listen;
impl NetGame for Listen {
    type Message = Vec<u8>;
    type Input = i32;
    type JoinData = ();
    const GAME_ID: &'static str = "test.listen_seat";
    const PROTOCOL_VERSION: u32 = 1;
}

type Server<S = LoopbackSocket> = NetServer<Listen, S>;
type Client = NetClient<Listen, LoopbackSocket>;

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn config(max_peers: usize) -> ServerConfig {
    ServerConfig {
        max_peers,
        ..ServerConfig::default()
    }
}

fn server(net: &LoopbackNet, max_peers: usize) -> Server {
    NetServer::with_secret(net.bind(addr(7790)).expect("bind"), config(max_peers), [3; 32])
}

fn client_on(sock: LoopbackSocket, to: SocketAddr, name: &str) -> Client {
    let cfg = ClientConfig {
        name: name.into(),
        ..ClientConfig::default()
    };
    NetClient::connect(sock, to, cfg, &()).expect("connect")
}

fn client(net: &LoopbackNet, name: &str) -> Client {
    client_on(net.bind(addr(0)).expect("bind client"), addr(7790), name)
}

/// Steps every endpoint until each client has connected or ended.
fn settle<S: DatagramSocket>(server: &mut Server<S>, clients: &mut [Client], mut now: u64) -> u64 {
    for _ in 0..400 {
        if clients
            .iter()
            .all(|c| c.is_connected() || matches!(c.state(), ClientState::Ended(_)))
        {
            break;
        }
        now += STEP_MS;
        clients.iter_mut().for_each(|c| c.update(now));
        server.update(now);
    }
    now
}

fn denied_full(c: &Client) -> bool {
    matches!(
        c.state(),
        ClientState::Ended(ClientEnd::Denied {
            reason: DenyReason::Full,
            ..
        })
    )
}

/// One `max_peers` is the same match on both hosts: a dedicated server seats `max_peers` remote
/// players, a listen server seats its own player and `max_peers - 1` remote ones.
#[test]
fn listen_and_dedicated_servers_seat_the_same_number_of_players() {
    const MAX: usize = 3;

    let net = LoopbackNet::new();
    let mut dedicated = server(&net, MAX);
    let mut clients: Vec<Client> = (0..=MAX).map(|k| client(&net, &format!("d{k}"))).collect();
    settle(&mut dedicated, &mut clients, 0);
    assert_eq!(clients.iter().filter(|c| c.is_connected()).count(), MAX);
    assert_eq!(clients.iter().filter(|c| denied_full(c)).count(), 1);

    let net = LoopbackNet::new();
    let mut listen = server(&net, MAX);
    assert_eq!(
        listen.enable_local_seat(PeerId::SERVER, "host", ()),
        Ok(PeerId::SERVER)
    );
    let mut clients: Vec<Client> = (0..MAX).map(|k| client(&net, &format!("l{k}"))).collect();
    settle(&mut listen, &mut clients, 0);
    assert_eq!(clients.iter().filter(|c| c.is_connected()).count(), MAX - 1);
    assert_eq!(clients.iter().filter(|c| denied_full(c)).count(), 1);
    assert_eq!(
        listen.session().peers().count(),
        MAX,
        "the seat is one of the peers"
    );
    assert_eq!(listen.status().peer_count, MAX);
}

/// The seat is a player peer in the session with no address, joins and leaves through the same
/// events a remote player does, and frees its slot on disable.
#[test]
fn seat_is_a_session_peer_with_join_and_leave_events() {
    let net = LoopbackNet::new();
    let mut s = server(&net, 1);
    assert_eq!(s.local_seat(), None);
    assert_eq!(
        s.enable_local_seat(PeerId::SERVER, "host", ()),
        Ok(PeerId::SERVER)
    );
    assert_eq!(
        s.enable_local_seat(PeerId::SERVER, "again", ()),
        Err(LocalSeatError::AlreadyEnabled)
    );
    let peer = s.session().peer(PeerId::SERVER).expect("seat in the session");
    assert_eq!(peer.name, "host");
    assert_eq!(peer.role, PeerRole::Player);
    assert_eq!(peer.addr, LOCAL_SEAT_ADDR);
    assert!(s.session().is_local(PeerId::SERVER));
    assert!(matches!(
        s.poll_event(),
        Some(ServerEvent::PeerJoined {
            peer: PeerId::SERVER,
            role: PeerRole::Player,
            ..
        })
    ));
    assert!(
        s.driver().peers().any(|p| p == PeerId::SERVER),
        "the seat has an input slot"
    );

    // The one slot is the seat's, so a remote join is refused.
    let mut late = vec![client(&net, "late")];
    let now = settle(&mut s, &mut late, 0);
    assert!(denied_full(&late[0]));

    // Long silence never times the seat out or interrupts it.
    let mut now = now;
    for _ in 0..3_000 {
        now += STEP_MS;
        s.update(now);
    }
    assert!(
        s.session().peer(PeerId::SERVER).is_some(),
        "the seat never times out"
    );
    while let Some(ev) = s.poll_event() {
        assert!(
            !matches!(ev, ServerEvent::PeerLeft { .. }),
            "no leave without a disable: {ev:?}"
        );
    }
    assert!(
        !s.kick(PeerId::SERVER, DisconnectReason::Kicked),
        "the seat has no link to kick"
    );
    assert!(
        !s.ban(PeerId::SERVER, "test", 0),
        "the seat has no address to ban"
    );
    assert!(s.session().bans().is_empty());
    assert!(s.session().peer(PeerId::SERVER).is_some());

    assert!(s.disable_local_seat());
    assert!(!s.disable_local_seat());
    assert!(matches!(
        s.poll_event(),
        Some(ServerEvent::PeerLeft {
            peer: PeerId::SERVER,
            reason: DisconnectReason::Left
        })
    ));
    assert!(s.session().peer(PeerId::SERVER).is_none());
    assert!(!s.driver().peers().any(|p| p == PeerId::SERVER));
    assert_eq!(s.status().local_seat, None);

    let mut joiner = vec![client(&net, "joiner")];
    settle(&mut s, &mut joiner, now);
    assert!(joiner[0].is_connected(), "the freed slot takes a remote player");
}

/// `send(PeerId::SERVER, ..)`, a send to the seat's id and `broadcast` all reach the seat in send
/// order, with their channels; a remote player gets the broadcast as before.
#[test]
fn sends_and_broadcasts_reach_the_seat_in_order() {
    let net = LoopbackNet::new();
    let mut s = server(&net, 4);
    s.enable_local_seat(PeerId::SERVER, "host", ()).expect("seat");
    let mut remote = vec![client(&net, "remote")];
    let mut now = settle(&mut s, &mut remote, 0);
    assert!(remote[0].is_connected());

    s.send(PeerId::SERVER, Channel::Unreliable, &vec![1])
        .expect("to the host");
    s.send(PeerId::SERVER, Channel::GAME_RPC, &vec![2])
        .expect("reliable to the host");
    assert_eq!(s.broadcast(Channel::GAME_RPC, &vec![3]), Ok(0), "nobody refused");
    s.send(PeerId::SERVER, Channel::Unreliable, &vec![4])
        .expect("after the broadcast");

    let got: Vec<(Channel, Vec<u8>)> = std::iter::from_fn(|| s.poll_local_message()).collect();
    assert_eq!(
        got,
        vec![
            (Channel::Unreliable, vec![1]),
            (Channel::GAME_RPC, vec![2]),
            (Channel::GAME_RPC, vec![3]),
            (Channel::Unreliable, vec![4]),
        ]
    );
    let status = s.status().local_seat.expect("seat status");
    assert_eq!(
        (status.peer, status.delivered, status.inbox, status.refused),
        (0, 4, 0, 0)
    );

    let mut remote_got = Vec::new();
    for _ in 0..50 {
        now += STEP_MS;
        s.update(now);
        remote[0].update(now);
        while let Some(ev) = remote[0].poll_event() {
            if let ClientEvent::Message { message, .. } = ev {
                remote_got.push(message);
            }
        }
    }
    assert_eq!(
        remote_got,
        vec![vec![3]],
        "only the broadcast went to the remote player"
    );
}

/// A message a remote peer's connection refuses is refused for the seat with the same error, and
/// a full inbox pushes back like a full send queue.
#[test]
fn seat_refuses_what_a_remote_peer_refuses() {
    let net = LoopbackNet::new();
    let mut s = server(&net, 4);
    s.enable_local_seat(PeerId::SERVER, "host", ()).expect("seat");
    let mut remote = vec![client(&net, "remote")];
    settle(&mut s, &mut remote, 0);
    let remote_id = remote[0].peer_id().expect("remote id");

    let undeclared = Channel::Stream(StreamId(31));
    assert_eq!(
        s.send(remote_id, undeclared, &vec![0]),
        Err(SendError::UnknownStream(31))
    );
    assert_eq!(
        s.send(PeerId::SERVER, undeclared, &vec![0]),
        Err(SendError::UnknownStream(31))
    );

    let big = vec![0u8; 16 * 1024];
    let remote_err = s
        .send(remote_id, Channel::Unreliable, &big)
        .expect_err("too large remote");
    let seat_err = s
        .send(PeerId::SERVER, Channel::Unreliable, &big)
        .expect_err("too large seat");
    assert!(matches!(remote_err, SendError::TooLarge { .. }), "{remote_err:?}");
    assert!(matches!(seat_err, SendError::TooLarge { .. }), "{seat_err:?}");

    s.set_local_inbox_capacity(2);
    s.send(PeerId::SERVER, Channel::GAME_RPC, &vec![1]).expect("one");
    s.send(PeerId::SERVER, Channel::GAME_RPC, &vec![2]).expect("two");
    assert_eq!(
        s.send(PeerId::SERVER, Channel::GAME_RPC, &vec![3]),
        Err(SendError::Backpressure(2))
    );
    assert_eq!(
        s.broadcast(Channel::GAME_RPC, &vec![4]),
        Ok(1),
        "the seat refused the broadcast"
    );
    let status = s.status().local_seat.expect("seat status");
    assert_eq!(status.inbox, 2);
    assert_eq!(status.inbox_capacity, 2);
    assert_eq!(
        status.refused, 4,
        "stream, size, and the full inbox refusing the send and the broadcast"
    );
    assert_eq!(s.poll_local_message(), Some((Channel::GAME_RPC, vec![1])));
    s.send(PeerId::SERVER, Channel::GAME_RPC, &vec![5])
        .expect("room again");
}

/// The seat's input reaches the tick driver like a remote player's, and its messages to the
/// server come out of `poll_event` from the seat.
#[test]
fn seat_input_and_messages_reach_the_simulation() {
    let net = LoopbackNet::new();
    let mut s = server(&net, 4);
    assert!(!s.push_local_input(0, 7), "no seat, no input");
    assert_eq!(
        s.push_local_message(Channel::GAME_RPC, vec![1]),
        Err(SendError::NotConnected)
    );
    s.enable_local_seat(PeerId::SERVER, "host", ()).expect("seat");
    while s.poll_event().is_some() {}

    let tick = s.driver().tick();
    assert!(s.push_local_input(tick, 7));
    let inputs = s.advance_tick(|_, _| {});
    assert_eq!(inputs.get(&PeerId::SERVER), Some(&7));

    s.push_local_message(Channel::GAME_RPC, vec![9])
        .expect("to the server");
    assert!(matches!(
        s.poll_event(),
        Some(ServerEvent::Message { peer: PeerId::SERVER, channel: Channel::GAME_RPC, message }) if message == vec![9]
    ));
    assert_eq!(
        s.push_local_message(Channel::Stream(StreamId(31)), vec![9]),
        Err(SendError::UnknownStream(31))
    );
    let status = s.status().local_seat.expect("seat status");
    assert_eq!((status.inputs, status.messages_in), (1, 1));
    let json = serde_json::to_value(s.status()).expect("json");
    assert_eq!(json["local_seat"]["peer"], 0);
    assert_eq!(json["local_seat"]["inputs"], 1);
}

/// A promoted host keeps the id it had as a client: the seat takes a held id, and only a held
/// one (or `PeerId::SERVER`).
#[test]
fn seat_takes_a_held_id_and_no_other() {
    let net = LoopbackNet::new();
    let mut s = server(&net, 2);
    assert_eq!(
        s.enable_local_seat(PeerId(5), "host", ()),
        Err(LocalSeatError::IdUnavailable),
        "an id nobody holds"
    );
    assert!(s.keep_peer_id(PeerId(5)));
    assert_eq!(s.enable_local_seat(PeerId(5), "host", ()), Ok(PeerId(5)));
    assert_eq!(s.session().reserved().count(), 0, "the hold became the seat");
    assert!(s.session().is_local(PeerId(5)));
    s.send(PeerId(5), Channel::GAME_RPC, &vec![1]).expect("by id");
    s.send(PeerId::SERVER, Channel::GAME_RPC, &vec![2])
        .expect("by the host alias");
    assert_eq!(std::iter::from_fn(|| s.poll_local_message()).count(), 2);

    // max_peers 2 = the seat and one remote.
    let mut clients = vec![client(&net, "a"), client(&net, "b")];
    settle(&mut s, &mut clients, 0);
    assert_eq!(clients.iter().filter(|c| c.is_connected()).count(), 1);
    let remote = clients.iter().find_map(NetClient::peer_id).expect("one remote");
    assert_ne!(remote, PeerId(5), "the seat's id is never issued to a join");
}

/// The host's own seat is never chosen to succeed the host.
#[test]
fn seat_is_never_a_migration_successor() {
    let net = LoopbackNet::new();
    let mut s = server(&net, 4);
    s.enable_local_seat(PeerId::SERVER, "host", ()).expect("seat");
    let mut remote = vec![client(&net, "remote")];
    let now = settle(&mut s, &mut remote, 0);
    let remote_id = remote[0].peer_id().expect("remote id");

    let mut journal = JournalHost::new(JournalConfig::default());
    journal.pump_server(now, &mut s, |bytes| bytes);
    let successors = journal.successors();
    assert!(!successors.contains(&PeerId::SERVER), "{successors:?}");
    assert!(successors.contains(&remote_id), "{successors:?}");
}

/// A bot client on the in-process side of a `HybridSocket` plays next to a remote client on its
/// remote side: both join, the bot's address is in process and exempt from the per-address cap.
#[test]
fn hybrid_socket_carries_an_in_process_bot_next_to_remote_players() {
    let net = LoopbackNet::new();
    let socket = HybridSocket::new(net.bind(addr(7791)).expect("bind")).expect("hybrid");
    let local = socket.local_endpoint();
    assert!(is_hybrid_local(local.ip()));
    let bots: Vec<LoopbackSocket> = (0..3)
        .map(|_| socket.bind_local_client().expect("bot socket"))
        .collect();
    let mut cfg = config(6);
    cfg.max_peers_per_ip = 1;
    let mut s: Server<HybridSocket<LoopbackSocket>> = NetServer::with_secret(socket, cfg, [4; 32]);
    s.enable_local_seat(PeerId::SERVER, "host", ()).expect("seat");

    let mut clients = vec![client_on(net.bind(addr(0)).expect("bind"), addr(7791), "remote")];
    for (k, sock) in bots.into_iter().enumerate() {
        clients.push(client_on(sock, local, &format!("bot{k}")));
    }
    let mut now = settle(&mut s, &mut clients, 0);
    assert!(
        clients.iter().all(Client::is_connected),
        "three bots share one in-process block past max_peers_per_ip 1"
    );
    let in_process = s
        .session()
        .peers()
        .filter(|p| is_hybrid_local(p.addr.ip()))
        .count();
    assert_eq!(in_process, 3);
    assert_eq!(s.session().peers().count(), 5, "seat, remote and three bots");

    assert_eq!(s.broadcast(Channel::GAME_RPC, &vec![7]), Ok(0));
    let mut heard = vec![false; clients.len()];
    for _ in 0..50 {
        now += STEP_MS;
        s.update(now);
        for (c, h) in clients.iter_mut().zip(&mut heard) {
            c.update(now);
            while let Some(ev) = c.poll_event() {
                if let ClientEvent::Message { message, .. } = ev {
                    *h |= message == vec![7];
                }
            }
        }
    }
    assert!(
        heard.iter().all(|h| *h),
        "every client heard the broadcast: {heard:?}"
    );
    assert_eq!(s.poll_local_message(), Some((Channel::GAME_RPC, vec![7])));
    let counters = s.socket().counters();
    assert!(counters.local_in > 0 && counters.local_out > 0, "{counters:?}");
    assert!(counters.remote_in > 0 && counters.remote_out > 0, "{counters:?}");
    assert_eq!(counters.forged_dropped, 0);
}

/// The listen example seats the host and runs one in-process bot through a `HybridSocket` next to
/// the remote clients; the dedicated run has neither.
#[test]
fn listen_example_seats_the_host_and_an_in_process_bot() {
    let _entry_point = net_core_listen::main;
    let listen = net_core_listen::run(net_core_listen::HostMode::Listen, 2, 60).expect("listen");
    assert_eq!(listen.mode, net_core_listen::HostMode::Listen);
    assert_eq!(listen.sim_steps, 60);
    assert_eq!(listen.local_host_pos, Some(120));
    let bot = listen.bot.expect("the bot joined");
    assert!(
        listen.positions.get(&bot).is_some_and(|x| *x > 0),
        "the bot's inputs reach the simulation: {:?}",
        listen.positions
    );
    let bot_view = listen.bot_view.as_ref().expect("the bot replicates");
    assert_eq!(
        bot_view.get(&PeerId::SERVER),
        Some(&120),
        "the bot sees the host player"
    );
    assert_eq!(listen.remote_views.len(), 2);
    assert_eq!(
        listen.session_peers, 4,
        "two remote clients, the bot and the seat"
    );
    assert_eq!(listen.seat_messages, 0);

    let dedicated = net_core_listen::run(net_core_listen::HostMode::Dedicated, 2, 60).expect("dedicated");
    assert_eq!((dedicated.bot, dedicated.bot_view.as_ref()), (None, None));
    assert_eq!(dedicated.session_peers, 2);
    assert_eq!(dedicated.local_host_pos, None);
}
