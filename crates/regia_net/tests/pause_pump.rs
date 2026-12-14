// SPDX-License-Identifier: MPL-2.0
//! The paused pump of a server-run world on the loopback hub (spec 124 § 7.3, § 7.4, § 12;
//! ADR-11572, ADR-11890): what a frozen client applies and delivers, what a frozen server keeps for
//! a dormant peer, and what the client's pause view shows of the policy.
//!
//! Time is the hub's step counter; nothing sleeps. Each test checks its own precondition (the
//! scenario really happened) before the bar.
#![cfg(feature = "ecs")]

use regia_ecs::ecs::system::RunSystemOnce;
use regia_ecs::prelude::*;
use regia_net::message::{Channel, MessageCounters, NetMessageRegistry, register_net_message};
use regia_net::pause::NetPause;
use regia_net::pause::rules::{PauseCtl, PausePolicy, PauseRight, PausedCommands, WhilePaused};
use regia_net::resume::{NetResumeState, server_peer_dormant, server_peer_resumed};
use regia_net::runtime::{Datagram, NetNode, server_add_peer};
use regia_net::testing::{FrameFate, LoopbackHub};
use regia_net::*;

/// A server-to-everyone notice on the reliable-unordered class with the default paused delivery
/// (`Hold`): applied only on a fixed step.
#[derive(Clone, Debug, PartialEq, Replicate)]
struct Notice {
    n: u32,
}
impl NetMessage for Notice {
    const DIRECTION: Direction = Direction::Broadcast;
    const CHANNEL: Channel = Channel::ReliableUnordered;
}
impl BroadcastMessage for Notice {}

/// A chat line to everyone, `Deliver`: it flows while paused.
#[derive(Clone, Debug, PartialEq, Replicate)]
struct ChatLine {
    n: u32,
}
impl NetMessage for ChatLine {
    const DIRECTION: Direction = Direction::Broadcast;
    const WHILE_PAUSED: PausedDelivery = PausedDelivery::Deliver;
}
impl BroadcastMessage for ChatLine {}

/// Client: `Notice` messages a fixed-step gameplay system read.
#[derive(Resource, Default)]
struct SeenNotices(u32);

/// The frame tag of a reliable-unordered message frame (`TAG_RUMSG`, wire 7).
const TAG_RUMSG: u8 = 9;
/// The frame tag of a `TICK` frame (wire 7).
const TAG_TICK: u8 = 1;

fn open_policy() -> PausePolicy {
    PausePolicy {
        rights: vec![PauseRight::AnyPlayer],
        ..PausePolicy::network_default()
    }
}

fn messages(world: &mut World) {
    register_net_message::<Notice>(world);
    register_net_message::<ChatLine>(world);
}

fn insert_pause(world: &mut World, policy: &PausePolicy, mode: &str) {
    if world.resource::<NetMode>().is_server() {
        world.insert_resource(NetPause::server(policy.resolve(60), policy.hash(), mode));
    } else {
        world.insert_resource(NetPause::client());
        world.init_resource::<SeenNotices>();
    }
}

fn setup_open(world: &mut World) {
    messages(world);
    insert_pause(world, &open_policy(), "open");
}

fn counters<M: NetMessage>(world: &World) -> MessageCounters {
    let registry = world.resource::<NetMessageRegistry>();
    let index = registry.index_of::<M>().expect("registered");
    registry.counters[usize::from(index)]
}

fn client_frozen(hub: &LoopbackHub, c: usize) -> bool {
    hub.clients[c].world.resource::<NetPause>().is_frozen()
}

fn server_frozen(hub: &LoopbackHub) -> bool {
    hub.server.world.resource::<NetPause>().is_frozen()
}

/// Steps until `done` (checked before each step) or `max` steps; whether `done` held.
fn run_until(hub: &mut LoopbackHub, max: usize, mut done: impl FnMut(&LoopbackHub) -> bool) -> bool {
    for _ in 0..max {
        if done(hub) {
            return true;
        }
        hub.step();
    }
    done(hub)
}

/// A hub with `clients` clients that read `Notice` in their fixed-step gameplay, run past the
/// policy's minimum running time.
fn hub(seed: u64, clients: usize, setup: fn(&mut World)) -> LoopbackHub {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, seed, setup);
    for _ in 0..clients {
        let c = hub.add_client();
        hub.clients[c]
            .gameplay
            .add_systems(|m: Res<NetMessages<Notice>>, mut seen: ResMut<SeenNotices>| {
                seen.0 += m.iter().count() as u32;
            });
    }
    // Past the policy's minimum running time (`min_running_s` 5 s = 300 ticks at 60 Hz).
    hub.run(400);
    hub
}

/// Client 0 presses Pause and the hub runs until the server is frozen.
fn pause(hub: &mut LoopbackHub) {
    hub.clients[0]
        .world
        .resource_mut::<NetPause>()
        .press(PauseCtl::Pause { name: "Ada".into() });
    assert!(run_until(hub, 200, server_frozen), "the server freezes");
}

/// ADR-11890 item 1: a `Hold` message that reaches a frozen client is not
/// applied by the paused pump (where no fixed-step system could read it and the next pump step
/// would clear it); it is delivered once, on the first fixed step after the resume.
#[test]
fn pause_pump_client_holds_hold_messages_until_resume() {
    let mut hub = hub(11, 1, setup_open);
    // Reliable-unordered message frames take 40 steps longer: the notice sent just before the
    // pause reaches the client while it is frozen.
    hub.down_filter = Some(Box::new(|d: &Datagram, _| {
        if d.bytes.first() == Some(&TAG_RUMSG) {
            FrameFate::Delay(40)
        } else {
            FrameFate::Deliver
        }
    }));
    hub.server
        .world
        .run_system_once(|mut net: NetSender| net.broadcast_session(Notice { n: 1 }))
        .expect("system runs")
        .expect("notice queued");
    pause(&mut hub);
    assert!(
        run_until(&mut hub, 200, |h| client_frozen(h, 0)),
        "the client freezes"
    );
    let mut received_frozen = false;
    for _ in 0..120 {
        let w = &hub.clients[0].world;
        if !client_frozen(&hub, 0) {
            break;
        }
        let c = counters::<Notice>(w);
        received_frozen |= c.received > 0;
        assert_eq!(c.delivered, 0, "a frozen client delivers no Hold message");
        assert_eq!(w.resource::<SeenNotices>().0, 0, "no fixed step ran while frozen");
        hub.step();
    }
    assert!(
        received_frozen,
        "precondition: the notice reached the client while it was frozen"
    );
    hub.clients[0]
        .world
        .resource_mut::<NetPause>()
        .press(PauseCtl::Resume);
    assert!(
        run_until(&mut hub, 2_000, |h| !client_frozen(h, 0) && !server_frozen(h)),
        "both ends resume"
    );
    hub.run(30);
    let w = &hub.clients[0].world;
    assert_eq!(counters::<Notice>(w).delivered, 1, "the notice is delivered once");
    assert_eq!(
        w.resource::<SeenNotices>().0,
        1,
        "a fixed-step system reads the notice after the resume"
    );
}

/// ADR-11890 item 2: the client pump applies the states up to the agreed tick
/// (the proxies settle) but its message clock (`NetNode::local_ticks`) and its applied message tick
/// (`NetNode::tick`) do not move while frozen, so a held message's wait budget is not spent by the
/// pause.
#[test]
fn pause_pump_client_tick_and_wait_clock_hold() {
    let mut hub = hub(12, 1, setup_open);
    // TICK frames (state and ordered messages) take 6 steps longer than pause frames: the client
    // freezes before the last ticks up to T arrive, and the pump applies them.
    hub.down_filter = Some(Box::new(|d: &Datagram, _| {
        if d.bytes.first() == Some(&TAG_TICK) {
            FrameFate::Delay(6)
        } else {
            FrameFate::Deliver
        }
    }));
    hub.run(20);
    pause(&mut hub);
    assert!(
        run_until(&mut hub, 200, |h| client_frozen(h, 0)),
        "the client freezes"
    );
    let (tick, local) = {
        let node = hub.clients[0].world.resource::<NetNode>();
        (node.tick, node.local_ticks)
    };
    let mut settled = false;
    for _ in 0..60 {
        hub.step();
        let w = &hub.clients[0].world;
        assert!(client_frozen(&hub, 0), "the pause holds");
        let node = w.resource::<NetNode>();
        assert_eq!(
            node.local_ticks, local,
            "the message wait clock holds while frozen"
        );
        assert_eq!(node.tick, tick, "NetNode::tick never moves while frozen");
        settled |= w.resource::<NetPause>().view().settled;
    }
    assert!(settled, "the pump applied the states up to T: the client settled");
    hub.clients[0]
        .world
        .resource_mut::<NetPause>()
        .press(PauseCtl::Resume);
    assert!(
        run_until(&mut hub, 2_000, |h| !client_frozen(h, 0) && !server_frozen(h)),
        "both ends resume"
    );
    hub.run(30);
    let node = hub.clients[0].world.resource::<NetNode>();
    assert!(node.tick > tick, "the applied tick moves again after the resume");
    assert!(
        node.local_ticks > local,
        "the wait clock runs again after the resume"
    );
}

/// A peer that is not a client of the hub, held dormant by the server.
const DORMANT: PeerId = PeerId(9);

/// ADR-11890 item 3: `Deliver` messages a frozen server addresses to a dormant
/// peer are held under the same bound as a running server's (`MAX_RELIABLE_QUEUE`, the oldest
/// make room, counted), never piled past it.
#[test]
fn pause_pump_dormant_peer_outbox_stays_bounded() {
    let mut hub = hub(13, 1, setup_open);
    server_add_peer(&mut hub.server.world, DORMANT);
    hub.run(2);
    assert!(
        server_peer_dormant(&mut hub.server.world, DORMANT),
        "the peer goes dormant"
    );
    pause(&mut hub);
    let sent_per_step = 1_000_u32;
    let steps = 6_u32;
    for step in 0..steps {
        assert!(server_frozen(&hub), "the pause holds");
        hub.server
            .world
            .run_system_once(move |mut net: NetSender| {
                for n in 0..sent_per_step {
                    net.broadcast_session(ChatLine {
                        n: step * sent_per_step + n,
                    })
                    .expect("chat queued");
                }
            })
            .expect("system runs");
        hub.step();
    }
    let total = u64::from(sent_per_step * steps);
    assert!(
        total > regia_net::message::MAX_RELIABLE_QUEUE as u64,
        "precondition: past the bound"
    );
    // The peer comes back while the world is still frozen.
    assert!(server_peer_resumed(&mut hub.server.world, DORMANT, 600_000));
    let st = hub.server.world.resource::<NetResumeState>();
    assert!(
        st.messages_kept <= regia_net::message::MAX_RELIABLE_QUEUE as u64,
        "kept {} of {total}: at most MAX_RELIABLE_QUEUE",
        st.messages_kept
    );
    assert_eq!(
        st.messages_kept + st.messages_overflowed,
        total,
        "every chat line is either kept or counted as overflowed"
    );
}

fn queue_policy() -> PausePolicy {
    PausePolicy {
        while_paused: WhilePaused {
            commands: PausedCommands::Queue,
        },
        ..open_policy()
    }
}

fn setup_queue(world: &mut World) {
    messages(world);
    insert_pause(world, &queue_policy(), "queue");
}

/// ADR-11890 item 5: a client reports the paused-command handling of the policy
/// the server sent it.
#[test]
fn pause_client_paused_commands_follow_the_policy() {
    let mut hub = hub(14, 1, setup_queue);
    hub.run(10);
    let p = hub.clients[0].world.resource::<NetPause>();
    assert!(
        p.mirror().policy().is_some_and(|r| r.queue_commands),
        "precondition: the Queue policy reached the client"
    );
    assert_eq!(p.paused_commands(), PausedCommands::Queue);
    assert_eq!(
        hub.server.world.resource::<NetPause>().paused_commands(),
        PausedCommands::Queue
    );
}

/// A 20-character mode name (the policy default `network_default` is 16).
const LONG_MODE: &str = "ranked_capture_flag_";

fn setup_long_mode(world: &mut World) {
    messages(world);
    insert_pause(world, &open_policy(), LONG_MODE);
}

/// ADR-11890 item 6: the mode name the server shows is the one its clients get,
/// up to `MAX_MODE_BYTES` bytes (cut on a character boundary), for the constructor's name and for
/// `set_mode`.
#[test]
fn pause_mode_name_is_the_same_on_both_ends() {
    let mut hub = hub(15, 1, setup_long_mode);
    hub.run(10);
    let server = hub.server.world.resource::<NetPause>().view().mode;
    let client = hub.clients[0].world.resource::<NetPause>().view().mode;
    assert_eq!(server.as_deref(), Some(LONG_MODE));
    assert_eq!(client, server, "the client shows the server's mode name");
    // 70 bytes of two-byte characters: both ends keep the same 64 bytes.
    let long: String = "é".repeat(35);
    hub.server.world.resource_mut::<NetPause>().set_mode(&long);
    hub.run(10);
    let server = hub
        .server
        .world
        .resource::<NetPause>()
        .view()
        .mode
        .expect("server mode");
    let client = hub.clients[0]
        .world
        .resource::<NetPause>()
        .view()
        .mode
        .expect("client mode");
    assert_eq!(
        server.len(),
        regia_net::pause::MAX_MODE_BYTES,
        "cut to MAX_MODE_BYTES bytes"
    );
    assert!(
        long.starts_with(&server),
        "a prefix of the name, cut on a character boundary"
    );
    assert_eq!(client, server, "the client shows the server's mode name");
}
