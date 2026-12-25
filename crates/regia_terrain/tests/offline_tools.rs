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

#[test]
fn kib_procgen_geometry_safety_tube_rejects_tight_bend_and_self_intersection() {
    use regia_terrain::ops::tube::{TubeParams, lava_tube};
    // Tight 90-degree bend with segment length 1 m and tube radius 2 m folds inner wall over itself.
    let tight_bend = TubeParams {
        path: vec![[0., 0., 0.], [0., 0., 1.], [1., 0., 1.]],
        radius_m: 2.0,
        sides: 8,
        roughness: 0.0,
        seed: 1,
    };
    assert!(
        lava_tube(&tight_bend).is_err(),
        "tight bend whose radius exceeds curvature radius must be refused"
    );

    // Wide loop with gentle local turns whose return leg crosses the entry leg at (0, 0, 4).
    let crossing = TubeParams {
        path: vec![
            [0., 0., 0.],
            [0., 0., 10.],
            [8., 0., 14.],
            [8., 0., 4.],
            [-4., 0., 4.],
        ],
        radius_m: 1.5,
        sides: 8,
        roughness: 0.0,
        seed: 2,
    };
    assert!(
        lava_tube(&crossing).is_err(),
        "non-adjacent self-intersecting tube path must be refused"
    );
}

#[test]
fn kib_procgen_geometry_safety_downsample_filters_nyquist_aliasing() {
    let source = GridFrame::square(17, 17, 1.0).expect("source");
    let mut heights = Vec::with_capacity(17 * 17);
    for r in 0..17_u32 {
        for c in 0..17_u32 {
            heights.push(if (r + c).is_multiple_of(2) { 1.0 } else { -1.0 });
        }
    }
    let target = GridFrame::square(9, 9, 2.0).expect("target");
    let down = resample(&source, &heights, &target).expect("downsample");
    assert_eq!(down, resample(&source, &heights, &target).expect("deterministic"));
    for r in 1..8_usize {
        for c in 1..8_usize {
            let v = down[r * 9 + c];
            assert!(
                v.abs() < 0.05,
                "Nyquist checkerboard aliased at ({c},{r}): expected near 0.0, got {v}"
            );
        }
    }
}

#[test]
fn kib_procgen_geometry_safety_pad_ranking_demotes_unsafe_foundations() {
    // Fixture 1: flat 3x3 cliff-edge mesa at [1,1,4,4] (rms 0, 20 m drop immediately outside)
    // vs gentle safe sloped meadow at cols >= 5 (rms > 0, gentle interior & apron slopes).
    let grid = GridFrame::square(11, 5, 1.0).expect("grid");
    let mut heights = vec![0.0_f32; 11 * 5];
    for r in 1..4_usize {
        for c in 1..4_usize {
            heights[r * 11 + c] = 20.0;
        }
    }
    for r in 0..5_usize {
        for c in 5..11_usize {
            heights[r * 11 + c] = 0.05 * (c - 4) as f32;
        }
    }
    let ranked = rank_pads(
        &grid,
        &heights,
        &PadSearch {
            size: [3, 3],
            stride: 1,
            limit: 4,
        },
    )
    .expect("ranked");
    assert!(
        ranked[0].rect[0] >= 5,
        "safe gentle meadow must rank ahead of sheer cliff-edge mesa; got {:?}",
        ranked[0]
    );

    // Fixture 2: 6x6 pad with one 2.2 m sinkhole (lower RMS ~0.361 m, 65.6 deg interior slope)
    // vs gentle safe 14-degree ramp (higher RMS ~0.427 m, 0.625 m max cut/fill).
    let grid2 = GridFrame::square(12, 6, 1.0).expect("grid2");
    let mut h2 = vec![0.0_f32; 12 * 6];
    h2[3 * 12 + 3] = -2.2;
    for r in 0..6_usize {
        for c in 6..12_usize {
            h2[r * 12 + c] = 0.25 * (c - 6) as f32;
        }
    }
    let ranked2 = rank_pads(
        &grid2,
        &h2,
        &PadSearch {
            size: [6, 6],
            stride: 6,
            limit: 2,
        },
    )
    .expect("ranked2");
    assert_eq!(
        ranked2[0].rect,
        [6, 0, 12, 6],
        "safe gentle ramp must rank ahead of localized sinkhole pad; got {:?}",
        ranked2
    );
}

#[test]
fn kib_procgen_geometry_safety_tube_collision_and_validation_edges() {
    use regia_terrain::ops::tube::{
        TubeIntersectionKind, TubeMesh, TubeParams, lava_tube, lava_tube_with_collision, validate_tube_mesh,
    };

    // Gentle 90-degree arc (curvature radius 10 m >> tube radius 1 m) succeeds and emits valid collision.
    let mut arc = Vec::new();
    for i in 0..=16_u32 {
        let a = (i as f32 / 16.0) * std::f32::consts::FRAC_PI_2;
        arc.push([10.0 * a.cos(), 0.0, 10.0 * a.sin()]);
    }
    let arc_params = TubeParams {
        path: arc,
        radius_m: 1.0,
        sides: 12,
        roughness: 0.15,
        seed: 42,
    };
    let built = lava_tube_with_collision(&arc_params).expect("gentle arc succeeds");
    assert_eq!(
        built,
        lava_tube_with_collision(&arc_params).expect("deterministic")
    );
    assert_eq!(built.collision.vertices, built.mesh.positions);
    assert_eq!(built.collision.indices.len(), built.mesh.indices.len() / 3);
    assert!(
        built
            .mesh
            .collision_set("collision_mesh_lava_tube")
            .validate()
            .is_ok(),
        "emitted CookedCollisionSet must pass asset validation"
    );
    assert!(
        validate_tube_mesh(&built.mesh, 17, 12, 16).is_empty(),
        "valid arc must report zero self-intersections"
    );
    for p in &built.mesh.positions {
        for (axis, &coord) in p.iter().enumerate() {
            assert!(coord >= built.bounds_min[axis] && coord <= built.bounds_max[axis]);
        }
    }

    // 3D helix with generous vertical pitch (no wall contact) succeeds.
    let mut helix = Vec::new();
    for i in 0..=24_u32 {
        let t = i as f32 * 0.4;
        helix.push([8.0 * t.cos(), t * 3.0, 8.0 * t.sin()]);
    }
    let helix_mesh = lava_tube(&TubeParams {
        path: helix,
        radius_m: 1.0,
        sides: 8,
        roughness: 0.1,
        seed: 9,
    })
    .expect("wide 3D helix succeeds");
    assert!(validate_tube_mesh(&helix_mesh, 25, 8, 8).is_empty());

    // Synthetic non-adjacent self-intersection detected and bounded by max_reports.
    let straight = lava_tube(&TubeParams {
        path: vec![
            [0.0, 0.0, 0.0],
            [0.0, 0.0, 4.0],
            [0.0, 0.0, 8.0],
            [0.0, 0.0, 12.0],
        ],
        radius_m: 1.0,
        sides: 6,
        roughness: 0.0,
        seed: 1,
    })
    .expect("straight");
    let mut crossed_positions = straight.positions.clone();
    // Move ring 3 back across strip 0 (z = 2.0) to create a non-adjacent collision with strip 0.
    for p in &mut crossed_positions[18..24] {
        p[2] = 2.0;
    }
    let crossed = TubeMesh {
        positions: crossed_positions,
        normals: straight.normals.clone(),
        indices: straight.indices.clone(),
    };
    let reports = validate_tube_mesh(&crossed, 4, 6, 2);
    assert!(!reports.is_empty());
    assert!(reports.len() <= 2);
    assert!(reports.iter().any(|w| matches!(
        w.kind,
        TubeIntersectionKind::RingFoldover | TubeIntersectionKind::NonAdjacentSelfIntersection
    )));
}

#[test]
fn kib_procgen_geometry_safety_downsample_filters_and_anisotropy() {
    use regia_terrain::ops::tools::{ResampleFilter, resample_with_filter};

    // Compare Bilinear (aliases) vs Triangle and Lanczos3 (antialiased) on Nyquist checkerboard.
    let source = GridFrame::square(17, 17, 1.0).expect("source");
    let mut checker = Vec::with_capacity(17 * 17);
    for r in 0..17_u32 {
        for c in 0..17_u32 {
            checker.push(if (r + c).is_multiple_of(2) { 1.0 } else { -1.0 });
        }
    }
    let target = GridFrame::square(9, 9, 2.0).expect("target");
    let raw = resample_with_filter(&source, &checker, &target, ResampleFilter::Bilinear).expect("raw");
    let tri = resample_with_filter(&source, &checker, &target, ResampleFilter::Triangle).expect("tri");
    let lanc = resample_with_filter(&source, &checker, &target, ResampleFilter::Lanczos3).expect("lanc");
    assert_eq!(raw[4 * 9 + 4], 1.0, "unfiltered bilinear hits peaks");
    assert!(
        tri[4 * 9 + 4].abs() < 1e-6,
        "triangle eliminates 2x Nyquist aliasing"
    );
    assert!(
        lanc[4 * 9 + 4].abs() < 0.02,
        "lanczos3 strongly suppresses 2x Nyquist aliasing"
    );
    // Triangle is monotonic (convex combination): never overshoots input extrema [-1, 1].
    assert!(tri.iter().all(|&h| (-1.0..=1.0).contains(&h)));

    // Anisotropic resampling in both pass orders (downsample X / upsample Z, and vice versa).
    let src_wide = GridFrame::new(33, 5, [1.0, 2.0], [0.0, 0.0]).expect("wide");
    let h_const = vec![42.5_f32; 33 * 5];
    let dst_tall = GridFrame::new(5, 9, [8.0, 1.0], [0.0, 0.0]).expect("tall");
    let out1 = resample(&src_wide, &h_const, &dst_tall).expect("aniso 1");
    assert!(out1.iter().all(|&v| (v - 42.5).abs() < 1e-5));

    let src_tall = GridFrame::new(5, 33, [2.0, 1.0], [0.0, 0.0]).expect("src tall");
    let dst_wide = GridFrame::new(9, 5, [1.0, 8.0], [0.0, 0.0]).expect("dst wide");
    let out2 = resample(&src_tall, &h_const, &dst_wide).expect("aniso 2");
    assert!(out2.iter().all(|&v| (v - 42.5).abs() < 1e-5));

    // High-ratio 16x downsample preserves flat constant and attenuates alternating stripes.
    let hi_src = GridFrame::square(65, 65, 1.0).expect("hi_src");
    let stripes: Vec<f32> = (0_usize..65 * 65)
        .map(|i| if (i % 65).is_multiple_of(2) { 10.0 } else { -10.0 })
        .collect();
    let hi_dst = GridFrame::square(5, 5, 16.0).expect("hi_dst");
    let down16 = resample(&hi_src, &stripes, &hi_dst).expect("down16");
    assert!(
        down16[2 * 5 + 2].abs() < 0.25,
        "16x downsample suppresses Nyquist stripes: {}",
        down16[2 * 5 + 2]
    );
}

#[test]
fn kib_procgen_geometry_safety_foundation_safety_policies_and_refusals() {
    use regia_terrain::ops::tools::{FoundationSafety, rank_pads_safe, score_pad_foundation};

    // Grid with only unsafe cliff-edge pads when reject_unsafe = true returns empty.
    let cliff_grid = GridFrame::square(5, 5, 1.0).expect("cliff_grid");
    let mut cliff_h = vec![0.0_f32; 25];
    for r in 1..4_usize {
        for c in 1..4_usize {
            cliff_h[r * 5 + c] = 20.0;
        }
    }
    let strict = FoundationSafety {
        reject_unsafe: true,
        ..FoundationSafety::default()
    };
    let rejected = rank_pads_safe(
        &cliff_grid,
        &cliff_h,
        &PadSearch {
            size: [3, 3],
            stride: 1,
            limit: 4,
        },
        &strict,
    )
    .expect("strict query succeeds");
    assert!(
        rejected.is_empty(),
        "all pads are cliff-unsafe and must be excluded"
    );

    // require_full_apron = true prefers interior full-apron pads over border pads on flat terrain.
    let flat_grid = GridFrame::square(6, 6, 1.0).expect("flat_grid");
    let flat_h = vec![5.0_f32; 36];
    let full_apron_policy = FoundationSafety {
        apron_samples: 1,
        require_full_apron: true,
        reject_unsafe: true,
        ..FoundationSafety::default()
    };
    let safe_only = rank_pads_safe(
        &flat_grid,
        &flat_h,
        &PadSearch {
            size: [2, 2],
            stride: 1,
            limit: 16,
        },
        &full_apron_policy,
    )
    .expect("full apron");
    // On a 6x6 grid with 2x2 pad and 1-sample apron, valid origins are c in 1..=3, r in 1..=3 (9 pads).
    assert_eq!(safe_only.len(), 9);
    assert_eq!(safe_only[0].pad.rect, [1, 1, 3, 3]);
    assert!(
        safe_only
            .iter()
            .all(|c| c.foundation.has_full_apron && c.foundation.safe)
    );

    // Direct score_pad_foundation agrees with rank_pads_safe and rejects out-of-bounds rects.
    let m = score_pad_foundation(&flat_grid, &flat_h, [0, 0, 2, 2], 5.0, &full_apron_policy)
        .expect("border score");
    assert!(!m.has_full_apron);
    assert!(!m.safe);
    assert!(score_pad_foundation(&flat_grid, &flat_h, [5, 0, 7, 2], 5.0, &full_apron_policy).is_err());

    // Invalid FoundationSafety parameters are refused deterministically.
    for bad in [
        FoundationSafety {
            max_interior_slope_deg: 0.0,
            ..FoundationSafety::default()
        },
        FoundationSafety {
            max_apron_slope_deg: 90.0,
            ..FoundationSafety::default()
        },
        FoundationSafety {
            max_cut_fill_m: -0.1,
            ..FoundationSafety::default()
        },
        FoundationSafety {
            max_apron_step_m: f64::NAN,
            ..FoundationSafety::default()
        },
        FoundationSafety {
            apron_samples: 33,
            ..FoundationSafety::default()
        },
    ] {
        assert!(
            rank_pads_safe(
                &flat_grid,
                &flat_h,
                &PadSearch {
                    size: [2, 2],
                    stride: 1,
                    limit: 1,
                },
                &bad,
            )
            .is_err()
        );
    }
}
