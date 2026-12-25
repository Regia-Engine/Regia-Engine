// SPDX-License-Identifier: MPL-2.0
//! Batched spatial queries (ADR-16072): the answers are the exact ones, the index only prunes, and
//! neither the worker count nor the order chunks run in changes a bit of them.

use std::ops::ControlFlow;

use regia_phys_core::broadphase::{BroadBody, BroadphaseConfig, FloorRule, bodies_on_different_floors};
use regia_phys_core::spatial::{DetSpatial, QueryScratch, SpatialRow, SpatialStats};
use regia_phys_core::spatial_batch::{BATCH_CHUNK, SpatialBatch, SpatialHit, SpatialQuery};
use regia_phys_core::{SerialExecutor, TaskExecutor};

const RULES: [FloorRule; 3] = [FloorRule::Bands, FloorRule::UndergroundOnly, FloorRule::Never];

/// Workers on their own threads, worker 0 on the caller.
struct Threads(usize);

impl TaskExecutor for Threads {
    fn max_concurrency(&self) -> usize {
        self.0
    }
    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        std::thread::scope(|scope| {
            for worker in 1..worker_count.clamp(1, self.0) {
                scope.spawn(move || f(worker));
            }
            f(0);
        });
    }
}

struct Seed(u64);

impl Seed {
    /// A value in `[lo, hi)`.
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        lo + (self.0 >> 40) as f32 * ((hi - lo) / 16_777_216.0)
    }
}

fn field(count: usize) -> Vec<SpatialRow> {
    let mut seed = Seed(0x1234_9876);
    (0..count)
        .map(|slot| {
            let floor = (slot % 3) as f32 * 6.0;
            let pos = [
                seed.range(-400.0, 400.0),
                floor + seed.range(0.0, 3.0),
                seed.range(-400.0, 400.0),
            ];
            let mut body = BroadBody::new(pos, seed.range(0.5, 4.0), [floor, floor + 4.0]);
            body.underground = slot % 3 == 0;
            if slot % 97 == 5 {
                body.radius = 60.0; // Above the large threshold: kept outside the cells.
            }
            SpatialRow {
                slot,
                body,
                group_mask: 1 << (slot % 4),
                flags: 0,
            }
        })
        .collect()
}

fn index(rows: &[SpatialRow], cell_size: f32, floor_rule: FloorRule) -> DetSpatial {
    let mut index = DetSpatial::new(BroadphaseConfig {
        cell_size,
        floor_rule,
        ..Default::default()
    });
    index.build(rows).expect("slots are a permutation");
    index
}

/// Every query kind from a spread of rows.
fn ask(rows: &[SpatialRow], batch: &mut SpatialBatch) {
    let mut seed = Seed(0x77);
    for row in rows.iter().step_by(5) {
        let from = row.body;
        let turn = seed.range(-1.0, 1.0);
        let dir = [turn, 1.0 - turn.abs()];
        let len = seed.range(0.0, 300.0);
        let to = [from.pos[0] + dir[0] * len, from.pos[2] + dir[1] * len];
        let mask = [u64::MAX, 0b0110, 0b1000][row.slot % 3];
        let r = seed.range(0.0, 120.0);
        for query in [
            SpatialQuery::nearest(from, r, mask),
            SpatialQuery::within(from, r, mask),
            SpatialQuery::sector(from, dir, seed.range(-1.0, 1.0), r, mask),
            SpatialQuery::segment_first(from, to, 0.0, mask),
            SpatialQuery::segment_all(from, to, seed.range(0.0, 3.0), mask),
            SpatialQuery::swept_sphere(from.pos, [to[0], from.pos[1] + turn * 9.0, to[1]], 0.5, mask),
        ] {
            batch.push(query.excluding(row.slot));
        }
    }
}

/// Every bit of every answer.
fn bits(batch: &SpatialBatch) -> Vec<Vec<(usize, u32)>> {
    (0..batch.len())
        .map(|q| {
            batch
                .hits(q)
                .iter()
                .map(|h| (h.slot, h.measure.to_bits()))
                .collect()
        })
        .collect()
}

#[test]
fn every_executor_gives_the_same_bits_and_counters() {
    let rows = field(700);
    for rule in RULES {
        let index = index(&rows, 25.0, rule);
        let mut serial = SpatialBatch::new();
        ask(&rows, &mut serial);
        assert!(serial.len() > 16 * BATCH_CHUNK, "more chunks than workers");
        serial.run(&index, &SerialExecutor);
        let want = bits(&serial);
        assert!(want.iter().filter(|hits| !hits.is_empty()).count() > want.len() / 4);
        for workers in [1, 2, 4, 8] {
            let mut batch = SpatialBatch::new();
            ask(&rows, &mut batch);
            // The second run reuses every buffer the first one filled.
            for _ in 0..2 {
                batch.run(&index, &Threads(workers));
                assert_eq!(bits(&batch), want, "{rule:?} with {workers} workers");
                assert_eq!(batch.stats(), serial.stats(), "{rule:?} with {workers} workers");
            }
        }
        // One query at a time gives the same answers as the batch.
        let mut one = SpatialBatch::new();
        let mut sum = SpatialStats::default();
        for (number, query) in serial.queries().iter().enumerate() {
            one.clear();
            one.push(*query);
            one.run(&index, &SerialExecutor);
            assert_eq!(bits(&one)[0], want[number]);
            sum.add_counters(&one.stats());
        }
        assert_eq!(sum, serial.stats());
    }
}

/// With one cell over the whole field every row is a candidate, so equal answers mean the small
/// cells pruned nothing an exact test accepts. Refiled rows take the unpacked path.
#[test]
fn pruning_never_changes_an_answer() {
    let mut rows = field(700);
    rows[40].body.radius = f32::NAN;
    rows[41].body.pos[0] = f32::INFINITY;
    for rule in RULES {
        let mut small = index(&rows, 25.0, rule);
        let mut whole = index(&rows, 1.0e5, rule);
        for moved in [false, true] {
            if moved {
                for slot in (0..rows.len()).step_by(3) {
                    let pos = rows[slot].body.pos;
                    let to = [pos[2] * 0.9, pos[0] * 0.9];
                    small.update(slot, to).expect("a live slot");
                    whole.update(slot, to).expect("a live slot");
                }
            }
            let mut a = SpatialBatch::new();
            ask(&rows, &mut a);
            a.run(&small, &Threads(4));
            let mut b = SpatialBatch::new();
            ask(&rows, &mut b);
            b.run(&whole, &SerialExecutor);
            assert_eq!(bits(&a), bits(&b), "{rule:?}, moved: {moved}");
            assert!(
                a.stats().candidates < b.stats().candidates / 2,
                "the index pruned"
            );
        }
    }
}

/// Closest approach of `p` to the path `a -> b`, and the fraction where a ball of `reach` touches.
#[expect(
    clippy::disallowed_methods,
    reason = "an f64 reference oracle, compared with a millimeter margin; never sim input"
)]
fn path_oracle(a: [f64; 3], b: [f64; 3], p: [f64; 3], reach: f64) -> (f64, f64) {
    let d: Vec<f64> = (0..3).map(|i| b[i] - a[i]).collect();
    let m: Vec<f64> = (0..3).map(|i| p[i] - a[i]).collect();
    let dd: f64 = d.iter().map(|v| v * v).sum();
    let md: f64 = m.iter().zip(&d).map(|(x, y)| x * y).sum();
    let mm: f64 = m.iter().map(|v| v * v).sum();
    let t = if dd == 0.0 { 0.0 } else { (md / dd).clamp(0.0, 1.0) };
    let gap = (0..3).map(|i| (m[i] - t * d[i]).powi(2)).sum::<f64>().sqrt();
    if mm <= reach * reach || dd == 0.0 {
        return (gap, 0.0);
    }
    let disc = (md * md - dd * (mm - reach * reach)).max(0.0);
    (gap, ((md - disc.sqrt()) / dd).clamp(0.0, 1.0))
}

/// Straight loops over all rows in f64. Rows within a millimeter of a boundary may fall either way.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "an f64 reference oracle, compared with a millimeter margin; never sim input"
)]
fn answers_match_a_loop_over_every_row() {
    const EDGE: f64 = 1.0e-3;
    let rows = field(500);
    let index = index(&rows, 25.0, FloorRule::Bands);
    let mut seed = Seed(0x5151);
    let wide = |v: [f32; 3]| v.map(f64::from);
    for shooter in (0..rows.len()).step_by(4) {
        let from = rows[shooter].body;
        let mask = if shooter % 8 == 0 { u64::MAX } else { 0b0101 };
        let to = [
            seed.range(-400.0, 400.0),
            seed.range(0.0, 16.0),
            seed.range(-400.0, 400.0),
        ];
        let r = seed.range(5.0, 150.0);
        let dir = [to[0] - from.pos[0], to[2] - from.pos[2]];
        let cos_half = seed.range(-0.9, 0.99);
        let mut batch = SpatialBatch::new();
        let within = batch.push(SpatialQuery::within(from, r, mask).excluding(shooter));
        let sector = batch.push(SpatialQuery::sector(from, dir, cos_half, r, mask).excluding(shooter));
        let all = batch.push(SpatialQuery::segment_all(from, [to[0], to[2]], 0.5, mask).excluding(shooter));
        let first =
            batch.push(SpatialQuery::segment_first(from, [to[0], to[2]], 0.5, mask).excluding(shooter));
        let sweep = batch.push(SpatialQuery::swept_sphere(from.pos, to, 0.5, mask).excluding(shooter));
        let near = batch.push(SpatialQuery::nearest(from, r, mask).excluding(shooter));
        batch.run(&index, &Threads(2));

        let flat = |v: [f32; 3]| [f64::from(v[0]), 0.0, f64::from(v[2])];
        let mut best_sweep = f64::INFINITY;
        let mut best_near = f64::INFINITY;
        for row in &rows {
            if row.slot == shooter || row.group_mask & mask == 0 {
                assert!((0..batch.len()).all(|q| batch.hits(q).iter().all(|h| h.slot != row.slot)));
                continue;
            }
            let has = |q: usize| batch.hits(q).iter().find(|h| h.slot == row.slot);
            let radius = f64::from(row.body.radius);
            let (gap, t) = path_oracle(wide(from.pos), wide(to), wide(row.body.pos), 0.5 + radius);
            if gap <= 0.5 + radius - EDGE {
                best_sweep = best_sweep.min(t);
            }
            if bodies_on_different_floors(FloorRule::Bands, &from, &row.body) {
                assert!(
                    [within, sector, all, first, near]
                        .iter()
                        .all(|&q| has(q).is_none())
                );
                continue;
            }
            let (dx, dz) = (
                f64::from(row.body.pos[0]) - f64::from(from.pos[0]),
                f64::from(row.body.pos[2]) - f64::from(from.pos[2]),
            );
            let d = dx.hypot(dz);
            best_near = best_near.min(d);
            let depth = f64::from(r) + radius - d;
            if depth.abs() > EDGE {
                assert_eq!(has(within).is_some(), depth > 0.0, "radius, slot {}", row.slot);
                let aim = f64::from(dir[0]).hypot(f64::from(dir[1]));
                let cos = (dx * f64::from(dir[0]) + dz * f64::from(dir[1])) / (d * aim);
                if (cos - f64::from(cos_half)).abs() > 1.0e-5 {
                    let inside = depth > 0.0 && cos > f64::from(cos_half);
                    assert_eq!(has(sector).is_some(), inside, "cone, slot {}", row.slot);
                }
            }
            let (gap, t) = path_oracle(flat(from.pos), flat(to), flat(row.body.pos), 0.5 + radius);
            if (gap - 0.5 - radius).abs() > EDGE {
                let hit = has(all);
                assert_eq!(hit.is_some(), gap < 0.5 + radius, "segment, slot {}", row.slot);
                if let Some(hit) = hit {
                    assert!(
                        (f64::from(hit.measure) - t).abs() < 2.0e-3,
                        "{} and {t}",
                        hit.measure
                    );
                }
            }
        }
        assert_eq!(
            batch.first(first),
            batch.first(all),
            "the first hit starts the full list"
        );
        assert!(
            batch
                .hits(all)
                .is_sorted_by(|a, b| (a.measure, a.slot) < (b.measure, b.slot))
        );
        assert!(batch.hits(within).is_sorted_by_key(|h| h.slot));
        match batch.first(sweep) {
            Some(hit) => assert!(f64::from(hit.measure) <= best_sweep + 2.0e-3),
            None => assert!(best_sweep.is_infinite()),
        }
        match batch.first(near) {
            Some(hit) => assert!((f64::from(hit.measure).sqrt() - best_near).abs() < EDGE),
            None => assert!(best_near > f64::from(r) - EDGE),
        }
    }
}

fn at(slot: usize, x: f32, z: f32) -> SpatialRow {
    SpatialRow {
        slot,
        body: BroadBody::new([x, 0.0, z], 1.0, [0.0, 2.0]),
        group_mask: 1,
        flags: slot as u32,
    }
}

#[test]
fn ties_choose_the_lowest_slot_and_the_filter_sees_the_query() {
    // Slots 1 and 2 stand at the same place, 3 behind them; 4 is the mirror of 3.
    let rows = [
        at(0, 0.0, 0.0),
        at(1, 10.0, 0.0),
        at(2, 10.0, 0.0),
        at(3, 20.0, 0.0),
        at(4, -20.0, 0.0),
    ];
    let index = index(&rows, 25.0, FloorRule::Bands);
    let me = rows[0].body;
    let mut batch = SpatialBatch::new();
    let near = batch.push(SpatialQuery::nearest(me, 50.0, 1).excluding(0));
    let shot = batch.push(SpatialQuery::segment_first(me, [32.0, 0.0], 0.0, 1).excluding(0));
    let pierce = batch.push(SpatialQuery::segment_all(me, [32.0, 0.0], 0.0, 1).excluding(0));
    let sweep = batch.push(SpatialQuery::swept_sphere(me.pos, [32.0, 0.0, 0.0], 1.0, 1).excluding(0));
    let edge = batch.push(SpatialQuery::nearest(me, 10.0, 1).excluding(0));
    assert!(batch.hits(near).is_empty(), "no answers before the run");
    batch.run(&index, &SerialExecutor);
    let hit = |slot, measure| Some(SpatialHit { slot, measure });
    assert_eq!(batch.first(near), hit(1, 100.0));
    assert_eq!(batch.first(edge), hit(1, 100.0), "the radius is inclusive");
    assert_eq!(batch.first(shot), hit(1, 0.28125));
    assert_eq!(batch.first(sweep), hit(1, 0.25));
    let order: Vec<_> = batch.hits(pierce).iter().map(|h| h.slot).collect();
    assert_eq!(order, [1, 2, 3]);
    assert!(batch.hits(99).is_empty() && batch.first(99).is_none());

    // The first query may not see the front pair, the others may not see slot 1.
    batch.run_filtered(&index, &Threads(2), |query, row| match query {
        0 => row.flags > 2,
        _ => row.flags != 1,
    });
    assert_eq!(batch.first(near), hit(3, 400.0));
    assert_eq!(batch.first(shot), hit(2, 0.28125));
    assert_eq!(batch.hits(pierce).len(), 2);

    batch.clear();
    assert!(batch.is_empty() && batch.hits(0).is_empty());
    assert_eq!(batch.stats(), SpatialStats::default());
    batch.run(&index, &Threads(4));
    assert!(batch.first(0).is_none());
}

#[test]
fn degenerate_queries_answer_without_panicking() {
    let rows = [at(0, 0.0, 0.0), at(1, 3.0, 0.0)];
    let full = index(&rows, 25.0, FloorRule::Bands);
    let empty = index(&[], 25.0, FloorRule::Bands);
    let me = rows[0].body;
    let nan = BroadBody::new([f32::NAN, 0.0, 0.0], 0.0, [0.0, 2.0]);
    let mut batch = SpatialBatch::new();
    let still = batch.push(SpatialQuery::segment_all(me, [0.0, 0.0], 0.0, 1));
    let disc = batch.push(SpatialQuery::sector(me, [0.0, 0.0], 1.0, 5.0, 1));
    let odd = batch.len();
    batch.push(SpatialQuery::nearest(nan, 5.0, 1));
    batch.push(SpatialQuery::within(nan, 5.0, 1));
    batch.push(SpatialQuery::within(me, f32::NAN, 1));
    batch.push(SpatialQuery::nearest(me, -1.0, 1));
    batch.push(SpatialQuery::segment_all(nan, [0.0, 0.0], 1.0, 1));
    batch.push(SpatialQuery::swept_sphere([0.0; 3], [f32::NAN; 3], f32::NAN, 1));
    batch.run(&full, &SerialExecutor);
    assert_eq!(
        batch.hits(still),
        [SpatialHit {
            slot: 0,
            measure: 0.0
        }]
    );
    assert_eq!(batch.hits(disc).len(), 2, "no direction means no angle");
    assert!((odd..batch.len()).all(|q| batch.hits(q).is_empty()));
    batch.run(&empty, &Threads(4));
    assert!((0..batch.len()).all(|q| batch.hits(q).is_empty()));
}

/// A reader visits what the index's own methods visit and counts the same.
#[test]
fn readers_match_the_index_and_share_scratches() {
    let rows = field(700);
    let few = field(90);
    let mut scratch = QueryScratch::new();
    for rule in RULES {
        // One scratch serves indices of different sizes in turn.
        for rows in [&rows, &few, &rows] {
            let mut own = index(rows, 25.0, rule);
            let shared = own.clone();
            own.reset_stats();
            scratch.take_stats();
            for row in rows.iter().step_by(9) {
                let me = row.body;
                let to = [me.pos[2], me.pos[0]];
                let mut a = Vec::new();
                let mut b = Vec::new();
                let mut reader = shared.reader(&mut scratch);
                macro_rules! same {
                    ($method:ident($($arg:expr),*)) => {
                        let _ = own.$method($($arg,)* |slot| { a.push(slot); ControlFlow::Continue(()) });
                        let _ = reader.$method($($arg,)* |slot| { b.push(slot); ControlFlow::Continue(()) });
                        assert_eq!(a, b, stringify!($method));
                    };
                }
                same!(within(me, 60.0, 0b0111));
                same!(along_segment(me, to, 2.0, u64::MAX));
                same!(within_sector(me, [1.0, 0.5], 0.7, 90.0, u64::MAX));
                same!(within_box(me, [me.pos[0], 0.0], [0.0, me.pos[2]], 0b1010));
                own.first_k_within(me, 80.0, u64::MAX, 3, &mut a);
                reader.first_k_within(me, 80.0, u64::MAX, 3, &mut b);
                assert_eq!(a, b);
                own.first_k_within_by(me, 80.0, u64::MAX, 3, &mut a, |slot| slot % 2 == 0);
                reader.first_k_within_by(me, 80.0, u64::MAX, 3, &mut b, |slot| slot % 2 == 0);
                assert_eq!(a, b);
                let metric = |slot: usize| {
                    let at = rows[slot].body.pos;
                    let (dx, dz) = (at[0] - me.pos[0], at[2] - me.pos[2]);
                    dx * dx + dz * dz
                };
                assert_eq!(
                    own.nearest(me, 0b0110, 100.0, metric),
                    reader.nearest(me, 0b0110, 100.0, metric)
                );
                assert_eq!(
                    own.first_along_segment(me, to, 0.0, u64::MAX, |slot| slot % 5 == 1),
                    reader.first_along_segment(me, to, 0.0, u64::MAX, |slot| slot % 5 == 1)
                );
            }
            let mut want = SpatialStats::default();
            want.add_counters(&own.stats());
            assert_eq!(scratch.stats(), want);
            // Draining the scratch into an index gives the totals its own queries would have.
            let mut drained = shared.clone();
            drained.reset_stats();
            drained.absorb_stats(&scratch.take_stats());
            assert_eq!(drained.stats(), own.stats());
        }
    }
}

#[test]
fn threads_query_one_index_at_the_same_time() {
    let rows = field(700);
    let index = index(&rows, 25.0, FloorRule::Bands);
    let sweep = |scratch: &mut QueryScratch| {
        let mut reader = index.reader(scratch);
        let mut seen = Vec::new();
        for row in &rows {
            let _ = reader.within(row.body, 40.0, u64::MAX, |slot| {
                seen.push(slot);
                ControlFlow::Continue(())
            });
        }
        seen
    };
    let want = sweep(&mut QueryScratch::new());
    std::thread::scope(|scope| {
        let runs: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| sweep(&mut QueryScratch::new())))
            .collect();
        for run in runs {
            assert_eq!(run.join().expect("the reader thread"), want);
        }
    });
}
