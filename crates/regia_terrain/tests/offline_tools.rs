// SPDX-License-Identifier: MPL-2.0
//! Deterministic acceptance checks for offline tools (ADR-12145).
use regia_terrain::ops::{
    GridFrame,
    tools::{PadSearch, height_diff, rank_pads, resample},
};

#[test]
fn diff_reports_signed_and_absolute_changes_without_hiding_tolerance() {
    let f = GridFrame::square(2, 2, 1.0).expect("frame");
    let d = height_diff(&f, &[0.; 4], &[1., -2., 0., 0.01], 0.1).expect("diff");
    assert_eq!(d.changed_samples, 2);
    assert_eq!(d.max_abs_m, 2.0);
    assert_eq!(d.max_at, [1, 0]);
    assert!((d.mean_delta_m + 0.2475).abs() < 1e-8);
    assert!(height_diff(&f, &[0.; 4], &[0.; 3], 0.).is_err());
}

#[test]
fn bilinear_resample_preserves_world_plane_and_refuses_extrapolation() {
    let source = GridFrame::new(3, 2, [2., 4.], [-5., 8.]).expect("source");
    let target = GridFrame::new(5, 5, [1., 1.], [-5., 8.]).expect("target");
    let heights = [0., 2., 4., 8., 10., 12.];
    let got = resample(&source, &heights, &target).expect("resample");
    for r in 0..5 {
        for c in 0..5 {
            assert_eq!(got[r * 5 + c], (c + 2 * r) as f32);
        }
    }
    let outside = GridFrame::square(3, 2, 3.).expect("outside");
    assert!(resample(&source, &heights, &outside).is_err());
}

#[test]
fn pad_ranking_prefers_flat_ground_and_breaks_ties_in_grid_order() {
    let grid = GridFrame::square(4, 3, 1.).expect("grid");
    let heights = [0., 0., 2., 4., 0., 0., 2., 4., 0., 0., 2., 4.];
    let p = PadSearch {
        size: [2, 2],
        stride: 1,
        limit: 3,
    };
    let ranked = rank_pads(&grid, &heights, &p).expect("pads");
    assert_eq!(ranked[0].rect, [0, 0, 2, 2]);
    assert_eq!(ranked[1].rect, [0, 1, 2, 3]);
    assert_eq!(ranked[0].rms_deviation_m, 0.);
    assert!(ranked[2].rms_deviation_m > 0.);
    assert!(rank_pads(&grid, &heights, &PadSearch { stride: 0, ..p }).is_err());
}

#[test]
fn tube_is_seeded_open_and_faces_the_inside() {
    use regia_terrain::ops::tube::{TubeParams, lava_tube};
    let p = TubeParams {
        path: vec![[0., 0., 0.], [0., 0., 10.], [0., 0., 20.]],
        radius_m: 2.,
        sides: 8,
        roughness: 0.1,
        seed: 7,
    };
    let mesh = lava_tube(&p).expect("tube");
    assert_eq!(mesh, lava_tube(&p).expect("same"));
    assert_eq!(mesh.positions.len(), 24);
    assert_eq!(mesh.indices.len(), 96);
    for (pos, n) in mesh.positions.iter().zip(&mesh.normals) {
        assert!(pos[0] * n[0] + pos[1] * n[1] < 0., "inward");
        assert!((n.iter().map(|v| v * v).sum::<f32>() - 1.).abs() < 1e-5);
    }
    for path in [vec![[0.; 3]; 2], vec![[0.; 3], [1., 0., 0.], [0.; 3]]] {
        assert!(lava_tube(&TubeParams { path, ..p.clone() }).is_err());
    }
}

#[test]
fn walkability_marks_cliffs_and_uses_anisotropic_world_spacing() {
    use regia_terrain::ops::tools::slope_walkability;
    let f = GridFrame::new(3, 2, [2., 4.], [0., 0.]).expect("frame");
    let map = slope_walkability(&f, &[0., 1., 2., 0., 1., 2.], 30.).expect("slope");
    assert!(map.walkable.iter().all(|b| *b));
    assert!(map.degrees.iter().all(|d| (*d - 26.56505).abs() < 0.001));
    let map = slope_walkability(&f, &[0., 0., 100., 0., 0., 100.], 30.).expect("cliff");
    assert!(map.walkable[0]);
    assert!(!map.walkable[1]);
    assert!(!map.walkable[2]);
    assert!(slope_walkability(&f, &[0.; 6], f32::NAN).is_err());
}

#[test]
fn resampling_shared_decimal_edges_does_not_extrapolate_or_lose_identity() {
    let source = GridFrame::new(3, 3, [0.1, 0.1], [10_000_000., -17.3]).expect("source");
    let h = [0., 1., 2., 3., 4., 5., 6., 7., 8.];
    assert_eq!(resample(&source, &h, &source).expect("identity"), h);
    let target = GridFrame::new(5, 5, [0.05, 0.05], source.origin).expect("target");
    let fine = resample(&source, &h, &target).expect("same far edge");
    assert_eq!(fine[24], 8.);
    assert_eq!(fine[12], 4.);
}
