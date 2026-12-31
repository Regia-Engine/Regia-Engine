// SPDX-License-Identifier: MPL-2.0
//! One client's frame cost against an army server (ADR-16184): a dedicated server holds N moving
//! units (default 400) for 40 peers on the acknowledged state channel; 39 peers are synthetic (their
//! frames are dropped and acknowledged), one is a real client world. The client's frames are delayed
//! by half the round trip each way. Every `burst` ticks a squad of units leaves the server, comes
//! back as new entities, walks out of the client's relevance radius or back into it, so the client
//! sees spawn and despawn bursts of a whole squad. The client also predicts one body of its own;
//! the server pushes it now and then, so the client rolls back and re-runs the ticks since.
//!
//! Prints p50/p95/p99/max of each client phase and of the client's net spans (wall time on this
//! thread, microseconds), and the allocations per frame of each phase. Frames are classed as
//! steady, spawn burst, despawn burst and resim. Time is a step counter; only the measurements read
//! the clock.
//!
//! ```text
//! cargo run --release -p regia_net --example net_client_apply_bench -- \
//!     [units] [peers] [rtt_ms] [ticks] [send_every] [squad] [burst] [bound_us]
//! ```
//!
//! With `bound_us` above zero the bench exits with status 1 when the slowest apply of a measured
//! frame after the join (steady, spawn burst, despawn burst or resim) took longer.
//!
//! Defaults: 400 units, 40 peers, 100 ms, 3600 ticks, a state every 3 ticks (20 Hz), squads of
//! 25, a burst every 60 ticks. Pin it to four cores (`taskset -c 0-3`) for the client budget of a
//! handheld-class machine.

// A counting global allocator is an `unsafe impl` by definition, as in the allocation tests.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use glam::Vec3;
use regia_ecs::prelude::*;
use regia_net::interp::install_interpolation;
use regia_net::predict::{ClientPrediction, set_transport_rtt};
use regia_net::replication::{ConnWire, NetPredicted, NetVelocity, ServerReplication, register_replicated};
use regia_net::runtime::{Datagram, NetNode, net_apply, net_receive, net_send, server_add_peer};
use regia_net::*;
use regia_scene::transform::Transform;

struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);

// SAFETY: forwards every call to the system allocator unchanged; the counter is an atomic.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller's contract for `alloc` is passed through.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller's contract for `realloc` is passed through.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// The client net spans timed by name (wall time between enter and exit on this thread).
const SPANS: [&str; 6] = [
    "net_messages_receive",
    "net_apply_state",
    "net_reconcile",
    "net_resim",
    "net_predict",
    "net_interp",
];

thread_local! {
    /// Open spans of the timing subscriber: span index and its enter time.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static OPEN: RefCell<Vec<(usize, Instant)>> = const { RefCell::new(Vec::new()) };
    /// Nanoseconds per span in the current frame.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static SPENT: RefCell<[u64; SPANS.len()]> = const { RefCell::new([0; SPANS.len()]) };
    /// Whether the spans count (the client's phases only, not the server's).
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static TIMING: RefCell<bool> = const { RefCell::new(false) };
}

/// A `tracing` subscriber that only times the spans in [`SPANS`]; every other callsite is off.
struct SpanTimer;

fn span_index(name: &str) -> Option<usize> {
    SPANS.iter().position(|s| *s == name)
}

impl tracing::Subscriber for SpanTimer {
    fn register_callsite(&self, meta: &'static tracing::Metadata<'static>) -> tracing::subscriber::Interest {
        if meta.is_span() && span_index(meta.name()).is_some() {
            tracing::subscriber::Interest::always()
        } else {
            tracing::subscriber::Interest::never()
        }
    }
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        meta.is_span() && span_index(meta.name()).is_some()
    }
    fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let i = span_index(attrs.metadata().name()).unwrap_or(0);
        tracing::span::Id::from_u64(i as u64 + 1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {}
    fn enter(&self, id: &tracing::span::Id) {
        if !TIMING.with(|t| *t.borrow()) {
            return;
        }
        let i = (id.into_u64() - 1) as usize;
        OPEN.with(|o| o.borrow_mut().push((i, Instant::now())));
    }
    fn exit(&self, id: &tracing::span::Id) {
        let i = (id.into_u64() - 1) as usize;
        let Some((open, at)) = OPEN.with(|o| o.borrow_mut().pop()) else {
            return;
        };
        if open == i {
            let ns = at.elapsed().as_nanos() as u64;
            SPENT.with(|s| s.borrow_mut()[i] += ns);
        }
    }
}

fn take_spans() -> [u64; SPANS.len()] {
    SPENT.with(|s| std::mem::take(&mut *s.borrow_mut()))
}

/// The replicated battle state of a unit (health and turret heading), as the army sample sends.
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct UnitNet {
    hp: u32,
    aim: f32,
}

#[derive(Clone, Debug, PartialEq, Default, Replicate)]
struct Pad {
    x: i8,
}

impl NetInput for Pad {}

/// A predicted body: its transform, owner and role.
type Body = (
    &'static mut Transform,
    Option<&'static NetOwner>,
    Option<&'static NetRole>,
);

fn step(
    cx: PredictionCx,
    inputs: Query<(&NetPlayer, &InputCommand<Pad>)>,
    mut q: Query<Body, With<NetPredicted>>,
) {
    for (mut t, owner, role) in &mut q {
        if !cx.simulates(role) {
            continue;
        }
        let Some(p) = cx.owner_player(owner) else {
            continue;
        };
        let x = inputs
            .iter()
            .find(|(n, _)| n.id == p)
            .map_or(0, |(_, c)| c.value.x);
        t.translation.x += f32::from(x) * 0.1;
    }
}

fn feed(cp: Res<ClientPrediction>, mut q: Query<&mut InputCommand<Pad>>) {
    let t = cp.client_tick().0;
    for mut c in &mut q {
        c.value = Pad {
            x: if (t / 40).is_multiple_of(2) { 1 } else { -1 },
        };
    }
}

/// Relevance radius of the army profile, in meters.
const RADIUS: f32 = 150.0;

fn setup(world: &mut World, mode: NetMode, peer: PeerId, send_every: u32) {
    world.insert_resource(mode);
    world.insert_resource(LocalPeer(Some(peer)));
    let mut settings = NetSettings::default();
    settings.replication.send_every_ticks = send_every;
    settings.replication.client_rate_bytes = 50_000_000;
    settings.replication.spawns_per_send = 100_000;
    world.insert_resource(settings);
    register_replicated::<UnitNet>(world, ReplicateOptions::default());
    if add_net_input::<Pad>(world).is_ok() {
        let _ = predict::<Transform>(world, Tolerance::position(0.01));
        add_predicted_systems(world, step);
    }
    regia_net::runtime::ensure_resources(world);
}

/// Where unit `i` stands at tick `t`: on a small circle around its own post inside the radius.
fn unit_at(i: usize, t: u32, away: bool) -> (Vec3, Vec3) {
    let post = Vec3::new(((i % 20) as f32 - 9.5) * 6.0, 0.0, ((i / 20) as f32 - 9.5) * 6.0);
    let w = 0.02 + (i % 7) as f32 * 0.003;
    let a = t as f32 * w + i as f32;
    let off = Vec3::new(a.cos(), 0.0, a.sin()) * 2.0;
    let vel = Vec3::new(-a.sin(), 0.0, a.cos()) * 2.0 * w * 60.0;
    let far = if away {
        Vec3::new(RADIUS * 4.0, 0.0, 0.0)
    } else {
        Vec3::ZERO
    };
    (post + off + far, vel)
}

fn spawn_unit(world: &mut World, i: usize, t: u32) -> Entity {
    let (p, v) = unit_at(i, t, false);
    world
        .spawn((
            Replicated::default(),
            Transform::from_translation(p),
            NetVelocity(v),
            UnitNet {
                hp: 100,
                aim: i as f32,
            },
        ))
        .id()
}

#[derive(Default)]
struct Samples {
    us: Vec<f64>,
    allocs: Vec<u64>,
}

impl Samples {
    fn push(&mut self, us: f64, allocs: u64) {
        self.us.push(us);
        self.allocs.push(allocs);
    }
}

fn pct(v: &[f64], p: usize) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v[(v.len() * p / 100).min(v.len() - 1)]
}

/// Prints one table row and returns the slowest sample (microseconds).
fn row(name: &str, s: &mut Samples) -> f64 {
    s.us.sort_by(f64::total_cmp);
    s.allocs.sort_unstable();
    let n = s.us.len();
    let amax = s.allocs.last().copied().unwrap_or(0);
    let a50 = s.allocs.get(n / 2).copied().unwrap_or(0);
    println!(
        "| {name:<24} | {n:>5} | {:>8.1} | {:>8.1} | {:>8.1} | {:>8.1} | {a50:>6} | {amax:>6} |",
        pct(&s.us, 50),
        pct(&s.us, 95),
        pct(&s.us, 99),
        s.us.last().copied().unwrap_or(0.0),
    );
    s.us.last().copied().unwrap_or(0.0)
}

/// Runs the bench and returns the slowest apply of a measured frame after the join (steady, spawn
/// burst, despawn burst or resim), in microseconds.
#[allow(clippy::too_many_lines)]
fn run(units: usize, peers: u32, rtt_ms: f64, ticks: u32, send_every: u32, squad: usize, burst: u32) -> f64 {
    let client_peer = PeerId(1);
    let mut server = World::new();
    setup(&mut server, NetMode::DedicatedServer, PeerId::SERVER, send_every);
    install_net_interest(&mut server);
    {
        let mut profiles = server.resource_mut::<NetProfiles>();
        let _ = profiles.insert(
            "army",
            NetProfile {
                relevance: RelevanceShape::Spatial {
                    radius: RADIUS,
                    hysteresis: 0.15,
                },
                ..NetProfile::default()
            },
        );
        profiles.set_default("army");
    }
    for p in 1..=peers {
        let peer = PeerId(p);
        server_add_peer(&mut server, peer);
        server
            .resource_mut::<ServerReplication>()
            .set_wire(peer, ConnWire::Acked);
        server.spawn((
            NetViewpoint {
                player: NetPlayerId { peer, local: 0 },
            },
            Transform::default(),
        ));
    }
    let body = server
        .spawn((
            Replicated::default(),
            Transform::default(),
            NetPredicted,
            NetOwner(client_peer),
        ))
        .id();
    let mut slots: Vec<Option<Entity>> = (0..units).map(|i| Some(spawn_unit(&mut server, i, 0))).collect();
    let mut away = vec![false; units];

    let mut client = World::new();
    setup(&mut client, NetMode::Client, client_peer, send_every);
    install_interpolation(&mut client, 60.0, f64::from(send_every));
    set_transport_rtt(&mut client, rtt_ms, 0.0);
    let mut gameplay = Schedule::default();
    gameplay.add_systems(feed);

    let half = ((rtt_ms / 2.0) * 60.0 / 1000.0).round() as u32;
    let mut down: VecDeque<(u32, Datagram)> = VecDeque::new();
    let mut up: VecDeque<(u32, Datagram)> = VecDeque::new();
    let squads = units.div_ceil(squad.max(1));
    let warm = 240;

    let mut receive = Samples::default();
    let mut apply_steady = Samples::default();
    let mut apply_spawn = Samples::default();
    let mut apply_despawn = Samples::default();
    let mut apply_resim = Samples::default();
    let mut apply_join = Samples::default();
    let mut predict_s = Samples::default();
    let mut interp = Samples::default();
    let mut frame = Samples::default();
    let mut spans: Vec<Samples> = SPANS.iter().map(|_| Samples::default()).collect();
    let mut joined = false;
    let mut max_resim = 0u32;
    let mut spawned_total = 0usize;
    let mut despawned_total = 0usize;
    let mut resims = 0u32;

    for t in 0..ticks {
        // Server tick.
        for (i, slot) in slots.iter().enumerate() {
            if let Some(e) = slot {
                let (p, v) = unit_at(i, t, away[i]);
                if let Some(mut tr) = server.get_mut::<Transform>(*e) {
                    tr.translation = p;
                }
                if let Some(mut nv) = server.get_mut::<NetVelocity>(*e) {
                    nv.0 = v;
                }
                if let Some(mut u) = server.get_mut::<UnitNet>(*e) {
                    u.aim = t as f32 * 0.01 + i as f32;
                    if (t + i as u32).is_multiple_of(97) {
                        u.hp = u.hp.saturating_sub(1);
                    }
                }
            }
        }
        if t > warm && burst > 0 && t.is_multiple_of(burst) {
            let k = t / burst;
            let s = (k / 4) as usize % squads;
            let range = s * squad..((s + 1) * squad).min(units);
            match k % 4 {
                0 => {
                    for slot in &mut slots[range] {
                        if let Some(e) = slot.take() {
                            server.despawn(e);
                        }
                    }
                }
                1 => {
                    for i in range {
                        if slots[i].is_none() {
                            slots[i] = Some(spawn_unit(&mut server, i, t));
                        }
                    }
                }
                2 => away[range].fill(true),
                _ => away[range].fill(false),
            }
        }
        while up.front().is_some_and(|(at, _)| *at <= t) {
            if let Some((_, d)) = up.pop_front() {
                server.resource_mut::<NetNode>().inbox.push(d);
            }
        }
        net_receive(&mut server);
        net_apply(&mut server);
        if t.is_multiple_of(29) {
            // A push the client cannot predict: its next state for the body mismatches.
            if let Some(mut tr) = server.get_mut::<Transform>(body) {
                tr.translation.y += 0.25;
            }
        }
        net_predict(&mut server);
        net_send(&mut server);
        let out = std::mem::take(&mut server.resource_mut::<NetNode>().outbox);
        for d in out {
            if d.peer == client_peer {
                down.push_back((t + half.max(1), d));
            }
        }
        {
            let mut rep = server.resource_mut::<ServerReplication>();
            for p in 2..=peers {
                rep.ack_all_state(PeerId(p));
            }
        }

        // Client frame.
        while down.front().is_some_and(|(at, _)| *at <= t) {
            if let Some((_, mut d)) = down.pop_front() {
                d.peer = PeerId::SERVER;
                client.resource_mut::<NetNode>().inbox.push(d);
            }
        }
        let measure = t >= warm || !joined;
        let _ = take_spans();
        TIMING.with(|x| *x.borrow_mut() = true);
        let a0 = ALLOCS.load(Ordering::Relaxed);
        let c0 = Instant::now();
        net_receive(&mut client);
        let c1 = Instant::now();
        let a1 = ALLOCS.load(Ordering::Relaxed);
        net_apply(&mut client);
        let c2 = Instant::now();
        let a2 = ALLOCS.load(Ordering::Relaxed);
        gameplay.run(&mut client);
        net_predict(&mut client);
        let c3 = Instant::now();
        let a3 = ALLOCS.load(Ordering::Relaxed);
        net_interpolate(&mut client, f64::from(t) * 1000.0 / 60.0);
        let c4 = Instant::now();
        let a4 = ALLOCS.load(Ordering::Relaxed);
        TIMING.with(|x| *x.borrow_mut() = false);
        net_send(&mut client);
        let out = std::mem::take(&mut client.resource_mut::<NetNode>().outbox);
        for mut d in out {
            d.peer = client_peer;
            up.push_back((t + half.max(1), d));
        }
        let spent = take_spans();
        let (spawned, despawned) = {
            let ev = client.resource::<NetEvents>();
            (ev.spawned.len(), ev.despawning.len())
        };
        let resim = spent[3] > 0;
        let us = |a: Instant, b: Instant| (b - a).as_secs_f64() * 1e6;
        if !joined && spawned >= units / 2 {
            joined = true;
            apply_join.push(us(c1, c2), a2 - a1);
            continue;
        }
        if !measure {
            continue;
        }
        spawned_total += spawned;
        despawned_total += despawned;
        if resim {
            resims += 1;
            let r = client.resource::<ClientPrediction>().stats.resim_ticks_last;
            max_resim = max_resim.max(r);
        }
        receive.push(us(c0, c1), a1 - a0);
        let apply = (us(c1, c2), a2 - a1);
        if spawned >= squad / 2 {
            apply_spawn.push(apply.0, apply.1);
        } else if despawned >= squad / 2 {
            apply_despawn.push(apply.0, apply.1);
        } else if resim {
            apply_resim.push(apply.0, apply.1);
        } else {
            apply_steady.push(apply.0, apply.1);
        }
        predict_s.push(us(c2, c3), a3 - a2);
        interp.push(us(c3, c4), a4 - a3);
        frame.push(us(c0, c4), a4 - a0);
        for (i, ns) in spent.iter().enumerate() {
            if *ns > 0 {
                spans[i].push(*ns as f64 / 1000.0, 0);
            }
        }
    }
    let copies = client.resource::<regia_net::runtime::NetEntities>().len();
    let cp = client.resource::<ClientPrediction>();
    println!(
        "\nunits {units}, peers {peers}, rtt {rtt_ms} ms ({half} ticks each way), ticks {ticks}, state every {send_every}, \
         squad {squad}, burst every {burst}: client copies {copies}, spawned {spawned_total}, despawned {despawned_total}, \
         rollbacks {resims} (corrections {}, resets {}), max resim {max_resim} ticks",
        cp.stats.corrections, cp.stats.resets
    );
    println!(
        "| phase                    | count |  p50 us  |  p95 us  |  p99 us  |  max us  | a p50  | a max  |"
    );
    println!(
        "|--------------------------|-------|----------|----------|----------|----------|--------|--------|"
    );
    row("receive", &mut receive);
    row("apply (join, all units)", &mut apply_join);
    let worst = [
        row("apply steady", &mut apply_steady),
        row("apply spawn burst", &mut apply_spawn),
        row("apply despawn burst", &mut apply_despawn),
        row("apply with resim", &mut apply_resim),
    ]
    .into_iter()
    .fold(0.0, f64::max);
    row("predict (gameplay+step)", &mut predict_s);
    row("interpolate", &mut interp);
    row("client frame total", &mut frame);
    for (i, s) in spans.iter_mut().enumerate() {
        row(&format!("span {}", SPANS[i]), s);
    }
    worst
}

fn main() {
    let _ = tracing::subscriber::set_global_default(SpanTimer);
    let args: Vec<f64> = std::env::args().skip(1).filter_map(|a| a.parse().ok()).collect();
    let arg = |i: usize, d: f64| args.get(i).copied().unwrap_or(d);
    let units = arg(0, 400.0) as usize;
    let peers = arg(1, 40.0) as u32;
    let rtt = arg(2, 100.0);
    let ticks = arg(3, 3600.0) as u32;
    let send_every = arg(4, 3.0) as u32;
    let squad = arg(5, 25.0) as usize;
    let burst = arg(6, 60.0) as u32;
    let bound_us = arg(7, 0.0);
    let worst = run(
        units,
        peers.max(1),
        rtt,
        ticks,
        send_every.max(1),
        squad.max(1),
        burst,
    );
    if bound_us > 0.0 {
        // The bound already carries its tolerance: the book page states the measured worst apply
        // and the bound passed here (twice that, for a loaded build host).
        println!("\nworst apply after join {worst:.1} us, bound {bound_us:.1} us");
        if worst > bound_us {
            println!("APPLY BOUND EXCEEDED");
            std::process::exit(1);
        }
    }
}
