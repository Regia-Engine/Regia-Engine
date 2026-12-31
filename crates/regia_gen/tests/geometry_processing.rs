// SPDX-License-Identifier: MPL-2.0
//! Analytic acceptance tests for the geometry processing kernels.
use regia_gen::edit::{EditMesh, processing::*};
use regia_gen::mesh_stats;

fn sphere(levels: usize, radius: f32) -> EditMesh {
    let mut m = EditMesh {
        positions: vec![
            [1., 0., 0.],
            [-1., 0., 0.],
            [0., 1., 0.],
            [0., -1., 0.],
            [0., 0., 1.],
            [0., 0., -1.],
        ],
        triangles: vec![
            [0, 2, 4],
            [2, 1, 4],
            [1, 3, 4],
            [3, 0, 4],
            [2, 0, 5],
            [1, 2, 5],
            [3, 1, 5],
            [0, 3, 5],
        ],
        ..Default::default()
    };
    for _ in 0..levels {
        let mut edges = std::collections::BTreeMap::new();
        let mut triangles = Vec::new();
        for [a, b, c] in m.triangles.clone() {
            let mut mid = |a: u32, b: u32| {
                *edges.entry((a.min(b), a.max(b))).or_insert_with(|| {
                    let p = std::array::from_fn::<_, 3, _>(|k| {
                        m.positions[a as usize][k] + m.positions[b as usize][k]
                    });
                    let len = p.iter().map(|x| x * x).sum::<f32>().sqrt();
                    m.positions.push(p.map(|x| x / len));
                    (m.positions.len() - 1) as u32
                })
            };
            let (ab, bc, ca) = (mid(a, b), mid(b, c), mid(c, a));
            triangles.extend([[a, ab, ca], [ab, b, bc], [ca, bc, c], [ab, bc, ca]]);
        }
        m.triangles = triangles;
    }
    for p in &mut m.positions {
        *p = p.map(|x| x * radius);
    }
    m.materials = vec![0; m.triangles.len()];
    m
}

fn patch(n: usize) -> EditMesh {
    let mut m = EditMesh::default();
    for y in 0..=n {
        for x in 0..=n {
            let z = if x == n / 2 && y == n / 2 { 0.3 } else { 0.0 };
            m.positions.push([x as f32 / n as f32, y as f32 / n as f32, z]);
        }
    }
    for y in 0..n {
        for x in 0..n {
            let a = (y * (n + 1) + x) as u32;
            let b = a + 1;
            let c = a + (n + 1) as u32;
            let d = c + 1;
            m.triangles.extend([[a, b, d], [a, d, c]]);
        }
    }
    m.materials = vec![3; m.triangles.len()];
    m
}

#[test]
fn sphere_curvature_matches_analytic_mean_gaussian_and_principal() {
    let m = sphere(4, 2.0);
    let out = curvature(&m, &CurvatureParams::default()).expect("sphere curvature");
    for c in out.values.iter().flatten() {
        assert!((c.mean - 0.5).abs() < 0.025, "{c:?}");
        assert!((c.gaussian - 0.25).abs() < 0.025, "{c:?}");
        assert!((c.min - 0.5).abs() < 0.12 && (c.max - 0.5).abs() < 0.12, "{c:?}");
    }
    assert_eq!(out, curvature(&m, &CurvatureParams::default()).expect("repeat"));
}

#[test]
fn liepa_hole_fill_restores_watertight_sphere_and_is_deterministic() {
    let mut m = sphere(2, 1.0);
    m.triangles.remove(0);
    m.materials.remove(0);
    let out = fill_holes(&m, &HoleFillParams::default()).expect("fill");
    assert_eq!(out.stats.holes_filled, 1);
    assert_eq!(out.mesh.triangles.len(), 128);
    assert!(mesh_stats(&out.mesh.to_cpu_mesh()).watertight);
    assert_eq!(out, fill_holes(&m, &HoleFillParams::default()).expect("repeat"));
}

#[test]
fn area_and_curvature_fairing_flatten_a_bump_with_fixed_boundary() {
    let m = patch(8);
    for objective in [FairingObjective::Area, FairingObjective::Curvature] {
        let p = FairingParams {
            objective,
            ..Default::default()
        };
        let out = fair(&m, &p).expect("fair");
        assert!(out.mesh.positions.iter().all(|p| p[2].abs() < 1e-4));
        for (i, p) in m.positions.iter().enumerate() {
            if p[0] == 0. || p[0] == 1. || p[1] == 0. || p[1] == 1. {
                assert_eq!(out.mesh.positions[i], *p);
            }
        }
        assert_eq!(out, fair(&m, &p).expect("repeat"));
    }
}

#[test]
fn uniform_remesh_sphere_edge_histogram_is_in_band() {
    let m = sphere(2, 1.0);
    let p = UniformRemeshParams {
        edge_length: 0.23,
        iterations: 6,
        ..Default::default()
    };
    let out = uniform_remesh(&m, &p).expect("remesh");
    assert!(mesh_stats(&out.mesh.to_cpu_mesh()).watertight);
    let s = &out.stats;
    assert!(s.edges_in_band as f64 / s.edges as f64 > 0.9, "{s:?}");
    assert_eq!(out, uniform_remesh(&m, &p).expect("repeat"));
}

#[test]
fn adaptive_remesh_sphere_has_curvature_driven_lengths() {
    let m = sphere(2, 1.0);
    let p = AdaptiveRemeshParams {
        min_edge_length: 0.1,
        max_edge_length: 0.4,
        approx_error: 0.01,
        iterations: 5,
        ..Default::default()
    };
    let out = adaptive_remesh(&m, &p).expect("adaptive");
    assert!(mesh_stats(&out.mesh.to_cpu_mesh()).watertight);
    assert!(
        out.stats.edges_in_band as f64 / out.stats.edges as f64 > 0.85,
        "{:?}",
        out.stats
    );
    assert_eq!(out, adaptive_remesh(&m, &p).expect("repeat"));
}

#[test]
fn fast_marching_sphere_matches_great_circle_and_handles_disconnected() {
    let m = sphere(4, 2.0);
    let p = GeodesicParams {
        sources: vec![0],
        ..Default::default()
    };
    let out = geodesic(&m, &p).expect("geodesic");
    for (i, position) in m.positions.iter().enumerate() {
        let exact = 2.0 * (f64::from(position[0]) / 2.0).clamp(-1., 1.).acos();
        assert!(
            (out.distances[i].expect("reachable") - exact).abs() < 0.16,
            "vertex {i}: {:?} vs {exact}",
            out.distances[i]
        );
    }
    assert_eq!(out, geodesic(&m, &p).expect("repeat"));
    let mut isolated = m.clone();
    isolated.positions.push([8., 8., 8.]);
    assert_eq!(
        geodesic(&isolated, &p).expect("isolated").distances.last(),
        Some(&None)
    );
}

#[test]
fn decimation_reduces_faces_preserves_closedness_and_is_deterministic() {
    let m = sphere(2, 1.0);
    let p = DecimateParams {
        target_triangles: 80,
        ..Default::default()
    };
    let out = decimate(&m, &p).expect("decimate");
    assert!(out.mesh.triangles.len() <= 80, "{:?}", out.stats);
    assert!(mesh_stats(&out.mesh.to_cpu_mesh()).watertight);
    assert_eq!(out, decimate(&m, &p).expect("repeat"));
}

#[test]
fn invalid_geometry_and_parameters_are_errors_without_mutation() {
    let m = sphere(1, 1.0);
    let before = m.hash();
    assert!(
        uniform_remesh(
            &m,
            &UniformRemeshParams {
                edge_length: 0.,
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(geodesic(&m, &GeodesicParams::default()).is_err());
    assert!(fair(&m, &FairingParams::default()).is_err());
    let mut bad = m.clone();
    bad.triangles.push(bad.triangles[0]);
    bad.materials.push(0);
    assert!(curvature(&bad, &CurvatureParams::default()).is_err());
    assert_eq!(m.hash(), before);
}

#[test]
fn curvature_flat_patch_is_zero_and_scales_with_radius() {
    let mut plane = patch(4);
    for p in &mut plane.positions {
        p[2] = 0.;
    }
    let c = curvature(&plane, &CurvatureParams::default()).expect("plane");
    for c in c.values.iter().flatten() {
        assert!(c.mean.abs() < 1e-12);
        assert!(c.gaussian.abs() < 1e-4, "{c:?}");
    }
    let a = curvature(&sphere(2, 1.), &CurvatureParams::default()).expect("unit");
    let b = curvature(&sphere(2, 2.), &CurvatureParams::default()).expect("double");
    for (a, b) in a.values.iter().zip(&b.values) {
        let (a, b) = (a.expect("curvature"), b.expect("curvature"));
        assert_eq!(a.mean, 2. * b.mean);
        assert_eq!(a.gaussian, 4. * b.gaussian);
    }
}

#[test]
fn fast_marching_cutoff_and_multiple_sources_have_explicit_unreachable_values() {
    let m = sphere(2, 1.);
    let p = GeodesicParams {
        sources: vec![0, 1, 0],
        max_distance: Some(0.),
    };
    let out = geodesic(&m, &p).expect("cutoff");
    assert_eq!(out.reached, 2);
    assert_eq!(out.distances[0], Some(0.));
    assert_eq!(out.distances[1], Some(0.));
    assert_eq!(out.distances[2], None);
    let reordered = GeodesicParams {
        sources: vec![1, 0],
        ..p
    };
    assert_eq!(out, geodesic(&m, &reordered).expect("reordered"));
}

#[test]
fn holes_respect_edge_limit_material_and_uv_seams() {
    let mut m = sphere(2, 1.);
    m.triangles.retain(|t| !t.contains(&4));
    m.materials = vec![0; m.triangles.len()];
    let skipped = fill_holes(
        &m,
        &HoleFillParams {
            max_edges: 3,
            ..Default::default()
        },
    )
    .expect("skip big hole");
    assert_eq!(skipped.stats.holes_filled, 0);
    let filled = fill_holes(
        &m,
        &HoleFillParams {
            material: 7,
            ..Default::default()
        },
    )
    .expect("fill fan hole");
    assert_eq!(filled.stats.holes_filled, 1);
    assert!(mesh_stats(&filled.mesh.to_cpu_mesh()).watertight);
    assert!(filled.mesh.materials.contains(&7));
    let closed = sphere(1, 1.);
    let mut seams = EditMesh::default();
    for t in &closed.triangles {
        let base = seams.positions.len() as u32;
        for &v in t {
            seams.positions.push(closed.positions[v as usize]);
            seams.uvs.push([v as f32, base as f32]);
        }
        seams.triangles.push([base, base + 1, base + 2]);
        seams.materials.push(0);
    }
    let out = fill_holes(&seams, &HoleFillParams::default()).expect("seams aren't holes");
    assert_eq!(out.stats.holes_filled, 0);
    assert_eq!(out.mesh, seams);
}

#[test]
fn nonmanifold_vertex_fans_and_degenerate_triangles_are_refused() {
    let m = EditMesh {
        positions: vec![
            [0., 0., 0.],
            [1., 0., 0.],
            [0., 1., 0.],
            [-1., 0., 0.],
            [0., -1., 0.],
        ],
        triangles: vec![[0, 1, 2], [0, 3, 4]],
        materials: vec![0, 0],
        ..Default::default()
    };
    assert!(curvature(&m, &CurvatureParams::default()).is_err());
    let mut m = m;
    m.triangles = vec![[0, 0, 1]];
    m.materials = vec![0];
    assert!(
        geodesic(
            &m,
            &GeodesicParams {
                sources: vec![0],
                ..Default::default()
            }
        )
        .is_err()
    );
}

#[test]
fn planar_decimation_keeps_boundary_and_zero_plane_error() {
    let mut m = patch(5);
    for p in &mut m.positions {
        p[2] = 0.;
    }
    let out = decimate(
        &m,
        &DecimateParams {
            target_triangles: 30,
            max_error: Some(0.),
        },
    )
    .expect("planar decimation");
    assert!(out.stats.target_reached, "{:?}", out.stats);
    let area: f64 = out
        .mesh
        .triangles
        .iter()
        .map(|t| {
            let [a, b, c] = t.map(|i| out.mesh.positions[i as usize].map(f64::from));
            0.5 * ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])).abs()
        })
        .sum();
    assert!((area - 1.).abs() < 1e-7);
    for p in &m.positions {
        if p[0] == 0. || p[0] == 1. || p[1] == 0. || p[1] == 1. {
            assert!(out.mesh.positions.contains(p));
        }
    }
}

#[test]
#[ignore = "manual CPU measurements; prints timings without wall-clock assertions"]
fn geometry_processing_measurements() {
    let m = sphere(3, 1.);
    let start = std::time::Instant::now();
    let c = curvature(&m, &CurvatureParams::default()).expect("curvature");
    let mean_error = c
        .values
        .iter()
        .flatten()
        .map(|v| (v.mean - 1.).abs())
        .sum::<f64>()
        / m.positions.len() as f64;
    println!(
        "curvature vertices={} mean_abs_error={mean_error} elapsed_us={}",
        m.positions.len(),
        start.elapsed().as_micros()
    );
    let start = std::time::Instant::now();
    let g = geodesic(
        &m,
        &GeodesicParams {
            sources: vec![0],
            ..Default::default()
        },
    )
    .expect("geodesic");
    let max_error = m
        .positions
        .iter()
        .zip(&g.distances)
        .map(|(p, d)| (d.expect("reachable") - f64::from(p[0]).clamp(-1., 1.).acos()).abs())
        .fold(0., f64::max);
    println!(
        "geodesic reached={} max_abs_error={max_error} elapsed_us={}",
        g.reached,
        start.elapsed().as_micros()
    );
    let m = sphere(2, 1.);
    let start = std::time::Instant::now();
    let r = uniform_remesh(
        &m,
        &UniformRemeshParams {
            edge_length: 0.23,
            iterations: 6,
            ..Default::default()
        },
    )
    .expect("uniform");
    println!(
        "uniform stats={:?} elapsed_us={}",
        r.stats,
        start.elapsed().as_micros()
    );
    let start = std::time::Instant::now();
    let r = adaptive_remesh(
        &m,
        &AdaptiveRemeshParams {
            min_edge_length: 0.1,
            max_edge_length: 0.4,
            approx_error: 0.01,
            iterations: 5,
            ..Default::default()
        },
    )
    .expect("adaptive");
    println!(
        "adaptive stats={:?} elapsed_us={}",
        r.stats,
        start.elapsed().as_micros()
    );
    let start = std::time::Instant::now();
    let r = decimate(
        &m,
        &DecimateParams {
            target_triangles: 80,
            ..Default::default()
        },
    )
    .expect("decimate");
    println!(
        "decimate stats={:?} elapsed_us={}",
        r.stats,
        start.elapsed().as_micros()
    );
    let mut open = m;
    open.triangles.remove(0);
    open.materials.remove(0);
    let start = std::time::Instant::now();
    let r = fill_holes(&open, &HoleFillParams::default()).expect("hole");
    println!(
        "hole stats={:?} elapsed_us={}",
        r.stats,
        start.elapsed().as_micros()
    );
    for objective in [FairingObjective::Area, FairingObjective::Curvature] {
        let start = std::time::Instant::now();
        let r = fair(
            &patch(8),
            &FairingParams {
                objective,
                ..Default::default()
            },
        )
        .expect("fair");
        println!(
            "fair objective={objective:?} stats={:?} elapsed_us={}",
            r.stats,
            start.elapsed().as_micros()
        );
    }
}

#[test]
fn adaptive_remesh_uses_different_density_on_different_sphere_radii() {
    let mut m = sphere(2, 0.5);
    let mut large = sphere(2, 2.);
    for p in &mut large.positions {
        p[0] += 10.;
    }
    let base = m.positions.len() as u32;
    m.positions.extend(large.positions);
    m.triangles
        .extend(large.triangles.into_iter().map(|t| t.map(|v| v + base)));
    m.materials.extend(large.materials);
    let p = AdaptiveRemeshParams {
        min_edge_length: 0.05,
        max_edge_length: 0.5,
        approx_error: 0.01,
        iterations: 5,
        ..Default::default()
    };
    let out = adaptive_remesh(&m, &p).expect("two curvature scales");
    assert!(mesh_stats(&out.mesh.to_cpu_mesh()).watertight);
    let mut edges = std::collections::BTreeSet::new();
    for t in &out.mesh.triangles {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            edges.insert((a.min(b), a.max(b)));
        }
    }
    let (mut sum, mut count) = ([0.; 2], [0usize; 2]);
    for (a, b) in edges {
        let (a, b) = (out.mesh.positions[a as usize], out.mesh.positions[b as usize]);
        let component = usize::from(a[0] > 5.);
        sum[component] += a
            .iter()
            .zip(b)
            .map(|(&a, b)| (f64::from(a) - f64::from(b)).powi(2))
            .sum::<f64>()
            .sqrt();
        count[component] += 1;
    }
    let small = sum[0] / count[0] as f64;
    let large = sum[1] / count[1] as f64;
    assert!(
        large > 1.5 * small && large < 2.5 * small,
        "small={small}, large={large}"
    );
    assert_eq!(out, adaptive_remesh(&m, &p).expect("repeat"));
}

#[test]
fn gaussian_curvature_stays_zero_on_a_finely_triangulated_plane() {
    let mut m = patch(64);
    for p in &mut m.positions {
        p[2] = 0.;
    }
    let out = curvature(&m, &CurvatureParams::default()).expect("fine plane");
    for c in out.values.iter().flatten() {
        assert!(c.gaussian.abs() < 1e-8, "{c:?}");
    }
}

#[test]
fn fairing_retains_original_split_corner_indices_and_uvs() {
    let source = sphere(1, 1.);
    let mut m = EditMesh::default();
    m.positions.push(source.positions[0]);
    m.uvs.push([0., 0.]);
    for t in source.triangles {
        let mut out = [0; 3];
        for (k, v) in t.into_iter().enumerate() {
            out[k] = if v == 0 {
                0
            } else {
                let id = m.positions.len() as u32;
                m.positions.push(source.positions[v as usize]);
                m.uvs.push([0., 0.]);
                id
            };
        }
        m.triangles.push(out);
        m.materials.push(0);
    }
    let params = FairingParams {
        locked_vertices: (0..m.positions.len() as u32).collect(),
        ..Default::default()
    };
    let out = fair(&m, &params).expect("welded geometry, preserved indexing");
    assert_eq!(out.mesh, m);
    assert_eq!(out.stats.vertices, m.positions.len());
}

#[test]
fn liepa_refinement_inserts_patch_vertices_and_keeps_the_existing_surface_fixed() {
    let n = 16u32;
    let mut m = EditMesh::default();
    for z in [0., 1.] {
        for i in 0..n {
            let (s, c) = regia_core::math::det::sin_cos(std::f32::consts::TAU * i as f32 / n as f32);
            m.positions.push([c, s, z]);
        }
    }
    m.positions.push([0., 0., 0.]);
    let center = 2 * n;
    for i in 0..n {
        let j = (i + 1) % n;
        m.triangles
            .extend([[i, j, n + j], [i, n + j, n + i], [center, j, i]]);
    }
    m.materials = vec![0; m.triangles.len()];
    let simple = fill_holes(
        &m,
        &HoleFillParams {
            refine: false,
            ..Default::default()
        },
    )
    .expect("triangulate");
    assert_eq!(simple.mesh.positions, m.positions);
    let out = fill_holes(&m, &HoleFillParams::default()).expect("refine and fair");
    assert!(out.stats.splits > 0, "{:?}", out.stats);
    assert!(out.mesh.positions.len() > m.positions.len());
    assert_eq!(&out.mesh.positions[..m.positions.len()], m.positions.as_slice());
    assert!(mesh_stats(&out.mesh.to_cpu_mesh()).watertight);
    assert_eq!(out, fill_holes(&m, &HoleFillParams::default()).expect("repeat"));
}

#[test]
fn coincident_uv_corners_do_not_turn_valid_geometry_into_nonmanifold_input() {
    let mesh = regia_gen::rounded_box(&regia_gen::Frame::xyz(), [1., 1., 1.], 0., 1, 1.).expect("box");
    let m = EditMesh::from_cpu_mesh(&mesh, 0).expect("editable");
    assert!(
        uniform_remesh(
            &m,
            &UniformRemeshParams {
                edge_length: 1.,
                ..Default::default()
            }
        )
        .is_ok()
    );
    assert!(
        decimate(
            &m,
            &DecimateParams {
                target_triangles: 4,
                ..Default::default()
            }
        )
        .is_ok()
    );
}
