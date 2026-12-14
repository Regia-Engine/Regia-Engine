// SPDX-License-Identifier: MPL-2.0
// ADR-14209. A radius query checked against brute force at cell boundaries and a nearest stream
// checked against a full sort, run on `DetSpatial`: `within` returns conservative candidates with the
// exact test in the visitor, in ascending slot order, so the result is also checked to ascend; the
// nearest stream is repeated `DetSpatial::nearest` calls that score the slots already streamed as
// infinitely far (the same distance-then-index order). `x * x` is exact for these inputs; the
// reference side sorts with `total_cmp`.

//! Range and nearest queries of [`DetSpatial`] against brute force (ADR-14209).

use std::ops::ControlFlow;

use regia_phys_core::broadphase::{BroadBody, BroadphaseConfig};
use regia_phys_core::spatial::{DetSpatial, SpatialRow};

fn point(x: f32, z: f32) -> BroadBody {
    BroadBody::new([x, 0.0, z], 0.0, [0.0, 2.0])
}

fn index(pts: &[(usize, f32, f32)], cell: f32) -> DetSpatial {
    let rows: Vec<SpatialRow> = pts
        .iter()
        .map(|&(slot, x, z)| SpatialRow {
            slot,
            body: point(x, z),
            group_mask: 1,
            flags: 0,
        })
        .collect();
    let mut grid = DetSpatial::new(BroadphaseConfig {
        cell_size: cell,
        ..BroadphaseConfig::default()
    });
    grid.build(&rows).expect("slots are a permutation");
    grid
}

#[test]
fn radius_query_matches_brute_force_including_cell_boundaries() {
    let pts: Vec<(usize, f32, f32)> = (0..250)
        .map(|i| {
            let x = ((i * 37) % 500) as f32 - 250.0;
            let z = ((i * 73) % 500) as f32 - 250.0;
            (i, x, z)
        })
        .collect();
    let mut grid = index(&pts, 32.0);
    for &(qx, qz, r) in &[
        (0.0, 0.0, 32.0),
        (-128.0, 64.0, 64.0),
        (12.5, -31.999, 10.0),
        (0.0, 0.0, 500.0),
    ] {
        let mut got = Vec::new();
        let _ = grid.within(point(qx, qz), r, 1, |id| {
            let (_, x, z) = pts[id];
            let d2 = (x - qx) * (x - qx) + (z - qz) * (z - qz);
            if d2 <= r * r {
                got.push(id);
            }
            ControlFlow::Continue(())
        });
        assert!(
            got.windows(2).all(|w| w[0] < w[1]),
            "ascending slots ({qx}, {qz}, r={r})"
        );
        let mut want: Vec<usize> = pts
            .iter()
            .filter(|&&(_, x, z)| (x - qx) * (x - qx) + (z - qz) * (z - qz) <= r * r)
            .map(|&(id, _, _)| id)
            .collect();
        want.sort_unstable();
        assert_eq!(got, want, "query ({qx}, {qz}, r={r})");
    }
}

#[test]
fn nearest_stream_matches_full_sort_order_exactly() {
    let pts: Vec<(usize, f32, f32)> = (0..200)
        .map(|i| {
            let x = ((i * 29) % 400) as f32 - 200.0;
            let z = ((i * 53) % 400) as f32 - 200.0;
            (i, x, z)
        })
        .collect();
    let mut grid = index(&pts, 64.0);
    let (qx, qz) = (17.25, -41.5);
    let d2 = |id: usize| {
        let (_, x, z) = pts[id];
        (x - qx) * (x - qx) + (z - qz) * (z - qz)
    };
    let mut taken = vec![false; pts.len()];
    let mut got = Vec::new();
    while let Some(id) = grid.nearest(point(qx, qz), 1, 1.0e6, |id| {
        if taken[id] { f32::INFINITY } else { d2(id) }
    }) {
        if taken[id] {
            break;
        }
        taken[id] = true;
        got.push(id);
    }
    let mut want: Vec<usize> = pts.iter().map(|&(id, _, _)| id).collect();
    want.sort_by(|&a, &b| d2(a).total_cmp(&d2(b)).then(a.cmp(&b)));
    assert_eq!(got, want);
}
