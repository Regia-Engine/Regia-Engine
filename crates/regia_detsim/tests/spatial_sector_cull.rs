// SPDX-License-Identifier: MPL-2.0
//! Sector cell culling parity and work-reduction tests (ADR-17294).

use std::ops::ControlFlow;

use regia_detsim::broadphase::{BroadBody, BroadphaseConfig, FloorRule};
use regia_detsim::float::{det_max, det_min};
use regia_detsim::math;
use regia_detsim::spatial::{DetSpatial, SpatialRow};

#[allow(dead_code)]
#[path = "support/spatial_fixture.rs"]
mod fixture;
use fixture::*;

fn linear_sector(
    rows: &[SpatialRow],
    apex: &BroadBody,
    dir: [f32; 2],
    cos_half: f32,
    r: f32,
    mask: u64,
    rule: FloorRule,
) -> Vec<usize> {
    rows.iter()
        .filter(|b| {
            if !accepted(apex, r, mask, b, rule) {
                return false;
            }
            let vx = b.body.pos[0] - apex.pos[0];
            let vz = b.body.pos[2] - apex.pos[2];
            let d2 = vx * vx + vz * vz;
            if d2 == 0.0 {
                return true;
            }
            let dot = vx * dir[0] + vz * dir[1];
            let norm = math::sqrt(d2) * math::sqrt(dir[0] * dir[0] + dir[1] * dir[1]);
            dot.partial_cmp(&(cos_half * norm)) != Some(std::cmp::Ordering::Less)
        })
        .map(|b| b.slot)
        .collect()
}

/// Diagonal 60-degree cones must cull grid cells outside the padded sector rather than
/// walking the full axis-aligned bounding box.
#[test]
fn within_sector_culls_cells_outside_narrow_cone() {
    let rows = field();
    let mut packed = DetSpatial::new(BroadphaseConfig {
        cell_size: 20.0,
        max_cells: 1 << 16,
        floor_rule: FloorRule::Never,
        ..BroadphaseConfig::default()
    });
    packed.build(&rows).expect("valid rows");
    let mut lists = packed.clone();
    // Force unpacked cell-list path without changing final positions.
    lists.update(0, [2000.0, 2000.0]).expect("valid slot");
    lists
        .update(0, [rows[0].body.pos[0], rows[0].body.pos[2]])
        .expect("valid slot");

    let cos_half = math::cos(std::f32::consts::FRAC_PI_6);
    let r = 300.0_f32;
    let dirs = [[1.0, 1.0], [-1.0, 1.0], [1.0, -1.0], [-1.0, -1.0]];
    let mut total_walked = 0_u64;
    let mut total_aabb_cells = 0_u64;

    for (k, q) in rows.iter().step_by(9).enumerate() {
        let dir = dirs[k % dirs.len()];
        let mask = !(1_u64 << (q.slot % 40));
        let expected = linear_sector(&rows, &q.body, dir, cos_half, r, mask, FloorRule::Never);

        packed.reset_stats();
        lists.reset_stats();
        let mut got_packed = Vec::new();
        let mut got_lists = Vec::new();
        let _ = packed.within_sector(q.body, dir, cos_half, r, mask, |slot| {
            if expected.binary_search(&slot).is_ok() {
                got_packed.push(slot);
            }
            ControlFlow::Continue(())
        });
        let _ = lists.within_sector(q.body, dir, cos_half, r, mask, |slot| {
            if expected.binary_search(&slot).is_ok() {
                got_lists.push(slot);
            }
            ControlFlow::Continue(())
        });
        assert_eq!(got_packed, expected, "packed query {}", q.slot);
        assert_eq!(got_lists, expected, "lists query {}", q.slot);
        let ordered_stats = packed.stats();
        assert_eq!(ordered_stats, lists.stats(), "packed vs lists stats {}", q.slot);

        packed.reset_stats();
        lists.reset_stats();
        packed.within_sector_unordered(q.body, dir, cos_half, r, mask, |_| {});
        lists.within_sector_unordered(q.body, dir, cos_half, r, mask, |_| {});
        assert_eq!(packed.stats(), ordered_stats, "packed unordered stats {}", q.slot);
        assert_eq!(lists.stats(), ordered_stats, "lists unordered stats {}", q.slot);

        let inv = 1.0 / math::sqrt(2.0);
        let u = [dir[0] * inv, dir[1] * inv];
        let s = math::sqrt(1.0 - cos_half * cos_half);
        let edges = [
            [r * (u[0] * cos_half - u[1] * s), r * (u[1] * cos_half + u[0] * s)],
            [r * (u[0] * cos_half + u[1] * s), r * (u[1] * cos_half - u[0] * s)],
        ];
        let mut lo = [0.0_f32; 2];
        let mut hi = [0.0_f32; 2];
        for axis in 0..2 {
            for e in &edges {
                lo[axis] = det_min(lo[axis], e[axis]);
                hi[axis] = det_max(hi[axis], e[axis]);
            }
        }
        let mut box_idx = packed.clone();
        box_idx.reset_stats();
        let _ = box_idx.within_box(
            q.body,
            [q.body.pos[0] + lo[0], q.body.pos[2] + lo[1]],
            [q.body.pos[0] + hi[0], q.body.pos[2] + hi[1]],
            mask,
            |_| ControlFlow::Continue(()),
        );
        total_walked += packed.stats().cells_walked;
        total_aabb_cells += box_idx.stats().cells_walked;
    }

    assert!(
        total_walked * 4 < total_aabb_cells * 3,
        "sector culling must skip >25% of diagonal AABB cells: walked={total_walked} aabb={total_aabb_cells}"
    );
}

/// Sector culling preserves every match across edge angles, degenerate dirs, outliers and moves.
#[test]
fn within_sector_culling_keeps_all_edge_and_outlier_matches() {
    let mut rows = field();
    rows[3].body.pos = [-2500.0, 0.0, -2500.0];
    rows[7].body.pos = [2500.0, 0.0, 2500.0];
    rows[11].body.radius = 500.0;
    rows[15].body.pos = [f32::NAN, 0.0, 0.0];

    let mut index = DetSpatial::new(BroadphaseConfig {
        cell_size: 20.0,
        max_cells: 1 << 16,
        floor_rule: FloorRule::Bands,
        world_bounds: Some([-500.0, -500.0, 500.0, 500.0]),
        ..BroadphaseConfig::default()
    });
    index.build(&rows).expect("valid rows");
    rows[19].body.pos[0] = -900.0;
    rows[19].body.pos[2] = 10.0;
    index.update(19, [-900.0, 10.0]).expect("valid slot");

    let apex = rows[5].body;
    for dir in [
        [1.0, 0.0],
        [0.0, -1.0],
        [-1.0, 1e-30],
        [0.0, 0.0],
        [f32::NAN, 1.0],
        [1e30, 1e30],
        [0.7, -0.7],
    ] {
        for cos_half in [1.5, 1.0, 0.99999, 0.8660254, 0.5, 0.0, -0.5, -1.0, f32::NAN] {
            for r in [0.0, 20.0, 300.0, 4000.0, f32::INFINITY, f32::NAN, -40.0] {
                let expected = linear_sector(&rows, &apex, dir, cos_half, r, u64::MAX, FloorRule::Bands);
                index.reset_stats();
                let mut actual = Vec::new();
                let _ = index.within_sector(apex, dir, cos_half, r, u64::MAX, |slot| {
                    if expected.binary_search(&slot).is_ok() {
                        actual.push(slot);
                    }
                    ControlFlow::Continue(())
                });
                let ordered_stats = index.stats();
                assert_eq!(actual, expected, "dir={dir:?} cos={cos_half} r={r}");

                index.reset_stats();
                let mut unordered = Vec::new();
                index.within_sector_unordered(apex, dir, cos_half, r, u64::MAX, |slot| {
                    unordered.push(slot);
                });
                assert_eq!(
                    index.stats(),
                    ordered_stats,
                    "unordered stats mismatch dir={dir:?} cos={cos_half} r={r}"
                );
                let len_before_dedup = unordered.len();
                unordered.sort_unstable();
                unordered.dedup();
                assert_eq!(
                    unordered.len(),
                    len_before_dedup,
                    "duplicate slot in within_sector_unordered dir={dir:?} cos={cos_half} r={r}"
                );
                let unordered_hits: Vec<usize> = unordered
                    .into_iter()
                    .filter(|slot| expected.binary_search(slot).is_ok())
                    .collect();
                assert_eq!(
                    unordered_hits, expected,
                    "unordered dir={dir:?} cos={cos_half} r={r}"
                );
            }
        }
    }
}
