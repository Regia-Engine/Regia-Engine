// SPDX-License-Identifier: MPL-2.0
//! Hinted nearest-enemy early-out parity tests (ADR-17294).

use regia_detsim::broadphase::{BroadBody, BroadphaseConfig, FloorRule, bodies_on_different_floors};
use regia_detsim::spatial::{DetSpatial, QueryScratch, SpatialRow};

#[allow(dead_code)]
#[path = "support/spatial_fixture.rs"]
mod fixture;
use fixture::*;

fn linear_nearest(
    rows: &[SpatialRow],
    q: &BroadBody,
    mask: u64,
    max_r: f32,
    rule: FloorRule,
) -> Option<usize> {
    let mut best = None;
    let mut best_d = max_r * max_r;
    for b in rows {
        if b.group_mask & mask != 0 && !bodies_on_different_floors(rule, q, &b.body) {
            let d = distance(q, &b.body);
            if d <= best_d && (best.is_none() || d < best_d) {
                best = Some(b.slot);
                best_d = d;
            }
        }
    }
    best
}

/// `nearest_with_hint` matches `nearest` bit-for-bit across all hint states and stops at ring 0
/// when the incumbent already lies inside the query's own cell.
#[test]
fn nearest_with_hint_matches_nearest_and_skips_ring_one_when_close() {
    let rows = field();
    let mut index = grid(FloorRule::Never);
    index.build(&rows).expect("valid rows");

    let mut scratch = QueryScratch::new();
    scratch.reserve_for(&index);
    for (k, q) in rows.iter().enumerate() {
        let mask = !(1_u64 << (q.slot % 40));
        let want = linear_nearest(&rows, &q.body, mask, 300.0, FloorRule::Never);
        let hints = [
            None,
            want,
            Some((k + 1) % rows.len()),
            Some(q.slot),
            Some(rows.len() + 5),
        ];
        for hint in hints {
            let mut reader = index.reader(&mut scratch);
            let got = reader.nearest_with_hint(q.body, mask, 300.0, hint, |slot| {
                distance(&q.body, &rows[slot].body)
            });
            assert_eq!(got, want, "slot={} hint={hint:?}", q.slot);
        }
    }

    // Center of a 40 m cell with an enemy 4 m away: edge distance is 20 m, so ring 1 cannot beat 4 m.
    let mut close_rows = vec![
        SpatialRow {
            slot: 0,
            body: BroadBody::new([0.0, 0.0, 0.0], 2.0, [-1.0, 1.0]),
            group_mask: 1,
            flags: 0,
        },
        SpatialRow {
            slot: 1,
            body: BroadBody::new([60.0, 0.0, 60.0], 2.0, [-1.0, 1.0]),
            group_mask: 1,
            flags: 0,
        },
        SpatialRow {
            slot: 2,
            body: BroadBody::new([64.0, 0.0, 60.0], 2.0, [-1.0, 1.0]),
            group_mask: 2,
            flags: 0,
        },
        SpatialRow {
            slot: 3,
            body: BroadBody::new([120.0, 0.0, 120.0], 2.0, [-1.0, 1.0]),
            group_mask: 2,
            flags: 0,
        },
    ];
    let mut small = DetSpatial::new(BroadphaseConfig {
        cell_size: 40.0,
        max_cells: 1024,
        floor_rule: FloorRule::Never,
        ..BroadphaseConfig::default()
    });
    small.build(&close_rows).expect("valid rows");
    small.reset_stats();
    let probe = close_rows[1].body;
    let found = small.nearest_with_hint(probe, 2, 300.0, Some(2), |slot| {
        distance(&probe, &close_rows[slot].body)
    });
    assert_eq!(found, Some(2));
    assert_eq!(
        small.stats().nearest_rings,
        1,
        "ring 1 must be skipped when incumbent is 4 m from cell center"
    );

    // Equal-distance tie across rings keeps the lower slot even when seeded with the higher slot.
    close_rows[0] = SpatialRow {
        slot: 0,
        body: BroadBody::new([39.0, 0.0, 60.0], 0.0, [-1.0, 1.0]),
        group_mask: 2,
        flags: 0,
    };
    close_rows[2] = SpatialRow {
        slot: 2,
        body: BroadBody::new([81.0, 0.0, 60.0], 0.0, [-1.0, 1.0]),
        group_mask: 2,
        flags: 0,
    };
    close_rows[1].body.radius = 0.0;
    close_rows[3].body.radius = 0.0;
    small.build(&close_rows).expect("valid rows");
    let found_tie = small.nearest_with_hint(probe, 2, 300.0, Some(2), |slot| {
        distance(&probe, &close_rows[slot].body)
    });
    assert_eq!(found_tie, Some(0), "lower slot must still win equal-distance tie");
}
