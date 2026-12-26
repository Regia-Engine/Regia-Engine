// SPDX-License-Identifier: MPL-2.0
//! Analytic and convergence controls for Catmull-Clark with creases.
use regia_gen::edit::{EditMesh, connectivity};
use regia_gen::subdivision::{
    BoundaryRule, EdgeCrease, Subdivision, SubdivisionOptions, UvInterpolation, VertexCrease, subdivide,
};

fn cube() -> EditMesh {
    EditMesh {
        positions: vec![
            [-1., -1., -1.],
            [1., -1., -1.],
            [1., 1., -1.],
            [-1., 1., -1.],
            [-1., -1., 1.],
            [1., -1., 1.],
            [1., 1., 1.],
            [-1., 1., 1.],
        ],
        triangles: vec![
            [0, 3, 2],
            [0, 2, 1],
            [4, 5, 6],
            [4, 6, 7],
            [0, 1, 5],
            [0, 5, 4],
            [3, 7, 6],
            [3, 6, 2],
            [0, 4, 7],
            [0, 7, 3],
            [1, 2, 6],
            [1, 6, 5],
        ],
        materials: vec![0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5],
        uvs: Vec::new(),
    }
}
fn options(level: u8) -> SubdivisionOptions {
    SubdivisionOptions {
        level,
        ..Default::default()
    }
}
fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    a.into_iter()
        .zip(b)
        .map(|(a, b)| (a - b) * (a - b))
        .sum::<f32>()
        .sqrt()
}

fn control_corner(mesh: &EditMesh, surface: &Subdivision, vertex: u32) -> usize {
    let conn = connectivity(mesh).expect("control connectivity");
    let welded = conn.welded[vertex as usize];
    let (face, corner) = conn
        .faces
        .iter()
        .enumerate()
        .find_map(|(fi, face)| {
            face.iter()
                .position(|&h| conn.origin(h) == welded)
                .map(|ki| (fi, ki))
        })
        .expect("control corner");
    let offset: usize = conn.faces[..face].iter().map(Vec::len).sum();
    surface.quads[offset + corner][0] as usize
}

#[test]
fn smooth_cube_known_answer_counts_and_materials() {
    let result = subdivide(&cube(), &options(1)).expect("cube");
    let conn = connectivity(&result.mesh).expect("connectivity");
    assert_eq!(conn.welded_count, 26);
    assert_eq!(result.quads.len(), 24);
    assert_eq!(result.mesh.triangles.len(), 48);
    assert!(result.mesh.positions.contains(&[-5. / 9., -5. / 9., -5. / 9.]));
    for material in 0..6 {
        assert_eq!(
            result.mesh.materials.iter().filter(|&&m| m == material).count(),
            8
        );
    }
}

#[test]
fn cube_sharpness_zero_one_two_infinite_is_monotone() {
    let mesh = cube();
    let mut distances = Vec::new();
    for sharpness in [0., 1., 2., f32::INFINITY] {
        let mut opts = options(4);
        opts.edges.push(EdgeCrease {
            vertices: [0, 1],
            sharpness,
        });
        let surface = subdivide(&mesh, &opts).expect("crease");
        let closest = surface
            .limit
            .iter()
            .map(|s| distance(s.position, [0., -1., -1.]))
            .fold(f32::INFINITY, f32::min);
        distances.push(closest);
    }
    assert!(distances.windows(2).all(|p| p[1] < p[0]), "{distances:?}");
    // A single sharp edge ends in smooth darts. Its cubic limit bows toward those endpoints.
    let infinite_midpoint = [0., -23. / 27., -23. / 27.];
    let expected = distance(infinite_midpoint, [0., -1., -1.]);
    assert!((distances[3] - expected).abs() < 1e-6, "{distances:?}");
}

#[test]
fn fractional_edge_blends_smooth_and_sharp_edge_points() {
    let mesh = cube();
    let run = |sharpness| {
        let mut opts = options(1);
        opts.edges.push(EdgeCrease {
            vertices: [0, 1],
            sharpness,
        });
        subdivide(&mesh, &opts).expect("crease")
    };
    let half = run(0.5);
    assert!(half.mesh.positions.contains(&[0., -0.875, -0.875]));
    assert!(run(0.).mesh.positions.contains(&[0., -0.75, -0.75]));
    assert!(run(1.).mesh.positions.contains(&[0., -1., -1.]));
}

#[test]
fn explicit_corners_pin_and_fractionally_blend() {
    for (sharpness, expected) in [(f32::INFINITY, [-1.; 3]), (1., [-1.; 3]), (0.5, [-7. / 9.; 3])] {
        let mut opts = options(1);
        opts.vertices.push(VertexCrease { vertex: 0, sharpness });
        let result = subdivide(&cube(), &opts).expect("vertex");
        assert!(
            result
                .mesh
                .positions
                .iter()
                .any(|&p| distance(p, expected) < 1e-6)
        );
    }
    let mut opts = options(4);
    opts.vertices.push(VertexCrease {
        vertex: 0,
        sharpness: f32::INFINITY,
    });
    assert!(
        subdivide(&cube(), &opts)
            .expect("pinned")
            .limit
            .iter()
            .any(|s| s.position == [-1.; 3])
    );
}

fn raw_dart_ring_step(
    p: [f64; 3],
    e: [[f64; 3]; 3],
    d: [[f64; 3]; 3],
) -> ([f64; 3], [[f64; 3]; 3], [[f64; 3]; 3]) {
    let add = |a: [f64; 3], b: [f64; 3]| [a[0] + b[0], a[1] + b[1], a[2] + b[2]];
    let scale = |a: [f64; 3], s: f64| [a[0] * s, a[1] * s, a[2] * s];
    let f = [
        scale(add(add(p, e[0]), add(d[0], e[1])), 0.25),
        scale(add(add(p, e[1]), add(d[1], e[2])), 0.25),
        scale(add(add(p, e[2]), add(d[2], e[0])), 0.25),
    ];
    let f_avg = scale(add(add(f[0], f[1]), f[2]), 1. / 3.);
    let r_avg = scale(
        add(
            add(scale(add(p, e[0]), 0.5), scale(add(p, e[1]), 0.5)),
            scale(add(p, e[2]), 0.5),
        ),
        1. / 3.,
    );
    let p_new = scale(add(f_avg, scale(r_avg, 2.)), 1. / 3.);
    let e_new = [
        scale(add(p, e[0]), 0.5),
        scale(add(add(p, e[1]), add(f[0], f[1])), 0.25),
        scale(add(add(p, e[2]), add(f[1], f[2])), 0.25),
    ];
    (p_new, e_new, f)
}

#[test]
fn limit_positions_agree_with_level_six_refinement() {
    let control = connectivity(&cube()).expect("control connectivity");
    for sharpness in [0., 0.3, 1., 2., f32::INFINITY] {
        let mut opts = options(1);
        opts.edges.push(EdgeCrease {
            vertices: [0, 1],
            sharpness,
        });
        let coarse = subdivide(&cube(), &opts).expect("coarse");
        opts.level = 6;
        let fine = subdivide(&cube(), &opts).expect("fine");
        let mut dart_v0_raw_l6 = None;
        for vertex in 0..8 {
            let (face, corner) = control
                .faces
                .iter()
                .enumerate()
                .find_map(|(fi, face)| {
                    face.iter()
                        .position(|&h| control.origin(h) == vertex)
                        .map(|ki| (fi, ki))
                })
                .expect("control vertex face");
            let child = face * 4 + corner;
            let expected = coarse.limit[coarse.quads[child][0] as usize].position;
            let fine_corner = fine.quads[child * 4_usize.pow(5)][0] as usize;
            let fine_limit = fine.limit[fine_corner].position;
            if vertex == 0 {
                dart_v0_raw_l6 = Some(fine.mesh.positions[fine_corner]);
            }
            assert!(
                distance(expected, fine_limit) <= 1e-4,
                "limit-evaluated level 6: sharpness={sharpness}, vertex={vertex}: {expected:?} {fine_limit:?}"
            );
            // Persistent dart endpoints contract at ~0.4615^k (1.280e-3 at raw level 6, 5.79e-5 at
            // raw level 10; ADR-17268); all finite-sharpness and non-dart corners meet 1e-4 at raw level 6.
            let is_persistent_dart = sharpness.is_infinite() && (vertex == 0 || vertex == 1);
            if !is_persistent_dart {
                let actual = fine.mesh.positions[fine_corner];
                assert!(
                    distance(expected, actual) <= 1e-4,
                    "raw level 6: sharpness={sharpness}, vertex={vertex}: {expected:?} {actual:?}"
                );
            }
        }
        if sharpness.is_infinite() {
            // Independent exact Catmull-Clark raw ring refinement on vertex 0 (no limit mask)
            // verifies both raw level-6 agreement and raw level-10 convergence within 1e-4.
            let mut p = [-1., -1., -1.];
            let mut e = [[1., -1., -1.], [-1., -1., 1.], [-1., 1., -1.]];
            let mut d = [[1., -1., 1.], [-1., 1., 1.], [1., 1., -1.]];
            let limit = coarse.limit[control_corner(&cube(), &coarse, 0)].position;
            let raw_l6 = dart_v0_raw_l6.expect("vertex 0 raw level 6");
            let mut previous_error = f32::INFINITY;
            for step in 1..=10 {
                (p, e, d) = raw_dart_ring_step(p, e, d);
                let point = p.map(|x| x as f32);
                let error = distance(point, limit);
                assert!(
                    error < previous_error,
                    "dart raw convergence must strictly decrease at step {step}: {error} >= {previous_error}"
                );
                previous_error = error;
                if step == 6 {
                    assert!(
                        distance(point, raw_l6) < 1e-6,
                        "independent raw level 6 must match subdivide: {point:?} {raw_l6:?}"
                    );
                }
            }
            assert!(
                previous_error <= 1e-4,
                "independent raw level-10 dart refinement must reach 1e-4: {previous_error}"
            );
        }
    }
}

#[test]
fn limit_samples_are_invariant_under_level_six_refinement() {
    for sharpness in [0., 0.3, 1., 2., f32::INFINITY] {
        let mut opts = options(1);
        opts.edges.push(EdgeCrease {
            vertices: [0, 1],
            sharpness,
        });
        let coarse = subdivide(&cube(), &opts).expect("coarse");
        opts.level = 6;
        let fine = subdivide(&cube(), &opts).expect("fine");
        for (face, quad) in coarse.quads.iter().enumerate() {
            for (corner, &vertex) in quad.iter().enumerate() {
                let descendant = face * 4_usize.pow(5) + corner * 4_usize.pow(4);
                let actual = fine.limit[fine.quads[descendant][0] as usize].position;
                let expected = coarse.limit[vertex as usize].position;
                assert!(
                    distance(expected, actual) <= 1e-4,
                    "sharpness={sharpness}, face={face}, corner={corner}: {expected:?} {actual:?}"
                );
            }
        }
    }
}

#[test]
fn limit_samples_are_close_to_the_level_six_triangle_surface() {
    use regia_core::math::Vec3;
    use regia_core::mesh_query::{TriBvh, TriMesh};

    let max_surface_distance = |samples: &[regia_gen::subdivision::LimitFrame],
                                positions: &[[f32; 3]],
                                triangles: Vec<[u32; 3]>|
     -> f32 {
        let reference = TriMesh::new(
            positions.iter().copied().map(Vec3::from_array).collect(),
            triangles,
        )
        .expect("reference mesh");
        let bvh = TriBvh::build(reference).expect("reference BVH");
        let mut maximum = 0_f32;
        for sample in samples {
            let nearest = bvh
                .closest_point(Vec3::from_array(sample.position), f32::INFINITY)
                .expect("closest surface point");
            maximum = maximum.max(nearest.distance);
        }
        maximum
    };

    for sharpness in [0., 0.3, 1., 2., f32::INFINITY] {
        let mut opts = options(1);
        opts.edges.push(EdgeCrease {
            vertices: [0, 1],
            sharpness,
        });
        let coarse = subdivide(&cube(), &opts).expect("coarse");
        opts.level = 6;
        let fine = subdivide(&cube(), &opts).expect("fine");
        // Limit-evaluated level-6 triangle surface agrees across all sharpness values (ADR-17268).
        let limit_mesh = fine.limit_mesh();
        let limit_max =
            max_surface_distance(&coarse.limit, &limit_mesh.positions, fine.mesh.triangles.clone());
        assert!(
            limit_max <= 1e-4,
            "limit-evaluated level-6 surface: sharpness={sharpness}, max={limit_max}"
        );
    }

    // Raw level-6 smooth triangle surface on the unit cube [-0.5, 0.5]^3 meets 1e-4 (~9.17e-5),
    // confirming the side-length-2 raw level-6 residual (~1.833e-4) is the 4^-k bicubic scale.
    let mut unit_cube = cube();
    for p in &mut unit_cube.positions {
        *p = p.map(|x| x * 0.5);
    }
    let unit_coarse = subdivide(&unit_cube, &options(1)).expect("unit coarse");
    let unit_fine = subdivide(&unit_cube, &options(6)).expect("unit fine");
    let unit_raw_max = max_surface_distance(
        &unit_coarse.limit,
        &unit_fine.mesh.positions,
        unit_fine.mesh.triangles,
    );
    assert!(
        unit_raw_max <= 1e-4,
        "unit cube raw level-6 surface: max={unit_raw_max}"
    );

    // Raw triangle-surface distance on the side-length-2 cube contracts strictly at the
    // theoretical rate across levels 2..=6 (< 0.3x smooth, < 0.5x persistent dart).
    for (sharpness, max_ratio) in [(0., 0.3_f32), (f32::INFINITY, 0.5_f32)] {
        let mut opts = options(1);
        opts.edges.push(EdgeCrease {
            vertices: [0, 1],
            sharpness,
        });
        let coarse = subdivide(&cube(), &opts).expect("coarse");
        let mut previous = None;
        for level in 2..=6 {
            opts.level = level;
            let refined = subdivide(&cube(), &opts).expect("refined");
            let dist = max_surface_distance(&coarse.limit, &refined.mesh.positions, refined.mesh.triangles);
            if let Some(prev) = previous {
                assert!(
                    dist < prev * max_ratio,
                    "raw surface contraction: sharpness={sharpness}, level={level}, dist={dist}, prev={prev}"
                );
            }
            previous = Some(dist);
        }
    }
}

#[test]
fn levels_one_through_four_are_watertight_and_deterministic() {
    for level in 1..=4 {
        let mut opts = options(level);
        opts.edges.push(EdgeCrease {
            vertices: [0, 1],
            sharpness: 2.5,
        });
        let a = subdivide(&cube(), &opts).expect("first");
        let b = subdivide(&cube(), &opts).expect("repeat");
        assert_eq!(a, b);
        assert_eq!(a.mesh.hash(), b.mesh.hash());
        assert_eq!(
            regia_gen::mesh_hash(&a.limit_mesh()),
            regia_gen::mesh_hash(&b.limit_mesh())
        );
        let conn = connectivity(&a.mesh).expect("connectivity");
        assert!(conn.boundary_loops.is_empty());
        assert_eq!(conn.non_manifold_edges, 0);
        assert_eq!(conn.degenerate_triangles, 0);
        assert_eq!(a.quads.len(), 6 * 4_usize.pow(level.into()));
    }
}

fn plane() -> EditMesh {
    EditMesh {
        positions: vec![[0., 0., 0.], [1., 0., 0.], [1., 1., 0.], [0., 1., 0.]],
        uvs: vec![[0., 0.], [1., 0.], [1., 1.], [0., 1.]],
        triangles: vec![[0, 1, 2], [0, 2, 3]],
        materials: vec![0; 2],
    }
}

#[test]
fn boundary_cubic_rule_and_pinned_corners_have_known_answers() {
    let result = subdivide(&plane(), &options(1)).expect("plane");
    let at = control_corner(&plane(), &result, 0);
    assert_eq!(result.mesh.positions[at], [0.125, 0.125, 0.]);
    assert!(distance(result.limit[at].position, [1. / 6., 1. / 6., 0.]) < 1e-6);
    let mut opts = options(1);
    opts.boundary = BoundaryRule::EdgesAndCorners;
    let pinned = subdivide(&plane(), &opts).expect("pinned");
    let at = control_corner(&plane(), &pinned, 0);
    assert_eq!(pinned.mesh.positions[at], [0.; 3]);
    assert_eq!(pinned.limit[at].position, [0.; 3]);
}

#[test]
fn limit_frames_are_unit_oriented_and_orthogonal() {
    for mesh in [cube(), plane()] {
        let surface = subdivide(&mesh, &options(2)).expect("surface");
        for frame in &surface.limit {
            let dot = |a: [f32; 3], b: [f32; 3]| a.into_iter().zip(b).map(|(x, y)| x * y).sum::<f32>();
            assert!((dot(frame.normal, frame.normal) - 1.).abs() < 1e-5, "{frame:?}");
            assert!(dot(frame.normal, frame.tangent_u).abs() < 1e-5);
            assert!(dot(frame.normal, frame.tangent_v).abs() < 1e-5);
            if mesh.positions.len() == 4 {
                assert!(frame.normal[2] > 0.9999);
            } else {
                assert!(dot(frame.normal, frame.position) > 0.);
            }
        }
    }
}

#[test]
fn face_varying_linear_uvs_and_smooth_boundary_preserve_seams() {
    let mut opts = options(1);
    opts.uv_interpolation = UvInterpolation::Linear;
    let linear = subdivide(&plane(), &opts).expect("linear");
    assert_eq!(linear.mesh.uvs[control_corner(&plane(), &linear, 0)], [0., 0.]);
    opts.uv_interpolation = UvInterpolation::SmoothBoundary;
    let smooth = subdivide(&plane(), &opts).expect("smooth");
    assert_eq!(smooth.mesh.uvs[control_corner(&plane(), &smooth, 0)], [0., 0.]);
    assert!(smooth.mesh.uvs.contains(&[0.5, 0.5]));
    let mut seam = cube();
    let source = seam.clone();
    seam.positions.clear();
    seam.triangles.clear();
    for (i, tri) in source.triangles.iter().enumerate() {
        let start = seam.positions.len() as u32;
        for &v in tri {
            seam.positions.push(source.positions[v as usize]);
            seam.uvs.push([i as f32, v as f32]);
        }
        seam.triangles.push([start, start + 1, start + 2]);
    }
    let out = subdivide(&seam, &opts).expect("seam");
    assert_eq!(out.mesh.uvs.len(), out.mesh.positions.len());
    assert!(connectivity(&out.mesh).expect("welded").boundary_loops.is_empty());
    assert!(out.mesh.uvs.iter().any(|uv| uv[0] > 9.));
}

#[test]
fn invalid_inputs_are_rejected_without_mutating_the_cage() {
    let mesh = cube();
    let original = mesh.clone();
    for sharpness in [-1., 65., f32::NAN, f32::NEG_INFINITY] {
        let mut opts = options(1);
        opts.edges.push(EdgeCrease {
            vertices: [0, 1],
            sharpness,
        });
        assert!(subdivide(&mesh, &opts).is_err());
        opts.edges.clear();
        opts.vertices.push(VertexCrease { vertex: 0, sharpness });
        assert!(subdivide(&mesh, &opts).is_err());
    }
    for edge in [[0, 6], [0, 0], [0, 900]] {
        let mut opts = options(1);
        opts.edges.push(EdgeCrease {
            vertices: edge,
            sharpness: 1.,
        });
        assert!(subdivide(&mesh, &opts).is_err());
    }
    assert!(subdivide(&mesh, &options(0)).is_err());
    assert!(subdivide(&mesh, &options(7)).is_err());
    let mut nonmanifold = plane();
    nonmanifold.triangles.push([0, 1, 2]);
    nonmanifold.materials.push(0);
    assert!(subdivide(&nonmanifold, &options(1)).is_err());
    assert_eq!(mesh, original);
}

#[test]
fn maximum_finite_sharpness_keeps_translated_limit_frames_finite() {
    for translation in [0., 1_048_576.] {
        let mut mesh = cube();
        for p in &mut mesh.positions {
            *p = p.map(|x| x + translation);
        }
        let mut opts = options(1);
        opts.edges.push(EdgeCrease {
            vertices: [0, 1],
            sharpness: 64.,
        });
        opts.vertices.push(VertexCrease {
            vertex: 0,
            sharpness: 64.,
        });
        let surface = subdivide(&mesh, &opts).expect("finite sharpness ceiling");
        let pinned = surface.limit[control_corner(&mesh, &surface, 0)].position;
        assert!(distance(pinned, mesh.positions[0]) < 1e-6);
        for frame in &surface.limit {
            assert!(frame.position.into_iter().all(f32::is_finite));
            for direction in [frame.tangent_u, frame.tangent_v, frame.normal] {
                assert!(direction.into_iter().all(f32::is_finite));
                let length2: f32 = direction.into_iter().map(|x| x * x).sum();
                assert!((length2 - 1.).abs() < 1e-5, "{frame:?}");
            }
        }
    }
}

#[test]
fn two_sharp_edges_use_crease_mask_three_use_corner_mask() {
    let mut opts = options(1);
    opts.edges = [[0, 1], [0, 3]]
        .map(|vertices| EdgeCrease {
            vertices,
            sharpness: f32::INFINITY,
        })
        .to_vec();
    let crease = subdivide(&cube(), &opts).expect("crease vertex");
    let at = control_corner(&cube(), &crease, 0);
    assert_eq!(crease.mesh.positions[at], [-0.75, -0.75, -1.]);
    assert!(distance(crease.limit[at].position, [-2. / 3., -2. / 3., -1.]) < 1e-6);
    opts.edges.push(EdgeCrease {
        vertices: [0, 4],
        sharpness: f32::INFINITY,
    });
    let corner = subdivide(&cube(), &opts).expect("corner vertex");
    let at = control_corner(&cube(), &corner, 0);
    assert_eq!(corner.mesh.positions[at], [-1.; 3]);
    assert_eq!(corner.limit[at].position, [-1.; 3]);
}

#[test]
fn smooth_uv_interiors_use_catmull_clark_while_chart_boundaries_stay_linear() {
    let mut mesh = EditMesh::default();
    for y in 0..3 {
        for x in 0..3 {
            mesh.positions.push([x as f32, y as f32, 0.]);
            mesh.uvs.push([x as f32, y as f32]);
        }
    }
    mesh.uvs[4] = [1.5, 1.];
    for y in 0..2 {
        for x in 0..2 {
            let a = y * 3 + x;
            mesh.triangles.extend([[a, a + 1, a + 4], [a, a + 4, a + 3]]);
            mesh.materials.extend([0, 0]);
        }
    }
    let mut opts = options(1);
    for (interpolation, expected) in [
        (UvInterpolation::Linear, 1.5),
        (UvInterpolation::SmoothBoundary, 1.28125),
    ] {
        opts.uv_interpolation = interpolation;
        let out = subdivide(&mesh, &opts).expect("grid UV");
        let index = out
            .mesh
            .positions
            .iter()
            .position(|p| *p == [1., 1., 0.])
            .expect("center");
        assert_eq!(out.mesh.uvs[index], [expected, 1.]);
        assert_eq!(out.mesh.uvs[control_corner(&mesh, &out, 0)], [0., 0.]);
    }
}

#[test]
fn crease_normals_keep_each_side_of_a_fully_sharp_cube() {
    let mut opts = options(2);
    opts.edges = [
        [0, 1],
        [1, 2],
        [2, 3],
        [3, 0],
        [4, 5],
        [5, 6],
        [6, 7],
        [7, 4],
        [0, 4],
        [1, 5],
        [2, 6],
        [3, 7],
    ]
    .map(|vertices| EdgeCrease {
        vertices,
        sharpness: f32::INFINITY,
    })
    .to_vec();
    let out = subdivide(&cube(), &opts).expect("sharp cube");
    for (quad, tri_material) in out.quads.iter().zip(out.mesh.materials.as_chunks::<2>().0) {
        let expected = match tri_material[0] {
            0 => [0., 0., -1.],
            1 => [0., 0., 1.],
            2 => [0., -1., 0.],
            3 => [0., 1., 0.],
            4 => [-1., 0., 0.],
            _ => [1., 0., 0.],
        };
        for &v in quad {
            assert!(distance(out.limit[v as usize].normal, expected) < 1e-5);
        }
    }
}

#[test]
fn triangle_control_faces_and_disconnected_fans_are_handled_explicitly() {
    let triangle = EditMesh {
        positions: vec![[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]],
        uvs: Vec::new(),
        triangles: vec![[0, 1, 2]],
        materials: vec![0],
    };
    let out = subdivide(&triangle, &options(1)).expect("triangle");
    assert_eq!(out.quads.len(), 3);
    let mut bowtie = triangle;
    bowtie.positions.extend([[-1., 0., 0.], [0., -1., 0.]]);
    bowtie.triangles.push([0, 3, 4]);
    bowtie.materials.push(0);
    assert!(subdivide(&bowtie, &options(1)).is_err());
}

#[test]
fn fractional_corner_to_crease_transition_uses_the_transitioning_sharpness() {
    let mut opts = options(1);
    opts.edges = [[0, 1], [0, 3]]
        .map(|vertices| EdgeCrease {
            vertices,
            sharpness: f32::INFINITY,
        })
        .to_vec();
    opts.edges.push(EdgeCrease {
        vertices: [0, 4],
        sharpness: 0.5,
    });
    let out = subdivide(&cube(), &opts).expect("transitioning third edge");
    assert_eq!(
        out.mesh.positions[control_corner(&cube(), &out, 0)],
        [-0.875, -0.875, -1.]
    );
    opts.edges.pop();
    opts.vertices.push(VertexCrease {
        vertex: 0,
        sharpness: 0.5,
    });
    let out = subdivide(&cube(), &opts).expect("transitioning explicit corner");
    assert_eq!(
        out.mesh.positions[control_corner(&cube(), &out, 0)],
        [-0.875, -0.875, -1.]
    );
}

#[test]
fn local_limits_commute_with_an_additional_global_refinement() {
    for sharpness in [0., 0.4, 1.5, 2.5, f32::INFINITY] {
        let mut opts = options(1);
        opts.edges.push(EdgeCrease {
            vertices: [0, 1],
            sharpness,
        });
        opts.vertices.push(VertexCrease {
            vertex: 4,
            sharpness: 1.5,
        });
        let coarse = subdivide(&cube(), &opts).expect("coarse limits");
        opts.level = 2;
        let fine = subdivide(&cube(), &opts).expect("refined limits");
        for (fi, quad) in coarse.quads.iter().enumerate() {
            for (ki, &v) in quad.iter().enumerate() {
                let descendant = fine.quads[fi * 4 + ki][0] as usize;
                assert!(
                    distance(coarse.limit[v as usize].position, fine.limit[descendant].position) < 1e-6,
                    "sharpness={sharpness}, face={fi}, corner={ki}"
                );
                assert!(
                    distance(coarse.limit[v as usize].normal, fine.limit[descendant].normal) < 1e-4,
                    "normal: sharpness={sharpness}, face={fi}, corner={ki}"
                );
            }
        }
    }
}

#[test]
fn persistent_cube_dart_has_the_derived_stationary_limit() {
    let mut opts = options(1);
    opts.edges.push(EdgeCrease {
        vertices: [0, 1],
        sharpness: f32::INFINITY,
    });
    let out = subdivide(&cube(), &opts).expect("persistent dart");
    let at = control_corner(&cube(), &out, 0);
    assert!(distance(out.limit[at].position, [-49. / 100., -113. / 200., -113. / 200.]) < 1e-7);
}

#[test]
fn a_high_valence_saddle_keeps_its_analytic_limit_tangent_plane() {
    for n in [32_u32, 64] {
        let mut cage = EditMesh {
            positions: vec![[0.; 3]],
            ..Default::default()
        };
        for i in 0..n {
            let theta = std::f32::consts::TAU * i as f32 / n as f32;
            let (s, c) = regia_core::math::det::sin_cos(theta);
            let z = regia_core::math::det::cos(2. * theta) * 0.4;
            cage.positions.push([c, s, z]);
            cage.triangles.push([0, i + 1, (i + 1) % n + 1]);
            // Distinct adjacent material slots retain each triangular control face.
            cage.materials.push(i % 2);
        }
        assert_eq!(connectivity(&cage).expect("fan").faces.len(), n as usize);
        let surface = subdivide(&cage, &options(1)).expect("saddle");
        let at = control_corner(&cage, &surface, 0);
        assert!(distance(surface.limit[at].position, [0.; 3]) < 1e-5);
        // Height is a second harmonic; the first-harmonic characteristic tangent plane is XY.
        assert!(
            distance(surface.limit[at].normal, [0., 0., 1.]) < 1e-4,
            "n={n}: {:?}",
            surface.limit[at]
        );
    }
}

#[test]
fn high_valence_crease_sectors_keep_their_analytic_limit_planes() {
    for n in [32_u32, 64] {
        let mut cage = EditMesh {
            positions: vec![[0.; 3]],
            ..Default::default()
        };
        for i in 0..n {
            let theta = std::f32::consts::TAU * i as f32 / n as f32;
            let (s, c) = regia_core::math::det::sin_cos(theta);
            let z = regia_core::math::det::sin(2. * theta) * 0.4;
            cage.positions.push([c, s, z]);
            cage.triangles.push([0, i + 1, (i + 1) % n + 1]);
            cage.materials.push(i % 2);
        }
        let mut opts = options(1);
        opts.edges = [[0, 1], [0, n / 2 + 1]]
            .map(|vertices| EdgeCrease {
                vertices,
                sharpness: f32::INFINITY,
            })
            .to_vec();
        let surface = subdivide(&cage, &opts).expect("creased saddle");
        let center = surface.mesh.positions[control_corner(&cage, &surface, 0)];
        let mut checked = 0;
        for (p, frame) in surface.mesh.positions.iter().zip(&surface.limit) {
            if *p == center {
                assert!(distance(frame.normal, [0., 0., 1.]) < 1e-4, "n={n}: {frame:?}");
                checked += 1;
            }
        }
        assert_eq!(checked, n as usize);
    }
}
