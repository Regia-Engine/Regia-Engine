// SPDX-License-Identifier: MPL-2.0
//! ECS-free client-server input delay tests (spec 120 addendum A1, ADR-16447):
//! - `PredictionDriver<G>` with `InputDelayPolicy` (no `ecs` feature required),
//! - Spec A1 test 6: `RollbackLog` over 2,000 units makes `d` fewer step calls per reconcile,
//! - constant-RTT correctness (zero extra mispredicts),
//! - two-run determinism,
//! - zero per-tick allocations in steady state.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use glam::{Quat, Vec3};
use regia_net::input_delay::{InputDelayController, InputDelayPolicy};
use regia_net::predict_driver::{DriverSettings, PredictedSim, PredictionDriver, Reconcile};
use regia_net::{PeerId, RollbackLog, TickInputs};

// ---- counting allocator for zero-alloc proof ----------------------------------------------------

struct CountingAlloc;

// Per thread: the tests of this file run in parallel, and only the measured one may count.
thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

#[allow(unsafe_code)]
// SAFETY: delegates every allocation call directly to `std::alloc::System` while incrementing the
// allocating thread's counter when that thread's `COUNTING` is enabled.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.get() {
            ALLOCS.set(ALLOCS.get() + 1);
        }
        // SAFETY: forwarding the caller's layout contract to System.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarding the caller's pointer and layout contract to System.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

// ---- ECS-free PredictionDriver test sim ---------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Body {
    x: f32,
    v: f32,
}

#[derive(Debug, Default)]
struct LineSim {
    first_runs: u64,
    resim_steps: u64,
}

impl PredictedSim for LineSim {
    type State = Body;
    type Input = f32;

    fn step(&mut self, s: &mut Body, _tick: u64, accel: &f32, first_run: bool) {
        if first_run {
            self.first_runs += 1;
        } else {
            self.resim_steps += 1;
        }
        s.v = (s.v + *accel / 60.0) * 0.99;
        s.x += s.v / 60.0;
    }

    fn matches(&self, predicted: &Body, server: &Body) -> bool {
        (predicted.x - server.x).abs() <= 1e-4 && (predicted.v - server.v).abs() <= 1e-4
    }

    fn error_m(&self, predicted: &Body, server: &Body) -> f32 {
        (predicted.x - server.x).abs()
    }

    fn pose(&self, s: &Body) -> (Vec3, Quat) {
        (Vec3::new(s.x, 0.0, 0.0), Quat::IDENTITY)
    }

    fn checksum(&self, s: &Body) -> Option<u64> {
        Some((u64::from(s.x.to_bits()) << 32) | u64::from(s.v.to_bits()))
    }
}

fn stick(tick: u64) -> f32 {
    ((tick / 25) % 5) as f32 * 2.0 - 4.0
}

fn run_driver_session(
    policy: InputDelayPolicy,
    rtt_ticks: u64,
    ticks: u64,
    push_every: Option<u64>,
) -> (Vec<u32>, u64, u64, u64, Body) {
    // 150 ms RTT at 60 Hz -> 9 ticks RTT, +2 margin -> need = 11, lead = 7.
    let need = (rtt_ticks + 2) as u16;
    let lead = (rtt_ticks / 2 + 2) as u16;
    let mut driver = PredictionDriver::new(LineSim::default(), DriverSettings::default(), Body::default())
        .with_input_delay_policy(policy);
    driver.set_initial_input_delay(need, lead);
    driver.start(0, &Body::default());
    driver.catch_up(u64::from(need));

    let mut server = Body::default();
    let mut server_sim = LineSim::default();
    let mut server_states: Vec<Body> = vec![server];
    let mut stamped_inputs: Vec<f32> = vec![0.0; (need as usize) + 1];

    let mut resim_depths = Vec::new();
    for step in 1..=ticks {
        let stamp = driver.stamp_tick() + 1;
        let inp = stick(stamp);
        if stamped_inputs.len() <= stamp as usize {
            stamped_inputs.resize(stamp as usize + 1, 0.0);
        }
        stamped_inputs[stamp as usize] = inp;
        driver.update_input_delay(need, lead);
        driver.predict(&inp);

        // Server simulates tick `step` (using the input stamped for `step`, already arrived).
        let s_inp = stamped_inputs.get(step as usize).copied().unwrap_or(0.0);
        server_sim.step(&mut server, step, &s_inp, true);
        if push_every.is_some_and(|p| step >= 30 && step.is_multiple_of(p)) {
            server.x += 0.25;
        }
        server_states.push(server);

        // Server state for `step` arrives after `rtt_ticks / 2` ticks; relative to stamp tick
        // `step + need`, that is `need` ticks behind `stamp`.
        if let Some(arrived) = driver.stamp_tick().checked_sub(u64::from(need))
            && let Some(st) = server_states.get(arrived as usize)
        {
            match driver.on_server_state(arrived, st) {
                Reconcile::Corrected { resim_ticks, .. } => resim_depths.push(resim_ticks),
                Reconcile::Reset { .. } => panic!("unexpected reset at tick {arrived}"),
                _ => {}
            }
        }
        driver.advance_visual();
    }

    (
        resim_depths,
        driver.stats().corrections,
        driver.stats().resim_ticks,
        driver.resim_ticks_saved(),
        *driver.state(),
    )
}

#[test]
fn prediction_driver_saves_exactly_d_reconcile_ticks_at_150ms_rtt() {
    let (off_depths, off_corr, off_resim, off_saved, _) =
        run_driver_session(InputDelayPolicy::off(), 9, 600, Some(30));
    let (d3_depths, d3_corr, d3_resim, d3_saved, _) =
        run_driver_session(InputDelayPolicy::fixed(3), 9, 600, Some(30));

    assert!(off_corr >= 15, "expected repeated reconciles: {off_corr}");
    assert_eq!(off_corr, d3_corr, "same number of reconciles");
    assert_eq!(off_depths.len(), d3_depths.len());
    assert_eq!(off_saved, 0);
    for (a, b) in off_depths.iter().zip(&d3_depths) {
        assert_eq!(*a, b + 3, "every reconcile re-runs exactly 3 fewer ticks");
    }
    assert_eq!(off_resim - d3_resim, d3_saved);
    assert_eq!(d3_saved, d3_corr * 3);
}

#[test]
fn prediction_driver_has_zero_mispredicts_at_constant_rtt_and_is_deterministic() {
    let (d0_depths, d0_corr, _, _, s0) = run_driver_session(InputDelayPolicy::off(), 9, 600, None);
    let (d3_depths_a, d3_corr_a, _, _, s3_a) = run_driver_session(InputDelayPolicy::fixed(3), 9, 600, None);
    let (d3_depths_b, d3_corr_b, _, _, s3_b) = run_driver_session(InputDelayPolicy::fixed(3), 9, 600, None);

    assert_eq!(d0_corr, 0);
    assert!(d0_depths.is_empty());
    assert_eq!(d3_corr_a, 0, "no extra mispredicts at constant RTT with d=3");
    assert!(d3_depths_a.is_empty());
    assert_eq!(d3_corr_a, d3_corr_b);
    assert_eq!(d3_depths_a, d3_depths_b);
    assert_eq!(
        s3_a.x.to_bits(),
        s3_b.x.to_bits(),
        "bit-identical across two runs"
    );
    assert_eq!(
        s3_a.v.to_bits(),
        s3_b.v.to_bits(),
        "bit-identical across two runs"
    );
    // Both runs moved substantially.
    assert!(s0.x.abs() > 1.0 && s3_a.x.abs() > 1.0);
}

#[test]
fn prediction_driver_input_delay_allocates_nothing_in_steady_state() {
    let mut driver = PredictionDriver::new(LineSim::default(), DriverSettings::default(), Body::default())
        .with_input_delay_policy(InputDelayPolicy::adaptive(4, 6));
    driver.set_initial_input_delay(11, 7);
    driver.start(0, &Body::default());
    driver.catch_up(11);

    let mut server = Body::default();
    let mut server_sim = LineSim::default();
    let mut history = vec![Body::default(); 256];

    ALLOCS.set(0);
    COUNTING.set(true);
    for step in 1..=200u64 {
        driver.update_input_delay(11, 7);
        let inp = stick(driver.stamp_tick() + 1);
        driver.predict(&inp);
        server_sim.step(&mut server, step, &stick(step), true);
        if step.is_multiple_of(20) {
            server.x += 0.1;
        }
        history[(step % 256) as usize] = server;
        if step > 11 {
            let s_tick = step - 11;
            let _ = driver.on_server_state(s_tick, &history[(s_tick % 256) as usize]);
        }
        driver.advance_visual();
    }
    COUNTING.set(false);
    assert_eq!(
        ALLOCS.get(),
        0,
        "PredictionDriver with input delay must allocate zero times per tick"
    );
    assert!(driver.resim_ticks_saved() > 0);
}

/// Spec 120 addendum A1 test 6 (ADR-16447): a `RollbackLog` game-owned step over 2,000 units
/// makes `d` fewer step calls per reconcile when passing `P = T - d` as the newest tick.
#[test]
fn rollback_log_2000_units_makes_d_fewer_step_calls_per_reconcile() {
    const UNITS: usize = 2_000;
    const RTT_NEED: u64 = 11; // 150 ms RTT + 2 margin at 60 Hz.
    const LEAD: u16 = 7;

    #[derive(Clone)]
    struct World2k {
        pos: Vec<f32>,
    }

    fn step_2k(w: &mut World2k, tick: u64, inputs: &TickInputs<i8>, calls: &mut u64) {
        *calls += 1;
        let cmd = inputs.get(&PeerId(1)).copied().unwrap_or(0);
        let delta = f32::from(cmd) * 0.05 + (tick as f32 * 1e-4);
        for p in &mut w.pos {
            *p += delta;
        }
    }

    let run = |policy: InputDelayPolicy| -> (u64, Vec<u64>) {
        let mut ctrl = InputDelayController::new();
        let d = policy.target_delay(RTT_NEED as u16, LEAD);
        ctrl.set_initial(d);

        let mut log: RollbackLog<World2k, i8> = RollbackLog::new(32);
        let mut state = World2k {
            pos: vec![0.0; UNITS],
        };
        let mut total_reconcile_calls = 0u64;
        let mut per_reconcile = Vec::new();

        // Pre-populate tick 0.
        log.record(0, state.clone(), TickInputs::new());

        // Pending inputs for (P, T].
        let mut pending: Vec<(u64, TickInputs<i8>)> = Vec::new();
        let mut present_tick = 0u64;

        // Initial catch-up to T = RTT_NEED, P = T - d.
        let mut stamp_tick = RTT_NEED;
        let present_target = stamp_tick.saturating_sub(u64::from(ctrl.current()));
        let mut dummy = 0u64;
        for t in 1..=present_target {
            let ti = TickInputs::new();
            step_2k(&mut state, t, &ti, &mut dummy);
            log.record(t, state.clone(), ti);
            present_tick = t;
        }
        for t in present_target + 1..=stamp_tick {
            pending.push((t, TickInputs::new()));
        }

        // Run 300 ticks, triggering a server correction every 25 ticks at S = T - RTT_NEED.
        for step in 1..=300u64 {
            stamp_tick += 1;
            let mut ti = TickInputs::new();
            ti.insert(
                PeerId(1),
                if (stamp_tick / 10).is_multiple_of(2) {
                    1
                } else {
                    -1
                },
            );
            pending.push((stamp_tick, ti));

            let active_d = ctrl.step(&policy, RTT_NEED as u16, LEAD, 1000.0 / 60.0, true);
            let target_p = stamp_tick.saturating_sub(u64::from(active_d));
            while present_tick < target_p {
                let next = present_tick + 1;
                let idx = pending
                    .iter()
                    .position(|(t, _)| *t == next)
                    .expect("queued input");
                let (_, inp) = pending.remove(idx);
                step_2k(&mut state, next, &inp, &mut dummy);
                log.record(next, state.clone(), inp);
                present_tick = next;
            }

            if step >= 25 && step.is_multiple_of(25) {
                let s_tick = stamp_tick - RTT_NEED;
                let mut server_state = log.state(s_tick).expect("s_tick in ring").clone();
                server_state.pos[0] += 0.5;
                let mut calls = 0u64;
                let corrected = log
                    .reconcile(s_tick, server_state, |s, t, inp| step_2k(s, t, inp, &mut calls))
                    .expect("reconcile");
                state = corrected.clone();
                total_reconcile_calls += calls;
                per_reconcile.push(calls);
            }
        }
        (total_reconcile_calls, per_reconcile)
    };

    let (off_calls, off_each) = run(InputDelayPolicy::off());
    let (d3_calls, d3_each) = run(InputDelayPolicy::fixed(3));

    assert_eq!(off_each.len(), 12);
    assert_eq!(d3_each.len(), 12);
    for (a, b) in off_each.iter().zip(&d3_each) {
        assert_eq!(
            *a,
            b + 3,
            "each 2,000-unit reconcile makes exactly 3 fewer step calls"
        );
    }
    assert_eq!(off_calls - d3_calls, 12 * 3);
}
