// SPDX-License-Identifier: MPL-2.0
//! Acceptance and common-metric A/B controls for collision-aware decomposition.
use regia_core::math::Vec3;
use regia_core::mesh_query::TriMesh;
use regia_physics::convex_decomposition::collision_aware::{Params, decompose, measure_concavity};
use regia_physics::convex_decomposition::{DecompositionParams, decompose as legacy};

fn box_parts(min: Vec3, max: Vec3, positions: &mut Vec<Vec3>, triangles: &mut Vec<[u32; 3]>) {
    let base = positions.len() as u32;
    for z in [min.z, max.z] {
        for y in [min.y, max.y] {
            for x in [min.x, max.x] {
                positions.push(Vec3::new(x, y, z));
            }
        }
    }
    // Corner k has x = bit 0, y = bit 1, z = bit 2; faces counter-clockwise from outside.
    let faces = [
        [0, 2, 3, 1], // -z
        [4, 5, 7, 6], // +z
        [0, 1, 5, 4], // -y
        [2, 6, 7, 3], // +y
        [0, 4, 6, 2], // -x
        [1, 3, 7, 5], // +x
    ];
    for [a, b, c, d] in faces {
        triangles.push([base + a, base + b, base + c]);
        triangles.push([base + a, base + c, base + d]);
    }
}

fn box_mesh(min: Vec3, max: Vec3) -> TriMesh {
    let (mut positions, mut triangles) = (Vec::new(), Vec::new());
    box_parts(min, max, &mut positions, &mut triangles);
    TriMesh::new(positions, triangles).expect("box")
}

/// The signed volume of a closed mesh (positive when its triangles face outward).
fn signed_volume(mesh: &TriMesh) -> f64 {
    let p = mesh.positions();
    mesh.triangles()
        .iter()
        .map(|&[a, b, c]| {
            let (a, b, c) = (
                p[a as usize].as_dvec3(),
                p[b as usize].as_dvec3(),
                p[c as usize].as_dvec3(),
            );
            a.dot(b.cross(c)) / 6.0
        })
        .sum()
}

/// An L-shaped prism: the outline (0,0) (2,0) (2,1) (1,1) (1,2) (0,2) extruded from z = 0 to 1
/// (volume 3).
fn l_shape() -> TriMesh {
    let outline = [
        [0.0, 0.0],
        [2.0, 0.0],
        [2.0, 1.0],
        [1.0, 1.0],
        [1.0, 2.0],
        [0.0, 2.0],
    ];
    let n = outline.len() as u32;
    let mut positions = Vec::new();
    for z in [0.0, 1.0] {
        for [x, y] in outline {
            positions.push(Vec3::new(x, y, z));
        }
    }
    let mut triangles = Vec::new();
    // A fan from (0,0) covers the L (it sees every corner).
    for i in 1..n - 1 {
        triangles.push([n, n + i, n + i + 1]); // top, counter-clockwise from +z
        triangles.push([0, i + 1, i]); // bottom, reversed
    }
    for i in 0..n {
        let j = (i + 1) % n;
        triangles.push([i, j, n + j]);
        triangles.push([i, n + j, n + i]);
    }
    let mesh = TriMesh::new(positions, triangles).expect("L");
    assert!((signed_volume(&mesh) - 3.0).abs() < 1e-6);
    mesh
}

fn torus(major_segments: u32, minor_segments: u32) -> TriMesh {
    let (major, minor) = (2.0f32, 0.6f32);
    let mut positions = Vec::new();
    for i in 0..major_segments {
        let u = std::f32::consts::TAU * i as f32 / major_segments as f32;
        for j in 0..minor_segments {
            let v = std::f32::consts::TAU * j as f32 / minor_segments as f32;
            let ring = major + minor * v.cos();
            positions.push(Vec3::new(ring * u.cos(), minor * v.sin(), ring * u.sin()));
        }
    }
    let at = |i: u32, j: u32| (i % major_segments) * minor_segments + j % minor_segments;
    let mut triangles = Vec::new();
    for i in 0..major_segments {
        for j in 0..minor_segments {
            triangles.push([at(i, j), at(i, j + 1), at(i + 1, j + 1)]);
            triangles.push([at(i, j), at(i + 1, j + 1), at(i + 1, j)]);
        }
    }
    let mut mesh = TriMesh::new(positions, triangles).expect("torus");
    if signed_volume(&mesh) < 0.0 {
        mesh.flip();
    }
    mesh
}

fn bowl() -> TriMesh {
    // Five closed slabs form an open-top vessel, joined without internal faces below.
    let mut p = Vec::new();
    let mut t = Vec::new();
    let outline = [[-2., -2.], [2., -2.], [2., 2.], [-2., 2.]];
    for (z, scale) in [(0., 1.), (2., 1.), (2., 0.75), (0.5, 0.75)] {
        for [x, y] in outline {
            p.push(Vec3::new(x * scale, y * scale, z));
        }
    }
    for ring in 0..3u32 {
        for i in 0..4u32 {
            let j = (i + 1) % 4;
            let [a, b, c, d] = [4 * ring + i, 4 * ring + j, 4 * (ring + 1) + j, 4 * (ring + 1) + i];
            t.extend([[a, b, c], [a, c, d]]);
        }
    }
    t.extend([[0, 2, 1], [0, 3, 2], [12, 13, 14], [12, 14, 15]]);
    TriMesh::new(p, t).expect("bowl")
}

fn options() -> Params {
    Params {
        threshold: 0.04,
        resolution: 384,
        max_hulls: 32,
        mcts_iterations: 24,
        ..Params::default()
    }
}

#[test]
fn known_shapes_meet_sampled_concavity_and_repeat_exactly() {
    for (name, mesh, max) in [
        ("L", l_shape(), 4),
        ("torus", torus(24, 12), 24),
        ("bowl", bowl(), 16),
    ] {
        let params = options();
        let a = decompose(&mesh, &params).expect(name);
        let b = decompose(&mesh, &params).expect(name);
        assert_eq!(a, b, "{name} fixed-seed output");
        assert!(
            a.hulls.len() > 1 && a.hulls.len() <= max,
            "{name}: {}",
            a.hulls.len()
        );
        assert!(a.stats.threshold_met, "{name}: {:?}", a.stats);
        assert!(a.stats.max_concavity <= params.threshold, "{name}: {:?}", a.stats);
        assert!(a.hulls.iter().all(|h| h.volume() > 0.0));
        assert_eq!(a.hulls.len() as u32, 1 + a.stats.cuts - a.stats.merges);
        println!("accept {name}: {:?}", a.stats);
    }
}

#[test]
fn a_hull_limit_reports_unmet_quality() {
    let out = decompose(
        &torus(24, 12),
        &Params {
            max_hulls: 1,
            ..options()
        },
    )
    .expect("limited");
    assert_eq!(out.hulls.len(), 1);
    assert!(!out.stats.threshold_met);
}

#[test]
fn convex_mesh_and_invalid_input() {
    let out = decompose(&box_mesh(Vec3::ZERO, Vec3::ONE), &options()).expect("box");
    assert_eq!(out.hulls.len(), 1);
    assert!(out.stats.max_concavity < 1e-5);
    assert!(decompose(&TriMesh::default(), &options()).is_err());
    assert!(
        decompose(
            &l_shape(),
            &Params {
                resolution: 0,
                ..options()
            }
        )
        .is_err()
    );
    let open = TriMesh::new(vec![Vec3::ZERO, Vec3::X, Vec3::Y], vec![[0, 1, 2]]).expect("open");
    assert!(decompose(&open, &options()).is_err());
}

#[test]
fn ab_same_distance_metric() {
    for (name, mesh) in [("L", l_shape()), ("torus", torus(24, 12)), ("bowl", bowl())] {
        let p = options();
        let new = decompose(&mesh, &p).expect(name);
        let old = legacy(
            &mesh,
            &DecompositionParams {
                max_hulls: p.max_hulls,
                resolution: 64,
                max_hull_vertices: 0,
                ..Default::default()
            },
        )
        .expect(name);
        let a = measure_concavity(&mesh, &new.hulls, p.resolution, p.seed).expect("measure new");
        let b = measure_concavity(&mesh, &old, p.resolution, p.seed).expect("measure old");
        println!(
            "AB {name}: legacy_hulls={} legacy_error={b:.8} collision_hulls={} collision_error={a:.8}",
            old.len(),
            new.hulls.len()
        );
        assert!(a.is_finite() && b.is_finite());
    }
}

#[test]
fn transformed_inverted_and_unused_vertices_do_not_change_quality() {
    let mesh = l_shape();
    let base = decompose(&mesh, &options()).expect("L");
    let mut translated = mesh
        .positions()
        .iter()
        .map(|p| *p * 8.0 + Vec3::new(32.0, -16.0, 64.0))
        .collect::<Vec<_>>();
    translated.insert(0, Vec3::splat(-1e30));
    translated.push(Vec3::splat(10000.0));
    let inverted = mesh
        .triangles()
        .iter()
        .map(|&[a, b, c]| [a + 1, c + 1, b + 1])
        .collect();
    let moved = TriMesh::new(translated, inverted).expect("moved");
    let out = decompose(&moved, &options()).expect("transformed");
    assert!(out.stats.threshold_met);
    assert_eq!(out.hulls.len(), base.hulls.len());
    assert!((out.stats.max_concavity - base.stats.max_concavity).abs() < 1e-5);
    assert!(out.hulls.iter().flat_map(|h| &h.vertices).all(|v| v.x < 100.0));
}

#[test]
fn every_parameter_range_is_checked_before_geometry() {
    for (p, field) in [
        (
            Params {
                threshold: f32::NAN,
                ..options()
            },
            "threshold",
        ),
        (
            Params {
                threshold: 0.0,
                ..options()
            },
            "threshold",
        ),
        (
            Params {
                max_hulls: 0,
                ..options()
            },
            "max_hulls",
        ),
        (
            Params {
                max_hulls: 65,
                ..options()
            },
            "max_hulls",
        ),
        (
            Params {
                resolution: 31,
                ..options()
            },
            "resolution",
        ),
        (
            Params {
                resolution: 16385,
                ..options()
            },
            "resolution",
        ),
        (
            Params {
                mcts_iterations: 0,
                ..options()
            },
            "mcts_iterations",
        ),
        (
            Params {
                mcts_iterations: 513,
                ..options()
            },
            "mcts_iterations",
        ),
        (
            Params {
                mcts_nodes: 0,
                ..options()
            },
            "mcts_nodes",
        ),
        (
            Params {
                mcts_nodes: 17,
                ..options()
            },
            "mcts_nodes",
        ),
        (
            Params {
                mcts_depth: 0,
                ..options()
            },
            "mcts_depth",
        ),
        (
            Params {
                mcts_depth: 7,
                ..options()
            },
            "mcts_depth",
        ),
        (
            Params {
                max_depth: 0,
                ..options()
            },
            "max_depth",
        ),
        (
            Params {
                max_depth: 17,
                ..options()
            },
            "max_depth",
        ),
    ] {
        assert_eq!(
            p.validate(),
            Err(regia_physics::convex_decomposition::collision_aware::Error::BadParams(field))
        );
        assert_eq!(
            decompose(&TriMesh::default(), &p).expect_err(field).code(),
            "bad_params"
        );
    }
    assert!(
        Params {
            threshold: 1.0,
            max_hulls: 64,
            resolution: 16384,
            mcts_iterations: 512,
            mcts_nodes: 16,
            mcts_depth: 6,
            max_depth: 16,
            ..options()
        }
        .validate()
        .is_ok()
    );
}

#[test]
fn oblique_torus_and_merge_quality() {
    let mesh = torus(24, 12);
    let rotation = regia_core::math::Quat::from_euler(regia_core::math::EulerRot::XYZ, 0.3, 0.5, 0.7);
    let mesh = TriMesh::new(
        mesh.positions().iter().map(|p| rotation * *p).collect(),
        mesh.triangles().to_vec(),
    )
    .expect("rotate");
    for merge in [false, true] {
        let out = decompose(&mesh, &Params { merge, ..options() }).expect("oblique torus");
        assert!(out.stats.threshold_met, "{merge}: {:?}", out.stats);
        assert!(out.hulls.len() <= 24);
    }
}

#[test]
fn surface_distance_detects_a_notch_beyond_the_volume_radius() {
    let mesh = l_shape();
    let p = Params {
        max_hulls: 1,
        ..options()
    };
    let out = decompose(&mesh, &p).expect("single hull");
    let radius = (0.3 * (3.0_f64 * (3.5 - 3.0) / 8.0 / (4.0 * std::f64::consts::PI)).cbrt()) as f32;
    assert!(
        out.stats.max_concavity > radius * 1.5,
        "surface term must dominate: {:?}",
        out.stats
    );
    assert!(out.stats.max_concavity <= 0.26);
    assert!(!out.stats.threshold_met);
}

#[test]
fn ab_metric_ignores_internal_and_overlapping_hull_faces() {
    use regia_physics::convex_decomposition::convex_hull_of_points;
    let source = box_mesh(Vec3::ZERO, Vec3::new(2.0, 1.0, 1.0));
    for (left_end, right_start) in [(1.0, 1.0), (1.25, 0.75)] {
        let a = box_mesh(Vec3::ZERO, Vec3::new(left_end, 1.0, 1.0));
        let b = box_mesh(Vec3::new(right_start, 0.0, 0.0), Vec3::new(2.0, 1.0, 1.0));
        let hulls = [
            convex_hull_of_points(a.positions(), 0).expect("a"),
            convex_hull_of_points(b.positions(), 0).expect("b"),
        ];
        let error = measure_concavity(&source, &hulls, 384, 1234).expect("boundary distance");
        assert!(
            error < 1e-4,
            "internal interfaces must not count as shape error: {error}"
        );
    }
    let h = convex_hull_of_points(source.positions(), 0).expect("hull");
    assert!(measure_concavity(&source, &[h.clone(), h], 384, 1234).expect("duplicate exterior") < 1e-4);
}

#[test]
fn merge_removes_cut_interfaces_and_preserves_original_quality() {
    let mesh = bowl();
    let separate = decompose(
        &mesh,
        &Params {
            merge: false,
            ..options()
        },
    )
    .expect("unmerged bowl");
    let merged = decompose(&mesh, &options()).expect("merged bowl");
    assert!(separate.stats.threshold_met && merged.stats.threshold_met);
    assert!(
        merged.stats.merges > 0,
        "merge must recover parts separated by cuts: {:?}",
        merged.stats
    );
    assert!(merged.hulls.len() < separate.hulls.len());
    assert!(
        measure_concavity(&mesh, &merged.hulls, 384, 1234).expect("original surface distance")
            <= options().threshold + 1e-4
    );
}

#[test]
fn ab_metric_ignores_multi_hull_t_junction_seams() {
    use regia_physics::convex_decomposition::convex_hull_of_points;
    let source = box_mesh(Vec3::ZERO, Vec3::new(2.0, 1.0, 1.0));
    for seam_jitter in [0.0_f32, 3e-8, -3e-8] {
        let left = box_mesh(Vec3::ZERO, Vec3::new(1.0, 1.0, 1.0));
        let right_bot = box_mesh(Vec3::new(1.0 + seam_jitter, 0.0, 0.0), Vec3::new(2.0, 1.0, 0.5));
        let right_top = box_mesh(
            Vec3::new(1.0 + seam_jitter, 0.0, 0.5 - seam_jitter),
            Vec3::new(2.0, 1.0, 1.0),
        );
        let hulls = [
            convex_hull_of_points(left.positions(), 0).expect("left"),
            convex_hull_of_points(right_bot.positions(), 0).expect("right_bot"),
            convex_hull_of_points(right_top.positions(), 0).expect("right_top"),
        ];
        let error = measure_concavity(&source, &hulls, 384, 1234).expect("t-junction distance");
        assert!(
            error < 1e-4,
            "multi-hull T-junction seam (jitter={seam_jitter}) must not leak interior slivers: {error}"
        );
    }
}

#[test]
fn torus_exterior_union_distance_respects_threshold() {
    let mesh = torus(24, 12);
    let p = options();
    let out = decompose(&mesh, &p).expect("torus");
    assert!(out.stats.threshold_met, "{:?}", out.stats);
    let exterior = measure_concavity(&mesh, &out.hulls, p.resolution, p.seed).expect("torus exterior");
    assert!(
        exterior <= p.threshold + 1e-4,
        "torus hull union exterior error must meet threshold: {exterior} ({:?})",
        out.stats
    );
}
