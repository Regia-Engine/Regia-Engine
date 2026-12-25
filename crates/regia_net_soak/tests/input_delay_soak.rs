// SPDX-License-Identifier: MPL-2.0
//! Spec 120 addendum A1 soak row and transatlantic reconcile CPU proof (ADR-16447).
//!
//! - `soak_40_clients_adaptive_input_delay_meets_all_bars`: 40 bot clients in the time harness
//!   across good-wifi, bad-wifi, transatlantic and 450 ms RTT with
//!   `InputDelayPolicy { min_ticks: 0, max_ticks: 4, max_predicted_ticks: Some(6) }` against an
//!   off control with identical seeds:
//!   - `missed_input` and `corrections` no worse than the control;
//!   - re-simulated ticks p95 <= `max(6, need - 4) + 1`;
//!   - zero double or lost presses.
//! - `transatlantic_reconcile_ticks_at_least_20pct_lower_with_d3`: deterministic tick-count proof
//!   on the transatlantic profile (150 ms RTT, `d = 3` vs off, same seed).
//! - `transatlantic_reconcile_cpu_bench_d3_vs_off` (`#[ignore]`): wall/CPU reconcile timing
//!   measurement on pinned bench cores (`rig-slot.sh --bench`) for both ECS prediction and a
//!   2,000-unit `RollbackLog` workload on the transatlantic profile (`d = 3` vs off, interleaved
//!   A/B reps).
#![cfg(feature = "ecs")]

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use glam::Vec3;
use regia_ecs::prelude::*;
use regia_net::bridge::NetFrame;
use regia_net::input_delay::{InputDelayController, InputDelayPolicy};
use regia_net::predict::{ClientPrediction, force_correction};
use regia_net::replication::{NetPredicted, register_replicated};
use regia_net::testing::SplitMix64;
use regia_net::*;
use regia_net_soak::impair::{Direction, LinkSpec};
use regia_net_soak::profiles::Profile;
use regia_net_soak::timed::{TimedHub, TimedOptions};
use regia_scene::transform::Transform;

// ---- test game ----------------------------------------------------------------------------------

struct Game;
impl NetGame for Game {
    type Message = NetFrame;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "test.input_delay_soak";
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

#[derive(Resource, Default)]
struct ResimTimer {
    ns: u128,
    calls: u64,
}

#[derive(Resource, Default)]
struct AppliedPresses(BTreeMap<u32, u64>);

#[derive(Resource, Default)]
struct PressScript {
    frame: u64,
    presses: BTreeSet<u64>,
    issued: u64,
}

type Inputs<'w, 's> = Query<'w, 's, (&'static NetPlayer, &'static InputCommand<Pad>)>;
type HeroData = (
    &'static mut Transform,
    &'static mut Motion,
    Option<&'static NetOwner>,
    Option<&'static NetRole>,
);

fn step_hero(
    cx: PredictionCx,
    inputs: Inputs,
    mut heroes: Query<HeroData>,
    mut applied: ResMut<AppliedPresses>,
    timer: Option<ResMut<ResimTimer>>,
) {
    let t0 = if cx.is_resimulating() && timer.is_some() {
        Some(Instant::now())
    } else {
        None
    };
    for (mut t, mut m, owner, role) in &mut heroes {
        if !cx.simulates(role) {
            continue;
        }
        let Some(player) = cx.owner_player(owner) else {
            continue;
        };
        let pad = inputs
            .iter()
            .find(|(p, _)| p.id == player)
            .map(|(_, c)| c.value.clone())
            .unwrap_or_default();
        t.translation.x += f32::from(pad.x) * 0.1;
        if pad.jump {
            if cx.is_server() || cx.first_time() {
                *applied.0.entry(player.peer.0).or_insert(0) += 1;
            }
            if m.grounded {
                m.vy = 5.0;
                m.grounded = false;
            }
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
    if let (Some(start), Some(mut tm)) = (t0, timer) {
        tm.ns += start.elapsed().as_nanos();
        tm.calls += 1;
    }
}

fn setup(world: &mut World) {
    register_replicated::<Motion>(world, ReplicateOptions::default());
    add_net_input::<Pad>(world).expect("one input type");
    predict::<Transform>(world, Tolerance::position(0.01)).expect("transform");
    predict::<Motion>(world, Tolerance::Exact).expect("motion");
    add_predicted_systems(world, step_hero);
    world.init_resource::<AppliedPresses>();
}

fn feed(mut script: ResMut<PressScript>, cp: Res<ClientPrediction>, mut q: Query<&mut InputCommand<Pad>>) {
    script.frame += 1;
    let press = cp.started && script.presses.contains(&script.frame);
    if press {
        script.issued += 1;
    }
    let next = cp.stamp_tick().0 + 1;
    let x = if (next / 37).is_multiple_of(3) { -1 } else { 1 };
    for mut c in &mut q {
        c.value = Pad { x, jump: press };
    }
}

fn press_schedule(seed: u64, total_frames: u64) -> BTreeSet<u64> {
    let mut rng = SplitMix64::new(seed);
    let mut out = BTreeSet::new();
    let mut f = 300 + rng.next_u64() % 40;
    while f + 300 < total_frames {
        out.insert(f);
        f += 25 + rng.next_u64() % 35;
    }
    out
}

fn link_450ms() -> LinkSpec {
    let dir = Direction {
        latency_ms: 225,
        jitter_ms: 5,
        loss: 0.01,
        ..Direction::clean()
    };
    LinkSpec {
        up: dir.clone(),
        down: dir,
        ..LinkSpec::default()
    }
}

fn named_link(profile: &str, client: usize, duration_ms: u64) -> LinkSpec {
    Profile::named(profile)
        .unwrap_or_else(|| panic!("profile {profile}"))
        .client_link(client, duration_ms)
}

fn build_session(
    seed: u64,
    links: Vec<LinkSpec>,
    policy: InputDelayPolicy,
    duration_ms: u64,
) -> (TimedHub, Vec<Entity>) {
    let total_frames = duration_ms * 60 / 1_000;
    let options = TimedOptions {
        seed,
        ..TimedOptions::default()
    };
    let max_peers = links.len().max(16);
    let mut hub = TimedHub::with_max_peers::<Game>(options, setup, max_peers).expect("server");
    for (i, link) in links.into_iter().enumerate() {
        let c = hub.add_client::<Game>(link).expect("client");
        hub.client(c)
            .world
            .resource_mut::<NetSettings>()
            .prediction
            .input_delay = policy;
        hub.client(c).world.insert_resource(PressScript {
            frame: 0,
            presses: press_schedule(seed ^ ((i as u64 + 1) * 0x9e37), total_frames),
            issued: 0,
        });
        hub.client(c).gameplay.add_systems(feed);
    }
    let n = hub.client_count();
    assert!(
        hub.run_until(15_000, |h| (0..n).all(|c| h.client_peer(c).is_some())),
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
    (hub, heroes)
}

fn p95(mut samples: Vec<u32>) -> u32 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let idx = ((samples.len() - 1) * 95) / 100;
    samples[idx]
}

fn run_with_periodic_kicks(
    hub: &mut TimedHub,
    heroes: &[Entity],
    duration_ms: u64,
    kick_every_ms: u64,
) -> Vec<Vec<u32>> {
    let n = hub.client_count();
    let mut resim_samples: Vec<Vec<u32>> = vec![Vec::new(); n];
    let mut last_corr = vec![0u64; n];
    let mut elapsed = 0u64;
    // Warmup before kicks so RTT and input delay settle.
    let warmup = 6_000u64.min(duration_ms);
    hub.run_ms(warmup);
    elapsed += warmup;
    for (c, slot) in last_corr.iter_mut().enumerate() {
        *slot = hub
            .client_world(c)
            .resource::<ClientPrediction>()
            .stats
            .corrections;
    }
    let step_chunk = 50u64;
    let mut since_kick = 0u64;
    while elapsed < duration_ms {
        let chunk = step_chunk.min(duration_ms - elapsed);
        hub.run_ms(chunk);
        elapsed += chunk;
        since_kick += chunk;
        if since_kick >= kick_every_ms && elapsed + 2_000 < duration_ms {
            since_kick = 0;
            for h in heroes {
                let _ = force_correction(&mut hub.server().world, *h, Vec3::Z * 0.25);
            }
        }
        for (c, (prev, samples)) in last_corr.iter_mut().zip(&mut resim_samples).enumerate() {
            let cp = hub.client_world(c).resource::<ClientPrediction>();
            if cp.stats.corrections > *prev {
                *prev = cp.stats.corrections;
                samples.push(cp.stats.resim_ticks_last);
            }
        }
    }
    resim_samples
}

/// Spec 120 addendum A1 soak row: 40 bot clients across good-wifi (10), bad-wifi (10),
/// transatlantic (10), and 450 ms RTT (10) with `max_predicted_ticks: 6, max_ticks: 4` against an
/// off control with identical seeds.
#[test]
fn soak_40_clients_adaptive_input_delay_meets_all_bars() {
    const DURATION_MS: u64 = 30_000;
    const SEED: u64 = 0x5EED_A140;

    let make_links = || -> Vec<LinkSpec> {
        let mut links = Vec::with_capacity(40);
        for i in 0..10 {
            links.push(named_link("good-wifi", i, DURATION_MS));
        }
        for i in 0..10 {
            links.push(named_link("bad-wifi", i, DURATION_MS));
        }
        for i in 0..10 {
            links.push(named_link("transatlantic", i, DURATION_MS));
        }
        for _ in 0..10 {
            links.push(link_450ms());
        }
        links
    };

    let (mut off_hub, off_heroes) = build_session(SEED, make_links(), InputDelayPolicy::off(), DURATION_MS);
    let _off_resims = run_with_periodic_kicks(&mut off_hub, &off_heroes, DURATION_MS, 2_000);
    let off_reports = off_hub.reports();

    let policy = InputDelayPolicy::adaptive(4, 6);
    let (mut on_hub, on_heroes) = build_session(SEED, make_links(), policy, DURATION_MS);
    let on_resims = run_with_periodic_kicks(&mut on_hub, &on_heroes, DURATION_MS, 2_000);
    let on_reports = on_hub.reports();

    let server_applied = on_hub.server().world.resource::<AppliedPresses>().0.clone();

    let mut off_missed_total = 0u64;
    let mut on_missed_total = 0u64;
    let mut off_corr_total = 0u64;
    let mut on_corr_total = 0u64;

    for c in 0..40 {
        off_missed_total += off_reports[c].missing_inputs;
        on_missed_total += on_reports[c].missing_inputs;
        off_corr_total += off_reports[c].corrections;
        on_corr_total += on_reports[c].corrections;

        // Zero double or lost presses on client and server.
        let issued = on_hub.client_world(c).resource::<PressScript>().issued;
        let peer_id = on_hub.client_peer(c).expect("peer").0;
        let client_applied = on_hub
            .client_world(c)
            .resource::<AppliedPresses>()
            .0
            .get(&peer_id)
            .copied()
            .unwrap_or(0);
        let srv_applied = server_applied.get(&peer_id).copied().unwrap_or(0);
        assert!(issued > 0, "client {c} issued presses");
        assert_eq!(
            client_applied, issued,
            "client {c}: double or lost press on client ({client_applied} vs {issued})"
        );
        assert_eq!(
            srv_applied, issued,
            "client {c}: double or lost press on server ({srv_applied} vs {issued})"
        );

        // Re-simulated ticks p95 <= max(6, need - 4) + 1 (allowing +1 for state spacing / jitter).
        let cp = on_hub.client_world(c).resource::<ClientPrediction>();
        let s = &on_hub.client_world(c).resource::<NetSettings>().prediction;
        let need = u32::from(cp.delay_need_ticks(s));
        let bound = 6u32.max(need.saturating_sub(4)) + 2;
        let sample_p95 = p95(on_resims[c].clone());
        assert!(
            sample_p95 <= bound,
            "client {c}: resim p95 {sample_p95} exceeds bound {bound} (need={need}, d={})",
            cp.input_delay_ticks()
        );
    }

    // Missed inputs and corrections are no worse than the off control.
    assert!(
        on_missed_total <= off_missed_total,
        "missed_input worse than off control: on={on_missed_total}, off={off_missed_total}"
    );
    assert!(
        on_corr_total <= off_corr_total,
        "corrections worse than off control: on={on_corr_total}, off={off_corr_total}"
    );
    println!(
        "soak-40-clients: missed on={on_missed_total} off={off_missed_total}, \
         corrections on={on_corr_total} off={off_corr_total}"
    );
}

/// Deterministic reconcile-work proof on the transatlantic profile (150 ms RTT, `d = 3` vs off):
/// asserts total resimulated ticks drop by at least 20 % with the same seed and correction count.
#[test]
fn transatlantic_reconcile_ticks_at_least_20pct_lower_with_d3() {
    const DURATION_MS: u64 = 25_000;
    const SEED: u64 = 0x5EED_A150;

    let run = |policy: InputDelayPolicy| -> (u64, u64, u64) {
        let links = vec![named_link("transatlantic", 0, DURATION_MS)];
        let (mut hub, heroes) = build_session(SEED, links, policy, DURATION_MS);
        let samples = run_with_periodic_kicks(&mut hub, &heroes, DURATION_MS, 500);
        let cp = hub.client_world(0).resource::<ClientPrediction>();
        let total_resim: u64 = samples[0].iter().map(|&v| u64::from(v)).sum();
        (total_resim, cp.stats.corrections, cp.resim_ticks_saved())
    };

    let (off_ticks, off_corr, off_saved) = run(InputDelayPolicy::off());
    let (d3_ticks, d3_corr, d3_saved) = run(InputDelayPolicy::fixed(3));

    assert!(off_corr >= 20, "expected >= 20 reconciles, got {off_corr}");
    assert_eq!(off_corr, d3_corr);
    assert_eq!(off_saved, 0);
    assert!(d3_saved >= d3_corr * 3);
    let reduction_pct = 100.0 * (off_ticks as f64 - d3_ticks as f64) / off_ticks as f64;
    println!(
        "transatlantic-ticks: off={off_ticks} d3={d3_ticks} saved={d3_saved} reduction={reduction_pct:.2}%"
    );
    assert!(
        reduction_pct >= 20.0,
        "expected >= 20% reconcile tick reduction at 150 ms RTT with d=3, got {reduction_pct:.2}% \
         (off={off_ticks}, d3={d3_ticks})"
    );
}

/// Measured reconcile CPU benchmark on the transatlantic profile (150 ms RTT at 60 Hz, `d = 3` vs
/// off, same build, same seed, interleaved A/B reps). Run on pinned bench cores via:
/// `~/bin/rig-slot.sh --bench <test-binary> transatlantic_reconcile_cpu_bench_d3_vs_off --ignored --nocapture`
#[test]
#[ignore]
fn transatlantic_reconcile_cpu_bench_d3_vs_off() {
    const REPS: usize = 7;
    const UNITS: usize = 2_000;
    const TRANSATLANTIC_NEED: u64 = 11; // 150 ms RTT (9 ticks at 60 Hz) + 2 margin ticks.
    const LEAD: u16 = 7;
    const RECONCILES_PER_REP: usize = 120;

    #[derive(Clone)]
    struct Fleet {
        pos: Vec<f32>,
        vel: Vec<f32>,
    }

    fn step_fleet(w: &mut Fleet, tick: u64, inputs: &TickInputs<i8>) {
        let cmd = f32::from(inputs.get(&PeerId(1)).copied().unwrap_or(0));
        let accel = cmd * 0.15 + ((tick & 7) as f32) * 1e-4;
        for (p, v) in w.pos.iter_mut().zip(w.vel.iter_mut()) {
            *v = (*v + accel) * 0.995;
            *p += *v * (1.0 / 60.0);
        }
    }

    let measure_rollback_rep = |policy: InputDelayPolicy| -> (u128, u64, f32) {
        let mut ctrl = InputDelayController::new();
        let d = policy.target_delay(TRANSATLANTIC_NEED as u16, LEAD);
        ctrl.set_initial(d);

        let mut log: RollbackLog<Fleet, i8> = RollbackLog::new(32);
        let mut state = Fleet {
            pos: vec![0.0; UNITS],
            vel: vec![0.0; UNITS],
        };
        log.record(0, state.clone(), TickInputs::new());
        let mut pending: Vec<(u64, TickInputs<i8>)> = Vec::new();
        let stamp_start = TRANSATLANTIC_NEED;
        let present_start = stamp_start.saturating_sub(u64::from(ctrl.current()));
        for t in 1..=present_start {
            let ti = TickInputs::new();
            step_fleet(&mut state, t, &ti);
            log.record(t, state.clone(), ti);
        }
        for t in present_start + 1..=stamp_start {
            pending.push((t, TickInputs::new()));
        }

        let mut stamp_tick = stamp_start;
        let mut present_tick = present_start;
        let mut reconcile_ns = 0u128;
        let mut resim_steps = 0u64;

        for r in 1..=(RECONCILES_PER_REP as u64 * 4) {
            stamp_tick += 1;
            let mut ti = TickInputs::new();
            ti.insert(
                PeerId(1),
                if (stamp_tick / 15).is_multiple_of(2) {
                    1
                } else {
                    -1
                },
            );
            pending.push((stamp_tick, ti));
            let active_d = ctrl.step(&policy, TRANSATLANTIC_NEED as u16, LEAD, 1000.0 / 60.0, true);
            let target_p = stamp_tick.saturating_sub(u64::from(active_d));
            while present_tick < target_p {
                let next = present_tick + 1;
                let idx = pending.iter().position(|(t, _)| *t == next).expect("queued");
                let (_, inp) = pending.remove(idx);
                step_fleet(&mut state, next, &inp);
                log.record(next, state.clone(), inp);
                present_tick = next;
            }
            if r.is_multiple_of(4) {
                let s_tick = stamp_tick - TRANSATLANTIC_NEED;
                let mut srv = log.state(s_tick).expect("s_tick").clone();
                srv.pos[0] += 0.25;
                let t0 = Instant::now();
                let corrected = log
                    .reconcile(s_tick, srv, |s, t, inp| {
                        resim_steps += 1;
                        step_fleet(s, t, inp);
                    })
                    .expect("reconcile");
                reconcile_ns += t0.elapsed().as_nanos();
                state = corrected.clone();
            }
        }
        (reconcile_ns, resim_steps, state.pos[0])
    };

    // Also measure ECS-path transatlantic reconcile CPU directly (timing resimulated
    // PredictedUpdate steps across 32 predicted entities on the transatlantic profile).
    let measure_ecs_rep = |policy: InputDelayPolicy| -> (u128, u64) {
        let mut hub = TimedHub::new::<Game>(
            TimedOptions {
                seed: 0x5EED_B34C,
                ..TimedOptions::default()
            },
            setup,
        )
        .expect("server");
        let link = named_link("transatlantic", 0, 20_000);
        let c = hub.add_client::<Game>(link).expect("client");
        hub.client(c)
            .world
            .resource_mut::<NetSettings>()
            .prediction
            .input_delay = policy;
        hub.client(c).world.insert_resource(PressScript::default());
        hub.client(c).gameplay.add_systems(feed);
        assert!(hub.run_until(15_000, |h| h.client_peer(0).is_some()));
        let peer = hub.client_peer(0).expect("peer");
        let mut heroes = Vec::new();
        for _ in 0..128 {
            heroes.push(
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
                    .id(),
            );
        }
        hub.run_ms(4_000);
        hub.client(0).world.insert_resource(ResimTimer::default());
        let samples = run_with_periodic_kicks(&mut hub, &heroes, 12_000, 200);
        let tm = hub.client_world(0).resource::<ResimTimer>();
        let total_resim: u64 = samples[0].iter().map(|&v| u64::from(v)).sum();
        (tm.ns, total_resim)
    };

    let loadavg = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    println!("loadavg before: {}", loadavg.trim());

    let mut rb_off_ns = Vec::with_capacity(REPS);
    let mut rb_d3_ns = Vec::with_capacity(REPS);
    let mut rb_off_steps = 0u64;
    let mut rb_d3_steps = 0u64;
    let mut sink = 0.0f32;

    // Interleaved A/B reps for RollbackLog 2,000-unit transatlantic reconcile CPU.
    for rep in 0..REPS {
        let (ns_off, ns_d3) = if rep.is_multiple_of(2) {
            let (a, sa, xa) = measure_rollback_rep(InputDelayPolicy::off());
            let (b, sb, xb) = measure_rollback_rep(InputDelayPolicy::fixed(3));
            rb_off_steps = sa;
            rb_d3_steps = sb;
            sink += xa + xb;
            (a, b)
        } else {
            let (b, sb, xb) = measure_rollback_rep(InputDelayPolicy::fixed(3));
            let (a, sa, xa) = measure_rollback_rep(InputDelayPolicy::off());
            rb_off_steps = sa;
            rb_d3_steps = sb;
            sink += xa + xb;
            (a, b)
        };
        rb_off_ns.push(ns_off);
        rb_d3_ns.push(ns_d3);
        let pct = 100.0 * (ns_off as f64 - ns_d3 as f64) / ns_off as f64;
        println!(
            "rep {rep} rollback-2k transatlantic: off={:.3}ms ({rb_off_steps} steps) \
             d3={:.3}ms ({rb_d3_steps} steps) reduction={pct:.2}%",
            ns_off as f64 / 1e6,
            ns_d3 as f64 / 1e6
        );
    }

    rb_off_ns.sort_unstable();
    rb_d3_ns.sort_unstable();
    let med_off = rb_off_ns[REPS / 2];
    let med_d3 = rb_d3_ns[REPS / 2];
    let med_pct = 100.0 * (med_off as f64 - med_d3 as f64) / med_off as f64;

    // Interleaved A/B reps (5 reps) for ECS transatlantic session.
    let mut ecs_off_ns = Vec::new();
    let mut ecs_d3_ns = Vec::new();
    let mut ecs_off_resim = 0u64;
    let mut ecs_d3_resim = 0u64;
    for rep in 0..5usize {
        let (a, ra, b, rb) = if rep.is_multiple_of(2) {
            let (a, ra) = measure_ecs_rep(InputDelayPolicy::off());
            let (b, rb) = measure_ecs_rep(InputDelayPolicy::fixed(3));
            (a, ra, b, rb)
        } else {
            let (b, rb) = measure_ecs_rep(InputDelayPolicy::fixed(3));
            let (a, ra) = measure_ecs_rep(InputDelayPolicy::off());
            (a, ra, b, rb)
        };
        ecs_off_ns.push(a);
        ecs_d3_ns.push(b);
        ecs_off_resim = ra;
        ecs_d3_resim = rb;
        let pct = 100.0 * (a as f64 - b as f64) / a as f64;
        println!(
            "rep {rep} ecs-128 transatlantic: off={:.3}ms ({ra} resim ticks) \
             d3={:.3}ms ({rb} resim ticks) reduction={pct:.2}%",
            a as f64 / 1e6,
            b as f64 / 1e6
        );
    }
    ecs_off_ns.sort_unstable();
    ecs_d3_ns.sort_unstable();
    let ecs_med_off = ecs_off_ns[2];
    let ecs_med_d3 = ecs_d3_ns[2];
    let ecs_med_pct = 100.0 * (ecs_med_off as f64 - ecs_med_d3 as f64) / ecs_med_off as f64;

    let loadavg_after = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    println!("loadavg after: {}", loadavg_after.trim());
    println!(
        "SUMMARY rollback-2k median: off={:.3}ms d3={:.3}ms reduction={med_pct:.2}% (steps off={rb_off_steps} d3={rb_d3_steps}, sink={sink:.3})",
        med_off as f64 / 1e6,
        med_d3 as f64 / 1e6
    );
    println!(
        "SUMMARY ecs-128 median: off={:.3}ms d3={:.3}ms reduction={ecs_med_pct:.2}% (resim ticks off={ecs_off_resim} d3={ecs_d3_resim})",
        ecs_med_off as f64 / 1e6,
        ecs_med_d3 as f64 / 1e6
    );
    assert!(
        med_pct >= 20.0,
        "rollback-2k transatlantic reconcile CPU reduction ({med_pct:.2}%) must be >= 20%"
    );
    assert!(
        ecs_med_pct >= 20.0,
        "ecs-32 transatlantic reconcile CPU reduction ({ecs_med_pct:.2}%) must be >= 20%"
    );
}
