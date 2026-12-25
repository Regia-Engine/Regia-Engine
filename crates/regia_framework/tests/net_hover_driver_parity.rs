// SPDX-License-Identifier: MPL-2.0
//! The ECS-free `PredictionDriver` (ADR-16136) against the ECS prediction path on recorded hover
//! runs: the same server states in, the same corrections, re-runs, states and rendered offsets out,
//! bit for bit.
//!
//! Each run is the `LoopbackHub` rig of `tests/net_hover.rs` (one dedicated server, one client
//! predicting its hull at 150 ms round trip). After every hub step the test reads what the ECS
//! client did (the newest server tick its reconcile took, the ticks it ran) and replays the same
//! frame through a driver that steps the hull with the same `tick_hull` call net_hover makes. The
//! client runs one tick per fixed step (`ticks_per_step`), so the clock adds no dilation part to the
//! ECS offset and the offsets compare whole.

use std::collections::BTreeMap;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_detsim::hover::RollingField;
use regia_detsim::hover::host::FloorSampler;
use regia_framework::det_hover::{
    DetHoverConfig, DetHoverFloor, DetHoverHull, DetHoverInput, DetHoverState, HopSpeedCache,
    compute_lean_of, hull_rotation, tick_hull,
};
use regia_framework::net_hover::{
    HoverNetInput, NetHover, NetHoverHulls, NetHoverStats, hover_state_matches, install_net_hover,
    net_hover_step,
};
use regia_net::predict::{
    ClientPrediction, InputCommand, NetVisualOffset, PredictionState, add_predicted_systems,
    force_correction, set_transport_rtt,
};
use regia_net::predict_driver::{DriverSettings, PredictedSim, PredictionDriver, Reconcile};
use regia_net::replication::NetPredicted;
use regia_net::settings::PredictionSettings;
use regia_net::testing::{LinkConditions, LoopbackHub};
use regia_net::{NetMode, NetOwner, NetRole, PeerId, Replicated, TransformReplication};
use regia_scene::Transform;

/// 4 ticks each way plus the tick in between: 9 ticks, 150 ms at 60 Hz.
const DELAY_150MS: u64 = 4;

#[derive(Resource, Clone, Copy)]
struct Script(fn(u32) -> HoverNetInput);

/// One side's newest run of each tick: the hull state, the input it stepped with, and the pose its
/// `Transform` took.
#[derive(Resource, Default)]
struct Log(BTreeMap<u32, (DetHoverState, DetHoverInput, Vec3, Quat)>);

fn feed(script: Res<Script>, cp: Res<ClientPrediction>, mut q: Query<&mut InputCommand<HoverNetInput>>) {
    let next = cp.client_tick().0 + 1;
    for mut c in &mut q {
        c.value = (script.0)(next);
    }
}

fn record(
    state: Res<PredictionState>,
    hulls: Query<(&DetHoverState, &DetHoverInput, &Transform, Option<&NetRole>)>,
    mut log: ResMut<Log>,
) {
    for (s, input, t, role) in &hulls {
        if state.simulates(role) {
            log.0
                .insert(state.tick.0, (*s, *input, t.translation, t.rotation));
        }
    }
}

fn setup(world: &mut World) {
    install_net_hover::<HoverNetInput>(world).expect("net hover");
    world.insert_resource(DetHoverFloor::new(RollingField));
    world.init_resource::<Log>();
    add_predicted_systems(world, record.after(net_hover_step::<HoverNetInput>));
}

fn driving(t: u32) -> HoverNetInput {
    if !(60..640).contains(&t) {
        return HoverNetInput::default();
    }
    HoverNetInput {
        throttle: if (t / 90).is_multiple_of(4) { 0.4 } else { 1.0 },
        strafe: if (t / 50).is_multiple_of(3) { -0.6 } else { 0.0 },
        steer: ((t as f32) * 0.021).sin() * 0.8,
        hop: t % 120 == 100,
        jump: t == 333,
    }
}

fn hop_at_200(t: u32) -> HoverNetInput {
    HoverNetInput {
        throttle: 0.5,
        hop: t == 200,
        ..HoverNetInput::default()
    }
}

fn hull_bundle(hull: DetHoverHull) -> impl Bundle {
    let floor = RollingField.floor(0.0, 0.0);
    (
        Replicated {
            transform: TransformReplication::Full,
            ..Replicated::default()
        },
        Transform::from_translation(Vec3::new(0.0, floor, 0.0)),
        hull,
        NetHover::for_hull(&hull, 0),
        DetHoverState::at_rest([0.0, floor, 0.0], 0.0, &hull.params),
        NetPredicted,
        NetOwner(PeerId(1)),
    )
}

struct Rig {
    hub: LoopbackHub,
    hull: Entity,
}

fn rig(seed: u64, script: fn(u32) -> HoverNetInput) -> Rig {
    let hull = DetHoverHull::DEFAULT;
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, seed, setup);
    hub.down = LinkConditions {
        delay_ticks: DELAY_150MS,
        ..LinkConditions::default()
    };
    hub.up = hub.down;
    let c = hub.add_client();
    set_transport_rtt(
        &mut hub.clients[c].world,
        (2 * DELAY_150MS + 1) as f64 * 1000.0 / 60.0,
        0.0,
    );
    // One predicted tick per fixed step: no dilation part in the ECS offset.
    hub.clients[c]
        .world
        .resource_mut::<ClientPrediction>()
        .ticks_per_step = Some(1);
    hub.clients[c].world.insert_resource(Script(script));
    hub.clients[c].gameplay.add_systems(feed);
    hub.server.world.resource_mut::<NetHoverHulls>().insert(hull);
    let hull = hub.server.world.spawn(hull_bundle(hull)).id();
    Rig { hub, hull }
}

/// A hull state and the pose its `Transform` holds.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Snap {
    body: DetHoverState,
    pos: Vec3,
    rot: Quat,
}

/// net_hover's step for one hull outside the ECS: the same `tick_hull` call, lean and rotation.
struct HoverSim {
    hull: DetHoverHull,
    config: DetHoverConfig,
    floor: DetHoverFloor,
    hops: HopSpeedCache,
    steps: u64,
    resim_steps: u64,
    hops_fired: u64,
}

impl PredictedSim for HoverSim {
    type State = Snap;
    type Input = DetHoverInput;

    fn step(&mut self, s: &mut Snap, _tick: u64, input: &DetHoverInput, first_run: bool) {
        let dt = self.config.dt;
        let speed = if input.hop {
            self.hops.get(&self.hull, &self.config.world, dt)
        } else {
            0.0
        };
        let tick = tick_hull(
            &self.hull,
            &mut s.body.0,
            input,
            &*self.floor.0,
            &self.config.world,
            speed,
            dt,
        );
        let lean = compute_lean_of(&self.hull, &s.body.0.state, input);
        s.pos = Vec3::from_array(s.body.0.pos);
        s.rot = hull_rotation(&s.body.0.state, &lean);
        if first_run {
            self.steps += 1;
            self.hops_fired += u64::from(tick.hopped);
        } else {
            self.resim_steps += 1;
        }
    }

    fn matches(&self, predicted: &Snap, server: &Snap) -> bool {
        hover_state_matches(&predicted.body, &server.body)
    }

    fn error_m(&self, predicted: &Snap, server: &Snap) -> f32 {
        Vec3::from_array(predicted.body.0.pos).distance(Vec3::from_array(server.body.0.pos))
    }

    fn pose(&self, s: &Snap) -> (Vec3, Quat) {
        (s.pos, s.rot)
    }
}

fn driver_for(world: &World) -> PredictionDriver<HoverSim> {
    let p = PredictionSettings::default();
    let sim = HoverSim {
        hull: DetHoverHull::DEFAULT,
        config: world
            .get_resource::<DetHoverConfig>()
            .copied()
            .unwrap_or_default(),
        floor: DetHoverFloor::new(RollingField),
        hops: HopSpeedCache::default(),
        steps: 0,
        resim_steps: 0,
        hops_fired: 0,
    };
    let settings = DriverSettings {
        // The ECS clears a rollback the input history (128 ticks) cannot replay.
        history_ticks: 128,
        resim_depth: p.max_resim_ticks,
        // The ECS path's step length, to the bit: from the fixed step's duration.
        step_ms: 1000.0 / regia_net::runtime::tick_hz(world),
        smooth_half_life_ms: p.smooth_half_life_ms,
        max_correction_speed_mps: p.max_correction_speed_mps,
        snap_distance_m: p.snap_distance_m,
    };
    PredictionDriver::new(sim, settings, Snap::default())
}

fn predicted_copy(hub: &mut LoopbackHub) -> Option<Entity> {
    let w = &mut hub.clients[0].world;
    let mut q = w.query_filtered::<(Entity, &NetRole), With<NetHover>>();
    q.iter(w).find(|(_, r)| **r == NetRole::Predicted).map(|(e, _)| e)
}

fn server_snap(hub: &LoopbackHub, tick: u32) -> Snap {
    let (body, _, pos, rot) = *hub
        .server
        .world
        .resource::<Log>()
        .0
        .get(&tick)
        .unwrap_or_else(|| panic!("server logged tick {tick}"));
    Snap { body, pos, rot }
}

/// What a parity run saw.
#[derive(Debug, Default)]
struct Parity {
    frames: u32,
    corrections: u64,
    resim_ticks: u64,
    max_offset_m: f32,
}

/// A server-side change at a server tick: a push through `force_correction`, or a write to the
/// hull's velocity.
enum Poke {
    Push(u32, Vec3),
    Velocity(u32, f32),
}

/// Runs `r` for `steps` hub steps and replays every client frame through a driver, asserting
/// parity after each.
fn run_parity(mut r: Rig, steps: u32, mut pokes: Vec<Poke>) -> Parity {
    let mut driver = driver_for(&r.hub.clients[0].world);
    let mut out = Parity::default();
    let (mut last_steps, mut last_resim) = (0u64, 0u64);
    for step in 0..steps {
        r.hub.step();
        let server_tick = r.hub.server_tick().0;
        if let Some(p) = pokes.first() {
            let at = match p {
                Poke::Push(t, _) | Poke::Velocity(t, _) => *t,
            };
            if server_tick >= at {
                match pokes.remove(0) {
                    Poke::Push(_, by) => {
                        force_correction(&mut r.hub.server.world, r.hull, by).expect("push");
                    }
                    Poke::Velocity(_, dv) => {
                        let mut s = r
                            .hub
                            .server
                            .world
                            .get_mut::<DetHoverState>(r.hull)
                            .expect("state");
                        s.0.state.velocity[0] += dv;
                    }
                }
            }
        }
        let Some(e) = predicted_copy(&mut r.hub) else {
            continue;
        };
        let w = &r.hub.clients[0].world;
        let hs = w.get_resource::<NetHoverStats>().copied().unwrap_or_default();
        let first = hs.steps - last_steps;
        let reruns = hs.resim_steps - last_resim;
        (last_steps, last_resim) = (hs.steps, hs.resim_steps);
        let cp = w.resource::<ClientPrediction>();
        let client_tick = u64::from(cp.client_tick().0);
        let newest = cp.newest_server_tick().map(|t| t.0);
        let ecs = cp.stats.clone();
        let log = &w.resource::<Log>().0;
        if !driver.started() {
            if first + reruns == 0 {
                continue;
            }
            let s = newest.expect("a server state started the prediction");
            driver.start(u64::from(s), &server_snap(&r.hub, s));
            driver.catch_up(client_tick - first);
        } else if let Some(n) = newest
            && Some(u64::from(n)) > driver.newest_server()
        {
            let got = driver.on_server_state(u64::from(n), &server_snap(&r.hub, n));
            if let Reconcile::Corrected { resim_ticks, .. } | Reconcile::Reset { resim_ticks, .. } = got {
                assert_eq!(resim_ticks, ecs.resim_ticks_last, "step {step}: re-run ticks");
                out.resim_ticks += u64::from(resim_ticks);
            }
        }
        for _ in 0..first {
            let t = driver.client_tick() + 1;
            let tick = u32::try_from(t).expect("tick");
            let (_, input, _, _) = log
                .get(&tick)
                .unwrap_or_else(|| panic!("client logged tick {tick}"));
            driver.predict(input);
        }
        driver.advance_visual();
        out.frames += 1;

        let ds = *driver.stats();
        assert_eq!(driver.client_tick(), client_tick, "step {step}: client tick");
        assert_eq!(
            (ds.corrections, ds.resets),
            (ecs.corrections, ecs.resets),
            "step {step}: {ds:?} vs {ecs:?}"
        );
        assert_eq!(ds.snaps, ecs.snaps, "step {step}: snaps");
        assert_eq!(
            ds.max_error_m.to_bits(),
            ecs.max_error_m.to_bits(),
            "step {step}: largest error"
        );
        let state = w.get::<DetHoverState>(e).copied().expect("client state");
        assert_eq!(driver.state().body, state, "step {step}: predicted state");
        let t = w.get::<Transform>(e).copied().expect("client transform");
        assert_eq!(
            (driver.state().pos, driver.state().rot),
            (t.translation, t.rotation),
            "step {step}: pose"
        );
        let o = w.get::<NetVisualOffset>(e).copied().unwrap_or_default();
        let d = driver.visual_offset();
        assert_eq!(
            (
                d.translation.to_array().map(f32::to_bits),
                d.rotation.to_array().map(f32::to_bits)
            ),
            (
                o.translation.to_array().map(f32::to_bits),
                o.rotation.to_array().map(f32::to_bits)
            ),
            "step {step}: rendered offset {d:?} vs {o:?}"
        );
        out.max_offset_m = out.max_offset_m.max(d.translation.length());
        let sim = driver.sim();
        assert_eq!(
            (sim.steps, sim.resim_steps),
            (hs.steps, hs.resim_steps),
            "step {step}: steps"
        );
        assert_eq!(sim.hops_fired, hs.hops, "step {step}: hops");
    }
    assert!(pokes.is_empty(), "every poke landed");
    out.corrections = driver.stats().corrections;
    out
}

/// A clean link: no correction on either path, and the two agree on every frame.
#[test]
fn a_clean_run_agrees_bit_for_bit() {
    let p = run_parity(rig(32, driving), 760, Vec::new());
    assert!(p.frames > 700, "{p:?}");
    assert_eq!(p.corrections, 0, "{p:?}");
}

/// A 1 m server push at tick 300: one correction on both paths, the same re-run, the same offset
/// decaying frame by frame.
#[test]
fn a_server_push_corrects_the_same_on_both_paths() {
    let p = run_parity(
        rig(33, driving),
        720,
        vec![Poke::Push(300, Vec3::new(1.0, 0.0, 0.0))],
    );
    assert_eq!(p.corrections, 1, "{p:?}");
    assert!(p.resim_ticks > 0 && p.max_offset_m > 0.5, "{p:?}");
}

/// A 20-tick outage of everything the client sends while the hull carves: the server repeats
/// commands, both paths mispredict for real and correct the same way.
#[test]
fn an_input_outage_corrects_the_same_on_both_paths() {
    let mut r = rig(36, driving);
    r.hub.up_drop = Some(Box::new(|step, _, _| (300..320).contains(&step)));
    let p = run_parity(r, 760, Vec::new());
    assert!(p.corrections >= 1, "{p:?}");
}

/// Three velocity pushes around a hop at tick 200: re-runs cross the hop on both paths, and the
/// driver's sim fires it once, like net_hover.
#[test]
fn reruns_across_a_hop_agree_and_fire_it_once() {
    let p = run_parity(
        rig(34, hop_at_200),
        360,
        vec![
            Poke::Velocity(196, 0.5),
            Poke::Velocity(199, 0.5),
            Poke::Velocity(201, 0.5),
        ],
    );
    assert!(p.corrections >= 3, "{p:?}");
}
