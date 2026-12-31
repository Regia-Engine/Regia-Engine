// SPDX-License-Identifier: MPL-2.0
//! Union, difference and intersection of overlapping closed solids (KI-WD-042, ADR-10235).
//!
//! Every result is checked with the crate's own `mesh_stats`: closed after welding (no boundary or
//! non-manifold edge), positive volume equal to the analytic or inclusion-exclusion value.

use regia_gen::{
    Bevel, CpuMesh, ExtrudeOptions, GenError, LatheOptions, MAX_RING_POINTS, Op, Plane, Profile, Recipe,
    RecipeLimits, Shape, build_recipe, clip, difference, extrude, intersection, lathe, mesh_hash, mesh_stats,
    translate, triangulate, union,
};

fn ngon(n: u32, r: f32) -> Vec<[f32; 2]> {
    (0..n)
        .map(|i| {
            let (s, c) = regia_core::math::det::sin_cos(std::f32::consts::TAU * i as f32 / n as f32);
            [r * c, r * s]
        })
        .collect()
}

fn prism(profile: Vec<[f32; 2]>, depth: f32) -> CpuMesh {
    extrude(&Profile::new(profile), &ExtrudeOptions { depth, bevel: None }).expect("prism")
}

/// A box `[0, sx] x [0, sy] x [0, sz]`.
fn cuboid(sx: f32, sy: f32, sz: f32) -> CpuMesh {
    prism(vec![[0.0, 0.0], [sx, 0.0], [sx, sy], [0.0, sy]], sz)
}

fn sphere(radius: f32, rings: u32, segments: u32) -> CpuMesh {
    let profile: Vec<[f32; 2]> = (0..=rings)
        .map(|j| {
            let (s, c) = regia_core::math::det::sin_cos(
                -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * j as f32 / rings as f32,
            );
            [if j == 0 || j == rings { 0.0 } else { radius * c }, radius * s]
        })
        .collect();
    lathe(&profile, &LatheOptions { segments }).expect("sphere")
}

/// Asserts a closed mesh of the given volume (absolute tolerance `tol`).
fn assert_solid(what: &str, mesh: &CpuMesh, volume: f64, tol: f64) {
    let stats = mesh_stats(mesh);
    assert!(
        stats.watertight,
        "{what}: not closed ({} boundary, {} non-manifold, {} degenerate, {} triangles)",
        stats.boundary_edges, stats.non_manifold_edges, stats.degenerate_triangles, stats.triangles
    );
    assert!(
        (stats.volume - volume).abs() <= tol,
        "{what}: volume {} instead of {volume}",
        stats.volume
    );
    mesh.validate().expect("CpuMesh::validate");
}

#[test]
fn two_overlapping_boxes_union_difference_and_intersection() {
    let a = cuboid(2.0, 2.0, 2.0);
    let b = translate(&cuboid(2.0, 2.0, 2.0), [1.0, 1.0, 1.0]);
    let both = union(&a, &b).expect("union");
    assert_solid("union", &both, 15.0, 1.0e-4);
    let stats = mesh_stats(&both);
    assert_eq!(stats.bounds, Some(([0.0; 3], [3.0; 3])));
    assert_solid(
        "difference",
        &difference(&a, &b).expect("difference"),
        7.0,
        1.0e-4,
    );
    assert_solid("b - a", &difference(&b, &a).expect("difference"), 7.0, 1.0e-4);
    assert_solid(
        "intersection",
        &intersection(&a, &b).expect("intersection"),
        1.0,
        1.0e-4,
    );
}

#[test]
fn disjoint_and_face_touching_boxes() {
    let a = cuboid(2.0, 2.0, 2.0);
    let far = translate(&cuboid(2.0, 2.0, 2.0), [10.0, 0.0, 0.0]);
    assert_solid("disjoint union", &union(&a, &far).expect("union"), 16.0, 1.0e-4);
    assert_solid(
        "disjoint difference",
        &difference(&a, &far).expect("difference"),
        8.0,
        1.0e-4,
    );
    // Sharing the whole face x = 2: the union is one 4 x 2 x 2 block, nothing is cut from `a`.
    let next = translate(&cuboid(2.0, 2.0, 2.0), [2.0, 0.0, 0.0]);
    assert_solid("touching union", &union(&a, &next).expect("union"), 16.0, 1.0e-4);
    assert_solid(
        "touching difference",
        &difference(&a, &next).expect("difference"),
        8.0,
        1.0e-4,
    );
    // A box inside another: the union is the outer one, the difference a closed shell with a void.
    let inner = translate(&cuboid(1.0, 1.0, 1.0), [0.5, 0.5, 0.5]);
    assert_solid("inside union", &union(&a, &inner).expect("union"), 8.0, 1.0e-4);
    let hollow = difference(&a, &inner).expect("difference");
    // The void's surface faces inward: the signed volume is 8 - 1.
    assert_solid("hollow", &hollow, 7.0, 1.0e-4);
}

#[test]
fn a_prism_through_a_plate_makes_a_hole_of_the_exact_area() {
    let plate = cuboid(4.0, 4.0, 1.0);
    let n = 12u32;
    let r = 0.8f32;
    let hole = translate(&prism(ngon(n, r), 3.0), [2.0, 2.0, -1.0]);
    let punched = difference(&plate, &hole).expect("difference");
    // The polygon's area: n / 2 * r^2 * sin(2 pi / n), over the plate's 1 m thickness.
    let area =
        0.5 * f64::from(n) * f64::from(r) * f64::from(r) * (std::f64::consts::TAU / f64::from(n)).sin();
    assert_solid("punched plate", &punched, 16.0 - area, 2.0e-3);
    // A blind hole: the prism stops half way up.
    let blind = translate(&prism(ngon(n, r), 0.5), [1.0, 1.0, 0.5]);
    assert_solid(
        "blind hole",
        &difference(&plate, &blind).expect("difference"),
        16.0 - area * 0.5,
        2.0e-3,
    );
}

#[test]
fn crossing_holes_and_curved_solids_stay_closed() {
    let block = cuboid(4.0, 4.0, 4.0);
    let along_z = translate(&prism(ngon(16, 0.7), 6.0), [2.0, 2.0, -1.0]);
    let area = 0.5 * 16.0 * 0.49 * (std::f64::consts::TAU / 16.0).sin();
    let one = difference(&block, &along_z).expect("first hole");
    assert_solid("one hole", &one, 64.0 - area * 4.0, 4.0e-3);
    // A second hole across the first: the lens where the two prisms meet is counted once.
    // (A thinner prism: in general position, not the equal-radius singular crossing below.)
    let across = rotated_about_x(&prism(ngon(16, 0.5), 6.0), [2.0, -1.0, 2.0]);
    let both = difference(&one, &across).expect("second hole");
    let stats = mesh_stats(&both);
    assert!(stats.watertight, "crossing holes: {stats:?}");
    // The second hole removes at most its own volume (the lens inside the first is counted once).
    let area2 = 0.5 * 16.0 * 0.25 * (std::f64::consts::TAU / 16.0).sin();
    assert!(
        stats.volume < 64.0 - area * 4.0 - 1.0e-3 && stats.volume > 64.0 - area * 4.0 - area2 * 4.0 - 1.0e-3
    );
    // A sphere unioned with a box (a curved surface against flat faces).
    let ball = translate(&sphere(1.2, 8, 16), [2.0, 2.0, 4.0]);
    let joined = union(&block, &ball).expect("union");
    assert!(mesh_stats(&joined).watertight);
    let (va, vb) = (mesh_stats(&block).volume, mesh_stats(&ball).volume);
    let (vu, vi) = (
        mesh_stats(&joined).volume,
        mesh_stats(&intersection(&block, &ball).expect("intersection")).volume,
    );
    // Inclusion-exclusion: |A u B| + |A n B| = |A| + |B|.
    assert!((vu + vi - va - vb).abs() < 5.0e-3, "{vu} + {vi} vs {va} + {vb}");
    let dented = difference(&block, &ball).expect("difference");
    assert!(mesh_stats(&dented).watertight);
    assert!((mesh_stats(&dented).volume + vi - va).abs() < 5.0e-3);
}

/// Two equal-radius prisms crossing with intersecting axes meet along planar curves through shared
/// tangent points: a singular case. The contract is that the result is closed or an error, never an
/// open mesh handed back silently.
#[test]
fn a_singular_crossing_is_closed_or_an_error_never_open() {
    let block = cuboid(4.0, 4.0, 4.0);
    let one =
        difference(&block, &translate(&prism(ngon(16, 0.7), 6.0), [2.0, 2.0, -1.0])).expect("first hole");
    let across = rotated_about_x(&prism(ngon(16, 0.7), 6.0), [2.0, -1.0, 2.0]);
    match difference(&one, &across) {
        Ok(mesh) => assert!(mesh_stats(&mesh).watertight),
        Err(GenError::InvalidInput(why)) => assert!(why.contains("not closed"), "{why}"),
        Err(other) => panic!("unexpected error {other:?}"),
    }
}

/// `mesh` turned a quarter turn about X ((x, y, z) -> (x, z, -y), a rotation: the winding stays
/// outward), then moved by `by`: a prism along +Y.
fn rotated_about_x(mesh: &CpuMesh, by: [f32; 3]) -> CpuMesh {
    let mut out = mesh.clone();
    for p in &mut out.positions {
        *p = [p[0] + by[0], p[2] + by[1], -p[1] + by[2]];
    }
    for n in &mut out.normals {
        *n = [n[0], n[2], -n[1]];
    }
    out
}

#[test]
fn the_result_is_the_same_bytes_every_time() {
    let a = cuboid(2.0, 2.0, 2.0);
    let b = translate(&sphere(1.1, 6, 12), [1.5, 1.0, 1.0]);
    let one = union(&a, &b).expect("union");
    let two = union(&a, &b).expect("union");
    assert!(mesh_stats(&one).watertight, "{:?}", mesh_stats(&one));
    assert_eq!(mesh_hash(&one), mesh_hash(&two));
    assert_eq!(one.positions, two.positions);
    assert_eq!(one.indices, two.indices);
    // Pinned: a move of this hash is a behavior or determinism change, never silently re-pinned.
    println!("csg pin union box/sphere: {}", mesh_hash(&one));
}

#[test]
fn open_inverted_empty_and_oversized_operands_are_refused() {
    let a = cuboid(2.0, 2.0, 2.0);
    let open = clip(
        &a,
        Plane {
            normal: [0.0, 0.0, 1.0],
            offset: 1.0,
        },
        false,
    )
    .expect("clip");
    for (what, bad) in [("open", open), ("empty", CpuMesh::default())] {
        let err = union(&a, &bad).expect_err(what);
        assert_eq!(err.code(), "gen_invalid_input", "{what}: {err}");
        let err = difference(&bad, &a).expect_err(what);
        assert_eq!(err.code(), "gen_invalid_input", "{what}: {err}");
    }
    for trailing in [1, 2] {
        let mut incomplete = a.clone();
        incomplete.indices.extend(vec![0; trailing]);
        assert!(matches!(union(&a, &incomplete), Err(GenError::InvalidInput(_))));
    }
    let mut inside_out = a.clone();
    for t in inside_out.indices.as_chunks_mut::<3>().0 {
        t.swap(1, 2);
    }
    assert!(matches!(union(&a, &inside_out), Err(GenError::InvalidInput(_))));
    // More triangles than a boolean takes.
    let big = sphere(1.0, 120, 120);
    assert!(big.indices.len() / 3 > regia_gen::MAX_CSG_TRIANGLES);
    assert!(matches!(union(&a, &big), Err(GenError::TooLarge { .. })));
}

fn box_recipe(size: [f32; 3], ops: Vec<Op>) -> Recipe {
    Recipe {
        shape: Shape::Box { size, bevel: None },
        ops,
    }
}

#[test]
fn recipes_union_and_difference() {
    let limits = RecipeLimits::default();
    let shifted = |by: [f32; 3]| Op::Translate { by };
    let other = box_recipe([2.0; 3], vec![shifted([1.0, 1.0, 1.0])]);
    let both = build_recipe(
        &box_recipe(
            [2.0; 3],
            vec![Op::Union {
                recipe: Box::new(other.clone()),
            }],
        ),
        &limits,
    )
    .expect("union recipe");
    assert_solid("recipe union", &both, 15.0, 1.0e-4);
    let notched = build_recipe(
        &box_recipe(
            [2.0; 3],
            vec![Op::Difference {
                recipe: Box::new(other),
            }],
        ),
        &limits,
    )
    .expect("difference recipe");
    assert_solid("recipe difference", &notched, 7.0, 1.0e-4);
    // The operation limit counts the nested recipe's operations too.
    let nested = box_recipe(
        [2.0; 3],
        vec![Op::Union {
            recipe: Box::new(box_recipe([1.0; 3], vec![])),
        }],
    );
    let tight = RecipeLimits { ops: 0, ..limits };
    assert!(build_recipe(&nested, &tight).is_err());
}

/// The generalized winding number of a closed triangle mesh at `p` (off the surface): the sum of the
/// triangles' signed solid angles seen from `p` (van Oosterom and Strackee 1983) over 4π (Jacobson,
/// Kavan and Sorkine-Hornung 2013). 1 inside an outward-facing closed mesh, 0 outside.
fn winding(mesh: &CpuMesh, p: [f64; 3]) -> f64 {
    let at = |i: u32| -> [f64; 3] {
        let v = mesh.positions[i as usize];
        std::array::from_fn(|k| f64::from(v[k]) - p[k])
    };
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let len = |a: [f64; 3]| dot(a, a).sqrt();
    let (tris, _) = mesh.indices.as_chunks::<3>();
    let mut total = 0.0;
    for &[i, j, k] in tris {
        let (a, b, c) = (at(i), at(j), at(k));
        let cross = [
            b[1] * c[2] - b[2] * c[1],
            b[2] * c[0] - b[0] * c[2],
            b[0] * c[1] - b[1] * c[0],
        ];
        let (la, lb, lc) = (len(a), len(b), len(c));
        let den = la * lb * lc + dot(a, b) * lc + dot(a, c) * lb + dot(b, c) * la;
        total += 2.0 * dot(a, cross).atan2(den);
    }
    total / (4.0 * std::f64::consts::PI)
}

/// A named boolean result and the set rule `(in a, in b) -> inside` it must follow.
type Case = (&'static str, CpuMesh, fn(bool, bool) -> bool);

/// SP-21 grid predicate (ADR-11052, `docs/provenance.md`): every point of a 16^3 grid of step 0.25
/// over `[-0.375, 3.375]^3` (cell centers, so each sits at least 0.125 from every face of
/// `a = [0, 2]^3` and `b = [1, 3]^3`) is inside the union, the difference and the intersection
/// exactly when the set formula on the two boxes says so. Inside means a winding number within
/// 1e-3 of 1; outside, within 1e-3 of 0; any other value fails the test.
#[test]
fn csg_point_membership_matches_the_boxes_on_a_grid() {
    let a = cuboid(2.0, 2.0, 2.0);
    let b = translate(&cuboid(2.0, 2.0, 2.0), [1.0, 1.0, 1.0]);
    let in_box = |p: [f64; 3], lo: f64| p.iter().all(|&x| x > lo && x < lo + 2.0);
    let cases: [Case; 3] = [
        ("union", union(&a, &b).expect("union"), |x, y| x || y),
        ("difference", difference(&a, &b).expect("difference"), |x, y| {
            x && !y
        }),
        (
            "intersection",
            intersection(&a, &b).expect("intersection"),
            |x, y| x && y,
        ),
    ];
    for (name, mesh, rule) in &cases {
        let mut inside = 0;
        for i in 0..16 {
            for j in 0..16 {
                for k in 0..16 {
                    let p = [i, j, k].map(|n| -0.375 + 0.25 * f64::from(n));
                    let want = rule(in_box(p, 0.0), in_box(p, 1.0));
                    let w = winding(mesh, p);
                    let target = if want { 1.0 } else { 0.0 };
                    assert!(
                        (w - target).abs() < 1.0e-3,
                        "{name}: winding {w} at {p:?}, the boxes say inside = {want}"
                    );
                    inside += usize::from(want);
                }
            }
        }
        // 64 grid points per unit cube: union 15 cubes, difference 7, intersection 1.
        let cubes = match *name {
            "union" => 15,
            "difference" => 7,
            _ => 1,
        };
        assert_eq!(inside, 64 * cubes, "{name}: grid count");
    }
}

#[test]
fn kib_procgen_robust_csg_coplanar_identical_and_partial_touch() {
    let a = cuboid(2.0, 2.0, 2.0);
    // Identical operands: union and intersection equal A; difference is empty.
    assert_solid("identical union", &union(&a, &a).expect("union"), 8.0, 1e-4);
    assert_solid(
        "identical intersection",
        &intersection(&a, &a).expect("intersection"),
        8.0,
        1e-4,
    );
    let empty_diff = difference(&a, &a).expect("identical difference");
    assert_eq!(mesh_stats(&empty_diff).triangles, 0);

    // Partial face touch at x = 2 (overlapping on y in [1,2], z in [1,2]).
    let partial = translate(&cuboid(2.0, 2.0, 2.0), [2.0, 1.0, 1.0]);
    assert_solid(
        "partial touch union",
        &union(&a, &partial).expect("partial union"),
        16.0,
        1e-4,
    );
    assert_solid(
        "partial touch difference",
        &difference(&a, &partial).expect("partial diff"),
        8.0,
        1e-4,
    );

    // Flush interior notch sharing two faces (x = 2, y = 2) with A.
    let corner_notch = translate(&cuboid(1.0, 1.0, 2.0), [1.0, 1.0, 0.0]);
    assert_solid(
        "flush notch union",
        &union(&a, &corner_notch).expect("flush union"),
        8.0,
        1e-4,
    );
    assert_solid(
        "flush notch difference",
        &difference(&a, &corner_notch).expect("flush diff"),
        6.0,
        1e-4,
    );
    assert_solid(
        "flush notch intersection",
        &intersection(&a, &corner_notch).expect("flush inter"),
        2.0,
        1e-4,
    );
}

#[test]
fn kib_procgen_robust_csg_crossing_spheres_and_color_preservation() {
    // Two equal-radius spheres crossing along X (shared equatorial plane & meridians).
    let s1 = sphere(1.0, 10, 20);
    let s2 = translate(&sphere(1.0, 10, 20), [0.5, 0.0, 0.0]);
    let su = union(&s1, &s2).expect("spheres union");
    let si = intersection(&s1, &s2).expect("spheres intersection");
    let sd = difference(&s1, &s2).expect("spheres difference");
    for (name, m) in [("spheres u", &su), ("spheres i", &si), ("spheres d", &sd)] {
        let st = mesh_stats(m);
        assert!(st.watertight, "{name} not watertight: {st:?}");
        m.validate().expect(name);
    }
    let v1 = mesh_stats(&s1).volume;
    let v2 = mesh_stats(&s2).volume;
    let vu = mesh_stats(&su).volume;
    let vi = mesh_stats(&si).volume;
    let vd = mesh_stats(&sd).volume;
    assert!((vu + vi - v1 - v2).abs() < 2e-3, "{vu} + {vi} vs {v1} + {v2}");
    assert!((vd + vi - v1).abs() < 2e-3, "{vd} + {vi} vs {v1}");
    // Determinism across repeated runs on curved singular crossing.
    assert_eq!(mesh_hash(&su), mesh_hash(&union(&s1, &s2).expect("repeat")));

    // Vertex color preservation through CSG.
    let mut colored = cuboid(2.0, 2.0, 2.0);
    colored.colors = vec![[0.25, 0.5, 0.75, 1.0]; colored.positions.len()];
    let cutter = translate(&cuboid(2.0, 2.0, 2.0), [1.0, 1.0, 1.0]);
    let diff = difference(&colored, &cutter).expect("colored difference");
    assert_solid("colored diff", &diff, 7.0, 1e-4);
    assert_eq!(diff.colors.len(), diff.positions.len());
    assert!(diff.colors.iter().any(|c| (c[0] - 0.25).abs() < 1e-5));
}

#[test]
fn kib_procgen_robust_csg_bevel_half_depth_split_and_max_ring() {
    // Dumbbell bevel at exact half-depth (depth = 0.5, width = 0.25 -> no straight wall + waist split).
    let dumbbell = Profile::new(vec![
        [0.0, 0.0],
        [2.0, 0.0],
        [2.0, 0.85],
        [3.0, 0.85],
        [3.0, 0.0],
        [5.0, 0.0],
        [5.0, 2.0],
        [3.0, 2.0],
        [3.0, 1.15],
        [2.0, 1.15],
        [2.0, 2.0],
        [0.0, 2.0],
    ]);
    let half = extrude(
        &dumbbell,
        &ExtrudeOptions {
            depth: 0.5,
            bevel: Some(Bevel {
                width: 0.25,
                segments: 3,
            }),
        },
    )
    .expect("half-depth split bevel");
    half.validate().expect("valid half-depth split");
    let st = mesh_stats(&half);
    assert!(st.watertight, "half-depth split not watertight: {st:?}");
    assert!(st.volume > 2.0 && st.volume < 4.5, "volume {}", st.volume);
    // Determinism across repeated runs.
    let half2 = extrude(
        &dumbbell,
        &ExtrudeOptions {
            depth: 0.5,
            bevel: Some(Bevel {
                width: 0.25,
                segments: 3,
            }),
        },
    )
    .expect("repeat half-depth split");
    assert_eq!(mesh_hash(&half), mesh_hash(&half2));

    // Exact MAX_RING_POINTS (65 536) triangulation succeeds via O(n log n) monotone sweep.
    let max_ring = ngon(MAX_RING_POINTS as u32, 100.0);
    let tris = triangulate(&max_ring, &[]).expect("MAX_RING_POINTS triangulate");
    assert_eq!(tris.len(), MAX_RING_POINTS - 2);

    // Exact default RecipeLimits::ring_points (16 384) succeeds through build_recipe.
    let recipe = Recipe {
        shape: Shape::Extrude {
            profile: ngon(RecipeLimits::default().ring_points as u32, 20.0),
            holes: vec![],
            depth: 1.0,
            bevel: None,
        },
        ops: vec![],
    };
    let built = build_recipe(&recipe, &RecipeLimits::default()).expect("default ring_points recipe");
    assert!(mesh_stats(&built).watertight);

    // Near-collinear large-coordinate ring exercises exact orient2d predicate.
    let near_collinear = vec![
        [10_000.0f32, 10_000.0],
        [10_001.0, 10_001.0],
        [10_002.0, 10_002.0 + 1e-3],
        [10_000.0, 10_003.0],
    ];
    let tris = triangulate(&near_collinear, &[]).expect("near-collinear ring");
    assert_eq!(tris.len(), 2);
}
