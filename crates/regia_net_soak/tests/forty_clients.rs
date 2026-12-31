// SPDX-License-Identifier: MPL-2.0
//! Forty-client dedicated replication profile and its virtual-time acceptance bars (ADR-16165).
#![cfg(feature = "ecs")]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use regia_core::memory::{self, TaggingAllocator};
use regia_ecs::prelude::*;
use regia_net::bridge::NetFrame;
use regia_net::predict::ClientPrediction;
use regia_net::profile::{NetProfile, NetProfiles, RelevanceShape};
use regia_net::replication::{NetPredicted, register_replicated};
use regia_net::runtime::NetNode;
use regia_net::server_host::{
    CliOverrides, GamePort, HostGame, HostTransport, ServerHost, ServerHostLink, TestClock,
};
use regia_net::session::NetSession;
use regia_net::*;
use regia_net_soak::impair::{Direction as ImpairDirection, DropCause, LinkSpec};
use regia_net_soak::report::Bar;
use regia_net_soak::timed::{
    CLIENTS_HEAP, SERVER_HEAP, Spread, TICK_US, TIMED_SERVER_ADDR, TimeReport, TimedHub, TimedOptions,
};
use regia_scene::transform::Transform;
use serde::Serialize;

// Share the scratch helper without linking the rendering test crate.
#[path = "../../regia_test_utils/src/temp.rs"]
pub mod temp;

// The engine's leak-soak allocator (ADR-539): a run reads the process's live heap bytes from its
// ledger, which RSS cannot give (the C allocator keeps freed pages resident).
#[global_allocator]
static ALLOC: TaggingAllocator = TaggingAllocator::system();

/// Held by every test of this binary: the soak rows read process-wide heap bytes, so no other test
/// may allocate beside them.
static ALONE: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The process's live heap bytes from the tagging allocator's ledger.
fn live_heap_bytes() -> i64 {
    let bytes = memory::live_heap_bytes().expect("the tagging allocator is installed and counting");
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

struct Game;
impl NetGame for Game {
    type Message = NetFrame;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.soak.forty";
    const PROTOCOL_VERSION: u32 = 1;
}

fn empty_setup(_: &mut World) {}

#[test]
fn fresh_rejoin_reuses_a_slot_without_retaining_the_old_world() {
    let _alone = alone();
    let mut hub = TimedHub::with_max_peers::<Game>(TimedOptions::default(), empty_setup, 40).expect("host");
    let c = hub.add_client::<Game>(LinkSpec::default()).expect("client");
    assert!(hub.run_until(5_000, |h| h.client_peer(c).is_some()));
    let old = hub.client_peer(c).expect("old peer");
    #[derive(Resource)]
    struct OldWorld;
    hub.client(c).world.insert_resource(OldWorld);
    assert!(
        hub.rejoin_client::<Game>(c).is_err(),
        "a live link is not replaced"
    );
    assert!(
        hub.rejoin_client::<Game>(100).is_err(),
        "invalid slot returns an error"
    );
    assert_eq!(hub.client_peer(c), Some(old));
    hub.client(c).world.resource_mut::<NetLink>().close();
    hub.run_ms(1_000);
    hub.rejoin_client::<Game>(c).expect("fresh rejoin");
    assert!(hub.run_until(5_000, |h| h.client_peer(c).is_some()));
    assert_ne!(hub.client_peer(c), Some(old));
    assert_eq!(hub.client_count(), 1);
    assert!(!hub.client_world(c).contains_resource::<OldWorld>());
}

/// ADR-11160 (1) on the ECS prediction path: a predicting client behind a 64 kbit/s uplink sends
/// its input frame (with the state acknowledgment) every second tick, so its uplink stays under
/// the link's rate and its 2,000-byte queue does not stand full; a clean client keeps one frame
/// per tick. With a frame every tick the thin client offered about 8.4 kB/s of wire into 8 kB/s,
/// its queue stood near 240 ms and the server's downlink controller cut it to a few kB/s.
#[test]
fn a_thin_uplink_predicting_client_sends_inputs_every_second_tick() {
    let _alone = alone();
    let mut hub = TimedHub::with_max_peers::<Game>(
        TimedOptions {
            seed: 0x7417,
            ..TimedOptions::default()
        },
        setup,
        4,
    )
    .expect("timed host");
    hub.server().gameplay.add_systems(authoritative);
    for id in 0..BODIES {
        hub.server().world.spawn((
            Replicated {
                transform: TransformReplication::PositionOnly,
                ..Replicated::default()
            },
            Transform::default(),
            Body {
                id,
                kind: (id % 2) as u8,
                ..Body::default()
            },
        ));
    }
    let thin = hub.add_client::<Game>(Row::Thin.link(0)).expect("thin client");
    let clean = hub.add_client::<Game>(Row::Thin.link(5)).expect("clean client");
    for i in [thin, clean] {
        hub.client(i).gameplay.add_systems(feed);
    }
    assert!(hub.run_until(5_000, |h| h.client_peer(thin).is_some()
        && h.client_peer(clean).is_some()));
    for i in [thin, clean] {
        let peer = hub.client_peer(i).expect("peer");
        hub.server().world.spawn((
            Replicated::default(),
            Drive { id: i as u32, x: 0 },
            NetPredicted,
            NetOwner(peer),
        ));
    }
    hub.run_ms(30_000);
    let interval = |hub: &TimedHub, i: usize| {
        hub.client_input_timing(i)
            .expect("connected")
            .input_send_interval
            .max(1)
    };
    assert_eq!(interval(&hub, thin), 2, "the thin uplink sends every second tick");
    assert_eq!(interval(&hub, clean), 1, "a clean uplink sends every tick");
    let stats = hub.net().stats(hub.client_endpoint(thin));
    let seconds = (hub.now_us() / 1_000_000) as usize;
    // The settled half of the run: the connect and the first state are behind it.
    let rates = wire_rates(
        &stats.up_offered_per_s,
        &stats.up_offered_datagrams_per_s,
        seconds,
    );
    let up = Spread::of(&rates[rates.len() / 2..]);
    let link_bytes_per_s = Row::Thin.link(0).up.bandwidth_bps as f64 / 8.0;
    assert!(
        up.p50 < 0.95 * link_bytes_per_s,
        "thin uplink wire p50 {:.0} B/s against a {link_bytes_per_s:.0} B/s link",
        up.p50
    );
    let report = hub.report(thin);
    assert_eq!(
        report.corrections,
        0,
        "thin client corrections: {}",
        report.line()
    );
}

/// Spec 73 § 5.2 at the thin-uplink cadence: a frame leaves every second tick and carries the
/// held tick's command too, one tick closer to its deadline than the frame's newest command, which
/// is the one the server's margin measures. Once the clocks settle, no command of five thin
/// clients reaches the server after its tick.
#[test]
fn thin_uplink_commands_arrive_before_their_tick() {
    const THIN: usize = 5;
    let _alone = alone();
    let mut hub = TimedHub::with_max_peers::<Game>(
        TimedOptions {
            seed: 0x7419,
            ..TimedOptions::default()
        },
        setup,
        THIN,
    )
    .expect("timed host");
    hub.server().gameplay.add_systems(authoritative);
    for id in 0..BODIES {
        hub.server().world.spawn((
            Replicated {
                transform: TransformReplication::PositionOnly,
                ..Replicated::default()
            },
            Transform::default(),
            Body {
                id,
                kind: (id % 2) as u8,
                ..Body::default()
            },
        ));
    }
    for i in 0..THIN {
        hub.add_client::<Game>(Row::Thin.link(i)).expect("thin client");
        hub.client(i).gameplay.add_systems(feed);
    }
    assert!(hub.run_until(5_000, |h| (0..THIN).all(|i| h.client_peer(i).is_some())));
    for i in 0..THIN {
        let peer = hub.client_peer(i).expect("peer");
        hub.server().world.spawn((
            Replicated::default(),
            Drive { id: i as u32, x: 0 },
            NetPredicted,
            NetOwner(peer),
        ));
    }
    // The connect's first probe train and the clock start are behind 10 s; the next rate
    // refresh train leaves about a minute into the connection.
    hub.run_ms(10_000);
    let behind = |hub: &TimedHub| -> Vec<u64> {
        (0..THIN)
            .map(|i| {
                let r = hub.report(i);
                r.missing_inputs + r.late_inputs
            })
            .collect()
    };
    let settled = behind(&hub);
    hub.run_ms(45_000);
    let after = behind(&hub);
    let late: Vec<u64> = after.iter().zip(&settled).map(|(a, b)| a - b).collect();
    for i in 0..THIN {
        let interval = hub.client_input_timing(i).expect("connected").input_send_interval;
        assert_eq!(interval, 2, "client {i} sends every second tick");
    }
    assert!(
        late.iter().all(|n| *n == 0),
        "missing + late commands per thin client over 45 settled seconds: {late:?}"
    );
}

/// Spec 120 § 9.1 on a thin uplink: five predicting clients behind 64 kbit/s uplinks with a
/// 2,000-byte queue leave and rejoin again and again, and no fresh session's prediction clock
/// steps backward. Each session starts its clock from the transport's first round trip while the
/// connect's traffic may still stand in the uplink queue.
#[test]
fn thin_uplink_rejoins_never_step_the_clock_backward() {
    const THIN: usize = 5;
    const CYCLES: usize = 10;
    let _alone = alone();
    let mut hub = TimedHub::with_max_peers::<Game>(
        TimedOptions {
            seed: 0x7418,
            ..TimedOptions::default()
        },
        setup,
        THIN,
    )
    .expect("timed host");
    hub.server().gameplay.add_systems(authoritative);
    for id in 0..BODIES {
        hub.server().world.spawn((
            Replicated {
                transform: TransformReplication::PositionOnly,
                ..Replicated::default()
            },
            Transform::default(),
            Body {
                id,
                kind: (id % 2) as u8,
                ..Body::default()
            },
        ));
    }
    for i in 0..THIN {
        hub.add_client::<Game>(Row::Thin.link(i)).expect("thin client");
        hub.client(i).gameplay.add_systems(feed);
    }
    let mut owned: Vec<Option<Entity>> = vec![None; THIN];
    let mut sessions = Vec::new();
    for cycle in 0..=CYCLES {
        let end = hub.now_us() + 15_000_000;
        while hub.now_us() < end {
            hub.run_ms(100);
            for (i, slot) in owned.iter_mut().enumerate() {
                if slot.is_none()
                    && let Some(peer) = hub.client_peer(i)
                {
                    *slot = Some(
                        hub.server()
                            .world
                            .spawn((
                                Replicated::default(),
                                Drive { id: i as u32, x: 0 },
                                NetPredicted,
                                NetOwner(peer),
                            ))
                            .id(),
                    );
                }
            }
        }
        for (i, slot) in owned.iter_mut().enumerate() {
            sessions.push((cycle, hub.report(i)));
            if cycle == CYCLES {
                continue;
            }
            hub.client(i).world.resource_mut::<NetLink>().close();
            if let Some(entity) = slot.take() {
                hub.server().world.despawn(entity);
            }
        }
        if cycle == CYCLES {
            break;
        }
        hub.run_ms(1_000);
        for i in 0..THIN {
            hub.rejoin_client::<Game>(i).expect("fresh rejoin");
            hub.client(i).gameplay.add_systems(feed);
        }
    }
    let stepped: Vec<_> = sessions.iter().filter(|(_, r)| r.backward_steps > 0).collect();
    for (cycle, r) in &stepped {
        eprintln!("cycle {cycle}: {}", r.line());
        for e in r.events.iter().filter(|e| e.kind == "resync") {
            eprintln!("  {e:?}");
        }
    }
    assert!(
        stepped.is_empty(),
        "{} of {} thin-uplink sessions stepped the prediction clock backward",
        stepped.len(),
        sessions.len()
    );
}

/// The world's removed-component entries across every component type.
fn removed_entries(world: &World) -> usize {
    world.removed_components().iter().map(|(_, m)| m.len()).sum()
}

/// A process tick ends the way `App::update` does, with `World::clear_trackers`: the removed-
/// component buffers then hold at most two ticks of removals. Without it every despawned item copy
/// left its removal entries in the client's world for good (the forty-client rows grew about
/// 37 MB over 110 s of virtual time).
#[test]
fn removed_component_buffers_stay_bounded_while_items_churn() {
    let _alone = alone();
    let mut hub = TimedHub::with_max_peers::<Game>(
        TimedOptions {
            seed: 0x7e3a,
            ..TimedOptions::default()
        },
        setup,
        2,
    )
    .expect("timed host");
    hub.server().gameplay.add_systems(authoritative);
    let c = hub.add_client::<Game>(LinkSpec::default()).expect("client");
    hub.client(c).gameplay.add_systems(feed);
    assert!(hub.run_until(5_000, |h| h.client_peer(c).is_some()));
    hub.run_ms(60_000);
    // A tick despawns at most one burst, each item with fewer than 16 components, and the
    // buffers keep two ticks: 2 x 48 x 16. Thirty bursts kept for good exceed it several times.
    let bound = 2 * BURST as usize * 16;
    let server = removed_entries(&hub.server().world);
    let client = removed_entries(&hub.client(c).world);
    assert!(
        server <= bound && client <= bound,
        "removed-component entries after 60 s of churn: server {server}, client {client}, bound {bound}"
    );
}

const CLIENTS: usize = 40;
const BODIES: u32 = 320;
const BURST: u32 = 48;
const FULL_MS: u64 = 600_000;
const LIGHT_MS: u64 = 20_000;
const JOIN_LIMIT_MS: u64 = 5_000;
/// The most the engine's live heap may grow over the memory window ([`heap_window_start_ms`]: all
/// clients joined and settled, items churning, five clients leaving and returning). Replication
/// state is bounded per entity and per peer, so a steady run stays near zero; a per-tick or
/// per-item leak crosses this within minutes.
const ENGINE_HEAP_GROWTH_MAX: i64 = 8 << 20;
/// How long after the last admission wave the heap window may open. A joined peer's server and
/// client state keeps filling for about 15 virtual seconds at 60 ms RTT and 1% loss (per-entity
/// baselines and acknowledgment state, prediction and interpolation history), then holds flat;
/// a window inside that span measures the warm-up, not a leak.
const HEAP_SETTLE_MS: u64 = 30_000;

/// When the heap window of a `duration_ms` run opens: at 45% of the run, and no sooner than
/// [`HEAP_SETTLE_MS`] after the last admission wave (at three eighths). `None` when the run ends
/// first, as the light rows do: their heap bar is reported skipped and the ten-minute rows gate it.
fn heap_window_start_ms(duration_ms: u64) -> Option<u64> {
    let start = (duration_ms * 9 / 20).max(duration_ms * 3 / 8 + HEAP_SETTLE_MS);
    (start < duration_ms).then_some(start)
}

#[derive(Component, Clone, Debug, Default, PartialEq, Eq, Replicate)]
struct Body {
    id: u32,
    x: i32,
    z: i32,
    kind: u8,
    tick: u32,
}

#[derive(Component, Clone, Debug, Default, PartialEq, Eq, Replicate)]
struct Drive {
    id: u32,
    x: i32,
}

#[derive(Clone, Debug, Default, PartialEq, Replicate)]
struct Pad {
    dx: i8,
}
impl NetInput for Pad {}

#[derive(Resource, Default)]
struct Running(bool);

#[derive(Resource, Default, Clone, Copy)]
struct ResimCost {
    ticks: u64,
    total_ns: u64,
    max_ns: u64,
}

fn tiered_from_env() -> bool {
    std::env::var("REGIA_FORTY_TIERED")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn percentile_sorted(sorted: &[f64], percent: usize) -> f64 {
    sorted
        .get((sorted.len() * percent).div_ceil(100).saturating_sub(1))
        .copied()
        .unwrap_or(0.0)
}

fn feed(cp: Res<ClientPrediction>, running: Res<Running>, mut inputs: Query<&mut InputCommand<Pad>>) {
    let _span = tracing::debug_span!("forty_input").entered();
    for mut input in &mut inputs {
        input.value.dx = if !running.0 {
            0
        } else if (cp.client_tick().0 / 47).is_multiple_of(2) {
            1
        } else {
            -1
        };
    }
}

fn predict_drive(
    cx: PredictionCx,
    inputs: Query<(&NetPlayer, &InputCommand<Pad>)>,
    mut drives: Query<(&mut Drive, Option<&NetOwner>, Option<&NetRole>)>,
    mut resim: ResMut<ResimCost>,
) {
    let _span = tracing::debug_span!("forty_predict").entered();
    let started = cx.is_resimulating().then(Instant::now);
    for (mut drive, owner, role) in &mut drives {
        if cx.simulates(role) {
            let player = cx.owner_player(owner);
            let dx = inputs
                .iter()
                .find(|(p, _)| Some(p.id) == player)
                .map_or(0, |(_, input)| i32::from(input.value.dx));
            drive.x = drive.x.wrapping_add(dx);
        }
    }
    if let Some(t0) = started {
        let ns = t0.elapsed().as_nanos() as u64;
        resim.ticks += 1;
        resim.total_ns += ns;
        resim.max_ns = resim.max_ns.max(ns);
    }
}

fn setup(world: &mut World) {
    if tiered_from_env() {
        world.resource_mut::<NetSettings>().prediction.tiered.enabled = true;
    }
    world.init_resource::<ResimCost>();
    let mut profiles = NetProfiles::default();
    profiles
        .insert(
            "forty-world",
            NetProfile {
                relevance: RelevanceShape::World,
                ..NetProfile::default()
            },
        )
        .expect("world relevance profile");
    profiles.set_default("forty-world");
    world.insert_resource(profiles);
    if world.resource::<NetMode>().is_server() {
        regia_net::relevance::install_net_interest(world);
    }
    register_replicated::<Body>(world, ReplicateOptions::default());
    register_replicated::<Drive>(world, ReplicateOptions::default());
    add_net_input::<Pad>(world).expect("one input type");
    predict::<Drive>(world, Tolerance::Exact).expect("predicted drive");
    add_predicted_systems(world, predict_drive);
    world.insert_resource(Running(true));
}

#[derive(Component)]
struct Expires(u32);

fn authoritative(world: &mut World) {
    let _span = tracing::debug_span!("forty_authoritative").entered();
    if !world.resource::<Running>().0 {
        return;
    }
    let tick = world.resource::<NetNode>().tick.0;
    let mut q = world.query::<(&mut Body, &mut Transform)>();
    for (mut body, mut transform) in q.iter_mut(world) {
        // Integer trajectories exercise changing components without a floating-point oracle.
        body.x = ((tick + body.id * 7) % 997) as i32;
        body.z = ((tick * 3 + body.id * 11) % 991) as i32;
        body.tick = tick;
        transform.translation.x = body.x as f32;
        transform.translation.z = body.z as f32;
    }
    let mut q = world.query::<(Entity, &Expires)>();
    let expired: Vec<_> = q
        .iter(world)
        .filter(|(_, e)| e.0 <= tick)
        .map(|(e, _)| e)
        .collect();
    for entity in expired {
        world.despawn(entity);
    }
    if tick.is_multiple_of(120) {
        for i in 0..BURST {
            world.spawn((
                Replicated {
                    transform: TransformReplication::PositionOnly,
                    ..Replicated::default()
                },
                Transform::default(),
                Body {
                    id: BODIES + tick * BURST + i,
                    kind: 2,
                    ..Body::default()
                },
                Expires(tick + 45),
            ));
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Row {
    Clean,
    Rtt60,
    Rtt150,
    Thin,
}
const ROWS: [Row; 4] = [Row::Clean, Row::Rtt60, Row::Rtt150, Row::Thin];

impl Row {
    fn name(self) -> &'static str {
        match self {
            Self::Clean => "forty-clean",
            Self::Rtt60 => "forty-rtt60-loss1",
            Self::Rtt150 => "forty-rtt150-loss3-jitter20-reorder1-dup1",
            Self::Thin => "forty-thin-five",
        }
    }

    fn link(self, client: usize) -> LinkSpec {
        let (latency_ms, loss, jitter_ms, reorder, duplicate) = match self {
            Self::Clean => (0, 0.0, 0, 0.0, 0.0),
            Self::Rtt60 | Self::Thin => (30, 0.01, 0, 0.0, 0.0),
            Self::Rtt150 => (75, 0.03, 20, 0.01, 0.01),
        };
        let down = ImpairDirection {
            latency_ms,
            loss,
            jitter_ms,
            reorder,
            duplicate,
            reorder_ms: 40,
            ..ImpairDirection::clean()
        };
        let mut up = down.clone();
        if matches!(self, Self::Thin) && client < 5 {
            up.bandwidth_bps = 64_000;
            up.queue_bytes = 2_000;
        }
        LinkSpec {
            up,
            down,
            ..LinkSpec::default()
        }
    }
}

#[derive(Default, Serialize)]
struct ClientNumbers {
    client: usize,
    corrections: u64,
    predicted_ticks: u64,
    item_observations: u64,
    measured_ms: u64,
    corrections_per_s: f64,
    clock_backward: u64,
    clock_resyncs: u64,
    disconnects: u64,
    first_full_ms: Vec<u64>,
    server_wire_bytes_per_s: Spread,
    /// What the client offered its access uplink per complete second, with 28 bytes of IPv4/UDP
    /// header per datagram.
    uplink_wire_bytes_per_s: Spread,
    /// Datagrams the client's full bottleneck queue dropped.
    queue_drops: u64,
    /// Largest queueing delay at the client's bottleneck, milliseconds.
    max_queue_delay_ms: u64,
    /// Server ticks that ran without this client's input, and inputs that arrived after their tick.
    missing_inputs: u64,
    late_inputs: u64,
    reliable_fragments_max: usize,
}

impl ClientNumbers {
    fn accumulate(&mut self, report: TimeReport) {
        self.corrections += report.corrections;
        self.predicted_ticks += report.predicted_ticks;
        self.measured_ms += report.measured_ms;
        self.clock_backward += report.backward_steps;
        self.clock_resyncs += report.resyncs;
        self.disconnects += report.disconnects;
        self.missing_inputs += report.missing_inputs;
        self.late_inputs += report.late_inputs;
        self.corrections_per_s = self.corrections as f64 * 1000.0 / self.measured_ms.max(1) as f64;
    }
}

#[derive(Default, Serialize)]
struct Numbers {
    profile: String,
    tiered: bool,
    seed: u64,
    duration_ms: u64,
    server_ticks: u64,
    tick_us: Spread,
    tick_p99_us: f64,
    resim_ticks_total: u64,
    resim_depth_max: u32,
    resim_cost_us_total: f64,
    resim_cost_us_max: f64,
    tiered_skipped_resims: u64,
    tiered_mid_snaps: u64,
    tiered_far_extrapolations: u64,
    clients: Vec<ClientNumbers>,
    rejoined: usize,
    state_checks: usize,
    trajectory_checks: u64,
    trajectory_mismatches: u64,
    mismatches: usize,
    pose_mismatches: usize,
    rss_start_bytes: Option<u64>,
    rss_end_bytes: Option<u64>,
    rss_peak_bytes: Option<u64>,
    rss_growth_bytes: Option<i64>,
    /// Process live heap bytes (counting allocator) at the start and end of the memory window.
    heap_start_bytes: Option<i64>,
    heap_end_bytes: Option<i64>,
    /// Growth of what the harness keeps for its own measurements over the window.
    harness_heap_growth_bytes: Option<i64>,
    /// Live heap growth over the window less the harness's: the engine's server and clients.
    engine_heap_growth_bytes: Option<i64>,
    server_hash: u64,
    bars: Vec<Bar>,
}

struct Driver {
    hub: TimedHub,
    session: NetSession,
    tick_us: Vec<f64>,
    reliable_max: BTreeMap<u32, usize>,
}
impl HostGame for Driver {
    fn session(&mut self) -> &mut NetSession {
        &mut self.session
    }
    fn host_game_port(&mut self, _: &GamePort) -> Option<Result<SocketAddr, (&'static str, String)>> {
        Some(Ok(SocketAddr::from(TIMED_SERVER_ADDR)))
    }
    fn install_link(&mut self, link: ServerHostLink) {
        self.hub.server().world.insert_resource(link);
    }
    fn game_port_peers(&mut self) -> Option<Vec<PeerId>> {
        Some(
            (0..self.hub.client_count())
                .filter_map(|i| self.hub.client_peer(i))
                .collect(),
        )
    }
    fn step(&mut self) {
        let _span = tracing::debug_span!("forty_host_step").entered();
        self.session.update_at(self.hub.now_us() / 1000);
        let target = self.hub.now_us() + TICK_US;
        while self.hub.now_us() < target {
            let before = self.hub.server_updates();
            let start = Instant::now();
            self.hub.step();
            if self.hub.server_updates() != before {
                self.tick_us.push(start.elapsed().as_secs_f64() * 1_000_000.0);
                let _span = tracing::debug_span!("forty_backlog").entered();
                let state = self.hub.server_world().resource::<regia_net::NetAgentState>();
                for endpoint in state.reports().values() {
                    for peer in &endpoint.peers {
                        let queued = peer.streams.iter().map(|s| s.queued_fragments).sum();
                        let max = self.reliable_max.entry(peer.id).or_default();
                        *max = (*max).max(queued);
                    }
                }
            }
        }
    }
}

fn full_state(world: &mut World) -> BTreeMap<u32, (i32, i32, u8, u32)> {
    let _span = tracing::debug_span!("forty_state_check").entered();
    let mut q = world.query::<&Body>();
    let map: BTreeMap<_, _> = q
        .iter(world)
        .map(|b| (b.id, (b.x, b.z, b.kind, b.tick)))
        .collect();
    assert_eq!(map.len(), q.iter(world).count(), "body IDs remain unique");
    map
}

fn drives(world: &mut World) -> BTreeMap<u32, i32> {
    let mut q = world.query::<&Drive>();
    let map: BTreeMap<_, _> = q.iter(world).map(|d| (d.id, d.x)).collect();
    assert_eq!(map.len(), q.iter(world).count(), "drive IDs remain unique");
    map
}

fn sample_bodies(world: &mut World, numbers: &mut Numbers) -> (usize, u64) {
    let mut q = world.query::<&Body>();
    let mut persistent = 0;
    let mut items = 0;
    for body in q.iter(world) {
        persistent += usize::from(body.id < BODIES);
        items += u64::from(body.id >= BODIES);
        numbers.trajectory_checks += 1;
        let expected = if body.tick == 0 {
            (0, 0)
        } else {
            (
                ((body.tick + body.id * 7) % 997) as i32,
                ((body.tick * 3 + body.id * 11) % 991) as i32,
            )
        };
        if (body.x, body.z) != expected || body.kind != if body.id < BODIES { (body.id % 2) as u8 } else { 2 }
        {
            numbers.trajectory_mismatches += 1;
        }
    }
    (persistent, items)
}

fn hash(state: &BTreeMap<u32, (i32, i32, u8, u32)>, drives: &BTreeMap<u32, i32>) -> u64 {
    let mut h = regia_net_soak::workload::Fnv64::new(0);
    for (&id, &(x, z, kind, tick)) in state {
        h.u64(u64::from(id))
            .u64(u64::from(x as u32))
            .u64(u64::from(z as u32))
            .u64(u64::from(kind))
            .u64(u64::from(tick));
    }
    for (&id, &x) in drives {
        h.u64(u64::from(id)).u64(u64::from(x as u32));
    }
    h.finish()
}

fn rss_bytes() -> Option<u64> {
    regia_net_soak::load::read_rss().map(|rss| rss.rss_kib * 1024)
}

/// Heap bytes this test's harness keeps for measurement and that grow with the run: the hub's
/// samples and traffic counters and the driver's tick timings.
fn harness_bytes(driver: &Driver) -> i64 {
    let held = driver.hub.telemetry_bytes() + driver.tick_us.capacity() * std::mem::size_of::<f64>();
    i64::try_from(held).unwrap_or(i64::MAX)
}

/// Bytes per complete second of `seconds` with 28 header bytes per datagram, skipping empty seconds.
fn wire_rates(bytes: &[u64], datagrams: &[u64], seconds: usize) -> Vec<f64> {
    bytes
        .iter()
        .take(seconds)
        .enumerate()
        .filter(|(_, b)| **b > 0)
        .map(|(sec, &b)| (b + datagrams.get(sec).copied().unwrap_or(0) * 28) as f64)
        .collect()
}

/// Opt-in timeline (`REGIA_FORTY_TRACE=1`): every `period_s` virtual seconds (`REGIA_FORTY_TRACE_S`,
/// 10 by default), one `NETSOAK40-TRACE` line per client with the period's offered bytes per second
/// each way, queue drops and the prediction counters so far.
fn trace_line(driver: &Driver, row: Row, elapsed_ms: u64, period_s: u64) {
    // With the allocation trace armed: the clients' live allocations by call path, then the
    // largest (path, size) groups.
    if memory::trace_status().armed {
        let snap = memory::trace_snapshot();
        let mut groups: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        for r in snap
            .records
            .iter()
            .filter(|r| r.owner == Some(CLIENTS_HEAP.name()))
        {
            let key = format!(
                "{} size={}",
                r.path.names().collect::<Vec<_>>().join("/"),
                r.bytes
            );
            let g = groups.entry(key).or_default();
            g.0 += 1;
            g.1 += r.bytes;
        }
        let mut by_path: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        for (k, (n, b)) in &groups {
            let g = by_path
                .entry(k.split(" size=").next().unwrap_or("").to_string())
                .or_default();
            g.0 += n;
            g.1 += b;
        }
        for (k, (n, b)) in &by_path {
            eprintln!(
                "NETSOAK40-ALLOCPATH t={}s {k} count={n} bytes={b}",
                elapsed_ms / 1000
            );
        }
        let mut top: Vec<_> = groups.into_iter().collect();
        top.sort_by_key(|(_, (_, b))| std::cmp::Reverse(*b));
        for (k, (n, b)) in top.iter().take(25) {
            eprintln!(
                "NETSOAK40-ALLOC t={}s {k} count={n} bytes={b} dropped={}",
                elapsed_ms / 1000,
                snap.dropped
            );
        }
    }
    eprintln!(
        "NETSOAK40-HEAP {} t={}s clients={} live_heap={} harness={} server={} client_processes={}",
        row.name(),
        elapsed_ms / 1000,
        driver.hub.client_count(),
        live_heap_bytes(),
        harness_bytes(driver),
        memory::owner_snapshot().live_bytes(SERVER_HEAP.name()),
        memory::owner_snapshot().live_bytes(CLIENTS_HEAP.name()),
    );
    let now_s = (driver.hub.now_us() / 1_000_000) as usize;
    let window = now_s.saturating_sub(period_s as usize)..now_s;
    for i in 0..driver.hub.client_count() {
        let stats = driver.hub.net().stats(driver.hub.client_endpoint(i));
        let per_s = |v: &[u64]| {
            v.get(window.clone())
                .map_or(0, |w| w.iter().sum::<u64>() / period_s)
        };
        let report = driver.hub.report(i);
        let interval = driver
            .hub
            .client_input_timing(i)
            .map_or(0, |t| t.input_send_interval);
        let link = driver.hub.client_link_stats(i).unwrap_or_default();
        let server = driver.hub.server_link_stats(i).unwrap_or_default();
        let (state, resync_pending) = driver
            .hub
            .client_world(i)
            .get_resource::<regia_net::replication::ClientReplication>()
            .map_or((Default::default(), 0), |c| (c.state.counters, c.resync.len()));
        eprintln!(
            "NETSOAK40-TRACE {} t={}s client={i} up={} up_datagrams={} down={} queue_drops={} max_queue_ms={} corrections={} predicted={} missing={} late={} resyncs={} backward={} lead_p50={:.2} rtt_err_p50={:.1} \
             interval={interval} overfilled={} up_target={} up_queue_ms={:.0} rtt_ms={:.0} down_target={} down_queue_ms={:.0} down_rtt_ms={:.0} down_cuts={} \
             baseline_missing={} record_errors={} stored_only={} resync_pending={resync_pending}",
            row.name(),
            elapsed_ms / 1000,
            per_s(&stats.up_offered_per_s),
            per_s(&stats.up_offered_datagrams_per_s),
            per_s(&stats.down_offered_per_s),
            stats.drops_of(DropCause::Queue),
            stats.max_queue_delay_us / 1000,
            report.corrections,
            report.predicted_ticks,
            report.missing_inputs,
            report.late_inputs,
            report.resyncs,
            report.backward_steps,
            report.lead_error_ticks.p50,
            report.rtt_error_ms.p50,
            link.uplink_overfilled,
            link.rate_target_bps,
            link.queue_delay_ms,
            link.rtt_ms,
            server.rate_target_bps,
            server.queue_delay_ms,
            server.rtt_ms,
            server.rate_cuts,
            state.baseline_missing,
            state.record_errors,
            state.stored_only,
        );
    }
}

fn configure_client(driver: &mut Driver, client: usize) {
    driver.hub.client(client).gameplay.add_systems(feed);
}

fn advance(host: &mut ServerHost, driver: &mut Driver, ms: u64) {
    let end = driver.hub.now_us() + ms * 1000;
    while driver.hub.now_us() < end {
        assert_eq!(host.run_once(driver), None, "host stays running");
    }
}

fn run(row: Row, duration_ms: u64, seed: u64) -> Numbers {
    let _span = tracing::info_span!("forty_profile", row = row.name(), duration_ms, seed).entered();
    let scratch = temp::TempDir::new("forty-soak");
    temp::write_atomic(
        &scratch.path().join("server.toml"),
        br#"
format_version = 1
[server]
name = "Replication stress"
max_players = 40
tick_hz = 60
idle_tick_hz = 60
[levels]
rotation = ["levels/stress.level.ron"]
"#,
    )
    .expect("host configuration");
    let clock = TestClock::new();
    let mut host = ServerHost::new(
        scratch.path(),
        CliOverrides::default(),
        Box::new(|_| None),
        Box::new(clock),
    )
    .expect("server host");
    let mut hub = TimedHub::with_max_peers::<Game>(
        TimedOptions {
            seed,
            ..TimedOptions::default()
        },
        setup,
        CLIENTS,
    )
    .expect("timed host");
    hub.server().gameplay.add_systems(authoritative);
    for id in 0..BODIES {
        hub.server().world.spawn((
            Replicated {
                transform: TransformReplication::PositionOnly,
                ..Replicated::default()
            },
            Transform::default(),
            Body {
                id,
                kind: (id % 2) as u8,
                ..Body::default()
            },
        ));
    }
    let mut driver = Driver {
        hub,
        session: NetSession::default(),
        tick_us: Vec::new(),
        reliable_max: BTreeMap::new(),
    };
    host.start(&mut driver, HostTransport::UdpAnyPort)
        .expect("host starts on impaired game port");
    assert!(host.game_owns_port());
    let mut numbers = Numbers {
        profile: row.name().into(),
        tiered: tiered_from_env(),
        seed,
        duration_ms,
        server_ticks: 0,
        tick_us: Spread::default(),
        tick_p99_us: 0.0,
        resim_ticks_total: 0,
        resim_depth_max: 0,
        resim_cost_us_total: 0.0,
        resim_cost_us_max: 0.0,
        tiered_skipped_resims: 0,
        tiered_mid_snaps: 0,
        tiered_far_extrapolations: 0,
        clients: (0..CLIENTS)
            .map(|client| ClientNumbers {
                client,
                ..ClientNumbers::default()
            })
            .collect(),
        rejoined: 0,
        state_checks: 0,
        trajectory_checks: 0,
        trajectory_mismatches: 0,
        mismatches: 0,
        pose_mismatches: 0,
        rss_start_bytes: None,
        rss_end_bytes: None,
        rss_peak_bytes: None,
        rss_growth_bytes: None,
        heap_start_bytes: None,
        heap_end_bytes: None,
        harness_heap_growth_bytes: None,
        engine_heap_growth_bytes: None,
        server_hash: 0,
        bars: Vec::new(),
    };
    let mut harness_start = 0i64;
    let mut joined_at = [None; CLIENTS];
    let mut first_full = [false; CLIENTS];
    let mut owned = [None; CLIENTS];
    let mut departed = false;
    let mut returned = false;
    let trace = std::env::var_os("REGIA_FORTY_TRACE").is_some();
    // `REGIA_FORTY_TRACE_S=<n>`: the trace period in virtual seconds (10 by default).
    let trace_s: u64 = std::env::var("REGIA_FORTY_TRACE_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&s| s > 0)
        .unwrap_or(10);
    // `REGIA_FORTY_ALLOC=<n>` arms the allocation trace, recording one allocation in `n`.
    if let Some(every) = std::env::var("REGIA_FORTY_ALLOC")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        memory::arm_trace(memory::TraceConfig {
            capacity: memory::MAX_TRACE_CAPACITY,
            min_bytes: 0,
            sample_every: every,
        });
    }
    let mut next_trace_ms = trace_s * 1000;
    let start = driver.hub.now_us();
    while driver.hub.now_us() - start < duration_ms * 1000 {
        let elapsed_ms = (driver.hub.now_us() - start) / 1000;
        // The last wave starts at three eighths of the run.
        let wanted = (((elapsed_ms * 8 / duration_ms).min(3) + 1) * 10) as usize;
        while driver.hub.client_count() < wanted {
            let i = driver.hub.client_count();
            let _span = tracing::debug_span!("forty_admission", client = i).entered();
            driver
                .hub
                .add_client::<Game>(row.link(i))
                .expect("client admission");
            configure_client(&mut driver, i);
            joined_at[i] = Some(driver.hub.now_us() / 1000);
        }
        if !departed && elapsed_ms >= duration_ms / 2 {
            let _span = tracing::info_span!("forty_leave_wave").entered();
            for (i, entity) in owned.iter_mut().enumerate().take(5) {
                numbers.clients[i].accumulate(driver.hub.report(i));
                let world = driver.hub.client_world(i);
                let resim = *world.resource::<ResimCost>();
                numbers.resim_ticks_total += resim.ticks;
                numbers.resim_cost_us_total += resim.total_ns as f64 / 1000.0;
                numbers.resim_cost_us_max = numbers.resim_cost_us_max.max(resim.max_ns as f64 / 1000.0);
                let stats = &world.resource::<ClientPrediction>().stats;
                numbers.resim_depth_max = numbers.resim_depth_max.max(stats.resim_ticks_max);
                numbers.tiered_skipped_resims += stats.tiered_skipped_resims;
                numbers.tiered_mid_snaps += stats.tiered_mid_snaps;
                numbers.tiered_far_extrapolations += stats.tiered_far_extrapolations;
                driver.hub.client(i).world.resource_mut::<NetLink>().close();
                if let Some(entity) = entity.take() {
                    driver.hub.server().world.despawn(entity);
                }
                first_full[i] = false;
                joined_at[i] = None;
            }
            departed = true;
        }
        if departed && !returned && elapsed_ms >= duration_ms / 2 + 1_000 {
            for (i, joined) in joined_at.iter_mut().enumerate().take(5) {
                driver.hub.rejoin_client::<Game>(i).expect("fresh rejoin");
                configure_client(&mut driver, i);
                *joined = Some(driver.hub.now_us() / 1000);
            }
            returned = true;
        }
        advance(&mut host, &mut driver, 100);
        // `advance` stops on the first tick at or past its end, so elapsed time leaves the
        // 100 ms grid; the trace keeps its own schedule.
        let traced_ms = (driver.hub.now_us() - start) / 1000;
        if trace && traced_ms >= next_trace_ms {
            trace_line(&driver, row, traced_ms, trace_s);
            next_trace_ms += trace_s * 1000;
        }
        let _span = tracing::debug_span!("forty_metrics").entered();
        for i in 0..driver.hub.client_count() {
            if owned[i].is_none()
                && let Some(peer) = driver.hub.client_peer(i)
            {
                owned[i] = Some(
                    driver
                        .hub
                        .server()
                        .world
                        .spawn((
                            Replicated::default(),
                            Drive { id: i as u32, x: 0 },
                            NetPredicted,
                            NetOwner(peer),
                        ))
                        .id(),
                );
            }
            if let Some(joined) = joined_at[i] {
                let now_ms = driver.hub.now_us() / 1000;
                let (count, items) = sample_bodies(&mut driver.hub.client(i).world, &mut numbers);
                numbers.clients[i].item_observations += items;
                if !first_full[i] && count == BODIES as usize {
                    numbers.clients[i].first_full_ms.push(now_ms - joined);
                    first_full[i] = true;
                    if returned && i < 5 {
                        numbers.rejoined += 1;
                    }
                }
                assert!(
                    first_full[i] || now_ms - joined < JOIN_LIMIT_MS,
                    "{} client {i}: first full state not received within {JOIN_LIMIT_MS} virtual ms",
                    row.name()
                );
            }
        }
        for (i, client) in numbers
            .clients
            .iter_mut()
            .enumerate()
            .take(driver.hub.client_count())
        {
            if let Some(peer) = driver.hub.client_peer(i) {
                client.reliable_fragments_max = client
                    .reliable_fragments_max
                    .max(driver.reliable_max.get(&peer.0).copied().unwrap_or(0));
            }
        }
        if let Some(rss) = rss_bytes() {
            numbers.rss_peak_bytes = Some(numbers.rss_peak_bytes.unwrap_or(0).max(rss));
            if elapsed_ms >= duration_ms * 9 / 20 && numbers.rss_start_bytes.is_none() {
                numbers.rss_start_bytes = Some(rss);
            }
            numbers.rss_end_bytes = Some(rss);
        }
        if heap_window_start_ms(duration_ms).is_some_and(|from| elapsed_ms >= from)
            && numbers.heap_start_bytes.is_none()
        {
            numbers.heap_start_bytes = Some(live_heap_bytes());
            harness_start = harness_bytes(&driver);
        }
    }
    // The window ends at the same virtual time as the RSS window, before the drain.
    if let Some(start) = numbers.heap_start_bytes {
        let end = live_heap_bytes();
        let harness = harness_bytes(&driver) - harness_start;
        numbers.heap_end_bytes = Some(end);
        numbers.harness_heap_growth_bytes = Some(harness);
        numbers.engine_heap_growth_bytes = Some(end - start - harness);
    }
    for (i, client) in numbers.clients.iter_mut().enumerate() {
        client.accumulate(driver.hub.report(i));
        let world = driver.hub.client_world(i);
        let resim = *world.resource::<ResimCost>();
        numbers.resim_ticks_total += resim.ticks;
        numbers.resim_cost_us_total += resim.total_ns as f64 / 1000.0;
        numbers.resim_cost_us_max = numbers.resim_cost_us_max.max(resim.max_ns as f64 / 1000.0);
        let pstats = &world.resource::<ClientPrediction>().stats;
        numbers.resim_depth_max = numbers.resim_depth_max.max(pstats.resim_ticks_max);
        numbers.tiered_skipped_resims += pstats.tiered_skipped_resims;
        numbers.tiered_mid_snaps += pstats.tiered_mid_snaps;
        numbers.tiered_far_extrapolations += pstats.tiered_far_extrapolations;
        let stats = driver.hub.net().stats(driver.hub.client_endpoint(i));
        let seconds = (driver.hub.now_us() / 1_000_000) as usize;
        // The clean server access link means every offered downlink byte came from the server.
        client.server_wire_bytes_per_s = Spread::of(&wire_rates(
            &stats.down_offered_per_s,
            &stats.down_offered_datagrams_per_s,
            seconds,
        ));
        client.uplink_wire_bytes_per_s = Spread::of(&wire_rates(
            &stats.up_offered_per_s,
            &stats.up_offered_datagrams_per_s,
            seconds,
        ));
        client.queue_drops = stats.drops_of(DropCause::Queue);
        client.max_queue_delay_ms = stats.max_queue_delay_us / 1000;
    }
    numbers.server_ticks = driver.hub.server_ticks();
    numbers.tick_us = Spread::of(&driver.tick_us);
    let mut sorted_ticks = driver.tick_us.clone();
    sorted_ticks.sort_by(f64::total_cmp);
    numbers.tick_p99_us = percentile_sorted(&sorted_ticks, 99);
    numbers.rss_growth_bytes = numbers
        .rss_start_bytes
        .zip(numbers.rss_end_bytes)
        .map(|(start, end)| end as i64 - start as i64);
    // Stop changes, retire every item, neutralize inputs, then compare complete maps after delivery.
    let _span = tracing::info_span!("forty_drain_and_check").entered();
    driver.hub.server().world.resource_mut::<Running>().0 = false;
    let mut q = driver
        .hub
        .server()
        .world
        .query_filtered::<Entity, With<Expires>>();
    let items: Vec<_> = q.iter(&driver.hub.server().world).collect();
    for e in items {
        driver.hub.server().world.despawn(e);
    }
    for i in 0..CLIENTS {
        driver.hub.client(i).world.resource_mut::<Running>().0 = false;
    }
    advance(&mut host, &mut driver, 5_000);
    let expected = full_state(&mut driver.hub.server().world);
    let expected_drives = drives(&mut driver.hub.server().world);
    numbers.server_hash = hash(&expected, &expected_drives);
    assert_eq!(expected.len(), BODIES as usize);
    assert_eq!(expected_drives.len(), CLIENTS);
    for i in 0..CLIENTS {
        let got = full_state(&mut driver.hub.client(i).world);
        let got_drives = drives(&mut driver.hub.client(i).world);
        numbers.state_checks += 1;
        let world = &mut driver.hub.client(i).world;
        let mut own_query = world.query::<(&Drive, &NetRole)>();
        let predicted: Vec<_> = own_query
            .iter(world)
            .filter(|(_, role)| **role == NetRole::Predicted)
            .map(|(drive, _)| drive.id)
            .collect();
        assert_eq!(predicted, vec![i as u32], "client predicts exactly its own drive");
        let mut q = world.query::<(&Body, Option<&Transform>)>();
        for (body, transform) in q.iter(world) {
            if transform.is_none_or(|t| {
                (t.translation.x - body.x as f32).abs() > 0.01
                    || (t.translation.z - body.z as f32).abs() > 0.01
            }) {
                numbers.pose_mismatches += 1;
            }
        }
        if got != expected || got_drives != expected_drives {
            numbers.mismatches += 1;
            eprintln!(
                "{} client {i}: body count {}, drive count {}; first body mismatch {:?}; first drive mismatch {:?}",
                row.name(),
                got.len(),
                got_drives.len(),
                expected.iter().find(|(id, b)| got.get(*id) != Some(*b)),
                expected_drives
                    .iter()
                    .find(|(id, x)| got_drives.get(*id) != Some(*x))
            );
        }
    }
    let status = driver
        .hub
        .server_world()
        .resource::<NetLink>()
        .status()
        .expect("server status");
    assert_eq!(status.peer_count, CLIENTS);
    let host_state = driver.hub.server_world().resource::<ServerHostLink>().snapshot();
    assert_eq!(host_state.state, regia_net::server_host::HostState::Running);
    assert_eq!(host_state.settings.max_players, CLIENTS as u32);
    // Read the same published state the agent's net.status/net.peers surface uses.
    assert!(
        driver
            .hub
            .server_world()
            .resource::<regia_net::NetAgentState>()
            .reports()
            .values()
            .any(|r| r.peers.len() == CLIENTS)
    );
    numbers.bars = judge(&numbers);
    numbers
}

fn judge(n: &Numbers) -> Vec<Bar> {
    let returning = n.clients.iter().all(|c| {
        let admissions = if c.client < 5 { 2 } else { 1 };
        c.first_full_ms.len() == admissions && c.first_full_ms.iter().all(|&ms| ms <= JOIN_LIMIT_MS)
    });
    let correction_percent = if n.profile.contains("loss3") || n.profile.contains("thin") {
        3
    } else {
        1
    };
    [
        ("reconnect_within_grace", n.rejoined == 5 && returning,
            format!("{} of 5 fresh returns; all 45 admissions within {JOIN_LIMIT_MS} virtual ms: {returning}", n.rejoined)),
        ("desync_zero", n.mismatches == 0 && n.pose_mismatches == 0 && n.trajectory_mismatches == 0 && n.state_checks == CLIENTS && n.trajectory_checks > 0,
            format!("{} settled mismatches in {} full-state checks; {} pose mismatches; {} trajectory mismatches in {} received bodies",
                n.mismatches, n.state_checks, n.pose_mismatches, n.trajectory_mismatches, n.trajectory_checks)),
        ("corrections", n.clients.iter().all(|c| c.corrections * 100 <= correction_percent * c.predicted_ticks),
            format!("max {:.4} corrections/s; cap {correction_percent}% of predicted ticks per client",
                n.clients.iter().map(|c| c.corrections_per_s).fold(0.0f64, f64::max))),
        ("clock_monotonic", n.clients.iter().all(|c| c.clock_backward == 0),
            format!("{} backward prediction-clock steps", n.clients.iter().map(|c| c.clock_backward).sum::<u64>())),
        ("involuntary_disconnects", n.clients.iter().all(|c| c.disconnects == 0),
            format!("{} unplanned client disconnects", n.clients.iter().map(|c| c.disconnects).sum::<u64>())),
        ("reliable_backlog", n.clients.iter().all(|c| c.reliable_fragments_max <= 256),
            format!("max {} queued fragments; cap 256", n.clients.iter().map(|c| c.reliable_fragments_max).max().unwrap_or(0))),
        ("engine_heap_bounded", n.engine_heap_growth_bytes.is_some_and(|g| g <= ENGINE_HEAP_GROWTH_MAX),
            format!("engine live heap growth {} bytes from {} virtual ms to the end of the run (harness growth {} bytes excluded); cap {ENGINE_HEAP_GROWTH_MAX}",
                n.engine_heap_growth_bytes.map_or_else(|| "unmeasured".into(), |g| g.to_string()),
                heap_window_start_ms(n.duration_ms).unwrap_or(n.duration_ms),
                n.harness_heap_growth_bytes.unwrap_or(0))),
        ("measurements_present", n.clients.len() == CLIENTS && n.clients.iter().all(|c| c.measured_ms > 0 && c.predicted_ticks > 0 && c.item_observations > 0 && c.server_wire_bytes_per_s.samples > 0),
            format!("{} clients have prediction and complete-second traffic measurements", n.clients.len())),
    ].into_iter().map(|(id, passed, detail)| {
        // A run too short to open the heap window judged no heap growth.
        let skipped = (id == "engine_heap_bounded" && heap_window_start_ms(n.duration_ms).is_none())
            .then(|| format!("a {} ms run ends before the heap window opens ({HEAP_SETTLE_MS} ms after the last admission wave); the ten-minute rows gate it", n.duration_ms));
        match skipped {
            Some(reason) => Bar {
                id: id.into(), passed: true, detail: format!("skipped: {reason}"),
                known_blockers: Vec::new(), gating: false, skipped: Some(reason),
            },
            None => Bar { id: id.into(), passed, detail, known_blockers: Vec::new(), gating: true, skipped: None },
        }
    }).collect()
}

fn assert_bars(n: &Numbers) {
    println!("NETSOAK40 {}", serde_json::to_string(n).expect("JSON metrics"));
    let misses: Vec<_> = n.bars.iter().filter(|b| !b.passed).collect();
    assert!(misses.is_empty(), "{} failed bars: {misses:?}", n.profile);
}

#[test]
fn forty_client_light_profile_meets_soak_bars() {
    let _alone = alone();
    for row in ROWS {
        assert_bars(&run(row, LIGHT_MS, 0x40_5eed));
    }
}

#[test]
#[ignore = "four ten-minute virtual-time rows; run on the testhost with --ignored --nocapture"]
fn forty_client_ten_minute_profiles_meet_soak_bars() {
    let _alone = alone();
    for row in ROWS {
        assert_bars(&run(row, FULL_MS, 0x40_5eed));
    }
}

/// Rows for diagnosis: `REGIA_FORTY_ROW` (row names, comma-separated), `REGIA_FORTY_MS` (virtual
/// ms), usually with `REGIA_FORTY_TRACE=1`.
#[test]
#[ignore = "diagnostic; selects its row and length from the environment"]
fn forty_client_one_row_from_env() {
    let _alone = alone();
    let names = std::env::var("REGIA_FORTY_ROW").unwrap_or_else(|_| Row::Thin.name().into());
    let ms = std::env::var("REGIA_FORTY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(LIGHT_MS);
    let rows: Vec<Row> = names
        .split(',')
        .map(|name| {
            ROWS.into_iter()
                .find(|r| r.name() == name.trim())
                .expect("REGIA_FORTY_ROW names rows, comma-separated")
        })
        .collect();
    // Every named row runs before the first failure is reported.
    let numbers: Vec<Numbers> = rows.into_iter().map(|row| run(row, ms, 0x40_5eed)).collect();
    for n in &numbers {
        assert_bars(n);
    }
}

#[test]
fn harness_telemetry_bytes_cover_the_per_update_samples() {
    let _alone = alone();
    let mut hub = TimedHub::with_max_peers::<Game>(TimedOptions::default(), setup, CLIENTS).expect("host");
    let c = hub.add_client::<Game>(Row::Rtt60.link(5)).expect("client");
    hub.client(c).gameplay.add_systems(feed);
    let empty = hub.telemetry_bytes();
    hub.run_ms(30_000);
    let measured_ms = hub.report(c).measured_ms;
    assert!(measured_ms > 10_000, "the client measured after its warmup");
    // At least one round-trip sample, (error, (ms, estimate, truth)), per 60 Hz client update.
    let per_update = std::mem::size_of::<f64>() + std::mem::size_of::<(u64, f64, f64)>();
    let samples = (measured_ms * 60 / 1000) as usize * per_update;
    let held = hub.telemetry_bytes();
    assert!(
        held >= empty + samples,
        "telemetry {held} bytes (empty hub {empty}) holds less than {samples} bytes of round-trip samples"
    );
}

#[test]
fn trajectory_oracle_detects_a_corrupt_received_component() {
    let _alone = alone();
    let mut world = World::new();
    let id = world
        .spawn(Body {
            id: 7,
            x: 53,
            z: 89,
            kind: 1,
            tick: 4,
        })
        .id();
    let mut numbers = Numbers::default();
    sample_bodies(&mut world, &mut numbers);
    assert_eq!(numbers.trajectory_mismatches, 0);
    world.get_mut::<Body>(id).expect("body").x += 1;
    sample_bodies(&mut world, &mut numbers);
    assert_eq!(numbers.trajectory_mismatches, 1);
    assert_eq!(numbers.trajectory_checks, 2);
}

#[test]
fn each_named_correctness_bar_rejects_its_failure() {
    let _alone = alone();
    fn rejects(id: &str, change: impl FnOnce(&mut Numbers)) {
        let mut n = Numbers {
            duration_ms: FULL_MS,
            rejoined: 5,
            state_checks: CLIENTS,
            trajectory_checks: 1,
            engine_heap_growth_bytes: Some(0),
            clients: (0..CLIENTS)
                .map(|client| ClientNumbers {
                    client,
                    measured_ms: 1,
                    predicted_ticks: 1,
                    item_observations: 1,
                    first_full_ms: vec![100; if client < 5 { 2 } else { 1 }],
                    server_wire_bytes_per_s: Spread {
                        samples: 1,
                        ..Spread::default()
                    },
                    ..ClientNumbers::default()
                })
                .collect(),
            ..Numbers::default()
        };
        assert!(judge(&n).iter().all(|b| b.passed));
        change(&mut n);
        let bars = judge(&n);
        let rejected = bars.iter().find(|b| b.id == id).expect("bar exists");
        assert!(rejected.gating && !rejected.passed, "{rejected:?}");
        assert!(rejected.skipped.is_none() && rejected.known_blockers.is_empty());
    }
    rejects("reconnect_within_grace", |n| n.rejoined = 4);
    rejects("reconnect_within_grace", |n| {
        n.clients[0].first_full_ms[1] = JOIN_LIMIT_MS + 1
    });
    rejects("desync_zero", |n| n.mismatches = 1);
    rejects("desync_zero", |n| n.pose_mismatches = 1);
    rejects("desync_zero", |n| n.trajectory_mismatches = 1);
    rejects("corrections", |n| n.clients[0].corrections = 1);
    rejects("clock_monotonic", |n| n.clients[0].clock_backward = 1);
    rejects("involuntary_disconnects", |n| n.clients[0].disconnects = 1);
    rejects("reliable_backlog", |n| n.clients[0].reliable_fragments_max = 257);
    rejects("engine_heap_bounded", |n| {
        n.engine_heap_growth_bytes = Some(ENGINE_HEAP_GROWTH_MAX + 1)
    });
    rejects("engine_heap_bounded", |n| n.engine_heap_growth_bytes = None);
    rejects("measurements_present", |n| n.clients[0].measured_ms = 0);
    rejects("measurements_present", |n| n.clients[0].item_observations = 0);
}

/// The heap window opens after the joins settle. The ten-minute rows keep the 45% start; a light
/// row ends before the window can open, so its heap bar is skipped and never gates, while a long
/// run with no heap number still fails it.
#[test]
fn heap_bar_judges_only_a_window_past_join_warm_up() {
    assert_eq!(heap_window_start_ms(FULL_MS), Some(FULL_MS * 9 / 20));
    assert_eq!(heap_window_start_ms(120_000), Some(75_000));
    assert_eq!(heap_window_start_ms(LIGHT_MS), None);
    let heap_bar = |duration_ms, growth| {
        let n = Numbers {
            duration_ms,
            engine_heap_growth_bytes: growth,
            ..Numbers::default()
        };
        judge(&n)
            .into_iter()
            .find(|b| b.id == "engine_heap_bounded")
            .expect("heap bar")
    };
    let light = heap_bar(LIGHT_MS, None);
    assert!(
        light.passed && !light.gating && light.skipped.is_some(),
        "{light:?}"
    );
    let full = heap_bar(FULL_MS, None);
    assert!(!full.passed && full.gating && full.skipped.is_none(), "{full:?}");
    let leak = heap_bar(FULL_MS, Some(ENGINE_HEAP_GROWTH_MAX + 1));
    assert!(!leak.passed && leak.gating, "{leak:?}");
}
