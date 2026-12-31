// SPDX-License-Identifier: MPL-2.0
//! Match-start readiness under simulated session and datagram clocks.

use regia_net::model::NetPlayerId;
use regia_net::session::{ContentManifest, DisconnectReason, Hello, HostOptions, SessionHub, SessionMsg};
use regia_net::socket::LoopbackSocket;
use regia_net::{
    ClientConfig, LoopbackNet, MIN_NET_PROTOCOL_VERSION, NET_PROTOCOL_VERSION, NetClient, NetGame, NetServer,
    PeerId, PresentationBarrier, ServerConfig,
};

fn manifest(version: u32) -> ContentManifest {
    ContentManifest::build("", "", version, 42, &[])
}

fn hello(version: u32) -> Hello {
    Hello {
        protocol_version: MIN_NET_PROTOCOL_VERSION,
        protocol_hash: 42,
        manifest: manifest(version),
        player_names: vec!["Seat".into()],
        password: None,
        auth: None,
        client_rate_bytes: 0,
        reconnect_token: None,
    }
}

fn joined(versions: &[u32]) -> SessionHub {
    let mut hub = SessionHub::new(
        Default::default(),
        HostOptions::default(),
        manifest(NET_PROTOCOL_VERSION),
    );
    hub.step_ms = 10;
    for &version in versions {
        hub.add_client(hello(version));
    }
    assert!(hub.run_until(100, |h| h.clients.clients().iter().all(|c| c.in_game())));
    hub.run(3);
    hub
}

fn seat(hub: &SessionHub, index: usize) -> NetPlayerId {
    NetPlayerId {
        peer: hub.clients.client(index).core.peer_id().expect("welcomed"),
        local: 0,
    }
}

fn present(hub: &mut SessionHub, index: usize) {
    let client = &mut hub.clients.client_mut(index).core;
    let travel = client.travel_id();
    assert!(client.presentation_ready(travel, hub.now_ms));
    assert!(
        !client.presentation_ready(travel, hub.now_ms),
        "one report per level"
    );
}

#[test]
fn fourth_seat_presents_three_seconds_after_the_others() {
    let mut hub = joined(&[6; 4]);
    let last = seat(&hub, 3);
    assert_eq!(hub.server.presentation_status().timeout_ms, 20_000);
    for index in 0..3 {
        present(&mut hub, index);
    }
    hub.run(5);
    let start = hub.now_ms;
    for _ in 0..300 {
        assert_eq!(
            hub.server.presentation_barrier(),
            PresentationBarrier::Waiting(vec![last])
        );
        hub.step();
    }
    assert_eq!(hub.now_ms - start, 3_000);
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::Waiting(vec![last])
    );
    present(&mut hub, 3);
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::Waiting(vec![last])
    );
    hub.run(5);
    assert_eq!(hub.server.presentation_barrier(), PresentationBarrier::Ready);
}

#[test]
fn timeout_is_from_activation_and_keeps_the_late_seats() {
    let mut hub = joined(&[6, 6]);
    let late = seat(&hub, 1);
    hub.server.set_presentation_timeout_ms(1_000);
    let travel = hub.server.travel("second");
    assert!(hub.server.presentation_level_active(travel));
    let active = hub.now_ms;
    hub.run(30);
    present(&mut hub, 0);
    hub.run(69);
    assert_eq!(hub.now_ms - active, 990);
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::Waiting(vec![late])
    );
    hub.step();
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::TimedOut(vec![late])
    );
    present(&mut hub, 1);
    hub.run(5);
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::TimedOut(vec![late])
    );
    assert_eq!(hub.server.presentation_status().elapsed_ms, 1_000);
}

#[test]
fn dropped_client_in_reconnect_grace_stops_counting() {
    let mut hub = joined(&[6, 6]);
    let late = seat(&hub, 1);
    present(&mut hub, 0);
    hub.run(5);
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::Waiting(vec![late])
    );
    let link = hub.clients.client(1).link;
    hub.server.link_down(link, DisconnectReason::Timeout, hub.now_ms);
    assert_eq!(hub.server.presentation_barrier(), PresentationBarrier::Ready);
}

#[test]
fn stale_wire_and_stale_callback_cannot_release_the_next_level() {
    let mut hub = joined(&[6]);
    let first = hub.server.travel_id();
    let player = seat(&hub, 0);
    present(&mut hub, 0);
    hub.run(5);
    assert_eq!(hub.server.presentation_barrier(), PresentationBarrier::Ready);
    let second = hub.server.travel("second");
    hub.run(30);
    assert_ne!(second, first);
    let client = hub.clients.client_mut(0);
    assert!(!client.core.presentation_ready(first, hub.now_ms));
    let old = SessionMsg::PresentationReady { travel_id: first }
        .encode()
        .expect("report");
    hub.server.receive(client.link, &old, hub.now_ms);
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::Waiting(vec![player])
    );
    present(&mut hub, 0);
    hub.run(5);
    assert_eq!(hub.server.presentation_barrier(), PresentationBarrier::Ready);
}

#[test]
fn previous_peer_counts_immediately_but_a_silent_current_peer_waits() {
    let mut hub = joined(&[5, 6]);
    let current = seat(&hub, 1);
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::Waiting(vec![current])
    );
    present(&mut hub, 1);
    hub.run(5);
    assert_eq!(hub.server.presentation_barrier(), PresentationBarrier::Ready);
    assert_eq!(
        joined(&[5]).server.presentation_barrier(),
        PresentationBarrier::Ready
    );
}

#[test]
fn joining_after_open_does_not_restart_the_countdown() {
    let mut hub = joined(&[6]);
    present(&mut hub, 0);
    hub.run(5);
    assert_eq!(hub.server.presentation_barrier(), PresentationBarrier::Ready);
    let new = hub.add_client(hello(6));
    assert!(hub.run_until(100, |h| h.clients.client(new).in_game()));
    assert_eq!(hub.server.presentation_barrier(), PresentationBarrier::Ready);
    hub.server.travel("again");
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::Waiting(vec![seat(&hub, 0), seat(&hub, new)])
    );
}

#[derive(Debug)]
struct Game;
impl NetGame for Game {
    type Message = u32;
    type Input = u32;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.presentation";
    const PROTOCOL_VERSION: u32 = 1;
}

#[test]
fn custom_screen_uses_only_the_game_owned_endpoint() {
    let net = LoopbackNet::new();
    let addr = ([127, 0, 0, 1], 4321).into();
    let mut server = NetServer::<Game, _>::new(net.bind(addr).expect("host"), ServerConfig::default());
    let mut client = NetClient::<Game, LoopbackSocket>::connect(
        net.bind(([127, 0, 0, 1], 0).into()).expect("bind"),
        addr,
        ClientConfig::default(),
        &(),
    )
    .expect("connect");
    for ms in (0..500).step_by(10) {
        client.update(ms);
        server.update(ms);
    }
    let peer = client.peer_id().expect("connected");
    assert_ne!(peer, PeerId::SERVER);
    let gate = server.presentation_gate();
    let waiting = PresentationBarrier::Waiting(vec![NetPlayerId { peer, local: 0 }]);
    assert_eq!(gate.poll(), waiting);
    client.presentation_ready(1).expect("first unobstructed frame");
    assert_eq!(gate.poll(), waiting);
    for ms in (500..800).step_by(10) {
        client.update(ms);
        server.update(ms);
    }
    assert_eq!(gate.poll(), PresentationBarrier::Ready);
    server.begin_presentation_level(2);
    client.presentation_ready(1).expect("delayed callback");
    for ms in (800..1000).step_by(10) {
        client.update(ms);
        server.update(ms);
    }
    assert_eq!(gate.poll(), waiting);
    client.presentation_ready(2).expect("second level");
    for ms in (1000..1300).step_by(10) {
        client.update(ms);
        server.update(ms);
    }
    assert_eq!(gate.poll(), PresentationBarrier::Ready);
}

#[test]
fn split_screen_report_releases_only_its_connection() {
    let mut hub = joined(&[6]);
    let mut split = hello(6);
    split.player_names.push("Second".into());
    let index = hub.add_client(split);
    hub.run(30);
    let first = seat(&hub, 0);
    let other = seat(&hub, index);
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::Waiting(vec![first, other, NetPlayerId { local: 1, ..other }])
    );
    present(&mut hub, index);
    hub.run(5);
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::Waiting(vec![first])
    );
}

#[test]
fn clients_still_enter_game_when_the_server_never_polls() {
    let mut hub = joined(&[6; 4]);
    hub.run_secs(21.0);
    assert!(hub.clients.clients().iter().all(|c| c.in_game()));
    assert_eq!(hub.server.presentation_status().opened_by, None);
    assert!(hub.server.presentation_status().seats.iter().all(|s| !s.ready));
}

#[test]
fn activation_after_a_slow_server_load_preserves_early_reports() {
    let mut hub = joined(&[6, 6]);
    let travel = hub.server.travel("asynchronous");
    hub.run(100);
    present(&mut hub, 0);
    hub.run(2_010);
    let late = seat(&hub, 1);
    assert!(hub.server.presentation_level_active(travel));
    assert!(!hub.server.presentation_level_active(travel));
    assert_eq!(hub.server.presentation_status().elapsed_ms, 0);
    hub.run(1_999);
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::Waiting(vec![late])
    );
    hub.step();
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::TimedOut(vec![late])
    );
}

#[test]
fn a_report_delivered_past_the_deadline_does_not_hide_a_timeout() {
    let mut hub = joined(&[6]);
    let late = seat(&hub, 0);
    hub.server.set_presentation_timeout_ms(100);
    assert!(hub.server.presentation_level_active(hub.server.travel_id()));
    hub.run(11);
    present(&mut hub, 0);
    hub.run(5);
    assert!(hub.server.presentation_status().seats[0].ready);
    assert_eq!(
        hub.server.presentation_barrier(),
        PresentationBarrier::TimedOut(vec![late])
    );
}

#[test]
fn an_older_host_gets_no_unknown_message() {
    let mut hub = SessionHub::new(Default::default(), HostOptions::default(), manifest(5));
    hub.add_client(hello(6));
    assert!(hub.run_until(100, |h| h.clients.client(0).in_game()));
    let id = hub.server.travel_id();
    assert!(!hub.clients.client_mut(0).core.presentation_ready(id, hub.now_ms));
    hub.run(30);
    assert!(hub.clients.client(0).in_game());
}

#[test]
fn a_listen_seat_uses_its_own_frame_and_leaves_without_a_transport() {
    let net = LoopbackNet::new();
    let mut host = NetServer::<Game, _>::new(
        net.bind(([127, 0, 0, 1], 0).into()).expect("bind"),
        ServerConfig::default(),
    );
    host.enable_local_seat(PeerId::SERVER, "host", ()).expect("seat");
    let gate = host.presentation_gate();
    let waiting = PresentationBarrier::Waiting(vec![NetPlayerId {
        peer: PeerId::SERVER,
        local: 0,
    }]);
    assert_eq!(gate.poll(), waiting);
    assert!(host.local_presentation_ready(1));
    assert_eq!(gate.poll(), PresentationBarrier::Ready);
    host.begin_presentation_level(2);
    assert!(!host.local_presentation_ready(1));
    assert_eq!(gate.poll(), waiting);
    assert!(host.disable_local_seat());
    assert_eq!(gate.poll(), PresentationBarrier::Ready);
}

// Model an old endpoint by sending the original zero-filled request padding. A new client
// talking to an old server also gets an unextended challenge and must keep the original join.
struct OldRequest(LoopbackSocket);
impl regia_net::DatagramSocket for OldRequest {
    fn send_to(&mut self, bytes: &[u8], dest: std::net::SocketAddr) -> std::io::Result<()> {
        use regia_net::handshake::{PacketKind, split_datagram};
        if matches!(split_datagram(bytes), Some((PacketKind::ConnectRequest, _))) {
            let mut request = bytes.to_vec();
            request[bytes.len() - 4..].fill(0);
            return self.0.send_to(&request, dest);
        }
        self.0.send_to(bytes, dest)
    }

    fn recv_from(&mut self, buf: &mut [u8]) -> std::io::Result<Option<(usize, std::net::SocketAddr)>> {
        self.0.recv_from(buf)
    }

    fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
        self.0.local_addr()
    }
}

#[test]
fn custom_screen_over_a_sealed_link_excludes_spectators_and_exempts_old_clients() {
    use regia_net::{CryptoMode, handshake::PeerRole};
    let net = LoopbackNet::new();
    let addr = ([127, 0, 0, 1], 4322).into();
    let mut server = NetServer::<Game, _>::new(
        net.bind(addr).expect("host"),
        ServerConfig {
            max_spectators: 1,
            crypto: CryptoMode::Required,
            ..Default::default()
        },
    );
    let socket = || net.bind(([127, 0, 0, 1], 0).into()).expect("socket");
    let config = || ClientConfig {
        crypto: CryptoMode::Required,
        ..Default::default()
    };
    let mut client = NetClient::<Game, _>::connect(socket(), addr, config(), &()).expect("new");
    let mut old = NetClient::<Game, _>::connect(OldRequest(socket()), addr, config(), &()).expect("old");
    let mut spectator = NetClient::<Game, _>::connect(
        socket(),
        addr,
        ClientConfig {
            role: PeerRole::Spectator,
            ..config()
        },
        &(),
    )
    .expect("spectator");
    for ms in (0..1000).step_by(10) {
        client.update(ms);
        old.update(ms);
        spectator.update(ms);
        server.update(ms);
    }
    let current = NetPlayerId {
        peer: client.peer_id().expect("connected"),
        local: 0,
    };
    assert!(spectator.peer_id().is_some());
    let legacy = old.peer_id().expect("legacy");
    client.presentation_ready(1).expect("early callback");
    let gate = server.presentation_gate();
    assert_eq!(gate.poll(), PresentationBarrier::Waiting(vec![current]));
    assert_eq!(gate.status().seats.len(), 2);
    assert!(
        gate.status()
            .seats
            .iter()
            .any(|s| s.peer == legacy && s.legacy && s.ready)
    );
    for ms in (1000..1500).step_by(10) {
        server.update(ms);
        client.update(ms);
        old.update(ms);
        spectator.update(ms);
    }
    assert_eq!(gate.poll(), PresentationBarrier::Ready);
    server.begin_presentation_level(2);
    gate.set_timeout_ms(50);
    server.update(1549);
    assert_eq!(gate.poll(), PresentationBarrier::TimedOut(vec![current]));

    // Both callbacks can run between network updates. The delayed callback from the
    // expired load must not replace the one matching the server's next invitation.
    server.begin_presentation_level(3);
    gate.set_timeout_ms(1_000);
    client.presentation_ready(3).expect("current");
    client.presentation_ready(2).expect("stale");
    assert_eq!(gate.poll(), PresentationBarrier::Waiting(vec![current]));
    for ms in (1550..1900).step_by(10) {
        server.update(ms);
        client.update(ms);
        old.update(ms);
        spectator.update(ms);
    }
    assert_eq!(gate.poll(), PresentationBarrier::Ready);
}

#[test]
fn four_game_owned_clients_retry_a_lost_report_without_repeating_the_callback() {
    use regia_net::ConditionerConfig;
    let net = LoopbackNet::new();
    let addr = ([127, 0, 0, 1], 4323).into();
    let mut server = NetServer::<Game, _>::new(net.bind(addr).expect("host"), ServerConfig::default());
    let mut clients = std::array::from_fn::<_, 4, _>(|i| {
        NetClient::<Game, _>::connect(
            net.bind(([127, 0, 0, 1], 0).into()).expect("socket"),
            addr,
            ClientConfig {
                name: format!("player {i}"),
                ..Default::default()
            },
            &(),
        )
        .expect("connect")
    });
    for ms in (0..500).step_by(10) {
        for client in &mut clients {
            client.update(ms);
        }
        server.update(ms);
    }
    let gate = server.presentation_gate();
    let slow = NetPlayerId {
        peer: clients[3].peer_id().expect("connected"),
        local: 0,
    };
    assert_eq!(gate.status().seats.len(), 4);
    for client in &mut clients[..3] {
        client.presentation_ready(1).expect("visible");
    }
    for ms in (500..3500).step_by(10) {
        for client in &mut clients {
            client.update(ms);
        }
        server.update(ms);
        assert!(matches!(gate.poll(), PresentationBarrier::Waiting(_)));
    }
    assert_eq!(gate.poll(), PresentationBarrier::Waiting(vec![slow]));
    clients[3].set_conditioner(ConditionerConfig {
        enabled: true,
        loss: 1.0,
        ..Default::default()
    });
    clients[3].presentation_ready(1).expect("one callback");
    for ms in (3500..3700).step_by(10) {
        for client in &mut clients {
            client.update(ms);
        }
        server.update(ms);
    }
    assert!(clients[3].conditioner().stats().dropped > 0);
    assert_eq!(gate.poll(), PresentationBarrier::Waiting(vec![slow]));
    clients[3].set_conditioner(ConditionerConfig::default());
    for ms in (3700..5700).step_by(10) {
        for client in &mut clients {
            client.update(ms);
        }
        server.update(ms);
    }
    assert_eq!(gate.poll(), PresentationBarrier::Ready);
}
