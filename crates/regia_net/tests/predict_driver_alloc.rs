// SPDX-License-Identifier: MPL-2.0
//! The ECS-free `PredictionDriver` (ADR-16136) allocates nothing per tick in steady state: its
//! input and state ring is sized once in `PredictionDriver::new`, and predicting, reconciling,
//! re-running after a correction, resetting and decaying the visual offset all work in place.
//! Counted with the shared counting allocator (ADR-5718) on this test's own thread.

use glam::{Quat, Vec3};
use regia_net::predict_driver::{DriverSettings, PredictedSim, PredictionDriver, Reconcile};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Body {
    x: f32,
    v: f32,
}

fn step_body(b: &mut Body, accel: f32) {
    b.v = (b.v + accel / 60.0) * 0.99;
    b.x += b.v / 60.0;
}

struct BodySim;

impl PredictedSim for BodySim {
    type State = Body;
    type Input = f32;

    fn step(&mut self, s: &mut Body, _tick: u64, accel: &f32, _first_run: bool) {
        step_body(s, *accel);
    }

    fn matches(&self, p: &Body, s: &Body) -> bool {
        p.x.to_bits() == s.x.to_bits() && p.v.to_bits() == s.v.to_bits()
    }

    fn error_m(&self, p: &Body, s: &Body) -> f32 {
        (p.x - s.x).abs()
    }

    fn pose(&self, s: &Body) -> (Vec3, Quat) {
        (Vec3::new(s.x, 0.0, 0.0), Quat::IDENTITY)
    }

    fn checksum(&self, s: &Body) -> Option<u64> {
        Some((u64::from(s.x.to_bits()) << 32) | u64::from(s.v.to_bits()))
    }
}

fn input(tick: u64) -> f32 {
    ((tick * 7_919) % 201) as f32 / 50.0 - 2.0
}

/// The server's states usually arrive this many ticks after the client predicted them.
const DELAY: u64 = 6;
/// Every this many ticks the states stop for `OUTAGE` ticks, then one arrives `LATE` ticks old.
const PERIOD: u64 = 400;
const OUTAGE: u64 = 40;
/// Deeper than the resimulation depth of the test (30) and inside the ring (64): a reset.
const LATE: u64 = 38;
/// Server states held for the delay; a fixed array, so the harness allocates nothing either.
const HELD: usize = 64;

fn held_at(held: &[Body; HELD], tick: u64) -> &Body {
    &held[(tick % HELD as u64) as usize]
}

/// Drives `ticks` client ticks from `from`: one prediction per tick, a server state every second
/// tick `DELAY` ticks late, the server stepping a different input every 37th tick and on the
/// first tick of each period (a correction and a re-run), and an outage every period that ends
/// with one state `LATE` ticks old (a rollback over the depth: a reset). Returns the reconciles
/// that compared a state.
fn drive(
    driver: &mut PredictionDriver<BodySim>,
    server: &mut Body,
    held: &mut [Body; HELD],
    from: u64,
    ticks: u64,
) -> u64 {
    let mut compared = 0;
    for tick in from..from + ticks {
        driver.predict(&input(tick));
        let phase = tick % PERIOD;
        let server_input = if tick.is_multiple_of(37) || phase == 1 {
            -input(tick)
        } else {
            input(tick)
        };
        step_body(server, server_input);
        held[(tick % HELD as u64) as usize] = *server;
        let sent = if phase == OUTAGE {
            Some(tick - LATE)
        } else if phase > OUTAGE && tick.is_multiple_of(2) {
            Some(tick - DELAY)
        } else {
            None
        };
        if let Some(t) = sent.filter(|_| tick > LATE) {
            let r = driver.on_server_state(t, held_at(held, t));
            if !matches!(r, Reconcile::Stale | Reconcile::Duplicate) {
                compared += 1;
            }
        }
        driver.advance_visual();
    }
    compared
}

#[test]
fn the_driver_allocates_nothing_per_tick() {
    let settings = DriverSettings {
        history_ticks: 64,
        resim_depth: 30,
        ..DriverSettings::default()
    };
    let mut driver = PredictionDriver::new(BodySim, settings, Body::default());
    let mut server = Body::default();
    let mut held = [Body::default(); HELD];
    driver.start(0, &server);
    // Warm-up: the first rollback, the first reset and tracing's first span (registration).
    let warm = drive(&mut driver, &mut server, &mut held, 1, 1_000);
    assert!(warm > 0);
    let (compared, counted) =
        alloc_counter::measure(|| drive(&mut driver, &mut server, &mut held, 1_001, 4_000));
    let s = *driver.stats();
    assert!(compared > 1_000, "{compared}");
    assert!(s.corrections > 50, "the run corrected: {s:?}");
    assert!(s.resets > 0, "the dropped runs reset: {s:?}");
    assert!(s.resim_ticks > s.corrections, "{s:?}");
    assert_eq!(
        counted.allocs, 0,
        "{} allocations ({} bytes) in 4000 ticks: {s:?}",
        counted.allocs, counted.bytes
    );
}
