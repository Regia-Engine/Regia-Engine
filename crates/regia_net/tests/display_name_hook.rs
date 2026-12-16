// SPDX-License-Identifier: MPL-2.0
//! `NetServer::set_display_name_check` (ADR-14494): the hook sees the joining player's name after
//! `NetGame::validate_join` and refuses a name it rejects with `invalid_join` and its own text; a
//! server without the hook admits the same name. In-memory loopback, a step counter for time.

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use common::{Duel, Team};
use regia_app::App;
use regia_net::bridge::NetFrame;
use regia_net::link::{LinkClock, LinkOptions, NetLinkPlugin};
use regia_net::model::NetMode;
use regia_net::prelude::*;
use regia_net::{LoopbackSocket, NetLink, NetPlugin};

type Server = NetServer<Duel, LoopbackSocket>;
type Client = NetClient<Duel, LoopbackSocket>;

const STEP_MS: u64 = 10;

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn server(net: &LoopbackNet) -> Server {
    NetServer::with_secret(
        net.bind(addr(7777)).expect("bind server"),
        ServerConfig::default(),
        [7; 32],
    )
}

fn client(net: &LoopbackNet, name: &str, team: u8) -> Client {
    let config = ClientConfig {
        name: name.into(),
        ..ClientConfig::default()
    };
    NetClient::connect(
        net.bind(addr(0)).expect("bind client"),
        addr(7777),
        config,
        &Team(team),
    )
    .expect("join fits")
}

/// Steps the server and the clients 100 times (1 s of test clock).
fn settle(server: &mut Server, clients: &mut [&mut Client]) {
    let mut now = 0;
    for _ in 0..100 {
        now += STEP_MS;
        for c in clients.iter_mut() {
            c.update(now);
        }
        server.update(now);
    }
}

fn denied(c: &Client) -> Option<(DenyReason, String)> {
    match c.state() {
        ClientState::Ended(ClientEnd::Denied { reason, detail }) => Some((*reason, detail.clone())),
        _ => None,
    }
}

/// Refuses names that contain `admin` in any case.
fn no_admin(name: &str) -> Result<(), String> {
    if name.to_lowercase().contains("admin") {
        Err("name_not_allowed".into())
    } else {
        Ok(())
    }
}

#[test]
fn a_display_name_hook_refuses_a_join_whose_name_it_rejects() {
    let net = LoopbackNet::new();
    let mut s = server(&net);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    s.set_display_name_check(move |name| {
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name.to_owned());
        no_admin(name)
    });
    let mut refused = client(&net, "The Admin", 0);
    let mut admitted = client(&net, "Rook", 1);
    settle(&mut s, &mut [&mut refused, &mut admitted]);

    assert_eq!(
        denied(&refused),
        Some((DenyReason::InvalidJoin, "name_not_allowed".to_owned()))
    );
    assert!(admitted.is_connected(), "{:?}", admitted.state());
    assert_eq!(s.session().len(), 1);
    let seen = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    assert!(seen.iter().any(|n| n == "The Admin"), "{seen:?}");
    assert!(seen.iter().any(|n| n == "Rook"), "{seen:?}");
}

#[test]
fn without_the_hook_the_same_name_is_admitted() {
    let net = LoopbackNet::new();
    let mut s = server(&net);
    let mut c = client(&net, "The Admin", 0);
    settle(&mut s, &mut [&mut c]);
    assert!(c.is_connected(), "{:?}", c.state());
    assert_eq!(s.session().len(), 1);
}

#[test]
fn validate_join_runs_before_the_hook_and_clearing_it_admits_again() {
    let net = LoopbackNet::new();
    let mut s = server(&net);
    let calls = Arc::new(Mutex::new(0_u32));
    let count = Arc::clone(&calls);
    s.set_display_name_check(move |name| {
        *count.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        no_admin(name)
    });
    // Team 7 fails the test game's `validate_join`: the hook is never asked.
    let mut bad_team = client(&net, "Rook", 7);
    settle(&mut s, &mut [&mut bad_team]);
    assert_eq!(denied(&bad_team).map(|(r, _)| r), Some(DenyReason::InvalidJoin));
    assert_ne!(
        denied(&bad_team).map(|(_, d)| d),
        Some("name_not_allowed".to_owned())
    );
    assert_eq!(*calls.lock().unwrap_or_else(PoisonError::into_inner), 0);

    s.clear_display_name_check();
    let mut c = client(&net, "The Admin", 0);
    settle(&mut s, &mut [&mut c]);
    assert!(c.is_connected(), "{:?}", c.state());
}

/// A link game with no join data.
struct Linked;
impl NetGame for Linked {
    type Message = NetFrame;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "test.display_name_link";
    const PROTOCOL_VERSION: u32 = 1;
}

#[test]
fn a_hosting_link_installs_the_hook_and_an_idle_one_does_not() {
    let net = LoopbackNet::new();
    let mut app = App::new();
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.add_plugins((
        NetPlugin {
            mode: NetMode::DedicatedServer,
        },
        NetLinkPlugin,
    ));
    let mut link = app.world_mut().resource_mut::<NetLink>();
    assert!(
        !link.set_display_name_check(Arc::new(no_admin)),
        "an idle link installs nothing"
    );
    let options = LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 16_000,
        },
        ..LinkOptions::default()
    };
    link.host::<Linked>(Box::new(net.bind(addr(7845)).expect("bind")), &options)
        .expect("host");
    assert!(link.set_display_name_check(Arc::new(no_admin)));
}
