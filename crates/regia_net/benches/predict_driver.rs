// SPDX-License-Identifier: MPL-2.0
//! Cost of one reconcile that corrects and re-runs 8 or 30 held ticks with the ECS-free
//! `PredictionDriver` (ADR-16136), for a single body and for a 64-body state (recorded, not
//! asserted). Each iteration predicts one tick and hands the driver a mismatched server state
//! `depth` ticks old, so every reconcile is a correction with a `depth`-tick re-run.
//! Run: `cargo bench -p regia_net --bench predict_driver`.

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use glam::{Quat, Vec3};
use regia_net::predict_driver::{DriverSettings, PredictedSim, PredictionDriver, Reconcile};

#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Body {
    x: f32,
    v: f32,
}

fn step_body(b: &mut Body, accel: f32) {
    b.v = (b.v + accel / 60.0) * 0.99;
    b.x += b.v / 60.0;
}

/// `N` bodies stepped with one input: the state of a small squad.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Bodies<const N: usize>([Body; N]);

impl<const N: usize> Default for Bodies<N> {
    fn default() -> Self {
        Self([Body::default(); N])
    }
}

struct BodiesSim<const N: usize>;

impl<const N: usize> PredictedSim for BodiesSim<N> {
    type State = Bodies<N>;
    type Input = f32;

    fn step(&mut self, s: &mut Bodies<N>, _tick: u64, accel: &f32, _first_run: bool) {
        for (i, b) in s.0.iter_mut().enumerate() {
            step_body(b, *accel + i as f32 * 0.01);
        }
    }

    fn matches(&self, p: &Bodies<N>, s: &Bodies<N>) -> bool {
        p.0.iter()
            .zip(&s.0)
            .all(|(a, b)| a.x.to_bits() == b.x.to_bits() && a.v.to_bits() == b.v.to_bits())
    }

    fn error_m(&self, p: &Bodies<N>, s: &Bodies<N>) -> f32 {
        p.0.iter()
            .zip(&s.0)
            .fold(0.0, |m, (a, b)| m.max((a.x - b.x).abs()))
    }

    fn pose(&self, s: &Bodies<N>) -> (Vec3, Quat) {
        (Vec3::new(s.0[0].x, 0.0, 0.0), Quat::IDENTITY)
    }
}

fn input(tick: u64) -> f32 {
    ((tick * 7_919) % 201) as f32 / 50.0 - 2.0
}

/// A started driver with `depth` predicted ticks past the start.
fn primed<const N: usize>(depth: u32) -> PredictionDriver<BodiesSim<N>> {
    let settings = DriverSettings {
        history_ticks: 64,
        resim_depth: 32,
        ..DriverSettings::default()
    };
    let mut d = PredictionDriver::new(BodiesSim::<N>, settings, Bodies::default());
    d.start(0, &Bodies::default());
    for t in 1..=u64::from(depth) {
        d.predict(&input(t));
    }
    d
}

/// One iteration: predict the next tick, then correct the tick `depth` back.
fn correct<const N: usize>(d: &mut PredictionDriver<BodiesSim<N>>, depth: u32) -> Reconcile {
    let tick = d.predict(&input(d.client_tick() + 1));
    let at = tick - u64::from(depth);
    let mut server = d.predicted(at).copied().unwrap_or_default();
    // Off by a small, bounded amount, so every reconcile mismatches and nothing drifts.
    server.0[0].x = if server.0[0].x > 0.0 { -0.5 } else { 0.5 };
    d.on_server_state(at, std::hint::black_box(&server))
}

fn bench_group<const N: usize>(c: &mut Criterion, name: &str) {
    let mut group = c.benchmark_group(format!("net_predict_driver_{name}"));
    for depth in [8u32, 30] {
        let mut d = primed::<N>(depth);
        // Every iteration is a correction with a `depth`-tick re-run.
        assert!(matches!(
            correct(&mut d, depth),
            Reconcile::Corrected { resim_ticks, .. } if resim_ticks == depth
        ));
        group.bench_with_input(BenchmarkId::new("reconcile_resim", depth), &depth, |b, &depth| {
            b.iter(|| correct(&mut d, depth));
        });
        group.bench_with_input(BenchmarkId::new("predict", depth), &depth, |b, _| {
            b.iter(|| {
                let next = d.client_tick() + 1;
                d.predict(std::hint::black_box(&input(next)))
            });
        });
    }
    group.finish();
}

fn bench_driver(c: &mut Criterion) {
    bench_group::<1>(c, "body");
    bench_group::<64>(c, "squad64");
}

criterion_group!(benches, bench_driver);
criterion_main!(benches);
