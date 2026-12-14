// SPDX-License-Identifier: MPL-2.0
//! Adversarial checks for packed cell lists, masked gathers and the floor fast path (ADR-10175).
//! Each probe is a differential oracle against a linear scan or a twin index.
//!
//! Covers rebuilds that shrink and grow the grid (stale list heads must never be read), row
//! counts on either side of a 64-bit candidate word, degenerate `max_cells`, a same-cell move
//! that must keep the packed copy, moves into and out of the wild list inside `within_mut`,
//! and debug capture agreeing between the packed path and the list path.

use std::ops::ControlFlow;

use regia_detsim::broadphase::{BroadBody, BroadphaseConfig, FloorRule, bodies_on_different_floors};
use regia_detsim::debug::{DebugCapture, DebugKind, DebugSink, DebugWhat};
use regia_detsim::float::{det_max, det_min};
use regia_detsim::spatial::{DetSpatial, SpatialRow};

const ALL: f32 = 1.0e6;
const RULES: [FloorRule; 3] = [FloorRule::Bands, FloorRule::UndergroundOnly, FloorRule::Never];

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

/// A scene of `n` rows in a `spread`-wide square: alternating teams, two-band floors with
/// underground top floor, every 31st row a NaN band, every 43rd a NaN position (wild).
fn scene(seed: u64, n: usize, spread: f32, floors: bool) -> Vec<SpatialRow> {
    let mut rng = Rng(seed);
    (0..n)
        .map(|slot| {
            let mut x = rng.range(-spread, spread);
            let z = rng.range(-spread, spread);
            let floor = if floors { (rng.next() % 3) as u8 } else { 0 };
            let y = f32::from(floor) * 6.0;
            let mut band = [y - 1.0, y + 1.0];
            if floors && slot % 31 == 3 {
                band = [f32::NAN, f32::NAN];
            }
            if slot % 43 == 5 {
                x = f32::NAN;
            }
            let team = slot % 4;
            let mut body = BroadBody::new([x, y, z], 0.5, band);
            body.underground = floor == 2;
            SpatialRow {
                slot,
                body,
                group_mask: if slot % 13 == 0 {
                    (1 << team) | (1 << ((team + 1) % 4))
                } else {
                    1 << team
                },
                flags: 0,
            }
        })
        .collect()
}

fn linear(rows: &[SpatialRow], rule: FloorRule, probe: &BroadBody, mask: u64) -> Vec<usize> {
    rows.iter()
        .filter(|r| r.group_mask & mask != 0 && !bodies_on_different_floors(rule, probe, &r.body))
        .map(|r| r.slot)
        .collect()
}

fn index(rule: FloorRule, max_cells: usize, cell_size: f32) -> DetSpatial {
    DetSpatial::new(BroadphaseConfig {
        cell_size,
        max_cells,
        floor_rule: rule,
        ..Default::default()
    })
}

fn dist_sq(a: &BroadBody, b: &BroadBody) -> f32 {
    let dx = b.pos[0] - a.pos[0];
    let dz = b.pos[2] - a.pos[2];
    dx * dx + dz * dz
}

/// Whole-grid delivery of every query kind against the linear scan, plus nearest and any_within.
/// This is exact: at radius ALL the envelope covers the whole grid, so delivery is exactly the
/// mask- and floor-passing rows in slot order.
fn check_exact(index: &mut DetSpatial, rows: &[SpatialRow], rule: FloorRule, what: &str) {
    for probe_slot in [0_usize, rows.len() / 3, rows.len() - 1] {
        let probe = rows[probe_slot].body;
        let mut probe = probe;
        if !probe.pos.iter().all(|v| v.is_finite()) {
            probe.pos = [0.0, 0.0, 0.0];
        }
        probe.band = [-100.0, 100.0]; // hits every floor: exercises the floor fast path too
        for mask in [u64::MAX, 1_u64 << (probe_slot % 4), 0] {
            let want = linear(rows, rule, &probe, mask);
            let what = format!("{what} probe {probe_slot} mask {mask:#x}");

            let mut got = Vec::new();
            let _ = index.within(probe, ALL, mask, |s| {
                got.push(s);
                ControlFlow::Continue(())
            });
            assert_eq!(got, want, "within {what}");

            let mut got = Vec::new();
            let _ = index.within_mut(probe, ALL, mask, |_, s| {
                got.push(s);
                ControlFlow::Continue(())
            });
            assert_eq!(got, want, "within_mut {what}");

            let mut got = Vec::new();
            let to = [probe.pos[0] + 40.0, probe.pos[2] - 25.0];
            let _ = index.along_segment(probe, to, ALL, mask, |s| {
                got.push(s);
                ControlFlow::Continue(())
            });
            assert_eq!(got, want, "along_segment {what}");

            let mut got = Vec::new();
            let _ = index.within_box(probe, [-ALL, -ALL], [ALL, ALL], mask, |s| {
                got.push(s);
                ControlFlow::Continue(())
            });
            assert_eq!(got, want, "within_box {what}");

            let mut got = Vec::new();
            let _ = index.within_sector(probe, [1.0, 0.5], -1.0, ALL, mask, |s| {
                got.push(s);
                ControlFlow::Continue(())
            });
            assert_eq!(got, want, "within_sector {what}");

            let expect = want
                .iter()
                .map(|&s| (dist_sq(&probe, &rows[s].body), s))
                .filter(|(d, _)| !d.is_nan() && *d <= ALL * ALL)
                .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)))
                .map(|(_, s)| s);
            assert_eq!(
                index.nearest(probe, mask, ALL, |s| dist_sq(&probe, &rows[s].body)),
                expect,
                "nearest {what}"
            );

            for target in [want.first().copied(), want.last().copied()] {
                let hit = index.any_within(probe, ALL, mask, |s| Some(s) == target);
                assert_eq!(hit, target.is_some(), "any_within {what}");
            }
        }
    }
}

/// Local queries stay sound (every delivered row passes mask and floor) and complete (every row
/// passing mask, floor and the exact disc test is delivered).
fn check_local(index: &mut DetSpatial, rows: &[SpatialRow], rule: FloorRule, what: &str, r: f32) {
    let probe_row = &rows[rows.len() / 2];
    let mut probe = probe_row.body;
    if !probe.pos.iter().all(|v| v.is_finite()) {
        probe.pos = [0.0, 0.0, 0.0];
    }
    for mask in [u64::MAX, 1_u64 << (probe_row.slot % 4)] {
        let what = format!("{what} r {r} mask {mask:#x}");
        let mut got = Vec::new();
        let _ = index.within(probe, r, mask, |s| {
            got.push(s);
            ControlFlow::Continue(())
        });
        let mut segment = Vec::new();
        let to = [probe.pos[0] + r * 0.6, probe.pos[2] + r * 0.2];
        let _ = index.along_segment(probe, to, r * 0.5, mask, |s| {
            segment.push(s);
            ControlFlow::Continue(())
        });
        for got in [&got, &segment] {
            for &s in got {
                let passes_mask_and_floor = rows[s].group_mask & mask != 0
                    && !bodies_on_different_floors(rule, &probe, &rows[s].body);
                assert!(passes_mask_and_floor, "soundness {what} slot {s}");
            }
        }
        let reach = |row: &SpatialRow| r + row.body.radius;
        for row in rows {
            if row.group_mask & mask == 0 || bodies_on_different_floors(rule, &probe, &row.body) {
                continue;
            }
            let d = dist_sq(&probe, &row.body);
            let accept = d.partial_cmp(&(reach(row) * reach(row))) != Some(std::cmp::Ordering::Greater);
            if accept && d.is_finite() {
                assert!(got.contains(&row.slot), "completeness {what} slot {}", row.slot);
            }
        }
    }
}

/// Rebuilds that shrink and grow the grid and the row count, with queries between them. Stale
/// list heads (the build resets only the used cells) must never be read: a wide build leaves
/// heads behind that a later small build must not see, and the word count of the candidate bit
/// set changes with the row count.
#[test]
fn rebuilds_that_shrink_and_grow_the_grid_stay_exact() {
    for rule in RULES {
        let wide = scene(0xa11c_e001, 900, 20_000.0, true);
        let small = scene(0xa11c_e002, 3, 1.0, true);
        let word_edge = scene(0xa11c_e003, 65, 60.0, true);
        let word_exact = scene(0xa11c_e004, 64, 60.0, true);
        let mid = scene(0xa11c_e005, 300, 400.0, true);
        let mut index = index(rule, 65_536, 16.0);
        // Wide first: the grid saturates max_cells, so every head is written.
        index.build(&wide).expect("permutation");
        check_exact(&mut index, &wide, rule, "wide");
        check_local(&mut index, &wide, rule, "wide", 24.0);
        // Same-cell move: the packed copy stays alive and must still answer.
        let mut moved = wide.clone();
        for (slot, row) in moved.iter_mut().enumerate() {
            if row.body.pos[0].is_finite() {
                row.body.pos[0] += 0.25;
                index
                    .update(slot, [row.body.pos[0], row.body.pos[2]])
                    .expect("slot exists");
                break;
            }
        }
        check_exact(&mut index, &moved, rule, "wide+same-cell move");
        // Refile (to the far corner and back) drops the index onto its lists.
        let slot = 4;
        let home = [wide[slot].body.pos[0], wide[slot].body.pos[2]];
        index.update(slot, [1.0e5, 1.0e5]).expect("slot exists");
        index.update(slot, home).expect("slot exists");
        check_exact(&mut index, &moved, rule, "wide+lists");
        check_local(&mut index, &moved, rule, "wide+lists", 24.0);
        // Shrink hard: 3 rows in a 2 m square, grid dims collapse to 1x1.
        index.build(&small).expect("permutation");
        check_exact(&mut index, &small, rule, "small");
        // Grow over the 64-row bit-word edge in both directions.
        index.build(&word_exact).expect("permutation");
        check_exact(&mut index, &word_exact, rule, "64");
        index.build(&word_edge).expect("permutation");
        check_exact(&mut index, &word_edge, rule, "65");
        // Empty, then back to a wide spread.
        index.build(&[]).expect("empty build");
        index.build(&mid).expect("permutation");
        check_exact(&mut index, &mid, rule, "mid");
        check_local(&mut index, &mid, rule, "mid", 16.0);
        // And wide again: every head must have been reset before refiling.
        index.build(&wide).expect("permutation");
        check_exact(&mut index, &wide, rule, "wide again");
    }
}

/// `max_cells` 1 and 2 force the grid geometry to widen its cells until everything fits.
#[test]
fn degenerate_max_cells_stay_conservative() {
    for rule in RULES {
        for max_cells in [1_usize, 2, 4] {
            let rows = scene(0xd00d_0001 + max_cells as u64, 200, 5_000.0, true);
            let mut index = index(rule, max_cells, 16.0);
            index.build(&rows).expect("permutation");
            check_exact(&mut index, &rows, rule, "degenerate");
            check_local(&mut index, &rows, rule, "degenerate", 40.0);
            // A refile must keep the degenerate grid answering.
            index.update(7, [1.0e6, -1.0e6]).expect("slot exists");
            index.update(9, [f32::NAN, 0.0]).expect("slot exists");
            let mut shadow = rows.clone();
            shadow[7].body.pos = [1.0e6, 0.0, -1.0e6];
            shadow[9].body.pos = [f32::NAN, 0.0, 0.0];
            check_exact(&mut index, &shadow, rule, "degenerate+lists");
        }
    }
}

/// `within_mut` visitors that move rows within their cell, across cells, into the wild list and
/// back out of it: delivery stays ascending and mask/floor-sound, every move lands, and the next
/// plain query sees the moved world.
#[test]
fn within_mut_moves_stay_ordered_and_land() {
    let rows = scene(0xfeed_0001, 260, 900.0, true);
    let mut shadow = rows.clone();
    for rule in RULES {
        let mut index = index(rule, 65_536, 16.0);
        index.build(&rows).expect("permutation");
        shadow.clone_from(&rows);
        let probe = {
            let mut p = rows[0].body;
            if !p.pos.iter().all(|v| v.is_finite()) {
                p.pos = [0.0, 0.0, 0.0];
            }
            p.band = [-100.0, 100.0];
            p
        };
        let mask = u64::MAX;
        let want = linear(&rows, rule, &probe, mask);
        let mut delivered = Vec::new();
        let _ = index.within_mut(probe, ALL, mask, |index, slot| {
            delivered.push(slot);
            // A deterministic move per slot: same-cell, refile far, to wild, from wild.
            let to = match slot % 4 {
                0 => [shadow[slot].body.pos[0] + 0.125, shadow[slot].body.pos[2]],
                1 => [9_000.0, -9_000.0],
                2 => [f32::NAN, 0.0],
                _ => [
                    det_max(shadow[slot].body.pos[2], -100.0),
                    det_min(shadow[slot].body.pos[0], 100.0),
                ],
            };
            shadow[slot].body.pos = [to[0], shadow[slot].body.pos[1], to[1]];
            index.update(slot, to).expect("slot exists");
            ControlFlow::Continue(())
        });
        let mut sorted = delivered.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            delivered, sorted,
            "{rule:?}: delivery must be ascending, once each"
        );
        assert_eq!(delivered, want, "{rule:?}: within_mut dropped or added a slot");
        for &slot in &delivered {
            let sound = shadow[slot].group_mask & mask != 0
                && !bodies_on_different_floors(rule, &probe, &shadow[slot].body);
            assert!(sound, "{rule:?}: unsound delivery of {slot}");
        }
        for (slot, row) in shadow.iter().enumerate() {
            let got = index.row(slot).expect("row lives").body.pos;
            assert_eq!(
                got.map(f32::to_bits),
                row.body.pos.map(f32::to_bits),
                "{rule:?}: move of slot {slot} did not land"
            );
        }
        // The next plain query sees the moved world, packed or not.
        check_exact(&mut index, &shadow, rule, "after within_mut");
    }
}

/// A packed index and one forced onto its lists must agree on the debug capture too: the same
/// query sequence leaves the same ring and the same drawn primitives.
#[derive(Default)]
struct Tape {
    lines: Vec<(u8, [u32; 3], [u32; 3])>,
    circles: Vec<(u8, [u32; 3], u32)>,
    texts: Vec<(u8, String)>,
}

impl DebugSink for Tape {
    fn line(&mut self, kind: DebugKind, a: [f32; 3], b: [f32; 3]) {
        self.lines
            .push((kind as u8, a.map(f32::to_bits), b.map(f32::to_bits)));
    }
    fn circle(&mut self, kind: DebugKind, center: [f32; 3], radius: f32) {
        self.circles
            .push((kind as u8, center.map(f32::to_bits), radius.to_bits()));
    }
    fn aabb(&mut self, _kind: DebugKind, _min: [f32; 3], _max: [f32; 3]) {}
    fn text(&mut self, kind: DebugKind, _at: [f32; 3], text: &str) {
        self.texts.push((kind as u8, text.to_owned()));
    }
}

#[test]
fn debug_capture_agrees_between_packed_and_lists() {
    let rows = scene(0xcafe_0001, 500, 700.0, true);
    for rule in [FloorRule::Bands, FloorRule::UndergroundOnly] {
        let run = |lists: bool| -> Tape {
            let mut index = index(rule, 65_536, 16.0);
            index.build(&rows).expect("permutation");
            if lists {
                // Refile away and back: membership ends where it began, the lists answer.
                index.update(2, [1.0e5, 1.0e5]).expect("slot exists");
                index
                    .update(2, [rows[2].body.pos[0], rows[2].body.pos[2]])
                    .expect("slot exists");
            }
            index.set_debug_capture(Some(DebugCapture {
                queries: 8,
                cells: 4096,
                ..DebugCapture::default()
            }));
            let probe = rows[0].body;
            let mut out = Vec::new();
            let _ = index.within(probe, ALL, 1, |_| ControlFlow::Continue(()));
            index.first_k_within_by(probe, ALL, u64::MAX, 6, &mut out, |s| s % 2 == 0);
            let _ = index.nearest(probe, 1, ALL, |s| dist_sq(&probe, &rows[s].body));
            let _ = index.along_segment(probe, [40.0, -25.0], 8.0, u64::MAX, |_| ControlFlow::Continue(()));
            let _ = index.within_sector(probe, [1.0, 0.0], 0.25, 30.0, u64::MAX, |_| {
                ControlFlow::Continue(())
            });
            let _ = index.within_box(probe, [-10.0, -10.0], [50.0, 50.0], u64::MAX, |_| {
                ControlFlow::Continue(())
            });
            assert!(index.stats().marked > 0);
            let mut tape = Tape::default();
            index.debug_emit(&mut tape, DebugWhat::QUERIES.union(DebugWhat::GRID));
            tape
        };
        let packed = run(false);
        let lists = run(true);
        assert_eq!(packed.circles, lists.circles, "{rule:?}: query circles");
        assert_eq!(packed.lines, lists.lines, "{rule:?}: query hits and grid");
        assert_eq!(packed.texts, lists.texts, "{rule:?}: occupancy text");
    }
}

/// The work counter invariant: every delivered candidate of a range, segment or shape query was
/// marked by its gather, and `nearest` / `any_within` never mark.
#[test]
fn every_delivered_candidate_was_marked() {
    let rows = scene(0xbeef_0001, 400, 500.0, true);
    let mut index = index(FloorRule::Bands, 65_536, 16.0);
    index.build(&rows).expect("permutation");
    let probe = rows[1].body;
    index.reset_stats();
    let _ = index.within(probe, 60.0, u64::MAX, |_| ControlFlow::Continue(()));
    let range = index.stats();
    assert!(range.marked >= range.candidates, "{range:?}");
    index.reset_stats();
    let _ = index.along_segment(probe, [80.0, 30.0], 5.0, u64::MAX, |_| ControlFlow::Continue(()));
    let segment = index.stats();
    assert!(segment.marked >= segment.candidates, "{segment:?}");
    index.reset_stats();
    let _ = index.within_box(probe, [-40.0, -40.0], [40.0, 40.0], u64::MAX, |_| {
        ControlFlow::Continue(())
    });
    let shape = index.stats();
    assert!(shape.marked >= shape.candidates, "{shape:?}");
    index.reset_stats();
    let _ = index.nearest(probe, u64::MAX, 100.0, |_| 1.0);
    assert_eq!(index.stats().marked, 0, "nearest does not mark");
    index.reset_stats();
    let _ = index.any_within(probe, 60.0, u64::MAX, |_| false);
    assert_eq!(index.stats().marked, 0, "any_within does not mark");
}
