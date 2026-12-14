// SPDX-License-Identifier: MPL-2.0
//! Ported radius and nearest-order tests verified against `regia_detsim::spatial::DetSpatial`.

use std::ops::ControlFlow;

use regia_detsim::broadphase::{BroadBody, BroadphaseConfig, FloorRule};
use regia_detsim::float::det_cmp;
use regia_detsim::spatial::{DetSpatial, SpatialRow};

fn point_row(slot: usize, x: f32, z: f32) -> SpatialRow {
    SpatialRow {
        slot,
        body: BroadBody {
            pos: [x, 0.0, z],
            radius: 0.0,
            band: [-1.0, 1.0],
            underground: false,
        },
        group_mask: 1,
        flags: 0,
    }
}

fn query_body(x: f32, z: f32) -> BroadBody {
    BroadBody {
        pos: [x, 0.0, z],
        radius: 0.0,
        band: [-1.0, 1.0],
        underground: false,
    }
}

#[test]
fn radius_query_matches_brute_force_including_cell_boundaries() {
    let config = BroadphaseConfig {
        cell_size: 32.0,
        floor_rule: FloorRule::Never,
        ..BroadphaseConfig::default()
    };
    let mut grid = DetSpatial::new(config);
    let pts: Vec<(usize, f32, f32)> = (0..250)
        .map(|i| {
            let x = ((i * 37) % 500) as f32 - 250.0;
            let z = ((i * 73) % 500) as f32 - 250.0;
            (i, x, z)
        })
        .collect();
    let rows: Vec<SpatialRow> = pts.iter().map(|&(id, x, z)| point_row(id, x, z)).collect();
    grid.build(&rows).expect("valid spatial rows");

    for &(qx, qz, r) in &[
        (0.0, 0.0, 32.0),
        (-128.0, 64.0, 64.0),
        (12.5, -31.999, 10.0),
        (0.0, 0.0, 500.0),
    ] {
        let mut got = Vec::new();
        let _ = grid.within(query_body(qx, qz), r, 1, |id| {
            let (_, x, z) = pts[id];
            let d2 = (x - qx) * (x - qx) + (z - qz) * (z - qz);
            if d2 <= r * r {
                got.push(id);
            }
            ControlFlow::Continue(())
        });
        assert!(
            got.windows(2).all(|w| w[0] < w[1]),
            "DetSpatial::within must deliver ascending slot order"
        );
        let want: Vec<usize> = pts
            .iter()
            .filter(|&&(_, x, z)| (x - qx) * (x - qx) + (z - qz) * (z - qz) <= r * r)
            .map(|&(id, _, _)| id)
            .collect();
        assert_eq!(got, want, "query ({qx}, {qz}, r={r})");
    }
}

#[test]
fn nearest_stream_matches_full_sort_order_exactly() {
    let config = BroadphaseConfig {
        cell_size: 64.0,
        floor_rule: FloorRule::Never,
        ..BroadphaseConfig::default()
    };
    let mut grid = DetSpatial::new(config);
    let pts: Vec<(usize, f32, f32)> = (0..200)
        .map(|i| {
            let x = ((i * 29) % 400) as f32 - 200.0;
            let z = ((i * 53) % 400) as f32 - 200.0;
            (i, x, z)
        })
        .collect();
    let rows: Vec<SpatialRow> = pts.iter().map(|&(id, x, z)| point_row(id, x, z)).collect();
    grid.build(&rows).expect("valid spatial rows");

    let (qx, qz) = (17.25, -41.5);
    let mut want: Vec<usize> = pts.iter().map(|&(id, _, _)| id).collect();
    want.sort_by(|&a, &b| {
        let da = (pts[a].1 - qx) * (pts[a].1 - qx) + (pts[a].2 - qz) * (pts[a].2 - qz);
        let db = (pts[b].1 - qx) * (pts[b].1 - qx) + (pts[b].2 - qz) * (pts[b].2 - qz);
        det_cmp(da, db).then(a.cmp(&b))
    });

    // Peel off each nearest point in turn (excluding already-emitted slots via NaN rejection) to
    // verify the full nearest stream matches the exact distance + lowest-slot sort order.
    let mut used = vec![false; pts.len()];
    let mut got = Vec::with_capacity(pts.len());
    for _ in 0..pts.len() {
        let next = grid
            .nearest(query_body(qx, qz), 1, 1000.0, |id| {
                if used[id] {
                    f32::NAN
                } else {
                    let (_, x, z) = pts[id];
                    (x - qx) * (x - qx) + (z - qz) * (z - qz)
                }
            })
            .expect("remaining point");
        used[next] = true;
        got.push(next);
    }
    assert_eq!(got, want);
}
