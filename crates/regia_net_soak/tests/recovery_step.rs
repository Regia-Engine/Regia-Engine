// SPDX-License-Identifier: MPL-2.0
//! Recovery after a 100 % uplink loss burst (ADR-10900, a deterministic impairment case):
//! the own pawn's drawn correction is spread over a few frames at a capped speed instead of one
//! sharp step, and its final error is still small.
//!
//! The client walks; for 600 ms every datagram is dropped, and in the middle of it the player
//! stops. The server never hears the stop until the link returns and repeats the last input
//! (walking), so its pawn overshoots. The pawn stands still from the stop on, so every movement of
//! its drawn pose (simulated pose + `NetVisualOffset`) after the stop is correction. Two bursts:
//!
//! - **Uplink only** (a partner game's case): the downlink stays clean, so the client sees the server's pawn
//!   walk on and is corrected a little every tick while the burst lasts.
//! - **Both directions** (a full outage): the client hears nothing, and when the link returns its
//!   prediction is corrected by the whole overshoot (most of a metre) at once: the case the cap is
//!   for.
//!
//! Bar ([`RECOVERY_STEP_BAR_M`]): no drawn step after the stop moves more than 0.09 m (the
//! default `prediction.max_correction_speed_mps` of 5 m/s is 0.083 m a step at 60 Hz; a partner game's own
//! bar is 0.15 m). The control run turns the cap off and shows the half-life's first step alone
//! is over the bar, so the test sees the problem it guards. Virtual time; deterministic from the
//! seed; nothing sleeps.
#![cfg(feature = "ecs")]

use glam::Vec3;
use regia_ecs::prelude::*;
use regia_net::bridge::NetFrame;
use regia_net::predict::{ClientPrediction, NetVisualOffset};
use regia_net::replication::{NetPredicted, register_replicated};
use regia_net::*;
use regia_net_soak::impair::{Direction, LinkPhase, LinkSpec};
use regia_net_soak::timed::{TimedHub, TimedOptions};
use regia_scene::transform::Transform;

/// The largest drawn step allowed after the stop, meters (see the module docs).
const RECOVERY_STEP_BAR_M: f32 = 0.09;
/// The largest drawn error left once the pawn settled, meters.
const FINAL_ERROR_BAR_M: f32 = 0.01;
/// Walking speed, meters a tick (3 m/s at 60 Hz).
const SPEED_M_PER_TICK: f32 = 0.05;
/// The uplink loss burst, virtual milliseconds.
const BURST: (u64, u64) = (5_000, 5_600);
/// When the player stops: inside the burst, so the server cannot hear it.
const STOP_AT_MS: u64 = 5_150;

struct Game;
impl NetGame for Game {
    type Message = NetFrame;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "test.recovery_step";
    const PROTOCOL_VERSION: u32 = 1;
}

#[derive(Clone, Debug, PartialEq, Default, Replicate)]
struct Pad {
    walk: bool,
}

impl NetInput for Pad {
    // A missing input repeats the last one (spec 73 § 5): the server keeps walking.
    fn on_missing(last: &Self) -> Self {
        last.clone()
    }
}

#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Walker {
    steps: u32,
}

/// Client: the last client tick the player walks on.
#[derive(Resource, Clone, Copy)]
struct StopAfter(u32);

type Inputs<'w, 's> = Query<'w, 's, (&'static NetPlayer, &'static InputCommand<Pad>)>;
type WalkerData = (
    &'static mut Transform,
    &'static mut Walker,
    Option<&'static NetOwner>,
    Option<&'static NetRole>,
);

fn step_walker(cx: PredictionCx, inputs: Inputs, mut walkers: Query<WalkerData>) {
    for (mut t, mut w, owner, role) in &mut walkers {
        if !cx.simulates(role) {
            continue;
        }
        let player = cx.owner_player(owner);
        let walk = inputs
            .iter()
            .find(|(p, _)| Some(p.id) == player)
            .is_some_and(|(_, c)| c.value.walk);
        if walk {
            t.translation.x += SPEED_M_PER_TICK;
            w.steps += 1;
        }
    }
}

fn setup(world: &mut World) {
    register_replicated::<Walker>(world, ReplicateOptions::default());
    add_net_input::<Pad>(world).expect("one input type");
    predict::<Transform>(world, Tolerance::position(0.01)).expect("transform");
    predict::<Walker>(world, Tolerance::Exact).expect("walker");
    add_predicted_systems(world, step_walker);
}

/// [`setup`] with the correction speed cap off: the plain half-life (the control run).
fn setup_uncapped(world: &mut World) {
    world
        .resource_mut::<NetSettings>()
        .prediction
        .max_correction_speed_mps = 0.0;
    setup(world);
}

fn feed(stop: Res<StopAfter>, cp: Res<ClientPrediction>, mut q: Query<&mut InputCommand<Pad>>) {
    let next = cp.client_tick().0 + 1;
    for mut c in &mut q {
        c.value = Pad { walk: next <= stop.0 };
    }
}

/// 30 ms each way; both directions drop everything inside [`BURST`].
fn outage_link() -> LinkSpec {
    let clean = Direction {
        latency_ms: 30,
        ..Direction::clean()
    };
    LinkSpec {
        up: clean.clone(),
        down: clean,
        outages: vec![BURST],
        ..LinkSpec::default()
    }
}

/// 30 ms each way; the uplink drops everything inside [`BURST`].
fn burst_link() -> LinkSpec {
    let clean = Direction {
        latency_ms: 30,
        ..Direction::clean()
    };
    let dead = Direction {
        loss: 1.0,
        ..clean.clone()
    };
    LinkSpec {
        up: clean.clone(),
        down: clean.clone(),
        phases: vec![
            LinkPhase {
                at_ms: BURST.0,
                up: dead,
                down: clean.clone(),
            },
            LinkPhase {
                at_ms: BURST.1,
                up: clean.clone(),
                down: clean,
            },
        ],
        ..LinkSpec::default()
    }
}

/// What one run measured.
#[derive(Debug)]
struct Recovery {
    /// The largest drawn step after the stop, meters.
    max_step_m: f32,
    /// Drawn steps over 1 mm after the stop (how many frames the correction was spread over).
    moving_frames: usize,
    /// The largest correction or reset the client made after the stop
    /// (`PredictionStats::last_correction_m`), meters.
    max_correction_m: f32,
    /// Corrections and resets after the stop.
    corrections: u64,
    snaps: u64,
    /// |drawn − server| once both stood still for 3 s, meters.
    final_error_m: f32,
}

fn client_walker(hub: &mut TimedHub) -> Option<Entity> {
    let w = &mut hub.client(0).world;
    let mut q = w.query_filtered::<(Entity, &NetRole), With<Walker>>();
    q.iter(w).find(|(_, r)| **r == NetRole::Predicted).map(|(e, _)| e)
}

fn drawn(world: &World, e: Entity) -> Vec3 {
    let sim = world.get::<Transform>(e).map_or(Vec3::NAN, |t| t.translation);
    let offset = world
        .get::<NetVisualOffset>(e)
        .map_or(Vec3::ZERO, |o| o.translation);
    sim + offset
}

fn run(seed: u64, setup: fn(&mut World), link: LinkSpec) -> Recovery {
    let mut hub = TimedHub::new::<Game>(
        TimedOptions {
            seed,
            ..TimedOptions::default()
        },
        setup,
    )
    .expect("server");
    let c = hub.add_client::<Game>(link).expect("client");
    hub.client(c).world.insert_resource(StopAfter(u32::MAX));
    hub.client(c).gameplay.add_systems(feed);
    assert!(
        hub.run_until(10_000, |h| h.client_peer(0).is_some()),
        "the client connects"
    );
    let peer = hub.client_peer(0).expect("peer");
    let hero = hub
        .server()
        .world
        .spawn((
            Replicated {
                transform: TransformReplication::PositionOnly,
                ..Replicated::default()
            },
            Transform::default(),
            Walker::default(),
            NetPredicted,
            NetOwner(peer),
        ))
        .id();
    hub.run_until_us(STOP_AT_MS * 1_000);
    let stop = hub.client(c).world.resource::<ClientPrediction>().client_tick().0;
    hub.client(c).world.insert_resource(StopAfter(stop));
    let e = client_walker(&mut hub).expect("the client predicts its walker");
    // Two updates for the last walking tick to run.
    let mut seen = hub.client_updates(c);
    while hub.client_updates(c) < seen + 2 {
        hub.step();
    }
    seen = hub.client_updates(c);
    let mut last = drawn(hub.client_world(c), e);
    let mut max_step_m = 0.0f32;
    let mut max_correction_m = 0.0f32;
    let mut moving_frames = 0;
    let before = hub.client_world(c).resource::<ClientPrediction>().stats.clone();
    let end_us = (BURST.1 + 3_000) * 1_000;
    while hub.now_us() < end_us {
        hub.step();
        if hub.client_updates(c) == seen {
            continue;
        }
        seen = hub.client_updates(c);
        let now = drawn(hub.client_world(c), e);
        let step = (now - last).length();
        max_step_m = max_step_m.max(step);
        if step > 1e-3 {
            moving_frames += 1;
        }
        let s = hub.client_world(c).resource::<ClientPrediction>().stats.clone();
        max_correction_m = max_correction_m.max(s.last_correction_m);
        last = now;
    }
    let stats = hub.client_world(c).resource::<ClientPrediction>().stats.clone();
    let server = hub
        .server_world()
        .get::<Transform>(hero)
        .map_or(Vec3::NAN, |t| t.translation);
    Recovery {
        max_step_m,
        moving_frames,
        max_correction_m,
        corrections: (stats.corrections + stats.resets) - (before.corrections + before.resets),
        snaps: stats.snaps - before.snaps,
        final_error_m: (last - server).length(),
    }
}

/// a partner game's case, a 100 % uplink loss burst: with the default settings no drawn step after the stop
/// is over the bar, nothing snaps, and the pawn ends where the server has it.
#[test]
fn recovery_after_a_full_uplink_loss_burst_is_drawn_smoothly() {
    let r = run(0x5EED_0B28, setup, burst_link());
    println!("recovery-step uplink burst: {r:?}");
    assert!(r.corrections >= 1, "the burst forced a correction: {r:?}");
    assert_eq!(r.snaps, 0, "smoothed, not snapped: {r:?}");
    assert!(
        r.max_step_m <= RECOVERY_STEP_BAR_M,
        "largest drawn step {} m over the {RECOVERY_STEP_BAR_M} m bar: {r:?}",
        r.max_step_m
    );
    assert!(
        r.final_error_m <= FINAL_ERROR_BAR_M,
        "final error {} m over {FINAL_ERROR_BAR_M} m: {r:?}",
        r.final_error_m
    );
}

/// A 100 % loss burst in both directions: the whole overshoot is corrected at once. The bar holds
/// with the default settings, the correction is spread over several frames, no snap hides it, and
/// the pawn ends where the server has it; with the cap off the same burst is drawn in one step over
/// the bar, so the test sees the problem it guards.
#[test]
fn recovery_after_a_full_outage_is_spread_over_frames() {
    let r = run(0x5EED_0B28, setup, outage_link());
    println!("recovery-step outage: {r:?}");
    assert!(r.corrections >= 1, "the burst forced a correction: {r:?}");
    assert!(
        r.max_correction_m >= 0.6,
        "the correction is large enough to matter: {r:?}"
    );
    assert_eq!(r.snaps, 0, "smoothed, not snapped: {r:?}");
    assert!(
        r.max_step_m <= RECOVERY_STEP_BAR_M,
        "largest drawn step {} m over the {RECOVERY_STEP_BAR_M} m bar: {r:?}",
        r.max_step_m
    );
    assert!(r.moving_frames >= 5, "spread over frames: {r:?}");
    assert!(
        r.final_error_m <= FINAL_ERROR_BAR_M,
        "final error {} m over {FINAL_ERROR_BAR_M} m: {r:?}",
        r.final_error_m
    );

    let control = run(0x5EED_0B28, setup_uncapped, outage_link());
    println!("recovery-step outage, cap off: {control:?}");
    assert!(
        control.max_step_m > RECOVERY_STEP_BAR_M,
        "the half-life alone draws one sharp step: {control:?}"
    );
    assert!(control.final_error_m <= FINAL_ERROR_BAR_M, "{control:?}");
}

/// The same seed gives the same numbers (the soak is deterministic).
#[test]
fn recovery_runs_are_deterministic() {
    let a = run(7, setup, outage_link());
    let b = run(7, setup, outage_link());
    assert_eq!(a.max_step_m.to_bits(), b.max_step_m.to_bits(), "{a:?} vs {b:?}");
    assert_eq!(a.final_error_m.to_bits(), b.final_error_m.to_bits());
    assert_eq!((a.corrections, a.snaps), (b.corrections, b.snaps));
}
