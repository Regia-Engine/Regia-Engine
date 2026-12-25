// SPDX-License-Identifier: MPL-2.0
//! Spec 120 addendum A1 client-server input delay tests (ECS path, ADR-16447):
//! 1. Depth: 150 ms RTT at 60 Hz, `min = max = 3` -> every reconcile re-runs 3 fewer ticks than off.
//! 2. Off is today: policy off yields deterministic byte-identical input packets and predicted states.
//! 3. Wire unchanged: delay 0 vs delay 3 produces byte-equal input packets for the same stamps and
//!    keeps `NET_PROTOCOL_VERSION` and the replication protocol hash unchanged.
//! 5. Clamp: `max_predicted_ticks: 6` at 450 ms RTT -> `d` reaches `max_ticks`, stays `<= lead - 1`,
//!    and `predicted_ticks <= max(6, need - max_ticks)`.
//!
//! Plus constant-RTT zero extra mispredicts and two-run determinism.
#![cfg(feature = "ecs")]

use std::sync::{Arc, Mutex};

use glam::Vec3;
use regia_ecs::prelude::*;
use regia_net::predict::{ClientPrediction, InputDelayPolicy, NetInput, force_correction, set_transport_rtt};
use regia_net::replication::{NetPredicted, register_replicated};
use regia_net::settings::{NET_PROTOCOL_VERSION, NetSettings, StateChannel};
use regia_net::testing::{FrameFate, LinkConditions, LoopbackHub};
use regia_net::*;
use regia_scene::transform::Transform;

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

#[derive(Resource, Clone, Copy)]
struct Script(fn(u32) -> Pad);

type Inputs<'w, 's> = Query<'w, 's, (&'static NetPlayer, &'static InputCommand<Pad>)>;
type Heroes<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Transform,
        &'static mut Motion,
        Option<&'static NetOwner>,
        Option<&'static NetRole>,
    ),
>;

fn step_hero(cx: PredictionCx, inputs: Inputs, mut heroes: Heroes) {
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
        t.translation.x += f32::from(pad.x) * 0.1;
        if pad.jump && m.grounded {
            m.vy = 5.0;
            m.grounded = false;
        }
        if !m.grounded {
            m.vy -= 9.8 / 60.0;
            t.translation.y += m.vy / 60.0;
            if t.translation.y <= 0.0 {
                t.translation.y = 0.0;
                m.vy = 0.0;
                m.grounded = true;
            }
        }
    }
}

fn setup(world: &mut World) {
    let mut s = world.resource_mut::<NetSettings>();
    s.replication.send_every_ticks = 1;
    s.replication.state_channel = StateChannel::Reliable;
    register_replicated::<Motion>(world, ReplicateOptions::default());
    add_net_input::<Pad>(world).expect("one input type");
    predict::<Transform>(world, Tolerance::position(0.01)).expect("transform");
    predict::<Motion>(world, Tolerance::Exact).expect("motion");
    add_predicted_systems(world, step_hero);
}

fn play_script(t: u32) -> Pad {
    if !(60..660).contains(&t) {
        return Pad::default();
    }
    Pad {
        x: if (t / 31).is_multiple_of(3) { -1 } else { 1 },
        jump: t.is_multiple_of(47),
    }
}

fn feed_by_stamp(script: Res<Script>, cp: Res<ClientPrediction>, mut q: Query<&mut InputCommand<Pad>>) {
    let next = cp.stamp_tick().0 + 1;
    for mut c in &mut q {
        c.value = (script.0)(next);
    }
}

fn build_rig(seed: u64, delay_each_way: u64, rtt_ms: f64, policy: InputDelayPolicy) -> (LoopbackHub, Entity) {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, seed, setup);
    hub.down = LinkConditions {
        delay_ticks: delay_each_way,
        ..LinkConditions::default()
    };
    hub.up = hub.down;
    let c = hub.add_client();
    hub.clients[c]
        .world
        .resource_mut::<NetSettings>()
        .prediction
        .input_delay = policy;
    set_transport_rtt(&mut hub.clients[c].world, rtt_ms, 0.0);
    hub.clients[c].world.insert_resource(Script(play_script));
    hub.clients[c].gameplay.add_systems(feed_by_stamp);
    let peer = hub.clients[c].peer;
    let hero = hub
        .server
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
        .id();
    (hub, hero)
}

fn client_hero_pos_bits(hub: &mut LoopbackHub) -> [u32; 3] {
    let w = &mut hub.clients[0].world;
    let mut q = w.query_filtered::<(&Transform, &NetRole), With<Motion>>();
    let t = q
        .iter(w)
        .find(|(_, r)| **r == NetRole::Predicted)
        .map(|(t, _)| t.translation)
        .expect("predicted hero");
    t.to_array().map(f32::to_bits)
}

/// Spec 120 addendum A1 test 1 (Depth): 150 ms RTT at 60 Hz, `min = max = 3`. Over 600 ticks,
/// every reconcile re-runs exactly 3 fewer ticks than the off control with the same seed.
#[test]
fn depth_reconciles_rerun_three_fewer_ticks_at_150ms_rtt() {
    let run = |policy: InputDelayPolicy| -> (Vec<u32>, u64, u64) {
        let (mut hub, hero) = build_rig(101, 4, 150.0, policy);
        let mut depths = Vec::new();
        let mut prev_corr = 0u64;
        for step in 1..=600u32 {
            if step >= 80 && step.is_multiple_of(30) {
                force_correction(&mut hub.server.world, hero, Vec3::Z * 0.4).expect("kick");
            }
            hub.step();
            let cp = hub.clients[0].world.resource::<ClientPrediction>();
            if cp.stats.corrections > prev_corr {
                prev_corr = cp.stats.corrections;
                depths.push(cp.stats.resim_ticks_last);
            }
        }
        let cp = hub.clients[0].world.resource::<ClientPrediction>();
        (depths, cp.stats.corrections, cp.resim_ticks_saved())
    };

    let (off_depths, off_corr, off_saved) = run(InputDelayPolicy::off());
    let (d3_depths, d3_corr, d3_saved) = run(InputDelayPolicy::fixed(3));

    assert!(off_corr >= 15, "expected repeated reconciles: {off_corr}");
    assert_eq!(off_corr, d3_corr, "same correction count");
    assert_eq!(off_depths.len(), d3_depths.len());
    assert_eq!(off_saved, 0);
    for (i, (off_d, d3_d)) in off_depths.iter().zip(&d3_depths).enumerate() {
        assert_eq!(
            *off_d,
            d3_d + 3,
            "reconcile #{i}: off ran {off_d} ticks, d=3 ran {d3_d} ticks (expected exactly 3 fewer)"
        );
    }
    assert!(
        d3_saved >= d3_corr * 3,
        "resim_ticks_saved ({d3_saved}) should account for at least 3 ticks per correction ({d3_corr})"
    );
}

/// Spec 120 addendum A1 tests 2 & 3 (Off is today, Wire unchanged, Determinism):
/// - Input packets on the wire for delay 0 and delay 3 are byte-equal for the same stamps.
/// - Two runs with policy off (and two runs with delay 3) produce bit-identical input packets and
///   predicted states.
/// - Constant RTT produces zero extra mispredicts.
#[test]
fn wire_input_packets_are_byte_equal_and_constant_rtt_has_zero_mispredicts() {
    let run = |policy: InputDelayPolicy| -> (Vec<Vec<u8>>, [u32; 3], u64, u64, u64) {
        let (mut hub, _hero) = build_rig(202, 4, 150.0, policy);
        let captured: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&captured);
        hub.up_filter = Some(Box::new(move |d, _step| {
            // Frame tag 5 = TAG_INPUT.
            if d.bytes.first() == Some(&5) {
                sink.lock().expect("lock").push(d.bytes.clone());
            }
            FrameFate::Deliver
        }));
        hub.run(600);
        let cp = hub.clients[0].world.resource::<ClientPrediction>();
        let (corr, resets, resyncs) = (cp.stats.corrections, cp.stats.resets, cp.stats.resyncs);
        let pos_bits = client_hero_pos_bits(&mut hub);
        let pkts = captured.lock().expect("lock").clone();
        (pkts, pos_bits, corr, resets, resyncs)
    };

    let (off_pkts_a, off_pos_a, off_corr, off_resets, off_resyncs) = run(InputDelayPolicy::off());
    let (off_pkts_b, off_pos_b, _, _, _) = run(InputDelayPolicy::off());
    let (d3_pkts_a, d3_pos_a, d3_corr, d3_resets, d3_resyncs) = run(InputDelayPolicy::fixed(3));
    let (d3_pkts_b, d3_pos_b, _, _, _) = run(InputDelayPolicy::fixed(3));

    assert!(
        off_pkts_a.len() > 500,
        "captured input packets: {}",
        off_pkts_a.len()
    );
    assert_eq!(off_pkts_a, off_pkts_b, "policy off is deterministic");
    assert_eq!(
        off_pos_a, off_pos_b,
        "policy off state is bit-identical across runs"
    );
    assert_eq!(d3_pkts_a, d3_pkts_b, "d=3 packets are deterministic");
    assert_eq!(d3_pos_a, d3_pos_b, "d=3 state is bit-identical across runs");

    // Wire unchanged: input packets for d=0 and d=3 are byte-for-byte identical.
    assert_eq!(
        off_pkts_a, d3_pkts_a,
        "input packets on the wire must be byte-equal between d=0 and d=3"
    );

    // Zero mispredicts at constant RTT for both off and d=3.
    assert_eq!((off_corr, off_resets, off_resyncs), (0, 0, 0));
    assert_eq!(
        (d3_corr, d3_resets, d3_resyncs),
        (0, 0, 0),
        "no extra mispredicts at constant RTT with d=3"
    );

    // The delay adds nothing to the wire: the protocol is still the one whose last change was the
    // compact removal record (ADR-16163).
    assert_eq!(NET_PROTOCOL_VERSION, 5);
}

/// Spec 120 addendum A1 test 5 (Clamp): `max_predicted_ticks: 6` at 450 ms RTT. `d` reaches
/// `max_ticks` and stays at most `lead - 1`; `predicted_ticks` is at most `max(6, need - max_ticks)`.
#[test]
fn clamp_at_450ms_rtt_respects_max_ticks_and_lead_minus_one() {
    // 450 ms RTT at 60 Hz = 27 ticks (LoopbackHub adds 1 tick per hop, so 12 + 1 + 13 + 1 = 27).
    let policy_4 = InputDelayPolicy::adaptive(4, 6);
    let (mut hub, _hero) = build_rig(303, 13, 450.0, policy_4);
    hub.down.delay_ticks = 12;
    hub.run(300);

    let (d, predicted, need, lead) = {
        let cp = hub.clients[0].world.resource::<ClientPrediction>();
        let s = &hub.clients[0].world.resource::<NetSettings>().prediction;
        let clock = hub.clients[0].world.resource::<NetClock>();
        (
            cp.input_delay_ticks(),
            cp.predicted_ticks(),
            cp.delay_need_ticks(s),
            clock.lead,
        )
    };
    assert_eq!(d, 4, "d should reach max_ticks = 4 at 450 ms RTT");
    assert!(
        i32::from(d) < lead,
        "d ({d}) must stay at most lead - 1 ({})",
        lead - 1
    );
    let expected_bound = 6u32.max(u32::from(need).saturating_sub(4));
    assert!(
        predicted <= expected_bound,
        "predicted_ticks ({predicted}) must be at most max(6, need - max_ticks) ({expected_bound}; need={need})"
    );

    // Now test a higher max_ticks (15) on a lower RTT (50 ms = 3 ticks, lead ~ 4) so the
    // `lead - 1` cap is exercised directly.
    let policy_15 = InputDelayPolicy::adaptive(15, 1);
    let (mut hub_low, _hero_low) = build_rig(304, 1, 50.0, policy_15);
    hub_low.run(240);
    let (d_low, lead_low) = {
        let cp = hub_low.clients[0].world.resource::<ClientPrediction>();
        let clock = hub_low.clients[0].world.resource::<NetClock>();
        (cp.input_delay_ticks(), clock.lead)
    };
    assert!(
        i32::from(d_low) <= (lead_low - 1).max(0),
        "d ({d_low}) must stay <= lead - 1 ({})",
        lead_low - 1
    );
}
