// SPDX-License-Identifier: MPL-2.0
//! The multiplayer pause of a server-run world on the time harness (spec 124 § 7, ADR-11572): a
//! real `NetServer` and its clients on the impaired network, in virtual time, seeded.
//!
//! Every test prints its measured numbers (`--nocapture` shows them): the settle time of each
//! client, the inputs missing after each resume and the clock counters against a never-paused
//! reference run of the same seed.
// The time harness runs ECS worlds (feature `ecs`, on by default).
#![cfg(feature = "ecs")]

use regia_ecs::ecs::system::RunSystemOnce;
use regia_ecs::prelude::*;
use regia_net::bridge::NetFrame;
use regia_net::message::{Channel, register_net_message};
use regia_net::pause::rules::{
    ChargeTo, CountdownKind, Countdowns, PauseBudget, PauseCtl, PausePhase, PausePolicy, PauseRight,
    PauseRoles, RequestRouting, RequestTo, ResumeRights, WithoutRight,
};
use regia_net::pause::{NetPause, NetPauseEvent};
use regia_net::predict::{ClientPrediction, ServerPrediction};
use regia_net::replication::{NetPredicted, register_replicated};
use regia_net::runtime::NetNode;
use regia_net::*;
use regia_net_soak::impair::LinkSpec;
use regia_net_soak::profiles::Profile;
use regia_net_soak::timed::{TICK_US, TimedHub, TimedOptions};
use regia_scene::transform::Transform;

// ---- the test game (time_harness.rs's hero) ----------------------------------------------------

struct Game;
impl NetGame for Game {
    type Message = NetFrame;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "test.pause_server_world";
    const PROTOCOL_VERSION: u32 = 1;
}

#[derive(Clone, Debug, PartialEq, Default, Replicate)]
struct Pad {
    x: i8,
    jump: bool,
}

impl NetInput for Pad {
    fn on_missing(last: &Self) -> Self {
        Self {
            jump: false,
            ..last.clone()
        }
    }
}

#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Motion {
    vy: f32,
    grounded: bool,
}

type Inputs<'w, 's> = Query<'w, 's, (&'static NetPlayer, &'static InputCommand<Pad>)>;
type HeroData = (
    &'static mut Transform,
    &'static mut Motion,
    Option<&'static NetOwner>,
    Option<&'static NetRole>,
);

/// Server: the input each player's hero was stepped with, per world tick (the never-paused
/// reference is fed these, spec 124 § 7.5).
#[derive(Resource, Default)]
struct Stepped(std::collections::BTreeMap<u32, std::collections::BTreeMap<NetPlayerId, Pad>>);

/// One tick of a hero: the step both the predicted system and the reference replay run.
fn advance(x: &mut f32, y: &mut f32, m: &mut Motion, pad: &Pad) {
    *x += f32::from(pad.x) * 0.1;
    if pad.jump && m.grounded {
        m.vy = 5.0;
        m.grounded = false;
    }
    if !m.grounded {
        m.vy -= 9.8 / 60.0;
        *y += m.vy / 60.0;
        if *y <= 0.0 {
            *y = 0.0;
            m.vy = 0.0;
            m.grounded = true;
        }
    }
}

fn step_hero(
    cx: PredictionCx,
    inputs: Inputs,
    mut heroes: Query<HeroData>,
    mut stepped: Option<ResMut<Stepped>>,
) {
    for (mut t, mut m, owner, role) in &mut heroes {
        if !cx.simulates(role) {
            continue;
        }
        let player = cx.owner_player(owner);
        let pad = inputs
            .iter()
            .find(|(p, _)| Some(p.id) == player)
            .map(|(_, c)| c.value.clone())
            .unwrap_or_default();
        if let (true, Some(stepped), Some(player)) = (cx.is_server(), stepped.as_mut(), player) {
            stepped
                .0
                .entry(cx.tick().0)
                .or_default()
                .insert(player, pad.clone());
        }
        let (mut x, mut y) = (t.translation.x, t.translation.y);
        advance(&mut x, &mut y, &mut m, &pad);
        t.translation.x = x;
        t.translation.y = y;
    }
}

/// The input of each client tick: every client walks and jumps on its own pattern, so a repeated
/// (missing) input shows in the digest.
fn play(t: u32) -> Pad {
    Pad {
        x: if (t / 37).is_multiple_of(3) { -1 } else { 1 },
        jump: t.is_multiple_of(50),
    }
}

/// Client: how many times the input was sampled (one per predicted tick).
#[derive(Resource, Default)]
struct Sampled(u64);

fn feed(cp: Res<ClientPrediction>, mut sampled: ResMut<Sampled>, mut q: Query<&mut InputCommand<Pad>>) {
    sampled.0 += 1;
    let next = cp.client_tick().0 + 1;
    for mut c in &mut q {
        c.value = play(next);
    }
}

/// A server-to-everyone notice on the unordered class. It keeps the default paused delivery
/// (hold): queued while frozen, it is sent after the resume.
#[derive(Clone, Debug, PartialEq, Replicate)]
struct Notice {
    n: u32,
}
impl NetMessage for Notice {
    const DIRECTION: Direction = Direction::Broadcast;
    const CHANNEL: Channel = Channel::ReliableUnordered;
}
impl BroadcastMessage for Notice {}

/// A chat line from a client (spec 124 § 12): `Deliver`, so it flows while paused and the server
/// reads it in `Update`.
#[derive(Clone, Debug, PartialEq, Replicate)]
struct Say {
    n: u32,
}
impl NetMessage for Say {
    const DIRECTION: Direction = Direction::ToServer;
    const WHILE_PAUSED: PausedDelivery = PausedDelivery::Deliver;
}
impl ToServerMessage for Say {}

/// The server's relay of a chat line to everyone, also `Deliver`.
#[derive(Clone, Debug, PartialEq, Replicate)]
struct ChatLine {
    n: u32,
}
impl NetMessage for ChatLine {
    const DIRECTION: Direction = Direction::Broadcast;
    const WHILE_PAUSED: PausedDelivery = PausedDelivery::Deliver;
}
impl BroadcastMessage for ChatLine {}

fn game(world: &mut World) {
    register_net_message::<Notice>(world);
    register_net_message::<Say>(world);
    register_net_message::<ChatLine>(world);
    register_replicated::<Motion>(world, ReplicateOptions::default());
    add_net_input::<Pad>(world).expect("one input type");
    predict::<Transform>(world, Tolerance::position(0.01)).expect("transform");
    predict::<Motion>(world, Tolerance::Exact).expect("motion");
    add_predicted_systems(world, step_hero);
}

fn notice_counters(world: &World) -> regia_net::message::MessageCounters {
    let registry = world.resource::<regia_net::message::NetMessageRegistry>();
    let index = registry.index_of::<Notice>().expect("Notice is registered");
    registry.counters[usize::from(index)]
}

fn insert_pause(world: &mut World, policy: &PausePolicy, mode: &str) {
    if world.resource::<NetMode>().is_server() {
        world.insert_resource(NetPause::server(policy.resolve(60), policy.hash(), mode));
    } else {
        world.insert_resource(NetPause::client());
    }
}

/// Any seated player pauses and resumes (a dedicated server has no host seat).
fn open_policy() -> PausePolicy {
    PausePolicy {
        rights: vec![PauseRight::AnyPlayer],
        ..PausePolicy::network_default()
    }
}

fn setup_open(world: &mut World) {
    game(world);
    insert_pause(world, &open_policy(), "open");
}

/// Spec 124 § 5.4: the commander pauses; anyone else asks the commander, who is charged.
fn partner_policy() -> PausePolicy {
    let ask = WithoutRight::Request(RequestRouting {
        to: RequestTo::Holders,
        expires_after_s: 15.0,
        charge: ChargeTo::Approver,
    });
    PausePolicy {
        enabled: true,
        rights: vec![PauseRight::Host, PauseRight::Role("commander".into())],
        without_right: ask.clone(),
        budget: PauseBudget {
            max_pauses: Some(3),
            max_total_s: Some(600.0),
            exempt: Vec::new(),
            fresh_for_new_occupant: true,
        },
        resume: ResumeRights {
            pauser: true,
            host: true,
            admins: true,
            holders: false,
            anyone_after_s: None,
            without_right: ask,
        },
        countdown: Countdowns {
            resume_s: 3.0,
            timeout_s: 10.0,
            interruptible: true,
        },
        auto_resume_after_s: None,
        orphan_resume_after_s: 60.0,
        ..PausePolicy::network_default()
    }
}

fn setup_partner(world: &mut World) {
    game(world);
    insert_pause(world, &partner_policy(), "strategy");
}

// ---- the hub -----------------------------------------------------------------------------------

struct Session {
    hub: TimedHub,
    heroes: Vec<Entity>,
    /// `(server tick about to step, digest of the world after the previous tick)`, one per
    /// world tick the server stepped.
    digests: Vec<(u32, u64)>,
}

fn link(profile: &str, client: usize) -> LinkSpec {
    Profile::named(profile)
        .unwrap_or_else(|| panic!("profile {profile}"))
        .client_link(client, 600_000)
}

fn session(seed: u64, profile: &str, clients: usize, setup: fn(&mut World)) -> Session {
    session_links(seed, (0..clients).map(|c| link(profile, c)).collect(), setup)
}

fn session_links(seed: u64, links: Vec<LinkSpec>, setup: fn(&mut World)) -> Session {
    let options = TimedOptions {
        seed,
        ..TimedOptions::default()
    };
    let mut hub = TimedHub::new::<Game>(options, setup).expect("server");
    hub.server().world.init_resource::<Stepped>();
    for l in links {
        let c = hub.add_client::<Game>(l).expect("client");
        hub.client(c).world.init_resource::<Sampled>();
        hub.client(c).gameplay.add_systems(feed);
    }
    let n = hub.client_count();
    assert!(
        hub.run_until(10_000, |h| (0..n).all(|c| h.client_peer(c).is_some())),
        "every client connects"
    );
    let heroes = (0..n)
        .map(|c| {
            let peer = hub.client_peer(c).expect("peer");
            hub.server()
                .world
                .spawn((
                    Replicated {
                        transform: TransformReplication::PositionOnly,
                        ..Replicated::default()
                    },
                    Transform::default(),
                    Motion {
                        vy: 0.0,
                        grounded: true,
                    },
                    NetPredicted,
                    NetOwner(peer),
                ))
                .id()
        })
        .collect();
    let mut s = Session {
        hub,
        heroes,
        digests: Vec::new(),
    };
    // Two seconds for the predictions to start and the clocks to settle.
    s.run_ms(2_000);
    s
}

/// A hero's state as the reference replay holds it: `(x, y, motion)`.
type HeroState = (f32, f32, Motion);

fn hero_state(world: &World, e: Entity) -> HeroState {
    let t = world
        .get::<Transform>(e)
        .map(|t| t.translation)
        .unwrap_or_default();
    let m = world.get::<Motion>(e).cloned().unwrap_or_default();
    (t.x, t.y, m)
}

fn state_bits((x, y, m): &HeroState) -> [u32; 4] {
    [x.to_bits(), y.to_bits(), m.vy.to_bits(), u32::from(m.grounded)]
}

fn hero_bits(world: &World, e: Entity) -> [u32; 4] {
    state_bits(&hero_state(world, e))
}

fn digest_of(states: &[HeroState]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for s in states {
        for w in state_bits(s) {
            for b in w.to_le_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    h
}

fn digest(world: &World, heroes: &[Entity]) -> u64 {
    let states: Vec<HeroState> = heroes.iter().map(|e| hero_state(world, *e)).collect();
    digest_of(&states)
}

impl Session {
    /// One hub update; records the digest when the server stepped a world tick.
    fn step(&mut self) {
        let before = self.hub.server_tick();
        self.hub.step();
        let after = self.hub.server_tick();
        if after != before {
            let d = digest(self.hub.server_world(), &self.heroes);
            self.digests.push((after, d));
        }
    }

    fn run_ms(&mut self, ms: u64) {
        let end = self.hub.now_us() + ms * 1000;
        while self.hub.now_us() < end {
            self.step();
        }
    }

    fn run_until(&mut self, limit_ms: u64, mut done: impl FnMut(&mut Self) -> bool) -> bool {
        let end = self.hub.now_us() + limit_ms * 1000;
        while !done(self) {
            if self.hub.now_us() > end {
                return false;
            }
            self.step();
        }
        true
    }

    fn run_to_tick(&mut self, tick: u32) {
        assert!(
            self.run_until(600_000, |s| s.hub.server_tick() >= tick),
            "the server reaches tick {tick}"
        );
    }

    fn server_pause(&mut self) -> Mut<'_, NetPause> {
        self.hub.server().world.resource_mut::<NetPause>()
    }

    fn client_pause(&mut self, c: usize) -> Mut<'_, NetPause> {
        self.hub.client(c).world.resource_mut::<NetPause>()
    }

    /// The server broadcasts one `Notice`.
    fn broadcast_notice(&mut self, n: u32) {
        self.hub
            .server()
            .world
            .run_system_once(move |mut net: NetSender| net.broadcast_session(Notice { n }))
            .expect("system runs")
            .expect("notice queued");
    }

    /// `Notice` messages the server handed to the transport.
    fn notices_sent(&self) -> u64 {
        notice_counters(self.hub.server_world()).sent
    }

    /// `Notice` messages client `c` delivered.
    fn notices_delivered(&self, c: usize) -> u64 {
        notice_counters(self.hub.client_world(c)).delivered
    }

    /// Client `c` says chat line `n`.
    fn say(&mut self, c: usize, n: u32) {
        self.hub
            .client(c)
            .world
            .run_system_once(move |mut net: NetSender| net.send_session_to_server(Say { n }))
            .expect("system runs")
            .expect("chat line queued");
    }

    /// The chat lines the server reads now, as an `Update` system would (`NetMessages<Say>`).
    fn server_heard(&self) -> Vec<(PeerId, u32)> {
        self.hub
            .server_world()
            .get_resource::<NetMessages<Say>>()
            .map(|q| q.iter().map(|r| (r.from, r.msg.n)).collect())
            .unwrap_or_default()
    }

    /// The server relays chat line `n` to everyone.
    fn relay(&mut self, n: u32) {
        self.hub
            .server()
            .world
            .run_system_once(move |mut net: NetSender| net.broadcast_session(ChatLine { n }))
            .expect("system runs")
            .expect("relay queued");
    }

    /// The relayed chat lines client `c` reads now (`NetMessages<ChatLine>`).
    fn client_heard(&self, c: usize) -> Vec<u32> {
        self.hub
            .client_world(c)
            .get_resource::<NetMessages<ChatLine>>()
            .map(|q| q.iter().map(|r| r.msg.n).collect())
            .unwrap_or_default()
    }

    fn server_frozen(&self) -> bool {
        self.hub.server_world().resource::<NetPause>().is_frozen()
    }

    fn client_frozen(&self, c: usize) -> bool {
        self.hub.client_world(c).resource::<NetPause>().is_frozen()
    }

    fn client_tick(&self, c: usize) -> u32 {
        self.hub
            .client_world(c)
            .get_resource::<ClientPrediction>()
            .map_or(0, |cp| cp.client_tick().0)
    }

    fn player(&self, c: usize) -> NetPlayerId {
        NetPlayerId {
            peer: self.hub.client_peer(c).expect("peer"),
            local: 0,
        }
    }

    /// The server's input counters of client `c`: (newest tick received, missing).
    /// How many times client `c` sampled its input.
    fn sampled(&self, c: usize) -> u64 {
        self.hub.client_world(c).resource::<Sampled>().0
    }

    fn input_stats(&self, c: usize) -> (Option<u32>, u64) {
        let player = self.player(c);
        self.hub
            .server_world()
            .get_resource::<ServerPrediction>()
            .and_then(|sp| sp.players.get(&player))
            .map_or((None, 0), |p| (p.newest_tick.map(|t| t.0), p.missing))
    }

    /// Client `c` presses Pause; runs until the server is frozen and returns the first world tick
    /// it did not step.
    fn pause_by(&mut self, c: usize, name: &str) -> u32 {
        let seq = self.client_pause(c).press(PauseCtl::Pause { name: name.into() });
        assert!(seq.is_some(), "a client sends Pause");
        assert!(
            self.run_until(5_000, |s| s.server_frozen()),
            "the server freezes within 5 s of client {c}'s press"
        );
        self.hub.server_tick()
    }

    /// Client `c` presses Resume; runs until the server is running again.
    fn resume_by(&mut self, c: usize) {
        let seq = self.client_pause(c).press(PauseCtl::Resume);
        assert!(seq.is_some(), "a client sends Resume");
        let t = self.hub.server_tick();
        assert!(
            self.run_until(10_000, |s| {
                if s.server_frozen() {
                    // No world tick is stepped during the countdown.
                    assert_eq!(s.hub.server_tick(), t, "a tick stepped during the countdown");
                    false
                } else {
                    true
                }
            }),
            "the server resumes within 10 s of client {c}'s press"
        );
        // The step that ends the countdown steps the first tick after T, and only that one.
        assert!(
            self.hub.server_tick() <= t + 1,
            "the resume stepped {} ticks at once",
            self.hub.server_tick() - t
        );
    }

    /// The sorted states of the heroes client `c` shows as proxies (every hero but its own).
    fn client_proxies(&mut self, c: usize) -> Vec<[u32; 4]> {
        let w = &mut self.hub.client(c).world;
        let mut q = w.query_filtered::<(Entity, &NetRole), With<Motion>>();
        let proxies: Vec<Entity> = q
            .iter(w)
            .filter(|(_, r)| **r == NetRole::Proxy)
            .map(|(e, _)| e)
            .collect();
        let mut v: Vec<[u32; 4]> = proxies.iter().map(|e| hero_bits(w, *e)).collect();
        v.sort_unstable();
        v
    }

    /// The sorted states of the server's heroes, without client `c`'s.
    fn server_heroes_but(&self, c: usize) -> Vec<[u32; 4]> {
        let w = self.hub.server_world();
        let mut v: Vec<[u32; 4]> = self
            .heroes
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != c)
            .map(|(_, e)| hero_bits(w, *e))
            .collect();
        v.sort_unstable();
        v
    }

    /// The heroes' states now (after world tick `server_tick - 1`).
    fn snapshot(&self) -> Vec<HeroState> {
        let w = self.hub.server_world();
        self.heroes.iter().map(|e| hero_state(w, *e)).collect()
    }

    /// The never-paused reference fed the same per-tick inputs (spec 124 § 7.5): from `from`
    /// (the heroes after world tick `start - 1`) every world tick `start .. end` is re-stepped with
    /// the inputs the server stepped it with; returns the world ticks whose digest differs from the
    /// server's, and the ticks the server never stepped.
    fn replay(&self, from: Vec<HeroState>, start: u32, end: u32) -> (Vec<u32>, Vec<u32>) {
        let stepped = &self.hub.server_world().resource::<Stepped>().0;
        let players: Vec<NetPlayerId> = (0..self.heroes.len()).map(|c| self.player(c)).collect();
        let ours: std::collections::BTreeMap<u32, u64> = self.digests.iter().copied().collect();
        let mut state = from;
        let (mut differ, mut unstepped) = (Vec::new(), Vec::new());
        for tick in start..end {
            let Some(pads) = stepped.get(&tick) else {
                unstepped.push(tick);
                continue;
            };
            for (s, p) in state.iter_mut().zip(&players) {
                let pad = pads.get(p).cloned().unwrap_or_default();
                advance(&mut s.0, &mut s.1, &mut s.2, &pad);
            }
            if let Some(d) = ours.get(&(tick + 1))
                && *d != digest_of(&state)
            {
                differ.push(tick);
            }
        }
        (differ, unstepped)
    }

    fn settle_ms(&mut self, c: usize) -> Option<u64> {
        self.client_pause(c)
            .drain_events()
            .into_iter()
            .find_map(|e| match e {
                NetPauseEvent::Settled { waited_ms, .. } => Some(waited_ms),
                _ => None,
            })
    }
}

fn percentile(v: &[u64], p: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    let mut s = v.to_vec();
    s.sort_unstable();
    let i = ((s.len() as f64 - 1.0) * p).round() as usize;
    s[i.min(s.len() - 1)]
}

// ---- server_world_pause_agreed_tick ------------------------------------------------------------

/// Spec 124 § 7.2-7.4 on one profile: the server steps no tick past the agreed tick T, no client
/// samples or sends an input while it is frozen, every proxy ends bitwise at the server's state at
/// T, and the inputs for T+1 on are stepped unchanged (the digest matches a never-paused run). A
/// `Hold` message waits for the resume; a `Deliver` chat line flows both ways while paused and is
/// read in `Update` (§ 12).
fn agreed_tick(profile: &str, seed: u64) {
    let mut s = session(seed, profile, 4, setup_open);
    let start = s.hub.server_tick();
    let from = s.snapshot();
    s.run_to_tick(start + 400);
    let t1 = s.pause_by(0, "Ada");
    let at = s.hub.server_world().resource::<NetPause>().view().at_world_tick;
    assert_eq!(
        at,
        Some(u64::from(t1 - 1)),
        "{profile}: the agreed tick is the last one stepped"
    );
    // Each client freezes once the state reaches it; from then on it neither predicts nor samples
    // input. The inputs it sent just before it froze are still in flight (one way); once they have
    // landed (1 s into the pause, past any profile's one-way delay) the server receives no newer one.
    let mut frozen_at: [Option<(u32, u64)>; 4] = [None; 4];
    let mut settles = Vec::new();
    let landed_at = s.hub.now_us() + 1_000_000;
    let mut newest_landed: Option<Vec<Option<u32>>> = None;
    let pause_end = s.hub.now_us() + 5_000_000;
    let notice_at = s.hub.now_us() + 1_000_000;
    let mut notice_queued = false;
    let notices_before = s.notices_sent();
    // A chat line (`Deliver`) flows while paused: client 0 says it 1 s in, the server reads it in
    // `Update` and relays it, and every client reads the relay, all before the resume.
    let mut said_at: Option<u64> = None;
    let mut heard_at: Option<u64> = None;
    let mut relay_read_at: [Option<u64>; 4] = [None; 4];
    let speaker = s.hub.client_peer(0).expect("client 0 is connected");
    while s.hub.now_us() < pause_end {
        s.step();
        assert_eq!(s.hub.server_tick(), t1, "{profile}: the server stepped past T");
        if !notice_queued && s.hub.now_us() >= notice_at {
            s.broadcast_notice(7);
            notice_queued = true;
            s.say(0, 9);
            said_at = Some(s.hub.now_us());
        }
        if heard_at.is_none() && s.server_heard().contains(&(speaker, 9)) {
            assert!(
                s.server_frozen(),
                "{profile}: the server read the chat line while paused"
            );
            heard_at = Some(s.hub.now_us());
            s.relay(9);
        }
        for (c, at) in relay_read_at.iter_mut().enumerate() {
            if at.is_none() && s.client_heard(c).contains(&9) {
                assert!(
                    s.client_frozen(c),
                    "{profile}: client {c} read the relay while paused"
                );
                *at = Some(s.hub.now_us());
            }
        }
        assert_eq!(
            s.notices_sent(),
            notices_before,
            "{profile}: a hold message was sent while paused"
        );
        for (c, seen) in frozen_at.iter_mut().enumerate() {
            if !s.client_frozen(c) {
                assert!(seen.is_none(), "{profile}: client {c} unfroze during the pause");
                continue;
            }
            let now = (s.client_tick(c), s.sampled(c));
            match *seen {
                None => *seen = Some(now),
                Some((tick, sampled)) => {
                    assert_eq!(now.0, tick, "{profile}: client {c} predicted while frozen");
                    assert_eq!(now.1, sampled, "{profile}: client {c} sampled input while frozen");
                }
            }
            if let Some(ms) = s.settle_ms(c) {
                settles.push(ms);
            }
        }
        if newest_landed.is_none() && s.hub.now_us() >= landed_at {
            newest_landed = Some((0..4).map(|c| s.input_stats(c).0).collect());
        }
    }
    let newest_landed = newest_landed.expect("the pause lasted past 1 s");
    for c in 0..4 {
        assert!(frozen_at[c].is_some(), "{profile}: client {c} froze");
        let settled = s.hub.client_world(c).resource::<NetPause>().view().settled;
        assert!(settled, "{profile}: client {c} settled within the limit");
        assert_eq!(
            newest_landed[c],
            s.input_stats(c).0,
            "{profile}: client {c} sent an input while paused"
        );
        assert_eq!(
            s.client_proxies(c),
            s.server_heroes_but(c),
            "{profile}: client {c}'s proxies are the server state at T"
        );
    }
    println!(
        "pause-server-world {profile}: T={} settle_ms p50={} p99={} n={}",
        t1 - 1,
        percentile(&settles, 0.5),
        percentile(&settles, 0.99),
        settles.len()
    );
    assert!(notice_queued, "{profile}: the notice was queued during the pause");
    let said_at = said_at.expect("the chat line was said during the pause");
    let heard_at = heard_at.unwrap_or_else(|| {
        panic!("{profile}: the server never read client 0's chat line (Deliver) while paused")
    });
    let relay_ms: Vec<Option<u64>> = relay_read_at
        .iter()
        .map(|at| at.map(|at| (at - said_at) / 1000))
        .collect();
    println!(
        "pause-server-world {profile}: chat while paused: server read it after {} ms, clients read \
         the relay after {relay_ms:?} ms",
        (heard_at - said_at) / 1000
    );
    for (c, at) in relay_read_at.iter().enumerate() {
        assert!(
            at.is_some(),
            "{profile}: client {c} never read the relayed chat line (Deliver) while paused"
        );
    }
    let delivered_before: Vec<u64> = (0..4).map(|c| s.notices_delivered(c)).collect();
    let missing_before: Vec<u64> = (0..4).map(|c| s.input_stats(c).1).collect();
    s.resume_by(0);
    // The inputs the server held through the pause (T+1 up to the newest that landed) are stepped
    // as received: none of those ticks is consumed with a repeat.
    let held_to: Vec<u32> = newest_landed.iter().map(|n| n.unwrap_or(0)).collect();
    let mut missing_held: [Option<u64>; 4] = [None; 4];
    let last_held = held_to.iter().copied().max().unwrap_or(0);
    assert!(
        s.run_until(60_000, |s| {
            for c in 0..4 {
                if missing_held[c].is_none() && s.hub.server_tick() > held_to[c] {
                    missing_held[c] = Some(s.input_stats(c).1 - missing_before[c]);
                }
            }
            s.hub.server_tick() > last_held
        }),
        "{profile}: the server steps the held inputs"
    );
    for c in 0..4 {
        assert!(held_to[c] >= t1, "{profile}: client {c} had inputs past T held");
        assert_eq!(
            missing_held[c],
            Some(0),
            "{profile}: client {c}: a held input for T+1..={} was consumed with a repeat",
            held_to[c]
        );
    }
    s.run_to_tick(t1 + 300);
    assert_eq!(
        s.notices_sent(),
        notices_before + 1,
        "{profile}: the held notice is sent after the resume"
    );
    for (c, before) in delivered_before.iter().enumerate() {
        assert_eq!(
            s.notices_delivered(c),
            before + 1,
            "{profile}: client {c} read the held notice after the resume"
        );
    }
    let (differ, unstepped) = s.replay(from, start, t1 + 300);
    println!(
        "pause-server-world {profile}: held inputs T+1..={held_to:?} stepped without a repeat; \
         ticks differing from the never-paused reference: {} (first {:?}), unstepped {:?}",
        differ.len(),
        differ.first(),
        unstepped
    );
    assert!(
        unstepped.is_empty(),
        "{profile}: world ticks {unstepped:?} were never stepped"
    );
    assert!(
        differ.is_empty(),
        "{profile}: world ticks {differ:?} differ from the never-paused run fed the same inputs"
    );
}

#[test]
fn server_world_pause_agreed_tick() {
    agreed_tick("good-wifi", 31);
    agreed_tick("bad-wifi", 32);
}

// ---- server_world_resume_is_invisible_to_the_sim -----------------------------------------------

fn invisible(profile: &str, seed: u64) {
    const CYCLES: u32 = 5;
    let mut s = session(seed, profile, 4, setup_open);
    // The clock counters are compared with a never-paused session of the same seed; the world
    // with a never-paused replay fed the same per-tick inputs (`Session::replay`).
    let mut reference = session(seed, profile, 4, setup_open);
    let start = s.hub.server_tick();
    let from = s.snapshot();
    let mut missing_after = Vec::new();
    let mut settles = Vec::new();
    for cycle in 0..CYCLES {
        s.run_to_tick(start + 400 + cycle * 600);
        let t1 = s.pause_by(cycle as usize % 4, "Ada");
        s.run_ms(2_000);
        for c in 0..4 {
            if let Some(ms) = s.settle_ms(c) {
                settles.push(ms);
            }
        }
        let missing_before: Vec<u64> = (0..4).map(|c| s.input_stats(c).1).collect();
        // `resume_by` checks no tick is stepped during the countdown.
        s.resume_by(cycle as usize % 4);
        s.run_to_tick(t1 + 30);
        let missing: u64 = (0..4).map(|c| s.input_stats(c).1 - missing_before[c]).sum();
        missing_after.push(missing);
    }
    let end = start + 3_000;
    s.run_to_tick(end);
    reference.run_to_tick(end);
    let mut seen = std::collections::BTreeSet::new();
    for (tick, _) in s.digests.iter().filter(|(t, _)| *t > start && *t <= end) {
        assert!(
            seen.insert(*tick),
            "{profile}: world tick {} stepped twice",
            tick - 1
        );
    }
    let (differ, unstepped) = s.replay(from, start, end);
    assert!(
        unstepped.is_empty(),
        "{profile}: world ticks {unstepped:?} were never stepped"
    );
    let ours = s.hub.reports();
    let theirs = reference.hub.reports();
    for (c, (a, b)) in ours.iter().zip(&theirs).enumerate() {
        println!("pause-server-world {profile} client {c} paused: {}", a.line());
        println!("pause-server-world {profile} client {c} reference: {}", b.line());
    }
    println!(
        "pause-server-world {profile}: missing T+1..T+30 per resume {missing_after:?}, settle_ms p50={} p99={} n={}, \
         ticks differing from the reference: {} (first {:?})",
        percentile(&settles, 0.5),
        percentile(&settles, 0.99),
        settles.len(),
        differ.len(),
        differ.first()
    );
    assert!(
        differ.is_empty(),
        "{profile}: world ticks {differ:?} differ from the never-paused run"
    );
    if profile == "good-wifi" {
        assert!(
            missing_after.iter().all(|m| *m == 0),
            "{profile}: inputs missing after a resume: {missing_after:?}"
        );
    }
    for (c, (a, b)) in ours.iter().zip(&theirs).enumerate() {
        assert_eq!(
            a.backward_steps, 0,
            "{profile}: client {c} stepped its clock back"
        );
        assert_eq!(a.resyncs, b.resyncs, "{profile}: client {c} resyncs");
        assert_eq!(a.snaps, b.snaps, "{profile}: client {c} snaps");
    }
}

#[test]
fn server_world_resume_is_invisible_to_the_sim() {
    invisible("good-wifi", 41);
    invisible("bad-wifi", 42);
}

// ---- paused_pump_keeps_the_session_alive -------------------------------------------------------

/// A 25 s pause (past the 20 s transport timeout) disconnects nobody; a client that goes silent
/// during it is still removed at `timeout_ms` after the server last heard it, within a tick.
#[test]
fn paused_pump_keeps_the_session_alive() {
    // Client 3 goes silent 2 s into the pause (its link is out both ways from then on), so the
    // 20 s timeout falls inside the 25 s pause.
    let mut links: Vec<LinkSpec> = (0..4).map(|c| link("good-wifi", c)).collect();
    let mut s = session_links(51, links.clone(), setup_open);
    let start = s.hub.server_tick();
    s.run_to_tick(start + 400);
    let _ = s.pause_by(0, "Ada");
    let silent_from_ms = s.hub.now_us() / 1000 + 2_000;
    // Restart with the outage scheduled at the same virtual instant: the run up to it is identical.
    links[3].outages = vec![(silent_from_ms, u64::MAX)];
    let mut s = session_links(51, links, setup_open);
    s.run_to_tick(start + 400);
    let t1 = s.pause_by(0, "Ada");
    let peer3 = s.hub.client_peer(3).expect("peer 3");
    let timeout_ms = regia_net::session::TimeoutPolicy::default().timeout_ms;
    // The server's own silence count of the peer (its session's last-seen stamp, published every
    // update): the last value it showed before the removal.
    let mut last_silent_ms = None;
    let mut removed = false;
    let end = s.hub.now_us() + 25_000_000;
    while s.hub.now_us() < end {
        s.step();
        assert_eq!(s.hub.server_tick(), t1, "the server stays frozen");
        if !removed {
            match server_silent_ms(&s, peer3) {
                Some(ms) if s.hub.server_world().resource::<NetNode>().has_peer(peer3) => {
                    last_silent_ms = Some(ms);
                }
                _ => removed = true,
            }
        }
    }
    for c in 0..3 {
        let r = s.hub.report(c);
        assert_eq!(
            r.disconnects,
            0,
            "client {c} disconnected during a 25 s pause: {}",
            r.line()
        );
        assert!(
            s.hub
                .server_world()
                .resource::<NetNode>()
                .has_peer(s.hub.client_peer(c).expect("peer")),
            "the server still has client {c}"
        );
    }
    assert!(removed, "the silent client is removed");
    let silent = last_silent_ms.expect("the server reported the peer before removing it") as f64;
    let tick_ms = TICK_US as f64 / 1000.0;
    println!(
        "pause-server-world keepalive: silent client removed in the update after the server counted \
         {silent} ms of silence (timeout {timeout_ms} ms, one tick {tick_ms:.3} ms)"
    );
    // Removed in the first update the silence reached the timeout: the update before it showed
    // less than the timeout, and no more than one tick less. The session clock counts whole
    // milliseconds, so one 16.667 ms tick advances it by 16 or 17 ms: one tick on that clock is
    // the tick rounded up.
    let tick_on_ms_clock = tick_ms.ceil();
    assert!(
        silent < timeout_ms as f64 && timeout_ms as f64 - silent <= tick_on_ms_clock,
        "the silent client is removed at timeout_ms ± 1 tick: last silence {silent} ms"
    );
    s.resume_by(0);
}

/// The server's `silent_ms` of `peer` in its endpoint report (`None` once it is not listed).
fn server_silent_ms(s: &Session, peer: PeerId) -> Option<u64> {
    let world = s.hub.server_world();
    let label = world.get_resource::<NetLink>()?.label().to_owned();
    let label = if label.is_empty() {
        "server".to_owned()
    } else {
        label
    };
    world
        .get_resource::<NetAgentState>()?
        .reports()
        .get(&label)?
        .peers
        .iter()
        .find(|p| p.id == peer.0)
        .map(|p| p.silent_ms)
}

// ---- partner_policy_end_to_end --------------------------------------------------------------------

/// Spec 124 § 5.4 over the real transport: seat 1 is the commander; seat 0's press is a request to
/// it, which it accepts and is charged for; its 600 s budget runs out into the 10 s timeout
/// countdown, and every step reads through `NetPause::view()` on a client.
#[test]
fn partner_policy_end_to_end() {
    let mut s = session(61, "good-wifi", 3, setup_partner);
    let seat = |s: &Session, c: usize| {
        let peer = s.hub.client_peer(c).expect("peer");
        s.hub
            .server_world()
            .resource::<NetPause>()
            .authority()
            .and_then(|a| a.seat_of(peer))
            .expect("seated")
    };
    let commander = seat(&s, 1);
    let asker = seat(&s, 0);
    let mut roles = PauseRoles::default();
    roles.roles.insert(commander, vec!["commander".into()]);
    s.server_pause().set_roles(roles);
    assert!(
        s.run_until(5_000, |s| s
            .hub
            .client_world(1)
            .resource::<NetPause>()
            .mirror()
            .roles()
            .is_some_and(|r| r.roles.iter().any(|(seat, _)| *seat == commander))),
        "the role summary reaches the clients"
    );
    let start = s.hub.server_tick();
    s.run_to_tick(start + 400);
    // Seat 0 has no right: its press is a request to the commander.
    s.client_pause(0).press(PauseCtl::Pause { name: "Ada".into() });
    assert!(
        s.run_until(5_000, |s| !s
            .hub
            .client_world(1)
            .resource::<NetPause>()
            .view()
            .requests
            .is_empty()),
        "the commander sees the request"
    );
    let view = s.hub.client_world(1).resource::<NetPause>().view();
    assert!(!s.server_frozen(), "a request does not pause");
    let req = view.requests[0].clone();
    assert_eq!(req.from, asker);
    assert_eq!(req.recipients, vec![commander]);
    s.client_pause(1).press(PauseCtl::Answer {
        id: req.id,
        accept: true,
    });
    assert!(
        s.run_until(5_000, |s| s.server_frozen()),
        "the accepted request pauses"
    );
    assert!(
        s.run_until(5_000, |s| s
            .hub
            .client_world(2)
            .resource::<NetPause>()
            .view()
            .frozen),
        "a bystander client freezes"
    );
    let view = s.hub.client_world(2).resource::<NetPause>().view();
    let charged = match &view.phase {
        Some(PausePhase::Paused { pause }) => pause.charged,
        other => panic!("paused, not {other:?}"),
    };
    assert_eq!(charged, Some(commander), "the pause is charged to the approver");
    let row = |v: &regia_net::pause::NetPauseView, seat: u16| {
        v.rows.iter().find(|r| r.seat == seat).map(|r| r.pauses)
    };
    assert_eq!(row(&view, commander), Some(1));
    assert_eq!(row(&view, asker).unwrap_or(0), 0, "the requester is not charged");
    // The commander's 600 s run out: the 10 s timeout countdown starts, then the match runs.
    assert!(
        s.run_until(620_000, |s| matches!(
            s.hub.client_world(2).resource::<NetPause>().view().countdown,
            Some((CountdownKind::BudgetTimeout, _))
        )),
        "the budget times out into its countdown"
    );
    let view = s.hub.client_world(2).resource::<NetPause>().view();
    let (_, left) = view.countdown.expect("countdown");
    assert!(
        (590..=600).contains(&left),
        "a 10 s countdown, {left} control ticks left on the client"
    );
    let row_ticks = view
        .rows
        .iter()
        .find(|r| r.seat == commander)
        .map(|r| r.paused_ticks);
    println!(
        "pause-server-world partner: budget timeout seen with {left} ticks left, charged ticks {row_ticks:?}"
    );
    assert!(
        s.run_until(15_000, |s| !s.server_frozen()),
        "the match resumes after the countdown"
    );
    assert!(
        s.run_until(5_000, |s| !s
            .hub
            .client_world(2)
            .resource::<NetPause>()
            .view()
            .frozen),
        "the client resumes"
    );
}
