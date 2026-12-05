// SPDX-License-Identifier: MPL-2.0
//! The spatial index's cost cuts (ADR-10175) answer exactly as before: packed cell lists after a
//! build, gathers that skip rows the query mask cannot match, and the floor test skipped when a
//! query's height band overlaps every row's band.
//!
//! Whole-grid queries (radius 1e6) gather every cell, so their candidates must be exactly the rows
//! that pass the mask and the floor rule, in slot order: a linear scan states that answer. Local
//! queries compare an index answering from its packed cells with one forced back onto its cell
//! lists by a refile, call by call and counter by counter.

use std::ops::ControlFlow;

use regia_detsim::broadphase::{BroadBody, BroadphaseConfig, FloorRule, bodies_on_different_floors};
use regia_detsim::spatial::{DetSpatial, SpatialRow};

/// Radius whose bounds clamp to the whole grid.
const ALL: f32 = 1.0e6;
const RULES: [FloorRule; 3] = [FloorRule::Bands, FloorRule::UndergroundOnly, FloorRule::Never];
const MASKS: [u64; 6] = [1, 2, 0b1010, 0b0111, u64::MAX, 0];

struct Rng(u64);

impl Rng {
    /// SplitMix64.
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / 16_777_216.0
    }
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }
}

/// Rows in slot order: four teams (some rows on two), optional floors 6 m apart with the top
/// floor underground, a few NaN bands and a few wild (NaN position) rows.
fn scene(seed: u64, n: usize, floors: bool) -> Vec<SpatialRow> {
    let mut rng = Rng(seed);
    (0..n)
        .map(|slot| {
            let mut x = rng.range(-200.0, 200.0);
            let z = rng.range(-200.0, 200.0);
            let floor = if floors { (rng.next() % 3) as u8 } else { 0 };
            let y = f32::from(floor) * 6.0;
            let mut band = [y - 1.0, y + 1.0];
            if floors && slot % 29 == 3 {
                band = [f32::NAN, f32::NAN];
            }
            if slot % 97 == 5 {
                x = f32::NAN;
            }
            let team = slot % 4;
            let group_mask = if slot % 13 == 0 {
                (1 << team) | (1 << ((team + 1) % 4))
            } else {
                1 << team
            };
            let mut body = BroadBody::new([x, y, z], 0.5, band);
            body.underground = floor == 2;
            SpatialRow {
                slot,
                body,
                group_mask,
                flags: slot as u32,
            }
        })
        .collect()
}

/// Query probes: a band over every floor (the fast path), one floor's band, the underground
/// floor, a NaN band and a height-blind outdoor probe.
fn probes(rng: &mut Rng) -> Vec<BroadBody> {
    let mut out = Vec::new();
    for band in [
        [-100.0, 100.0],
        [5.0, 7.0],
        [11.0, 13.0],
        [f32::NAN, f32::NAN],
        [-1.0, 1.0],
    ] {
        let mut b = BroadBody::new(
            [rng.range(-150.0, 150.0), 0.0, rng.range(-150.0, 150.0)],
            0.0,
            band,
        );
        b.underground = band[0] == 11.0;
        out.push(b);
    }
    out
}

fn index(rule: FloorRule, rows: &[SpatialRow]) -> DetSpatial {
    let mut index = DetSpatial::new(BroadphaseConfig {
        cell_size: 16.0,
        floor_rule: rule,
        ..Default::default()
    });
    // Out of slot order on purpose: the build files by slot, not by input position.
    let mut shuffled = rows.to_vec();
    shuffled.reverse();
    index.build(&shuffled).expect("slots are a permutation");
    index
}

/// Refile one row away and back (each move changes its cell), so the index answers from its cell
/// lists instead of the packed copy until the next build. Positions end where they began.
fn force_lists(index: &mut DetSpatial, rows: &[SpatialRow]) {
    let slot = 1;
    let home = [rows[slot].body.pos[0], rows[slot].body.pos[2]];
    let before = index.stats().refiles;
    for to in [[1.0e5, 1.0e5], [-1.0e5, -1.0e5], home] {
        index.update(slot, to).expect("slot exists");
    }
    assert!(index.stats().refiles >= before + 2, "{:?}", index.stats());
}

/// Rows passing the mask and the floor rule against `probe`, ascending.
fn linear(rows: &[SpatialRow], rule: FloorRule, probe: &BroadBody, mask: u64) -> Vec<usize> {
    rows.iter()
        .filter(|r| r.group_mask & mask != 0 && !bodies_on_different_floors(rule, probe, &r.body))
        .map(|r| r.slot)
        .collect()
}

fn dist(a: &BroadBody, b: &BroadBody) -> f32 {
    let dx = b.pos[0] - a.pos[0];
    let dz = b.pos[2] - a.pos[2];
    dx * dx + dz * dz
}

/// Every query kind over the whole grid against the linear answer.
fn check_whole_grid(
    index: &mut DetSpatial,
    rows: &[SpatialRow],
    rule: FloorRule,
    probe: &BroadBody,
    mask: u64,
) {
    let want = linear(rows, rule, probe, mask);
    let what = format!("{rule:?} mask {mask:#x} band {:?}", probe.band);

    let before = index.stats();
    let mut got = Vec::new();
    let _ = index.within(*probe, ALL, mask, |s| {
        got.push(s);
        ControlFlow::Continue(())
    });
    assert_eq!(got, want, "within {what}");
    let after = index.stats();
    assert_eq!(after.candidates - before.candidates, want.len() as u64, "{what}");
    // Every gathered row shares a mask bit; the floor rule rejects after the mark.
    let marked = after.marked - before.marked;
    let mask_rows = rows.iter().filter(|r| r.group_mask & mask != 0).count() as u64;
    assert_eq!(marked, mask_rows, "marked {what}");

    let mut out = Vec::with_capacity(rows.len());
    index.first_k_within_by(*probe, ALL, mask, 5, &mut out, |s| s % 3 == 0);
    let first: Vec<usize> = want.iter().copied().filter(|s| s % 3 == 0).take(5).collect();
    assert_eq!(out, first, "first_k {what}");

    // A Break stops the visit at once.
    let mut seen = Vec::new();
    let _ = index.within(*probe, ALL, mask, |s| {
        seen.push(s);
        if seen.len() == 3 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    assert_eq!(
        seen,
        want.iter().copied().take(3).collect::<Vec<_>>(),
        "break {what}"
    );

    let mut got = Vec::new();
    let _ = index.within_mut(*probe, ALL, mask, |_, s| {
        got.push(s);
        ControlFlow::Continue(())
    });
    assert_eq!(got, want, "within_mut {what}");

    let mut got = Vec::new();
    let to = [probe.pos[0] + 40.0, probe.pos[2] - 25.0];
    let _ = index.along_segment(*probe, to, ALL, mask, |s| {
        got.push(s);
        ControlFlow::Continue(())
    });
    assert_eq!(got, want, "along_segment {what}");

    let mut got = Vec::new();
    let _ = index.within_box(*probe, [-ALL, -ALL], [ALL, ALL], mask, |s| {
        got.push(s);
        ControlFlow::Continue(())
    });
    assert_eq!(got, want, "within_box {what}");

    let mut got = Vec::new();
    let _ = index.within_sector(*probe, [1.0, 0.5], -1.0, ALL, mask, |s| {
        got.push(s);
        ControlFlow::Continue(())
    });
    assert_eq!(got, want, "within_sector {what}");

    // Nearest: the lowest (distance, slot) among the matches; wild rows give NaN and never win.
    let expect = want
        .iter()
        .map(|&s| (dist(probe, &rows[s].body), s))
        .filter(|(d, _)| !d.is_nan())
        .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)))
        .map(|(_, s)| s);
    let mut called = Vec::new();
    let before_nearest = index.stats();
    let found = index.nearest(*probe, mask, ALL, |s| {
        called.push(s);
        dist(probe, &rows[s].body)
    });
    assert_eq!(found, expect, "nearest {what}");
    // The metric is called only for mask and floor matches, each once. Not for every match: the ring
    // early-out (ADR-8875) skips rings that can neither win nor
    // tie, and the wild rows (NaN here) are always tested (ADR-10756).
    called.sort_unstable();
    let calls = called.len();
    called.dedup();
    assert_eq!(called.len(), calls, "nearest metric called once per row {what}");
    assert!(
        called.iter().all(|s| want.binary_search(s).is_ok()),
        "nearest metric rows {what}: {called:?}"
    );
    assert!(
        want.iter()
            .filter(|&&s| dist(probe, &rows[s].body).is_nan())
            .all(|s| called.binary_search(s).is_ok()),
        "nearest wild rows {what}"
    );
    assert_eq!(
        index.stats().candidates - before_nearest.candidates,
        calls as u64,
        "nearest candidates {what}"
    );

    for (target, expect) in [
        (want.first().copied(), !want.is_empty()),
        (want.last().copied(), !want.is_empty()),
    ] {
        let hit = index.any_within(*probe, ALL, mask, |s| Some(s) == target);
        assert_eq!(hit, expect, "any_within {what}");
    }
    let outsider = (0..rows.len()).find(|s| !want.contains(s));
    if let Some(outsider) = outsider {
        assert!(
            !index.any_within(*probe, ALL, mask, |s| s == outsider),
            "any_within outsider {what}"
        );
    }
}

#[test]
fn whole_grid_queries_deliver_exactly_the_mask_and_floor_matches() {
    for (seed, floors) in [(0x5eed_0001_u64, false), (0x5eed_0002, true), (0x5eed_0003, true)] {
        let rows = scene(seed, 700, floors);
        let mut rng = Rng(seed ^ 0xabcd);
        let probes = probes(&mut rng);
        for rule in RULES {
            for lists in [false, true] {
                let mut index = index(rule, &rows);
                if lists {
                    force_lists(&mut index, &rows);
                }
                for probe in &probes {
                    for mask in MASKS {
                        check_whole_grid(&mut index, &rows, rule, probe, mask);
                    }
                }
            }
        }
    }
}

/// One local query of each kind; returns everything observable about it.
fn local_answers(
    index: &mut DetSpatial,
    rows: &[SpatialRow],
    probe: &BroadBody,
    r: f32,
    mask: u64,
) -> Vec<Vec<usize>> {
    let mut within = Vec::new();
    let _ = index.within(*probe, r, mask, |s| {
        within.push(s);
        ControlFlow::Continue(())
    });
    let mut first = Vec::with_capacity(rows.len());
    index.first_k_within_by(*probe, r, mask, 4, &mut first, |s| {
        dist(probe, &rows[s].body) <= r * r
    });
    let mut segment = Vec::new();
    let to = [probe.pos[0] + r * 0.7, probe.pos[2] + r * 0.4];
    let _ = index.along_segment(*probe, to, 0.25, mask, |s| {
        segment.push(s);
        ControlFlow::Continue(())
    });
    let mut sector = Vec::new();
    let _ = index.within_sector(*probe, [0.3, -1.0], 0.5, r, mask, |s| {
        sector.push(s);
        ControlFlow::Continue(())
    });
    let mut metric = Vec::new();
    let nearest = index.nearest(*probe, mask, r, |s| {
        metric.push(s);
        dist(probe, &rows[s].body)
    });
    // The nearest metric's call order follows each cell's list: compare it as a set.
    metric.sort_unstable();
    let any = index.any_within(*probe, r, mask, |s| s % 7 == 0);
    vec![
        within,
        first,
        segment,
        sector,
        metric,
        nearest.into_iter().collect(),
        vec![usize::from(any)],
    ]
}

#[test]
fn packed_cells_and_cell_lists_agree_on_every_local_query_and_counter() {
    for rule in RULES {
        let rows = scene(0x5eed_0101, 900, true);
        let mut packed = index(rule, &rows);
        let mut lists = index(rule, &rows);
        force_lists(&mut lists, &rows);
        packed.reset_stats();
        lists.reset_stats();
        let mut rng = Rng(0x77);
        for (i, row) in rows.iter().enumerate() {
            let mut probe = row.body;
            if !probe.pos.iter().all(|v| v.is_finite()) {
                probe.pos = [0.0, 0.0, 0.0];
            }
            if i % 5 == 0 {
                probe.band = [-100.0, 100.0];
            }
            let r = [2.5, 16.0, 24.0, 40.0][i % 4];
            let mask = [1_u64 << (i % 4), !(1_u64 << (i % 4)), u64::MAX][(rng.next() % 3) as usize];
            let a = local_answers(&mut packed, &rows, &probe, r, mask);
            let b = local_answers(&mut lists, &rows, &probe, r, mask);
            assert_eq!(a, b, "{rule:?} probe {i} r {r} mask {mask:#x}");
        }
        assert_eq!(packed.stats(), lists.stats(), "{rule:?}");
        assert!(packed.stats().marked > 0 && packed.stats().candidates > 0);
    }
}

#[test]
fn a_refile_after_the_build_is_seen_by_the_next_query() {
    let rows = scene(0x5eed_0201, 400, false);
    let mut index = index(FloorRule::Bands, &rows);
    let slot = 8;
    let old = rows[slot].body;
    assert!(old.pos[0].is_finite());
    let mut far = old;
    far.pos = [old.pos[0] + 150.0, 0.0, old.pos[2]];
    if far.pos[0] > 200.0 {
        far.pos[0] = old.pos[0] - 150.0;
    }
    let near = |index: &mut DetSpatial, at: &BroadBody| {
        let mut got = Vec::new();
        let _ = index.within(*at, 1.0, u64::MAX, |s| {
            if dist(at, &rows[s].body) <= 1.0 || s == slot {
                got.push(s);
            }
            ControlFlow::Continue(())
        });
        got.contains(&slot)
    };
    assert!(near(&mut index, &old));
    assert!(!near(&mut index, &far));
    index.update(slot, [far.pos[0], far.pos[2]]).expect("slot exists");
    assert!(!near(&mut index, &old), "the old cell no longer lists the slot");
    assert!(near(&mut index, &far), "the new cell lists it");
    assert_eq!(
        index.nearest(far, 1 << (slot % 4), 0.5, |s| if s == slot {
            0.0
        } else {
            f32::NAN
        }),
        Some(slot)
    );
    // The next build packs again with the moved row in place.
    let mut moved = rows.clone();
    moved[slot].body.pos = far.pos;
    index.build(&moved).expect("slots are a permutation");
    assert!(near(&mut index, &far));
    assert!(!near(&mut index, &old));
}

#[test]
fn a_masked_gather_marks_only_the_rows_its_mask_matches() {
    // 400 rows, four teams interleaved by slot; one team's mask over the whole grid. Before
    // ADR-10175 the gather marked every row of the walked cells (400) and the visit dropped
    // three in four; now only the team's 100 rows are marked.
    let rows: Vec<SpatialRow> = (0..400)
        .map(|slot| SpatialRow {
            slot,
            body: BroadBody::new(
                [(slot % 20) as f32 * 8.0, 0.0, (slot / 20) as f32 * 8.0],
                0.5,
                [-1.0, 1.0],
            ),
            group_mask: 1 << (slot % 4),
            flags: 0,
        })
        .collect();
    let mut index = DetSpatial::new(BroadphaseConfig {
        cell_size: 16.0,
        ..Default::default()
    });
    index.build(&rows).expect("slots are a permutation");
    let probe = rows[0].body;
    let mut visited = 0;
    let _ = index.within(probe, ALL, 1, |_| {
        visited += 1;
        ControlFlow::Continue(())
    });
    let stats = index.stats();
    assert_eq!(visited, 100);
    assert_eq!(stats.candidates, 100);
    assert_eq!(stats.marked, 100, "{stats:?}");
}

/// Refile every finite row in ascending slot order: prepending restores each list's original
/// descending slot order. Unlike `force_lists`, this permits an exact nearest callback-order
/// comparison, including several members in a cell. Exercise thin grids, bitset boundaries,
/// large rows, high mask bits, early breaks and debug capture together (ADR-10902 review).
#[test]
fn packed_spans_preserve_callback_order_break_counters_and_debug_hits() {
    use regia_detsim::debug::{DebugCapture, DebugRecorder, DebugWhat};

    for n in [1, 63, 64, 65, 129] {
        for shape in 0..4 {
            let mut rows = scene(0x0005_eed1_0902, n, true);
            for row in &mut rows {
                // This reference restores list order by refiling; every row must be tame.
                row.body.band = [row.body.pos[1] - 1.0, row.body.pos[1] + 1.0];
                // Keep debug primitives finite so equality compares coordinates directly.
                if !row.body.pos[0].is_finite() || shape == 1 {
                    row.body.pos[0] = 0.0;
                }
                if shape == 2 {
                    row.body.pos[2] = 0.0;
                }
                if row.slot.is_multiple_of(11) {
                    row.body.radius = 100.0;
                }
                row.group_mask = [0, 1, 1 << 63, u64::MAX][row.slot % 4];
            }
            for rule in RULES {
                let mut packed = DetSpatial::new(BroadphaseConfig {
                    cell_size: 16.0,
                    max_cells: if shape == 0 { 1 } else { 1024 },
                    floor_rule: rule,
                    ..Default::default()
                });
                packed.build(&rows).expect("valid rows");
                let mut lists = packed.clone();
                for row in &rows {
                    lists.update(row.slot, [f32::NAN, 0.0]).expect("valid slot");
                    lists
                        .update(row.slot, [row.body.pos[0], row.body.pos[2]])
                        .expect("valid slot");
                }
                assert!(lists.stats().refiles >= 2 * n as u64);
                packed.reset_stats();
                lists.reset_stats();
                for caps in [None, Some(0), Some(1), Some(4)] {
                    for index in [&mut packed, &mut lists] {
                        index.set_debug_capture(caps.map(|queries| DebugCapture {
                            queries,
                            ..Default::default()
                        }));
                    }
                    for r in [0.0, 13.0, ALL] {
                        for mask in [0, 1, 1 << 63, u64::MAX] {
                            let probe = BroadBody::new([0.0; 3], 0.0, [-1.0, 1.0]);
                            let mut traces = Vec::new();
                            for index in [&mut packed, &mut lists] {
                                let mut trace = Vec::new();
                                let mut calls = Vec::new();
                                let before = index.stats().candidates;
                                let best = index.nearest(probe, mask, r, |s| {
                                    calls.push(s);
                                    dist(&probe, &rows[s].body)
                                });
                                assert_eq!(index.stats().candidates - before, calls.len() as u64);
                                trace.push(calls);
                                trace.push(best.into_iter().collect());
                                for mode in 0..4 {
                                    let before = index.stats().candidates;
                                    let mut calls = Vec::new();
                                    let mut visit = |s| {
                                        calls.push(s);
                                        if calls.len() == 3 {
                                            ControlFlow::Break(())
                                        } else {
                                            ControlFlow::Continue(())
                                        }
                                    };
                                    let flow = match mode {
                                        0 => index.within(probe, r, mask, &mut visit),
                                        1 => index.within_box(probe, [-r; 2], [r; 2], mask, &mut visit),
                                        2 => index.within_sector(probe, [1.0, 0.5], 0.5, r, mask, &mut visit),
                                        _ => index.along_segment(probe, [r, -r], 0.5, mask, &mut visit),
                                    };
                                    assert_eq!(flow.is_break(), calls.len() == 3);
                                    assert_eq!(index.stats().candidates - before, calls.len() as u64);
                                    trace.push(calls);
                                }
                                let mut debug = DebugRecorder::default();
                                index.debug_emit(&mut debug, DebugWhat::QUERIES);
                                traces.push((trace, index.stats(), debug));
                            }
                            assert_eq!(
                                traces[0], traces[1],
                                "n={n}, shape={shape}, {rule:?}, {caps:?}, r={r}, mask={mask}"
                            );
                        }
                    }
                }
            }
        }
    }
}
