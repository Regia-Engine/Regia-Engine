// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for learned cloth contact: the broad-phase tree, two-pass pair extraction, the 2-ring
//! exclusion table, contact and friction gradients, and step truncation (spec 55 §§ 11.3, 11.5, 11.13).

use std::collections::BTreeSet;

use glam::{DVec3, Vec3};
use regia_physics::cloth::learned::contact::{
    BodyProxy, CONTACT_SHADERS, ContactMesh, ContactPairs, ContactParams, ContactState, FILTER_RINGS,
    MAX_PAIRS_PER_QUERY, TwoRingTable, brute_force_pairs, contact_diagonal, contact_energy_and_grad,
    count_triangle_intersections, extract_pairs_cpu, point_triangle_distance, segment_segment_distance,
    segment_segment_parameters, triangles_intersect,
};
use regia_physics::cloth::learned::dat::{DAT_SHADERS, DatParams, DatState, truncate_cpu};
use regia_physics::cloth::learned::lbvh::{Aabb, LBVH_SHADERS, Lbvh};
use regia_physics::cloth::learned::{
    DEFAULT_DENSITY, DEFAULT_DT, DEFAULT_GRAVITY, DEFAULT_QUERY_RADIUS, DEFAULT_REFRESH_RADIUS,
    DEFAULT_TRI_KA, DEFAULT_TRI_KE, DEFAULT_TRUNCATION_RADIUS, LearnedEnergyMesh, LearnedTriangle,
    LearnedVertex, MAX_STORAGE_BUFFERS_PER_STAGE, WORKGROUP_SIZE,
};

/// Substeps of the truncation scenarios: 10 s at the default step of 1/300 s.
const TRUNCATION_SUBSTEPS: usize = 3_000;

/// Solver iterations per substep of the test solver.
const SOLVER_ITERATIONS: usize = 3;

// ---------------------------------------------------------------------------------------------------------
// Deterministic pseudo-random helpers
// ---------------------------------------------------------------------------------------------------------

/// Hash of `(i, salt)` mapped to `[0, 1)`.
fn hash01(i: u32, salt: u32) -> f32 {
    let mut h = i.wrapping_mul(0x9E37_79B9) ^ salt.wrapping_mul(0x85EB_CA6B).wrapping_add(0x27D4_EB2F);
    h ^= h >> 16;
    h = h.wrapping_mul(0x7FEB_352D);
    h ^= h >> 15;
    h = h.wrapping_mul(0x846C_A68B);
    h ^= h >> 16;
    (h >> 8) as f32 / 16_777_216.0
}

/// A vector with each component in `[-amplitude, amplitude)`.
fn jitter(i: u32, salt: u32, amplitude: f32) -> Vec3 {
    let unit = Vec3::new(
        hash01(i, salt),
        hash01(i, salt.wrapping_add(1)),
        hash01(i, salt.wrapping_add(2)),
    );
    amplitude * (2.0 * unit - Vec3::ONE)
}

fn to_f64(points: &[Vec3]) -> Vec<DVec3> {
    points.iter().map(|p| p.as_dvec3()).collect()
}

// ---------------------------------------------------------------------------------------------------------
// Scene builders
// ---------------------------------------------------------------------------------------------------------

/// A cloth mesh with its contact topology, a body mesh, and the distance links of the test solver.
struct Scene {
    mesh: LearnedEnergyMesh,
    contact: ContactMesh,
    positions: Vec<Vec3>,
    body: Vec<Vec3>,
    body_triangles: Vec<[u32; 3]>,
    /// `(a, b, rest length)` distance links between cloth vertices.
    links: Vec<(u32, u32, f32)>,
}

impl Scene {
    fn vertex_count(&self) -> usize {
        self.positions.len()
    }

    /// Cloth and body triangles over one vertex array: cloth vertices first, body vertices after.
    fn combined_triangles(&self) -> Vec<[u32; 3]> {
        let offset = self.vertex_count() as u32;
        let mut all = self.contact.triangles.clone();
        all.extend(
            self.body_triangles
                .iter()
                .map(|t| [t[0] + offset, t[1] + offset, t[2] + offset]),
        );
        all
    }

    fn combined_positions(&self, positions: &[Vec3]) -> Vec<Vec3> {
        let mut all = positions.to_vec();
        all.extend_from_slice(&self.body);
        all
    }
}

/// Triangles of an `nx` by `nz` vertex grid whose vertex `(i, j)` has index `base + j * nx + i`.
///
/// Each quad is split along the `(i, j)`-`(i + 1, j + 1)` diagonal.
fn sheet_triangles(nx: usize, nz: usize, base: u32) -> Vec<[u32; 3]> {
    let mut triangles = Vec::new();
    for j in 0..nz - 1 {
        for i in 0..nx - 1 {
            let v00 = base + (j * nx + i) as u32;
            let v10 = v00 + 1;
            let v01 = v00 + nx as u32;
            let v11 = v01 + 1;
            triangles.push([v00, v10, v11]);
            triangles.push([v00, v11, v01]);
        }
    }
    triangles
}

/// Distance links of a grid sheet: grid edges, both quad diagonals, and skip-one links that resist bending.
fn sheet_links(nx: usize, nz: usize, base: u32, rest: &[Vec3]) -> Vec<(u32, u32, f32)> {
    let index = |i: usize, j: usize| base + (j * nx + i) as u32;
    let mut pairs = Vec::new();
    for j in 0..nz {
        for i in 0..nx {
            if i + 1 < nx {
                pairs.push((index(i, j), index(i + 1, j)));
            }
            if j + 1 < nz {
                pairs.push((index(i, j), index(i, j + 1)));
            }
            if i + 1 < nx && j + 1 < nz {
                pairs.push((index(i, j), index(i + 1, j + 1)));
                pairs.push((index(i + 1, j), index(i, j + 1)));
            }
            if i + 2 < nx {
                pairs.push((index(i, j), index(i + 2, j)));
            }
            if j + 2 < nz {
                pairs.push((index(i, j), index(i, j + 2)));
            }
        }
    }
    pairs
        .into_iter()
        .map(|(a, b)| (a, b, rest[a as usize].distance(rest[b as usize])))
        .collect()
}

/// Vertices of a flat `nx` by `nz` sheet in the xz plane, vertex `(i, j)` at `origin + (i, 0, j) * spacing`.
fn flat_sheet(nx: usize, nz: usize, spacing: f32, origin: Vec3) -> Vec<Vec3> {
    let mut points = Vec::with_capacity(nx * nz);
    for j in 0..nz {
        for i in 0..nx {
            points.push(origin + Vec3::new(i as f32 * spacing, 0.0, j as f32 * spacing));
        }
    }
    points
}

/// A planar body grid of `quads` by `quads` cells centered on `center`, rising by `tilt` per meter of x.
fn ground(quads: usize, spacing: f32, center: Vec3, tilt: f32) -> (Vec<Vec3>, Vec<[u32; 3]>) {
    let n = quads + 1;
    let half = 0.5 * quads as f32 * spacing;
    let mut points = Vec::with_capacity(n * n);
    for j in 0..n {
        for i in 0..n {
            let dx = i as f32 * spacing - half;
            let dz = j as f32 * spacing - half;
            points.push(center + Vec3::new(dx, tilt * dx, dz));
        }
    }
    (points, sheet_triangles(n, n, 0))
}

fn build_scene(
    positions: Vec<Vec3>,
    triangles: &[[u32; 3]],
    layers: &[u8],
    pinned: &[bool],
    body: Vec<Vec3>,
    body_triangles: Vec<[u32; 3]>,
    links: Vec<(u32, u32, f32)>,
) -> Scene {
    let n = positions.len();
    let vertices = (0..n)
        .map(|i| LearnedVertex {
            layer: layers[i],
            pin: pinned[i],
            ..LearnedVertex::default()
        })
        .collect();
    let mesh_triangles = triangles
        .iter()
        .map(|&indices| {
            LearnedTriangle::from_rest_3d(
                indices,
                layers[indices[0] as usize],
                &positions,
                DEFAULT_TRI_KE,
                DEFAULT_TRI_KA,
            )
            .expect("rest triangle is not degenerate")
        })
        .collect();
    let mut mesh = LearnedEnergyMesh {
        vertices,
        triangles: mesh_triangles,
        ..LearnedEnergyMesh::default()
    };
    mesh.compute_vertex_masses(&vec![DEFAULT_DENSITY; n]);
    mesh.validate().expect("test mesh is valid");
    let contact =
        ContactMesh::from_energy_mesh(&mesh, body.len(), &body_triangles).expect("contact topology builds");
    Scene {
        mesh,
        contact,
        positions,
        body,
        body_triangles,
        links,
    }
}

/// Dimensions of [`two_sheet_scene`].
struct TwoSheets {
    /// Vertices along each side of a sheet.
    side: usize,
    spacing: f32,
    lower_y: f32,
    upper_y: f32,
    ground_quads: usize,
    ground_spacing: f32,
    ground_y: f32,
    /// Amplitude of the per-vertex height noise.
    jitter: f32,
}

/// Two flat square sheets on layers 0 and 1, the upper one shifted in x and z, over a planar body grid.
fn two_sheet_scene(spec: &TwoSheets) -> Scene {
    let side = spec.side;
    let per_sheet = side * side;
    let mut positions = flat_sheet(side, side, spec.spacing, Vec3::new(0.0, spec.lower_y, 0.0));
    positions.extend(flat_sheet(
        side,
        side,
        spec.spacing,
        Vec3::new(0.007, spec.upper_y, 0.005),
    ));
    for (i, p) in positions.iter_mut().enumerate() {
        p.y += jitter(i as u32, 11, spec.jitter).y;
    }
    let mut triangles = sheet_triangles(side, side, 0);
    triangles.extend(sheet_triangles(side, side, per_sheet as u32));
    let mut layers = vec![0_u8; per_sheet];
    layers.extend(vec![1_u8; per_sheet]);
    let mut links = sheet_links(side, side, 0, &positions);
    links.extend(sheet_links(side, side, per_sheet as u32, &positions));
    let middle = 0.5 * (side - 1) as f32 * spec.spacing;
    let (body, body_triangles) = ground(
        spec.ground_quads,
        spec.ground_spacing,
        Vec3::new(middle, spec.ground_y, middle),
        0.0,
    );
    let pinned = vec![false; 2 * per_sheet];
    build_scene(
        positions,
        &triangles,
        &layers,
        &pinned,
        body,
        body_triangles,
        links,
    )
}

/// Cross-section `(x, y)` of a sheet folded into a U: a lower flap, `arc_points` points on the half
/// circle of the fold, and an upper flap that runs back over the lower one, shifted by 0.3 spacings.
fn fold_profile(flat_cols: usize, spacing: f32, gap: f32, arc_points: usize) -> Vec<(f32, f32)> {
    let radius = 0.5 * gap;
    let x_fold = flat_cols as f32 * spacing;
    let mut profile = Vec::new();
    for c in 0..=flat_cols {
        profile.push((c as f32 * spacing, 0.0));
    }
    for k in 0..arc_points {
        let angle = (-90.0 + 180.0 * (k + 1) as f32 / (arc_points + 1) as f32).to_radians();
        profile.push((x_fold + radius * angle.cos(), radius + radius * angle.sin()));
    }
    profile.push((x_fold, gap));
    for c in 1..=flat_cols {
        profile.push((x_fold - (c as f32 - 0.3) * spacing, gap));
    }
    profile
}

/// Dimensions of [`fold_scene`].
struct Fold {
    /// Vertex rows along the fold axis.
    nz: usize,
    /// Quads along each flap.
    flat_cols: usize,
    spacing: f32,
    /// Distance between the two flaps.
    gap: f32,
    /// Vertex columns on the half circle between the flaps.
    arc_points: usize,
    /// Pins the fold columns when set.
    pin_fold: bool,
    ground_y: f32,
    ground_tilt: f32,
    /// Amplitude of the per-vertex position noise on the flaps.
    jitter: f32,
}

/// One sheet folded into a U over a planar body grid.
fn fold_scene(spec: &Fold) -> Scene {
    let (nz, flat_cols) = (spec.nz, spec.flat_cols);
    let profile = fold_profile(flat_cols, spec.spacing, spec.gap, spec.arc_points);
    let nx = profile.len();
    let mut positions = Vec::with_capacity(nx * nz);
    for j in 0..nz {
        for &(x, y) in &profile {
            positions.push(Vec3::new(x, y, j as f32 * spec.spacing));
        }
    }
    let fold_columns = flat_cols..=flat_cols + spec.arc_points + 1;
    let mut pinned = vec![false; nx * nz];
    for (index, p) in positions.iter_mut().enumerate() {
        let column = index % nx;
        if fold_columns.contains(&column) {
            pinned[index] = spec.pin_fold;
        } else {
            *p += jitter(index as u32, 23, spec.jitter);
        }
    }
    let triangles = sheet_triangles(nx, nz, 0);
    let links = sheet_links(nx, nz, 0, &positions);
    let layers = vec![0_u8; nx * nz];
    let center = Vec3::new(
        0.5 * flat_cols as f32 * spec.spacing,
        spec.ground_y,
        0.5 * (nz - 1) as f32 * spec.spacing,
    );
    let (body, body_triangles) = ground(4, 0.06, center, spec.ground_tilt);
    build_scene(
        positions,
        &triangles,
        &layers,
        &pinned,
        body,
        body_triangles,
        links,
    )
}

/// Pair buffers large enough that the scenes of this file never drop a pair.
fn roomy_params(vertex_count: usize) -> ContactParams {
    ContactParams {
        max_vt_pairs: 64 * vertex_count as u32,
        max_ee_pairs: 128 * vertex_count as u32,
        ..ContactParams::for_vertex_count(vertex_count)
    }
}

// ---------------------------------------------------------------------------------------------------------
// Broad-phase tree
// ---------------------------------------------------------------------------------------------------------

fn random_boxes(count: usize, salt: u32) -> Vec<Aabb> {
    (0..count)
        .map(|i| {
            let center = jitter(i as u32, salt, 0.5);
            let half = 0.03
                * Vec3::new(
                    hash01(i as u32, salt + 7) + 0.05,
                    hash01(i as u32, salt + 8) + 0.05,
                    hash01(i as u32, salt + 9) + 0.05,
                );
            Aabb {
                min: center - half,
                max: center + half,
            }
        })
        .collect()
}

fn brute_force_overlaps(boxes: &[Aabb], query: &Aabb) -> Vec<u32> {
    boxes
        .iter()
        .enumerate()
        .filter(|(_, b)| b.overlaps(query))
        .map(|(i, _)| i as u32)
        .collect()
}

fn tree_overlaps(tree: &Lbvh, query: &Aabb) -> Vec<u32> {
    let mut hits = Vec::new();
    let overflowed = tree.query(query, |prim| hits.push(prim));
    assert!(!overflowed, "traversal stack overflowed");
    hits.sort_unstable();
    hits
}

#[test]
fn lbvh_matches_brute_force_overlaps() {
    let mut boxes = random_boxes(700, 3);
    let mut tree = Lbvh::build(&boxes);
    tree.check_invariants(&boxes)
        .expect("tree invariants after build");
    let queries = random_boxes(120, 91);
    for query in &queries {
        assert_eq!(tree_overlaps(&tree, query), brute_force_overlaps(&boxes, query));
    }

    // Moving every box and refitting keeps the topology and must still find every overlap.
    for (i, b) in boxes.iter_mut().enumerate() {
        let shift = jitter(i as u32, 55, 0.04);
        b.min += shift;
        b.max += shift;
    }
    tree.refit(&boxes);
    tree.check_invariants(&boxes)
        .expect("tree invariants after refit");
    for query in &queries {
        assert_eq!(tree_overlaps(&tree, query), brute_force_overlaps(&boxes, query));
    }

    // The same input builds the same tree.
    let again = Lbvh::build(&boxes);
    assert_eq!(again.sorted_keys, Lbvh::build(&boxes).sorted_keys);
}

#[test]
fn lbvh_handles_duplicates_and_tiny_inputs() {
    let everything = Aabb {
        min: Vec3::splat(-10.0),
        max: Vec3::splat(10.0),
    };
    let nothing = Aabb {
        min: Vec3::splat(50.0),
        max: Vec3::splat(51.0),
    };

    let empty = Lbvh::build(&[]);
    assert_eq!(empty.prim_count(), 0);
    assert!(tree_overlaps(&empty, &everything).is_empty());

    for count in [1_usize, 2, 3, 65] {
        // Identical boxes share one Morton code; the primitive index breaks the tie.
        let same = vec![
            Aabb {
                min: Vec3::splat(0.25),
                max: Vec3::splat(0.5),
            };
            count
        ];
        let tree = Lbvh::build(&same);
        tree.check_invariants(&same)
            .expect("tree invariants with duplicate boxes");
        let expected: Vec<u32> = (0..count as u32).collect();
        assert_eq!(tree_overlaps(&tree, &everything), expected);
        assert!(tree_overlaps(&tree, &nothing).is_empty());
    }

    let few = random_boxes(2, 17);
    let tree = Lbvh::build(&few);
    tree.check_invariants(&few)
        .expect("tree invariants with two boxes");
    assert_eq!(tree_overlaps(&tree, &everything), vec![0, 1]);
}

// ---------------------------------------------------------------------------------------------------------
// Exact distances and the intersection counter
// ---------------------------------------------------------------------------------------------------------

#[test]
fn distance_functions_match_dense_sampling() {
    const STEPS: usize = 80;
    for case in 0..60_u32 {
        let point = |k: u32| jitter(case * 16 + k, 400, 0.1).as_dvec3();
        let (p, a, b, c) = (point(0), point(1), point(2), point(3));
        let exact = point_triangle_distance(p, a, b, c);
        let mut sampled = f64::INFINITY;
        for i in 0..=STEPS {
            for j in 0..=STEPS - i {
                let u = i as f64 / STEPS as f64;
                let v = j as f64 / STEPS as f64;
                let q = a + u * (b - a) + v * (c - a);
                sampled = sampled.min(p.distance(q));
            }
        }
        let resolution = (b - a).length().max((c - a).length()) / STEPS as f64;
        assert!(
            exact <= sampled + 1e-12,
            "case {case}: point-triangle {exact} above sampled {sampled}"
        );
        assert!(
            sampled - exact <= 2.0 * resolution,
            "case {case}: point-triangle {exact} far below {sampled}"
        );

        let (p1, q1, p2, q2) = (point(4), point(5), point(6), point(7));
        let exact = segment_segment_distance(p1, q1, p2, q2);
        let mut sampled = f64::INFINITY;
        for i in 0..=STEPS {
            for j in 0..=STEPS {
                let s = i as f64 / STEPS as f64;
                let t = j as f64 / STEPS as f64;
                sampled = sampled.min((p1 + s * (q1 - p1)).distance(p2 + t * (q2 - p2)));
            }
        }
        let resolution = (q1 - p1).length().max((q2 - p2).length()) / STEPS as f64;
        assert!(
            exact <= sampled + 1e-12,
            "case {case}: segment-segment {exact} above sampled {sampled}"
        );
        assert!(
            sampled - exact <= 2.0 * resolution,
            "case {case}: segment-segment {exact} far below {sampled}"
        );
    }

    // Parallel and degenerate segments stay finite.
    let d = segment_segment_distance(
        DVec3::ZERO,
        DVec3::X,
        DVec3::new(0.25, 0.5, 0.0),
        DVec3::new(0.75, 0.5, 0.0),
    );
    assert!((d - 0.5).abs() < 1e-12);
    let d = segment_segment_distance(DVec3::ZERO, DVec3::ZERO, DVec3::Y, DVec3::Y);
    assert!((d - 1.0).abs() < 1e-12);
}

#[test]
fn triangle_intersection_counter_detects_crossings() {
    let flat = [
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(1.0, 0.0, 0.0),
        Vec3::new(0.0, 0.0, 1.0),
    ];
    // A triangle that pierces the flat one through its interior.
    let piercing = [
        Vec3::new(0.2, -0.5, 0.2),
        Vec3::new(0.3, 0.5, 0.2),
        Vec3::new(0.2, 0.5, 0.3),
    ];
    // The same triangle lifted clear of the flat one.
    let lifted = piercing.map(|p| p + Vec3::new(0.0, 1.0, 0.0));
    // A coplanar overlapping triangle: layers at rest on each other are not counted.
    let coplanar = flat.map(|p| p + Vec3::new(0.1, 0.0, 0.1));

    let d = |t: [Vec3; 3]| t.map(|p| p.as_dvec3());
    assert!(triangles_intersect(d(flat), d(piercing)));
    assert!(triangles_intersect(d(piercing), d(flat)));
    assert!(!triangles_intersect(d(flat), d(lifted)));
    assert!(!triangles_intersect(d(flat), d(coplanar)));

    let mut positions = flat.to_vec();
    positions.extend_from_slice(&piercing);
    positions.extend_from_slice(&lifted);
    let triangles = [[0, 1, 2], [3, 4, 5], [6, 7, 8]];
    assert_eq!(count_triangle_intersections(&positions, &triangles, &[]), 1);

    // Triangles that share a vertex, directly or through a stitch, are adjacent and never counted.
    let sharing = [[0, 1, 2], [0, 4, 5]];
    assert_eq!(count_triangle_intersections(&positions, &sharing, &[]), 0);
    assert_eq!(
        count_triangle_intersections(&positions, &triangles[..2], &[[0, 3]]),
        0
    );
}

// ---------------------------------------------------------------------------------------------------------
// Pair extraction
// ---------------------------------------------------------------------------------------------------------

/// The U-folded sheet over a tilted body grid used by the recall and overflow tests.
fn recall_scene() -> Scene {
    fold_scene(&Fold {
        nz: 8,
        flat_cols: 7,
        spacing: 0.02,
        gap: 0.01,
        arc_points: 0,
        pin_fold: false,
        ground_y: -0.012,
        ground_tilt: 0.05,
        jitter: 0.001,
    })
}

/// `found` must hold every pair of `must` and nothing outside `may`, without duplicates.
fn assert_pair_band(label: &str, found: &[[u32; 2]], must: &[[u32; 2]], may: &[[u32; 2]]) {
    let found_set: BTreeSet<[u32; 2]> = found.iter().copied().collect();
    assert_eq!(
        found_set.len(),
        found.len(),
        "{label}: a pair was extracted twice"
    );
    let may_set: BTreeSet<[u32; 2]> = may.iter().copied().collect();
    let missed: Vec<&[u32; 2]> = must.iter().filter(|p| !found_set.contains(*p)).collect();
    assert!(
        missed.is_empty(),
        "{label}: {} of {} pairs within the query radius were missed, first {:?}",
        missed.len(),
        must.len(),
        missed.first()
    );
    let extra: Vec<&[u32; 2]> = found.iter().filter(|p| !may_set.contains(*p)).collect();
    assert!(
        extra.is_empty(),
        "{label}: {} extracted pairs lie beyond the query radius, first {:?}",
        extra.len(),
        extra.first()
    );
}

/// Checks extracted pairs against the all-pairs oracle: nothing within the query radius is missed, and
/// nothing beyond the extraction margin is reported.
fn assert_full_recall(label: &str, found: &ContactPairs, scene: &Scene, positions: &[Vec3]) {
    let radius = f64::from(DEFAULT_QUERY_RADIUS);
    let must = brute_force_pairs(&scene.contact, radius, positions, &scene.body);
    let may = brute_force_pairs(&scene.contact, radius * 1.01 + 5e-5, positions, &scene.body);
    let sets = [
        ("cloth vertex-triangle", &found.vt, &must.vt, &may.vt),
        ("cloth edge-edge", &found.ee, &must.ee, &may.ee),
        (
            "body vertex-triangle",
            &found.body_vt,
            &must.body_vt,
            &may.body_vt,
        ),
        ("body edge-edge", &found.body_ee, &must.body_ee, &may.body_ee),
        (
            "body vertex against cloth triangle",
            &found.body_tv,
            &must.body_tv,
            &may.body_tv,
        ),
    ];
    for (name, found_set, must_set, may_set) in sets {
        assert!(
            !must_set.is_empty(),
            "{label}: the scene has no {name} pair, so the check proves nothing"
        );
        assert_pair_band(&format!("{label}: {name}"), found_set, must_set, may_set);
    }
    assert_eq!(
        found.stats.dropped_contact_pairs, 0,
        "{label}: pairs were dropped"
    );
    assert_eq!(
        found.stats.traversal_stack_overflows, 0,
        "{label}: traversal stack overflowed"
    );
    assert_eq!(found.stats.vt_pairs as usize, found.vt.len());
    assert_eq!(found.stats.ee_pairs as usize, found.ee.len());
    assert_eq!(found.stats.body_vt_pairs as usize, found.body_vt.len());
    assert_eq!(found.stats.body_ee_pairs as usize, found.body_ee.len());
    assert_eq!(found.stats.body_tv_pairs as usize, found.body_tv.len());
    assert_eq!(
        found.stats.pair_count() as usize,
        found.vt.len() + found.ee.len() + found.body_vt.len() + found.body_ee.len() + found.body_tv.len()
    );
}

#[test]
fn cloth_contact_finds_every_pair() {
    let scene = recall_scene();
    let params = roomy_params(scene.vertex_count());
    let found = extract_pairs_cpu(&scene.contact, &params, &scene.positions, &scene.body);
    assert_full_recall("cpu", &found, &scene, &scene.positions);
}

/// Hop distance between every two vertices of a mesh, by breadth-first search over its triangle edges.
fn hop_distances(vertex_count: usize, triangles: &[[u32; 3]]) -> Vec<Vec<u32>> {
    let mut adjacency = vec![BTreeSet::new(); vertex_count];
    for t in triangles {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            adjacency[a as usize].insert(b);
            adjacency[b as usize].insert(a);
        }
    }
    (0..vertex_count)
        .map(|source| {
            let mut distance = vec![u32::MAX; vertex_count];
            distance[source] = 0;
            let mut frontier = vec![source as u32];
            while !frontier.is_empty() {
                let mut next = Vec::new();
                for &v in &frontier {
                    for &w in &adjacency[v as usize] {
                        if distance[w as usize] == u32::MAX {
                            distance[w as usize] = distance[v as usize] + 1;
                            next.push(w);
                        }
                    }
                }
                frontier = next;
            }
            distance
        })
        .collect()
}

/// A flat fine sheet: primitives three hops apart lie within the query radius of each other.
fn exclusion_scene() -> Scene {
    let side = 12;
    let mut positions = flat_sheet(side, side, 0.008, Vec3::ZERO);
    for (i, p) in positions.iter_mut().enumerate() {
        p.y += jitter(i as u32, 71, 0.0002).y;
    }
    let triangles = sheet_triangles(side, side, 0);
    let links = sheet_links(side, side, 0, &positions);
    let n = positions.len();
    build_scene(
        positions,
        &triangles,
        &vec![0; n],
        &vec![false; n],
        Vec::new(),
        Vec::new(),
        links,
    )
}

/// Checks that `found` rejects every pair within two hops and keeps every pair within the query radius
/// at three hops or more.
fn assert_two_ring_exclusion(label: &str, found: &ContactPairs, scene: &Scene) {
    let hops = hop_distances(scene.vertex_count(), &scene.contact.triangles);
    let x = to_f64(&scene.positions);
    let radius = f64::from(DEFAULT_QUERY_RADIUS);
    let rings = FILTER_RINGS;

    let vt_hops = |v: u32, t: usize| {
        let tri = scene.contact.triangles[t];
        tri.iter()
            .map(|&w| hops[v as usize][w as usize])
            .min()
            .unwrap_or(0)
    };
    let ee_hops = |e: usize, f: usize| {
        let (a, b) = (scene.contact.edges[e], scene.contact.edges[f]);
        let mut least = u32::MAX;
        for &p in &a {
            for &q in &b {
                least = least.min(hops[p as usize][q as usize]);
            }
        }
        least
    };

    let mut must_vt = Vec::new();
    let mut may_vt = Vec::new();
    for v in 0..scene.vertex_count() as u32 {
        for (t, tri) in scene.contact.triangles.iter().enumerate() {
            if vt_hops(v, t) <= rings {
                continue;
            }
            let d = point_triangle_distance(
                x[v as usize],
                x[tri[0] as usize],
                x[tri[1] as usize],
                x[tri[2] as usize],
            );
            if d <= radius {
                must_vt.push([v, t as u32]);
            }
            if d <= radius * 1.01 + 5e-5 {
                may_vt.push([v, t as u32]);
            }
        }
    }
    let mut must_ee = Vec::new();
    let mut may_ee = Vec::new();
    for (e, a) in scene.contact.edges.iter().enumerate() {
        for (f, b) in scene.contact.edges.iter().enumerate().skip(e + 1) {
            if ee_hops(e, f) <= rings {
                continue;
            }
            let d = segment_segment_distance(
                x[a[0] as usize],
                x[a[1] as usize],
                x[b[0] as usize],
                x[b[1] as usize],
            );
            if d <= radius {
                must_ee.push([e as u32, f as u32]);
            }
            if d <= radius * 1.01 + 5e-5 {
                may_ee.push([e as u32, f as u32]);
            }
        }
    }
    assert!(
        !must_vt.is_empty(),
        "{label}: no vertex-triangle pair at three hops within the radius"
    );
    assert!(
        !must_ee.is_empty(),
        "{label}: no edge-edge pair at three hops within the radius"
    );

    for pair in &found.vt {
        let h = vt_hops(pair[0], pair[1] as usize);
        assert!(
            h > rings,
            "{label}: vertex-triangle pair {pair:?} is {h} hops apart"
        );
    }
    for pair in &found.ee {
        let h = ee_hops(pair[0] as usize, pair[1] as usize);
        assert!(h > rings, "{label}: edge-edge pair {pair:?} is {h} hops apart");
        assert!(
            pair[0] < pair[1],
            "{label}: edge-edge pair {pair:?} is not ordered"
        );
    }
    assert_pair_band(&format!("{label}: vertex-triangle"), &found.vt, &must_vt, &may_vt);
    assert_pair_band(&format!("{label}: edge-edge"), &found.ee, &must_ee, &may_ee);
    assert_eq!(
        found.stats.dropped_contact_pairs, 0,
        "{label}: pairs were dropped"
    );
}

#[test]
fn cloth_contact_two_ring_exclusion() {
    let scene = exclusion_scene();

    // The table itself: exactly the vertices within two hops, the vertex included.
    let hops = hop_distances(scene.vertex_count(), &scene.contact.triangles);
    let table = &scene.contact.two_ring;
    assert_eq!(hops.len(), scene.vertex_count());
    for (a, row) in hops.iter().enumerate() {
        assert_eq!(row.len(), scene.vertex_count());
        for (b, &hop) in row.iter().enumerate() {
            assert_eq!(
                table.within(a as u32, b as u32),
                hop <= FILTER_RINGS,
                "vertices {a} and {b} are {hop} hops apart"
            );
        }
    }

    // A stitch joins its two vertices like an edge.
    let stitched = TwoRingTable::build(6, &[[0, 1, 2], [3, 4, 5]], &[[2, 3]], FILTER_RINGS);
    assert!(stitched.within(2, 3) && stitched.within(3, 2));
    assert!(stitched.within(0, 3) && stitched.within(2, 5));
    assert!(!stitched.within(0, 4) && !stitched.within(1, 5));

    let params = roomy_params(scene.vertex_count());
    let found = extract_pairs_cpu(&scene.contact, &params, &scene.positions, &scene.body);
    assert_two_ring_exclusion("cpu", &found, &scene);
}

#[test]
fn cloth_contact_overflow_is_counted() {
    let scene = recall_scene();
    let full = extract_pairs_cpu(
        &scene.contact,
        &roomy_params(scene.vertex_count()),
        &scene.positions,
        &scene.body,
    );
    let tiny = ContactParams {
        max_vt_pairs: 8,
        max_ee_pairs: 8,
        ..ContactParams::for_vertex_count(scene.vertex_count())
    };
    let first = extract_pairs_cpu(&scene.contact, &tiny, &scene.positions, &scene.body);
    let second = extract_pairs_cpu(&scene.contact, &tiny, &scene.positions, &scene.body);
    assert_eq!(first, second, "overflow must drop the same pairs on every run");
    assert!(first.vt.len() <= 8 && first.body_vt.len() <= 8 && first.body_tv.len() <= 8);
    assert!(first.ee.len() <= 8 && first.body_ee.len() <= 8);
    // Every pair that did not fit is counted, and nothing else.
    assert_eq!(
        first.stats.dropped_contact_pairs,
        full.stats.pair_count() - first.stats.pair_count()
    );
    assert!(first.stats.dropped_contact_pairs > 0);
    // Kept pairs are the head of the full list in query order.
    assert_eq!(first.vt[..], full.vt[..first.vt.len()]);
    assert_eq!(first.ee[..], full.ee[..first.ee.len()]);
    assert!(u64::from(MAX_PAIRS_PER_QUERY) * scene.vertex_count() as u64 > 8);
}

// ---------------------------------------------------------------------------------------------------------
// Contact and friction gradients
// ---------------------------------------------------------------------------------------------------------

/// Turns `points` by `angle` radians about the vertical axis through their centroid.
fn rotate_y(points: &mut [Vec3], angle: f32) {
    let center = points.iter().copied().sum::<Vec3>() / points.len().max(1) as f32;
    let (sin, cos) = angle.sin_cos();
    for p in points {
        let (dx, dz) = (p.x - center.x, p.z - center.z);
        p.x = center.x + cos * dx - sin * dz;
        p.z = center.z + sin * dx + cos * dz;
    }
}

/// Vertices of the near-parallel triangle pair at the end of [`gradient_scene`].
const NEAR_PARALLEL_VERTICES: usize = 6;

/// Two triangles on layers 0 and 1 whose facing edges are turned 1e-4 rad against each other, 3 mm apart.
///
/// The squared sine of 1e-8 lies below the bound at which segments count as parallel, but far above
/// rounding error: an implementation with a smaller bound finds its closest points near the far end of
/// the edges and puts the force on other vertices. The 1 mm sideways offset keeps the closest points of
/// the triangles off the boundary between two features, so finite differences converge.
fn near_parallel_triangles(origin: Vec3) -> [Vec3; NEAR_PARALLEL_VERTICES] {
    const LENGTH: f32 = 0.02;
    const ANGLE: f32 = 1.0e-4;
    let start = Vec3::new(0.004, 0.003, 0.001);
    [
        origin,
        origin + Vec3::new(LENGTH, 0.0, 0.0),
        origin + Vec3::new(0.011, 0.0, -LENGTH),
        origin + start,
        origin + start + Vec3::new(LENGTH, -LENGTH * ANGLE, 0.0),
        origin + start + Vec3::new(0.009, 0.0, LENGTH),
    ]
}

/// Two small layered sheets a few millimeters apart over a body grid, with a sphere and a capsule
/// touching the upper sheet, and a separate near-parallel triangle pair above them: every kind of
/// contact is active.
///
/// The upper sheet and the body grid are each turned about the vertical axis, so that no closest point
/// sits on the boundary between two features of a triangle or between two parallel edges, where the
/// distance has no second derivative and finite differences do not converge.
fn gradient_scene() -> (Scene, Vec<BodyProxy>) {
    let mut scene = two_sheet_scene(&TwoSheets {
        side: 4,
        spacing: 0.02,
        lower_y: 0.0,
        upper_y: 0.0045,
        ground_quads: 2,
        ground_spacing: 0.05,
        ground_y: -0.003,
        jitter: 0.0004,
    });
    let per_sheet = scene.vertex_count() / 2;
    rotate_y(&mut scene.positions[per_sheet..], 15.0_f32.to_radians());
    rotate_y(&mut scene.body, 30.0_f32.to_radians());
    let upper = &scene.positions[per_sheet..];
    let sphere_radius = 0.02;
    let capsule_radius = 0.01;
    // The sphere rests over an inner vertex of the upper sheet, the capsule along its last row.
    let (row_start, row_end) = (upper[12], upper[15]);
    let along = (row_end - row_start) * 0.1;
    let lift = Vec3::new(0.0, capsule_radius + 0.0012, 0.0);
    let proxies = vec![
        BodyProxy::sphere(
            upper[5] + Vec3::new(0.002, sphere_radius + 0.001, 0.001),
            sphere_radius,
            0.4,
        ),
        BodyProxy::capsule(
            row_start - along + lift,
            row_end + along + lift,
            capsule_radius,
            0.8,
        ),
    ];

    let first = scene.vertex_count() as u32;
    let mut positions = scene.positions;
    positions.extend(near_parallel_triangles(Vec3::new(0.0, 0.1, 0.0)));
    let mut triangles = scene.contact.triangles.clone();
    triangles.push([first, first + 1, first + 2]);
    triangles.push([first + 3, first + 4, first + 5]);
    let mut layers: Vec<u8> = scene.mesh.vertices.iter().map(|v| v.layer).collect();
    layers.extend([0, 0, 0, 1, 1, 1]);
    let pinned = vec![false; positions.len()];
    let scene = build_scene(
        positions,
        &triangles,
        &layers,
        &pinned,
        scene.body,
        scene.body_triangles,
        scene.links,
    );
    (scene, proxies)
}

/// The compute shaders cannot resolve a squared sine below 1e-6, so the reference must not either.
#[test]
fn cloth_near_parallel_edges_take_the_parallel_branch() {
    let [a0, a1, _, b0, b1, _] = near_parallel_triangles(Vec3::ZERO).map(|p| p.as_dvec3());
    let (s, t) = segment_segment_parameters(a0, a1, b0, b1);
    assert!(
        (s - 0.2).abs() < 1e-3 && t == 0.0,
        "edges 1e-4 rad apart: closest at ({s}, {t})"
    );

    // Ten times the bound's angle is an ordinary pair: the closest points are the true ones.
    let direction = DVec3::new(1.0, -0.01, 0.0).normalize();
    let (s, t) = segment_segment_parameters(a0, a1, b0, b0 + 0.02 * direction);
    assert!(
        s > 0.99 && t > 0.75,
        "edges 1e-2 rad apart: closest at ({s}, {t})"
    );
}

/// Positions at the start of the substep for a slip of about `slip` meters per vertex.
fn slipped_start(positions: &[Vec3], slip: f32, salt: u32) -> Vec<Vec3> {
    positions
        .iter()
        .enumerate()
        .map(|(i, p)| *p - jitter(i as u32, salt, slip))
        .collect()
}

/// Slip magnitudes of the gradient tests: none, well inside the smoothed friction zone, and far outside.
const SLIP_CASES: [(&str, f32); 3] = [("zero slip", 0.0), ("micro slip", 1.0e-5), ("large slip", 1.0e-3)];

#[test]
fn cloth_contact_gradients_match_finite_differences() {
    const H: f64 = 2.0e-9;
    let (scene, proxies) = gradient_scene();
    let n = scene.vertex_count();
    let params = roomy_params(n);
    let pairs = extract_pairs_cpu(&scene.contact, &params, &scene.positions, &scene.body);
    assert!(!pairs.vt.is_empty() && !pairs.ee.is_empty());
    assert!(!pairs.body_vt.is_empty() && !pairs.body_ee.is_empty() && !pairs.body_tv.is_empty());

    let x0 = to_f64(&scene.positions);
    let body = to_f64(&scene.body);
    for (case, (label, slip)) in SLIP_CASES.into_iter().enumerate() {
        let start = to_f64(&slipped_start(&scene.positions, slip, 100 + case as u32));
        let body_start = to_f64(&slipped_start(&scene.body, 0.5 * slip, 200 + case as u32));
        let moved: Vec<BodyProxy> = proxies
            .iter()
            .map(|p| {
                p.with_start(
                    p.a - Vec3::new(0.6 * slip, 0.0, 0.3 * slip),
                    p.b - Vec3::new(0.6 * slip, 0.0, 0.3 * slip),
                )
            })
            .collect();
        let energy = |x: &[DVec3], grad: &mut [DVec3]| {
            let state = ContactState {
                positions: x,
                start: &start,
                body: &body,
                body_start: &body_start,
                proxies: &moved,
            };
            contact_energy_and_grad(&scene.contact, &params, &pairs, &state, &x0, grad)
        };

        let mut analytic = vec![DVec3::ZERO; n];
        let e0 = energy(&x0, &mut analytic);
        assert!(e0.is_finite() && e0 > 0.0, "{label}: energy {e0}");
        assert!(
            analytic.iter().all(|g| g.is_finite()),
            "{label}: non-finite gradient"
        );
        let active = analytic.iter().filter(|g| g.length() > 1e-6).count();
        assert!(
            active * 2 > n,
            "{label}: only {active} of {n} vertices feel a contact"
        );

        let mut scratch = x0.clone();
        let mut unused = vec![DVec3::ZERO; n];
        let mut worst = 0.0_f64;
        for v in 0..n {
            for axis in 0..3 {
                let original = scratch[v][axis];
                scratch[v][axis] = original + H;
                let plus = energy(&scratch, &mut unused);
                scratch[v][axis] = original - H;
                let minus = energy(&scratch, &mut unused);
                scratch[v][axis] = original;
                let fd = (plus - minus) / (2.0 * H);
                let exact = analytic[v][axis];
                let error = (exact - fd).abs() / fd.abs().max(exact.abs()).max(1.0);
                worst = worst.max(error);
                assert!(
                    error < 1e-5,
                    "{label}: vertex {v} axis {axis}: analytic {exact:e} against finite difference {fd:e}"
                );
            }
        }
        eprintln!("cloth_contact_gradients_match_finite_differences: {label}: worst error {worst:e}");
    }

    // With no slip the friction term adds nothing: the gradient is the contact gradient alone.
    let frictionless = ContactParams {
        body_friction: 0.0,
        ..params
    };
    let mut no_friction_mesh = scene.contact.clone();
    no_friction_mesh.vertex_friction.iter_mut().for_each(|f| *f = 0.0);
    let smooth: Vec<BodyProxy> = proxies
        .iter()
        .map(|p| BodyProxy { friction: 0.0, ..*p })
        .collect();
    let mut with_friction = vec![DVec3::ZERO; n];
    let mut without_friction = vec![DVec3::ZERO; n];
    let state = ContactState {
        positions: &x0,
        start: &x0,
        body: &body,
        body_start: &body,
        proxies: &proxies,
    };
    contact_energy_and_grad(&scene.contact, &params, &pairs, &state, &x0, &mut with_friction);
    let state = ContactState {
        proxies: &smooth,
        ..state
    };
    contact_energy_and_grad(
        &no_friction_mesh,
        &frictionless,
        &pairs,
        &state,
        &x0,
        &mut without_friction,
    );
    for (a, b) in with_friction.iter().zip(&without_friction) {
        assert!((*a - *b).length() < 1e-12);
    }
}

#[test]
fn cloth_contact_diagonal_bounds_the_step() {
    let (scene, proxies) = gradient_scene();
    let n = scene.vertex_count();
    let params = roomy_params(n);
    let pairs = extract_pairs_cpu(&scene.contact, &params, &scene.positions, &scene.body);
    let x0 = to_f64(&scene.positions);
    let body = to_f64(&scene.body);
    let state = ContactState {
        positions: &x0,
        start: &x0,
        body: &body,
        body_start: &body,
        proxies: &proxies,
    };
    let diagonal = contact_diagonal(&scene.contact, &params, &pairs, &state);
    let mut grad = vec![DVec3::ZERO; n];
    let before = contact_energy_and_grad(&scene.contact, &params, &pairs, &state, &x0, &mut grad);
    assert_eq!(diagonal.len(), n);
    assert!(diagonal.iter().all(|d| d.is_finite() && *d >= 0.0));

    // A step scaled by the diagonal must not raise the contact energy.
    let stepped: Vec<DVec3> = (0..n)
        .map(|i| {
            if diagonal[i] > 0.0 {
                x0[i] - grad[i] / diagonal[i]
            } else {
                x0[i]
            }
        })
        .collect();
    let state = ContactState {
        positions: &stepped,
        ..state
    };
    let mut unused = vec![DVec3::ZERO; n];
    let after = contact_energy_and_grad(&scene.contact, &params, &pairs, &state, &x0, &mut unused);
    assert!(after < before, "energy rose from {before} to {after}");
}

// ---------------------------------------------------------------------------------------------------------
// Step truncation
// ---------------------------------------------------------------------------------------------------------

/// What the truncation test solver needs from a contact implementation, CPU or GPU.
trait ContactBackend {
    /// Records the positions at the start of a substep, the reference of friction slip.
    fn begin_substep(&mut self, start: &[Vec3]);
    /// Extracts pairs around `x` and makes `x` the reference of the truncation ball.
    fn refresh(&mut self, x: &[Vec3]) -> ContactPairs;
    /// Contact and friction gradient at `x`.
    fn gradient(&mut self, x: &[Vec3]) -> Vec<Vec3>;
    /// Truncates the step from `x` to `proposal`: accepted positions, smallest step fraction, refresh flag.
    fn truncate(&mut self, x: &[Vec3], proposal: &[Vec3]) -> (Vec<Vec3>, f32, bool);
}

struct CpuBackend<'a> {
    scene: &'a Scene,
    params: ContactParams,
    dat: DatParams,
    start: Vec<DVec3>,
    x_ref: Vec<Vec3>,
    pairs: ContactPairs,
}

impl<'a> CpuBackend<'a> {
    fn new(scene: &'a Scene) -> Self {
        Self {
            scene,
            params: roomy_params(scene.vertex_count()),
            dat: DatParams::default(),
            start: to_f64(&scene.positions),
            x_ref: scene.positions.clone(),
            pairs: ContactPairs::default(),
        }
    }
}

impl ContactBackend for CpuBackend<'_> {
    fn begin_substep(&mut self, start: &[Vec3]) {
        self.start = to_f64(start);
    }

    fn refresh(&mut self, x: &[Vec3]) -> ContactPairs {
        self.x_ref = x.to_vec();
        self.pairs = extract_pairs_cpu(&self.scene.contact, &self.params, x, &self.scene.body);
        self.pairs.clone()
    }

    fn gradient(&mut self, x: &[Vec3]) -> Vec<Vec3> {
        let positions = to_f64(x);
        let body = to_f64(&self.scene.body);
        let state = ContactState {
            positions: &positions,
            start: &self.start,
            body: &body,
            body_start: &body,
            proxies: &[],
        };
        let mut grad = vec![DVec3::ZERO; x.len()];
        contact_energy_and_grad(
            &self.scene.contact,
            &self.params,
            &self.pairs,
            &state,
            &positions,
            &mut grad,
        );
        grad.iter().map(|g| g.as_vec3()).collect()
    }

    fn truncate(&mut self, x: &[Vec3], proposal: &[Vec3]) -> (Vec<Vec3>, f32, bool) {
        let state = DatState {
            positions: x,
            proposal,
            x_ref: &self.x_ref,
            body: &self.scene.body,
            proxies: &[],
        };
        let out = truncate_cpu(&self.scene.contact, &self.pairs, &self.dat, &state);
        let least = out.alpha.iter().copied().fold(1.0_f32, f32::min);
        (out.next, least, out.refresh_needed)
    }
}

/// Moves linked vertices toward their rest distance, a few Gauss-Seidel sweeps over all links.
fn project_links(points: &mut [Vec3], links: &[(u32, u32, f32)], pinned: &[bool], sweeps: usize) {
    for _ in 0..sweeps {
        for &(a, b, rest) in links {
            let (a, b) = (a as usize, b as usize);
            let (wa, wb) = (f32::from(u8::from(!pinned[a])), f32::from(u8::from(!pinned[b])));
            if wa + wb == 0.0 {
                continue;
            }
            let delta = points[b] - points[a];
            let length = delta.length();
            if length < 1e-9 {
                continue;
            }
            let correction = (length - rest) / (length * (wa + wb)) * delta;
            points[a] += wa * correction;
            points[b] -= wb * correction;
        }
    }
}

/// Totals of one truncation scenario.
struct ScenarioReport {
    intersections: u64,
    least_alpha: f32,
    dropped: u64,
    refreshes: u32,
    final_positions: Vec<Vec3>,
}

/// Runs the scenario with a small implicit solver: per iteration one diagonally scaled step on inertia
/// plus contact, link projection, then truncation. Triangle intersections of cloth and body are counted
/// after every substep.
fn run_truncation_scenario(
    scene: &Scene,
    backend: &mut dyn ContactBackend,
    mut velocity: Vec<Vec3>,
    extra_acceleration: &[Vec3],
    substeps: usize,
) -> ScenarioReport {
    let n = scene.vertex_count();
    let dt = DEFAULT_DT;
    let gravity = Vec3::from_array(DEFAULT_GRAVITY);
    let params = roomy_params(n);
    let pinned = &scene.contact.vertex_pinned;
    let stiffness: Vec<f32> = scene.mesh.vertices.iter().map(|v| v.mass / (dt * dt)).collect();
    let body = to_f64(&scene.body);
    let all_triangles = scene.combined_triangles();

    let mut x = scene.positions.clone();
    let mut pairs = ContactPairs::default();
    let mut need_refresh = true;
    let mut report = ScenarioReport {
        intersections: 0,
        least_alpha: 1.0,
        dropped: 0,
        refreshes: 0,
        final_positions: Vec::new(),
    };
    assert_eq!(
        count_triangle_intersections(&scene.combined_positions(&x), &all_triangles, &[]),
        0,
        "the scenario must start free of intersections"
    );

    for _ in 0..substeps {
        let start = x.clone();
        backend.begin_substep(&start);
        let start_f64 = to_f64(&start);
        let inertial: Vec<Vec3> = (0..n)
            .map(|i| {
                if pinned[i] {
                    x[i]
                } else {
                    x[i] + dt * velocity[i] + dt * dt * (gravity + extra_acceleration[i])
                }
            })
            .collect();
        for _ in 0..SOLVER_ITERATIONS {
            if need_refresh {
                pairs = backend.refresh(&x);
                report.dropped += u64::from(pairs.stats.dropped_contact_pairs);
                report.dropped += u64::from(pairs.stats.traversal_stack_overflows);
                report.refreshes += 1;
            }
            let grad = backend.gradient(&x);
            let positions = to_f64(&x);
            let state = ContactState {
                positions: &positions,
                start: &start_f64,
                body: &body,
                body_start: &body,
                proxies: &[],
            };
            let diagonal = contact_diagonal(&scene.contact, &params, &pairs, &state);
            let mut proposal: Vec<Vec3> = (0..n)
                .map(|i| {
                    if pinned[i] {
                        x[i]
                    } else {
                        let force = stiffness[i] * (x[i] - inertial[i]) + grad[i];
                        x[i] - force / (stiffness[i] + diagonal[i] as f32)
                    }
                })
                .collect();
            project_links(&mut proposal, &scene.links, pinned, 4);
            let (next, least, refresh) = backend.truncate(&x, &proposal);
            assert!(
                next.iter().all(|p| p.is_finite()),
                "truncation produced a non-finite position"
            );
            x = next;
            report.least_alpha = report.least_alpha.min(least);
            need_refresh = refresh;
        }
        for i in 0..n {
            velocity[i] = 0.98 * (x[i] - start[i]) / dt;
        }
        report.intersections += u64::from(count_triangle_intersections(
            &scene.combined_positions(&x),
            &all_triangles,
            &[],
        ));
    }
    report.final_positions = x;
    report
}

/// Two layers over a flat body grid: the upper one is thrown down fast enough to pass through the lower
/// one within a few substeps if nothing limits the step.
fn drop_scenario() -> (Scene, Vec<Vec3>, Vec<Vec3>) {
    let scene = two_sheet_scene(&TwoSheets {
        side: 8,
        spacing: 0.02,
        lower_y: 0.03,
        upper_y: 0.06,
        ground_quads: 4,
        ground_spacing: 0.06,
        ground_y: 0.0,
        jitter: 0.0,
    });
    let per_sheet = scene.vertex_count() / 2;
    let mut velocity = vec![Vec3::ZERO; per_sheet];
    velocity.extend(vec![Vec3::new(0.0, -6.0, 0.0); per_sheet]);
    let extra = vec![Vec3::ZERO; 2 * per_sheet];
    (scene, velocity, extra)
}

/// A U-folded sheet resting just above a flat body grid with its fold pinned: the upper flap is pressed
/// down onto the lower one at fifteen times gravity.
fn compression_scenario() -> (Scene, Vec<Vec3>, Vec<Vec3>) {
    let flat_cols = 7;
    let arc_points = 2;
    let scene = fold_scene(&Fold {
        nz: 6,
        flat_cols,
        spacing: 0.02,
        gap: 0.03,
        arc_points,
        pin_fold: true,
        ground_y: -0.006,
        ground_tilt: 0.0,
        jitter: 0.0,
    });
    let nx = 2 * flat_cols + 2 + arc_points;
    let n = scene.vertex_count();
    let press = Vec3::new(0.0, -15.0 * 9.81, 0.0);
    let extra = (0..n)
        .map(|index| {
            if index % nx > flat_cols + arc_points + 1 {
                press
            } else {
                Vec3::ZERO
            }
        })
        .collect();
    (scene, vec![Vec3::ZERO; n], extra)
}

fn assert_layers_stayed_apart(label: &str, scene: &Scene, report: &ScenarioReport) {
    assert_eq!(
        report.intersections, 0,
        "{label}: triangle intersections over the run"
    );
    assert_eq!(report.dropped, 0, "{label}: contact pairs were dropped");
    assert!(
        report.least_alpha < 1.0,
        "{label}: no step was ever truncated, so the scenario does not exercise truncation"
    );
    assert!(
        report.refreshes >= 2,
        "{label}: the broad phase was refreshed {} times",
        report.refreshes
    );
    let ground_y = scene.body.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max);
    for (i, p) in report.final_positions.iter().enumerate() {
        assert!(
            p.y > ground_y,
            "{label}: vertex {i} ended below the body at y = {}",
            p.y
        );
    }
    eprintln!(
        "cloth_truncation_keeps_layers_apart: {label}: least alpha {}, {} refreshes",
        report.least_alpha, report.refreshes
    );
}

#[test]
fn cloth_truncation_keeps_layers_apart() {
    let (scene, velocity, extra) = drop_scenario();
    let mut backend = CpuBackend::new(&scene);
    let report = run_truncation_scenario(&scene, &mut backend, velocity, &extra, TRUNCATION_SUBSTEPS);
    assert_layers_stayed_apart("cpu two-layer drop", &scene, &report);
    // The upper layer came to rest on the lower one instead of passing through it.
    let per_sheet = scene.vertex_count() / 2;
    let lower = report.final_positions[..per_sheet]
        .iter()
        .map(|p| p.y)
        .fold(f32::NEG_INFINITY, f32::max);
    let upper = report.final_positions[per_sheet..]
        .iter()
        .map(|p| p.y)
        .fold(f32::INFINITY, f32::min);
    assert!(
        upper > lower,
        "upper layer at {upper} ended below the lower layer at {lower}"
    );

    let (scene, velocity, extra) = compression_scenario();
    let mut backend = CpuBackend::new(&scene);
    let report = run_truncation_scenario(&scene, &mut backend, velocity, &extra, TRUNCATION_SUBSTEPS);
    assert_layers_stayed_apart("cpu fold under compression", &scene, &report);
}

#[test]
fn cloth_truncation_requests_refresh() {
    let (scene, _) = gradient_scene();
    let n = scene.vertex_count();
    let params = roomy_params(n);
    let dat = DatParams::default();
    assert!((dat.truncation_radius - DEFAULT_TRUNCATION_RADIUS).abs() < 1e-9);
    assert!((dat.refresh_radius - DEFAULT_REFRESH_RADIUS).abs() < 1e-9);
    let x = scene.positions.clone();
    let pairs = extract_pairs_cpu(&scene.contact, &params, &x, &scene.body);
    let truncate = |proposal: &[Vec3], x_ref: &[Vec3]| {
        let state = DatState {
            positions: &x,
            proposal,
            x_ref,
            body: &scene.body,
            proxies: &[],
        };
        truncate_cpu(&scene.contact, &pairs, &dat, &state)
    };

    // No motion: nothing is truncated and no refresh is requested.
    let still = truncate(&x, &x);
    assert_eq!(still.next, x);
    assert!(still.alpha.iter().all(|a| *a == 1.0));
    assert!(!still.refresh_needed);

    // A corner vertex of the upper sheet moving up and away from everything: free until the refresh radius.
    let corner = n - NEAR_PARALLEL_VERTICES - 1;
    let lift = |amount: f32| {
        let mut proposal = x.clone();
        proposal[corner].y += amount;
        proposal
    };
    let short = truncate(&lift(0.005), &x);
    assert!((short.next[corner] - lift(0.005)[corner]).length() < 1e-7);
    assert!(!short.refresh_needed);
    let far = truncate(&lift(0.007), &x);
    assert!((far.next[corner] - lift(0.007)[corner]).length() < 1e-7);
    assert!(
        far.refresh_needed,
        "displacement beyond the refresh radius must request a refresh"
    );
    let beyond = truncate(&lift(0.02), &x);
    let moved = (beyond.next[corner] - x[corner]).length();
    assert!(
        (moved - dat.truncation_radius).abs() < 1e-6,
        "ball clamp left the vertex {moved} m away"
    );
    assert!(beyond.refresh_needed);

    // The ball is centered on the reference positions, not on the current ones.
    let mut x_ref = x.clone();
    x_ref[corner].y -= 0.008;
    let clamped = truncate(&lift(0.004), &x_ref);
    let from_ref = (clamped.next[corner] - x_ref[corner]).length();
    assert!(
        (from_ref - dat.truncation_radius).abs() < 1e-6,
        "vertex ended {from_ref} m from its reference"
    );
    // A vertex already outside the ball does not move at all.
    x_ref[corner].y -= 0.001;
    let frozen = truncate(&lift(0.004), &x_ref);
    assert_eq!(frozen.next[corner], x[corner]);

    // Pushing the upper sheet through the lower one: every crossing step is cut short, a refresh is
    // requested, and the result is free of intersections. The even push would carry the sheet all the way
    // to the other side, where nothing intersects any more; the slanted one would leave it stuck halfway.
    let side = 4;
    let per_sheet = side * side;
    assert_eq!(n, 2 * per_sheet + NEAR_PARALLEL_VERTICES);
    let upper = per_sheet..2 * per_sheet;
    let triangles = scene.combined_triangles();
    let intersections =
        |points: &[Vec3]| count_triangle_intersections(&scene.combined_positions(points), &triangles, &[]);
    let lower_top = x[..per_sheet].iter().map(|p| p.y).fold(f32::MIN, f32::max);
    assert_eq!(intersections(&x), 0);
    for slanted in [false, true] {
        let mut crossing = x.clone();
        for (i, p) in crossing[upper.clone()].iter_mut().enumerate() {
            let share = if slanted {
                (i % side) as f32 / (side - 1) as f32
            } else {
                1.0
            };
            p.y -= 0.008 * share;
        }
        if slanted {
            assert!(intersections(&crossing) > 0);
        }
        let cut = truncate(&crossing, &x);
        assert!(cut.refresh_needed, "slanted {slanted}");
        assert!(
            cut.alpha[upper.clone()].iter().any(|a| *a < 1.0),
            "slanted {slanted}"
        );
        assert_eq!(intersections(&cut.next), 0, "slanted {slanted}");
        // The inner vertices lie over the lower sheet, so they have to end above it.
        for inner in [5, 6, 9, 10] {
            let y = cut.next[per_sheet + inner].y;
            assert!(
                y > lower_top,
                "slanted {slanted}: inner vertex {inner} went through, from {} to {y}",
                x[per_sheet + inner].y
            );
        }
        for (i, a) in cut.alpha.iter().enumerate() {
            assert!((0.0..=1.0).contains(a), "vertex {i}: step fraction {a}");
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// Shader limits
// ---------------------------------------------------------------------------------------------------------

#[test]
fn cloth_contact_shaders_stay_inside_limits() {
    assert_eq!(LBVH_SHADERS.len(), 5);
    assert_eq!(CONTACT_SHADERS.len(), 5);
    assert_eq!(DAT_SHADERS.len(), 3);
    let workgroup = format!("@workgroup_size({WORKGROUP_SIZE}, 1, 1)");
    for &(name, source) in LBVH_SHADERS.iter().chain(CONTACT_SHADERS).chain(DAT_SHADERS) {
        let code: String = source
            .lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            source.starts_with("// SPDX-License-Identifier: MPL-2.0"),
            "{name}: missing license header"
        );
        assert!(code.contains("@compute"), "{name}: no compute entry point");
        let entry_points = code.matches("@compute").count();
        assert_eq!(
            code.matches(workgroup.as_str()).count(),
            entry_points,
            "{name}: every entry point must declare {workgroup}"
        );
        let storage = code.matches("var<storage").count();
        assert!(
            (1..=MAX_STORAGE_BUFFERS_PER_STAGE).contains(&storage),
            "{name}: {storage} storage buffers"
        );
        for forbidden in [
            "var<workgroup>",
            "atomic<f32>",
            "atomic<i64>",
            "atomic<u64>",
            "enable ",
            "isnan(",
            "isinf(",
            "f16",
            "f64",
        ] {
            assert!(
                !code.contains(forbidden),
                "{name}: uses {forbidden}, which core WGSL here must not"
            );
        }
        // A function-local variable of array or struct type becomes a layout-decorated SPIR-V function
        // variable, which Vulkan validation rejects.
        for line in code.lines().map(str::trim_start) {
            let local_aggregate = line
                .strip_prefix("var ")
                .and_then(|rest| rest.split_once(": "))
                .is_some_and(|(_, ty)| {
                    ty.starts_with("array<") || ty.starts_with(|c: char| c.is_ascii_uppercase())
                });
            assert!(
                !local_aggregate,
                "{name}: function-local array or struct variable: {line}"
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// GPU
// ---------------------------------------------------------------------------------------------------------

#[cfg(feature = "cloth-gpu")]
mod gpu_tests {
    use std::sync::{Mutex, OnceLock};

    use glam::{DVec3, Vec3};
    use regia_physics::cloth::learned::contact::{
        BodyProxy, ContactPairs, ContactParams, ContactState, GpuContact, contact_energy_and_grad,
        count_triangle_intersections, read_buffer_vec3s, read_status_flags,
    };
    use regia_physics::cloth::learned::dat::{DatParams, DatState, GpuDat, truncate_cpu};
    use regia_physics::cloth::learned::gpu_energy::GpuEnergyEvaluator;
    use regia_physics::cloth::learned::lbvh::{Aabb, GpuLbvh, LBVH_LEAF, Lbvh, LbvhPipelines};
    use regia_physics::cloth::learned::{
        FLAG_ACCUM_CLAMPED, FLAG_NON_FINITE, FLAG_REFRESH_NEEDED, LearnedEnergyParams, LearnedEnergyState,
    };

    use super::{
        ContactBackend, SLIP_CASES, Scene, TRUNCATION_SUBSTEPS, assert_full_recall,
        assert_layers_stayed_apart, assert_two_ring_exclusion, compression_scenario, drop_scenario,
        exclusion_scene, gradient_scene, jitter, recall_scene, roomy_params, run_truncation_scenario,
        slipped_start, to_f64,
    };

    struct HeadlessGpu {
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter_name: String,
        backend: wgpu::Backend,
    }

    fn shared_gpu() -> &'static HeadlessGpu {
        static GPU: OnceLock<HeadlessGpu> = OnceLock::new();
        static INIT_LOCK: Mutex<()> = Mutex::new(());
        GPU.get_or_init(|| {
            let _guard = INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
            desc.backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::PRIMARY);
            let instance = wgpu::Instance::new(desc);
            let adapter =
                regia_core::tasks::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: None,
                    force_fallback_adapter: false,
                    ..Default::default()
                }))
                .or_else(|_| {
                    regia_core::tasks::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::LowPower,
                        compatible_surface: None,
                        force_fallback_adapter: true,
                        ..Default::default()
                    }))
                })
                .expect("headless wgpu adapter (lavapipe or hardware GPU)");
            let info = adapter.get_info();
            let (device, queue) =
                regia_core::tasks::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                    label: Some("cloth_learned_contact_test"),
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
                    ..Default::default()
                }))
                .expect("wgpu device");
            HeadlessGpu {
                device,
                queue,
                adapter_name: info.name,
                backend: info.backend,
            }
        })
    }

    /// The GPU objects of one scene: energy buffers, contact, and truncation.
    struct GpuScene {
        gpu: &'static HeadlessGpu,
        evaluator: GpuEnergyEvaluator,
        contact: GpuContact,
        dat: GpuDat,
    }

    impl GpuScene {
        fn new(scene: &Scene, params: &ContactParams, proxies: &[BodyProxy]) -> Self {
            let gpu = shared_gpu();
            let evaluator = GpuEnergyEvaluator::new(&gpu.device, &scene.mesh).expect("energy evaluator");
            let mut contact = GpuContact::new(&gpu.device, &scene.contact, params, evaluator.buffers())
                .expect("contact buffers and pipelines");
            let dat = GpuDat::new(&gpu.device, &contact, evaluator.buffers(), &DatParams::default())
                .expect("truncation buffers and pipelines");
            contact
                .write_body(&gpu.queue, &scene.body, &scene.body)
                .expect("body upload");
            contact.write_proxies(&gpu.queue, proxies).expect("proxy upload");
            let this = Self {
                gpu,
                evaluator,
                contact,
                dat,
            };
            this.write_positions(&scene.positions);
            this.contact
                .write_substep_start(&gpu.queue, &scene.positions)
                .expect("start upload");
            this
        }

        fn write_positions(&self, x: &[Vec3]) {
            let state = LearnedEnergyState {
                positions: x.to_vec(),
                x_inertial: x.to_vec(),
                targets: x.to_vec(),
                f_wind: vec![Vec3::ZERO; x.len()],
            };
            self.evaluator
                .update_state(&self.gpu.queue, &state, &LearnedEnergyParams::default())
                .expect("state upload");
        }

        fn encoder(&self) -> wgpu::CommandEncoder {
            self.gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("cloth_learned_contact_test"),
                })
        }

        fn refresh_pairs(&mut self, x: &[Vec3]) -> ContactPairs {
            self.write_positions(x);
            let mut encoder = self.encoder();
            self.contact.encode_refresh(&mut encoder).expect("refresh passes");
            self.gpu.queue.submit([encoder.finish()]);
            self.contact
                .read_pairs(&self.gpu.device, &self.gpu.queue)
                .expect("pair readback")
        }

        fn contact_gradient(&self, x: &[Vec3]) -> Vec<Vec3> {
            self.write_positions(x);
            let mut encoder = self.encoder();
            self.evaluator.encode_clear(&mut encoder).expect("clear pass");
            self.contact
                .encode_contact_gradients(&mut encoder)
                .expect("contact passes");
            self.evaluator.encode_resolve(&mut encoder).expect("resolve pass");
            self.gpu.queue.submit([encoder.finish()]);
            let buffers = self.evaluator.buffers();
            read_buffer_vec3s(&self.gpu.device, &self.gpu.queue, &buffers.grad_out, x.len())
                .expect("gradient readback")
        }

        fn status_flags(&self) -> u32 {
            read_status_flags(&self.gpu.device, &self.gpu.queue, self.evaluator.buffers())
                .expect("status readback")
        }

        fn truncate_step(&self, x: &[Vec3], proposal: &[Vec3]) -> (Vec<Vec3>, Vec<f32>, bool) {
            self.write_positions(x);
            self.dat
                .write_proposal(&self.gpu.queue, proposal)
                .expect("proposal upload");
            let mut encoder = self.encoder();
            self.evaluator.encode_clear(&mut encoder).expect("clear pass");
            self.dat.encode_truncate(&mut encoder).expect("truncation passes");
            self.gpu.queue.submit([encoder.finish()]);
            let next = self
                .dat
                .read_next(&self.gpu.device, &self.gpu.queue)
                .expect("position readback");
            let alpha = self
                .dat
                .read_alpha(&self.gpu.device, &self.gpu.queue)
                .expect("alpha readback");
            let flags = self.status_flags();
            assert_eq!(
                flags & FLAG_NON_FINITE,
                0,
                "truncation raised the non-finite flag"
            );
            (next, alpha, flags & FLAG_REFRESH_NEEDED != 0)
        }
    }

    impl ContactBackend for GpuScene {
        fn begin_substep(&mut self, start: &[Vec3]) {
            self.contact
                .write_substep_start(&self.gpu.queue, start)
                .expect("start upload");
        }

        fn refresh(&mut self, x: &[Vec3]) -> ContactPairs {
            self.refresh_pairs(x)
        }

        fn gradient(&mut self, x: &[Vec3]) -> Vec<Vec3> {
            self.contact_gradient(x)
        }

        fn truncate(&mut self, x: &[Vec3], proposal: &[Vec3]) -> (Vec<Vec3>, f32, bool) {
            let (next, alpha, refresh) = self.truncate_step(x, proposal);
            (next, alpha.iter().copied().fold(1.0_f32, f32::min), refresh)
        }
    }

    #[test]
    fn lbvh_gpu_tree_is_valid_and_complete() {
        let gpu = shared_gpu();
        let scene = recall_scene();
        let inflate = 0.01_f32;
        let points: Vec<[f32; 4]> = scene.positions.iter().map(|p| [p.x, p.y, p.z, 0.0]).collect();
        let prims: Vec<[u32; 4]> = scene
            .contact
            .triangles
            .iter()
            .map(|t| [t[0], t[1], t[2], 0])
            .collect();
        let upload = |label: &str, bytes: &[u8]| {
            let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: bytes.len() as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            gpu.queue.write_buffer(&buffer, 0, bytes);
            buffer
        };
        let point_bytes: Vec<u8> = points.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
        let prim_bytes: Vec<u8> = prims.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
        let point_buffer = upload("test_points", &point_bytes);
        let prim_buffer = upload("test_prims", &prim_bytes);

        let pipelines = LbvhPipelines::new(&gpu.device);
        let tree = GpuLbvh::new(
            &gpu.device,
            &pipelines,
            &point_buffer,
            &prim_buffer,
            prims.len() as u32,
            0,
            inflate,
        )
        .expect("tree buffers");
        for pass in 0..2 {
            let mut encoder = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("lbvh_test"),
                });
            if pass == 0 {
                tree.encode_build(&pipelines, &mut encoder).expect("build passes");
            } else {
                tree.encode_refit(&pipelines, &mut encoder).expect("refit passes");
            }
            gpu.queue.submit([encoder.finish()]);
            let nodes = tree.read_nodes(&gpu.device, &gpu.queue).expect("node readback");
            let n = prims.len();
            assert_eq!(nodes.len(), 2 * n - 1);

            // Every primitive is exactly one leaf reachable from the root, and every node box holds its
            // children and the primitive it stands for.
            let boxes: Vec<Aabb> = scene
                .contact
                .triangles
                .iter()
                .map(|t| Aabb::from_points(&t.map(|v| scene.positions[v as usize])).inflated(inflate - 1e-6))
                .collect();
            let mut seen = vec![false; n];
            let mut stack = vec![0_u32];
            while let Some(index) = stack.pop() {
                let node = nodes[index as usize];
                let node_box = Aabb {
                    min: Vec3::from_array(node.aabb_min),
                    max: Vec3::from_array(node.aabb_max),
                };
                if node.right == LBVH_LEAF {
                    let prim = node.left as usize;
                    assert!(!seen[prim], "primitive {prim} appears in two leaves");
                    seen[prim] = true;
                    assert!(
                        node_box.contains(&boxes[prim]),
                        "leaf box of primitive {prim} does not hold it"
                    );
                    continue;
                }
                for child in [node.left, node.right] {
                    let c = nodes[child as usize];
                    let child_box = Aabb {
                        min: Vec3::from_array(c.aabb_min),
                        max: Vec3::from_array(c.aabb_max),
                    };
                    assert!(
                        node_box.contains(&child_box),
                        "node {index} does not hold child {child}"
                    );
                    stack.push(child);
                }
            }
            assert!(
                seen.iter().all(|s| *s),
                "a primitive is not reachable from the root"
            );
        }
        // The reference builds the same number of nodes from the same boxes.
        let reference = Lbvh::build(
            &scene
                .contact
                .triangles
                .iter()
                .map(|t| Aabb::from_points(&t.map(|v| scene.positions[v as usize])).inflated(inflate))
                .collect::<Vec<_>>(),
        );
        assert_eq!(reference.nodes.len(), 2 * prims.len() - 1);
        eprintln!(
            "lbvh_gpu_tree_is_valid_and_complete: adapter {} ({:?})",
            gpu.adapter_name, gpu.backend
        );
    }

    // Coincident point primitives force the index tie-break across sort blocks and workgroups.
    // Moving all of them between refits makes a stale bound observable even if it was conservative.
    #[test]
    fn lbvh_gpu_refits_moving_leaves_with_equal_keys() {
        use wgpu::util::DeviceExt;

        let gpu = shared_gpu();
        let pipelines = LbvhPipelines::new(&gpu.device);
        for count in [1_u32, 513] {
            let prims: Vec<_> = (0..count).map(|i| [i, i, i, 0]).collect();
            let mut points = vec![[0.0_f32; 4]; count as usize];
            let prim_buffer = gpu.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("point_primitives"),
                contents: bytemuck::cast_slice(&prims),
                usage: wgpu::BufferUsages::STORAGE,
            });
            let point_buffer = gpu.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("moving_points"),
                contents: bytemuck::cast_slice(&points),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            });
            let tree = GpuLbvh::new(
                &gpu.device,
                &pipelines,
                &point_buffer,
                &prim_buffer,
                count,
                0,
                0.0,
            )
            .expect("point tree");
            let mut reference = Lbvh::default();
            for (pass, scale) in [0.0, 1.0, -1.0, 0.0].into_iter().enumerate() {
                for (i, point) in points.iter_mut().enumerate() {
                    let k = (i + 1) as f32 * scale;
                    *point = [k, -k, k * 2.0, 0.0];
                }
                gpu.queue
                    .write_buffer(&point_buffer, 0, bytemuck::cast_slice(&points));
                let boxes: Vec<_> = points
                    .iter()
                    .map(|p| Aabb::from_points(&[Vec3::from_slice(p)]))
                    .collect();
                let mut encoder = gpu.device.create_command_encoder(&Default::default());
                if pass == 0 {
                    reference = Lbvh::build(&boxes);
                    tree.encode_build(&pipelines, &mut encoder).expect("build");
                } else {
                    reference.refit(&boxes);
                    tree.encode_refit(&pipelines, &mut encoder).expect("refit");
                }
                gpu.queue.submit([encoder.finish()]);
                let nodes = tree.read_nodes(&gpu.device, &gpu.queue).expect("node readback");
                assert_eq!(nodes.len(), reference.nodes.len());
                for (i, (got, expected)) in nodes.iter().zip(&reference.nodes).enumerate() {
                    assert_eq!(got, expected, "count {count}, pass {pass}, node {i}");
                }
            }
        }
    }

    #[test]
    fn cloth_contact_finds_every_pair() {
        let scene = recall_scene();
        let params = roomy_params(scene.vertex_count());
        let mut gpu_scene = GpuScene::new(&scene, &params, &[]);
        let found = gpu_scene.refresh_pairs(&scene.positions);
        assert_full_recall("gpu", &found, &scene, &scene.positions);
        // A second refresh over the same positions reports the same pairs in the same order.
        let again = gpu_scene.refresh_pairs(&scene.positions);
        assert_eq!(found, again);
        eprintln!(
            "cloth_contact_finds_every_pair: adapter {} ({:?}), {} pairs",
            gpu_scene.gpu.adapter_name,
            gpu_scene.gpu.backend,
            found.stats.pair_count()
        );
    }

    #[test]
    fn cloth_contact_two_ring_exclusion() {
        let scene = exclusion_scene();
        let params = roomy_params(scene.vertex_count());
        let mut gpu_scene = GpuScene::new(&scene, &params, &[]);
        let found = gpu_scene.refresh_pairs(&scene.positions);
        assert_two_ring_exclusion("gpu", &found, &scene);
        assert!(found.body_vt.is_empty() && found.body_ee.is_empty() && found.body_tv.is_empty());
    }

    #[test]
    fn cloth_contact_overflow_is_counted() {
        let scene = recall_scene();
        let full =
            GpuScene::new(&scene, &roomy_params(scene.vertex_count()), &[]).refresh_pairs(&scene.positions);
        let tiny = ContactParams {
            max_vt_pairs: 8,
            max_ee_pairs: 8,
            ..ContactParams::for_vertex_count(scene.vertex_count())
        };
        let gpu = shared_gpu();
        let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut gpu_scene = GpuScene::new(&scene, &tiny, &[]);
        let first = gpu_scene.refresh_pairs(&scene.positions);
        let second = gpu_scene.refresh_pairs(&scene.positions);
        let error = regia_core::tasks::block_on(scope.pop());
        assert!(error.is_none(), "device error with a tiny pair buffer: {error:?}");

        assert_eq!(first, second, "overflow must drop the same pairs on every run");
        assert!(first.vt.len() <= 8 && first.body_vt.len() <= 8 && first.body_tv.len() <= 8);
        assert!(first.ee.len() <= 8 && first.body_ee.len() <= 8);
        assert!(first.stats.dropped_contact_pairs > 0);
        assert_eq!(
            first.stats.dropped_contact_pairs,
            full.stats.pair_count() - first.stats.pair_count(),
            "every pair that did not fit is counted, and nothing else"
        );
        assert_eq!(first.vt[..], full.vt[..first.vt.len()]);
        assert_eq!(first.ee[..], full.ee[..first.ee.len()]);

        // The passes that consume the pair buffers stay inside them too.
        let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let grad = gpu_scene.contact_gradient(&scene.positions);
        let (next, _, _) = gpu_scene.truncate_step(&scene.positions, &scene.positions);
        let error = regia_core::tasks::block_on(scope.pop());
        assert!(
            error.is_none(),
            "device error consuming a tiny pair buffer: {error:?}"
        );
        assert!(grad.iter().all(|g| g.is_finite()));
        assert_eq!(next.len(), scene.vertex_count());
    }

    #[test]
    fn cloth_contact_gradients_match_cpu() {
        let (scene, proxies) = gradient_scene();
        let n = scene.vertex_count();
        let params = roomy_params(n);
        let x = &scene.positions;
        let x_f64 = to_f64(x);
        let body = to_f64(&scene.body);
        for (case, (label, slip)) in SLIP_CASES.into_iter().enumerate() {
            let start = slipped_start(x, slip, 100 + case as u32);
            let body_start = slipped_start(&scene.body, 0.5 * slip, 200 + case as u32);
            let shift = Vec3::new(0.6 * slip, 0.0, 0.3 * slip);
            let moved: Vec<BodyProxy> = proxies
                .iter()
                .map(|p| p.with_start(p.a - shift, p.b - shift))
                .collect();

            let mut gpu_scene = GpuScene::new(&scene, &params, &moved);
            gpu_scene
                .contact
                .write_body(&gpu_scene.gpu.queue, &scene.body, &body_start)
                .expect("body upload");
            gpu_scene
                .contact
                .write_substep_start(&gpu_scene.gpu.queue, &start)
                .expect("start upload");
            let pairs = gpu_scene.refresh_pairs(x);
            let gpu_grad = gpu_scene.contact_gradient(x);
            let flags = gpu_scene.status_flags();
            assert_eq!(
                flags & (FLAG_NON_FINITE | FLAG_ACCUM_CLAMPED),
                0,
                "{label}: status flags {flags:#x}"
            );

            let start_f64 = to_f64(&start);
            let body_start_f64 = to_f64(&body_start);
            let state = ContactState {
                positions: &x_f64,
                start: &start_f64,
                body: &body,
                body_start: &body_start_f64,
                proxies: &moved,
            };
            let mut cpu_grad = vec![DVec3::ZERO; n];
            contact_energy_and_grad(&scene.contact, &params, &pairs, &state, &x_f64, &mut cpu_grad);
            let mut worst = 0.0_f64;
            let mut active = 0;
            for v in 0..n {
                assert!(
                    gpu_grad[v].is_finite(),
                    "{label}: vertex {v}: non-finite gradient"
                );
                if cpu_grad[v].length() > 1e-6 {
                    active += 1;
                }
                for axis in 0..3 {
                    let exact = cpu_grad[v][axis];
                    let got = f64::from(gpu_grad[v][axis]);
                    let error = (exact - got).abs();
                    worst = worst.max(error);
                    assert!(
                        error <= 1e-5 || error <= 1e-4 * exact.abs(),
                        "{label}: vertex {v} axis {axis}: gpu {got:e} against cpu {exact:e}"
                    );
                }
            }
            assert!(
                active * 2 > n,
                "{label}: only {active} of {n} vertices feel a contact"
            );
            eprintln!(
                "cloth_contact_gradients_match_cpu: {label}: adapter {} ({:?}), worst absolute error {worst:e}",
                gpu_scene.gpu.adapter_name, gpu_scene.gpu.backend
            );
        }
    }

    #[test]
    fn cloth_truncation_matches_cpu() {
        let (scene, proxies) = gradient_scene();
        let n = scene.vertex_count();
        let params = roomy_params(n);
        let x = &scene.positions;
        let mut gpu_scene = GpuScene::new(&scene, &params, &proxies);
        let pairs = gpu_scene.refresh_pairs(x);
        let triangles = scene.combined_triangles();
        for (round, reach) in [0.0_f32, 0.002, 0.006, 0.03].into_iter().enumerate() {
            let proposal: Vec<Vec3> = x
                .iter()
                .enumerate()
                .map(|(i, p)| *p + jitter(i as u32, 900 + round as u32, reach))
                .collect();
            let (next, alpha, refresh) = gpu_scene.truncate_step(x, &proposal);
            let state = DatState {
                positions: x,
                proposal: &proposal,
                x_ref: x,
                body: &scene.body,
                proxies: &proxies,
            };
            let cpu = truncate_cpu(&scene.contact, &pairs, &DatParams::default(), &state);
            assert_eq!(refresh, cpu.refresh_needed, "reach {reach}: refresh flag");
            for v in 0..n {
                assert!(
                    (alpha[v] - cpu.alpha[v]).abs() < 1e-4,
                    "reach {reach}: vertex {v}: step fraction {} against {}",
                    alpha[v],
                    cpu.alpha[v]
                );
                assert!(
                    (next[v] - cpu.next[v]).length() < 2e-6,
                    "reach {reach}: vertex {v}: position {} against {}",
                    next[v],
                    cpu.next[v]
                );
            }
            assert_eq!(
                count_triangle_intersections(&scene.combined_positions(&next), &triangles, &[]),
                0,
                "reach {reach}: truncated step intersects"
            );
            if reach == 0.0 {
                assert!(!refresh && alpha.iter().all(|a| *a == 1.0));
            }
        }
    }

    #[test]
    fn cloth_truncation_keeps_layers_apart() {
        let (scene, velocity, extra) = drop_scenario();
        let params = roomy_params(scene.vertex_count());
        let mut backend = GpuScene::new(&scene, &params, &[]);
        let report = run_truncation_scenario(&scene, &mut backend, velocity, &extra, TRUNCATION_SUBSTEPS);
        assert_layers_stayed_apart("gpu two-layer drop", &scene, &report);

        let (scene, velocity, extra) = compression_scenario();
        let params = roomy_params(scene.vertex_count());
        let mut backend = GpuScene::new(&scene, &params, &[]);
        let report = run_truncation_scenario(&scene, &mut backend, velocity, &extra, TRUNCATION_SUBSTEPS);
        assert_layers_stayed_apart("gpu fold under compression", &scene, &report);
    }
}
