// SPDX-License-Identifier: MPL-2.0
//! Step 1 acceptance tests for the static-triangle store (`geom::mesh`) and `TriangleSource`
//! (`geom::tri_source` on `Mesh`, `HeightGrid`, and `HeightField`) (ADR-14294).

#[path = "support/rng.rs"]
mod rng;

use std::sync::Arc;

use regia_phys_core::geom::height::{
    Diagonal, DiagonalTie, GridFrame, HeightGrid, HeightInterp, TriangleForm,
};
use regia_phys_core::geom::mesh::{Mesh, MeshData, MeshDef, MeshRayHit};
use regia_phys_core::geom::tri_source::{
    ALL_FLAT_EDGES, CONCAVE_EDGE_2, HEIGHT_FIELD_HOLE, HeightField, SourceTriangle, TriangleSource,
    height_triangle_under,
};
use regia_phys_core::hash::StateHash;
use regia_phys_core::linalg::{Aabb, Vec3};
use regia_phys_core::state;
use rng::Rng;

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Independent brute-force ray-triangle intersection matching Box3D's `b3IntersectRayTriangle`.
fn brute_ray_triangle(origin: Vec3, delta: Vec3, v1: Vec3, v2: Vec3, v3: Vec3) -> f32 {
    let e1 = v3 - v2;
    let e2 = v1 - v3;
    let e3 = v2 - v1;

    let m1 = (v2 + v3).scale(0.5);
    let m2 = (v3 + v1).scale(0.5);
    let m3 = (v1 + v2).scale(0.5);

    let n1 = e1.cross(m1 - origin);
    let n2 = e2.cross(m2 - origin);
    let n3 = e3.cross(m3 - origin);

    if n1.dot(delta) < 0.0 || n2.dot(delta) < 0.0 || n3.dot(delta) < 0.0 {
        return 1.0;
    }

    let normal = (v2 - v1).cross(v3 - v1);
    let denom = normal.dot(delta);
    if denom >= 0.0 {
        return 1.0;
    }
    let lambda = normal.dot(v1 - origin) / denom;
    if lambda <= 0.0 {
        return 1.0;
    }
    if lambda < 1.0 { lambda } else { 1.0 }
}

/// Independent brute-force AABB-triangle SAT test.
fn brute_aabb_triangle(aabb: Aabb, v1: Vec3, v2: Vec3, v3: Vec3) -> bool {
    let min_f = |a: f32, b: f32| if a < b { a } else { b };
    let max_f = |a: f32, b: f32| if a > b { a } else { b };

    let tri_min = Vec3::new(
        min_f(v1.x, min_f(v2.x, v3.x)),
        min_f(v1.y, min_f(v2.y, v3.y)),
        min_f(v1.z, min_f(v2.z, v3.z)),
    );
    let tri_max = Vec3::new(
        max_f(v1.x, max_f(v2.x, v3.x)),
        max_f(v1.y, max_f(v2.y, v3.y)),
        max_f(v1.z, max_f(v2.z, v3.z)),
    );
    if max_f(aabb.lower.x - tri_max.x, tri_min.x - aabb.upper.x) > 0.0
        || max_f(aabb.lower.y - tri_max.y, tri_min.y - aabb.upper.y) > 0.0
        || max_f(aabb.lower.z - tri_max.z, tri_min.z - aabb.upper.z) > 0.0
    {
        return false;
    }

    let c = (aabb.lower + aabb.upper).scale(0.5);
    let e = aabb.upper - c;
    let a = v1 - c;
    let b = v2 - c;
    let d = v3 - c;

    let tmin = Vec3::new(
        min_f(a.x, min_f(b.x, d.x)),
        min_f(a.y, min_f(b.y, d.y)),
        min_f(a.z, min_f(b.z, d.z)),
    );
    let tmax = Vec3::new(
        max_f(a.x, max_f(b.x, d.x)),
        max_f(a.y, max_f(b.y, d.y)),
        max_f(a.z, max_f(b.z, d.z)),
    );
    if max_f(tmin.x - e.x, -(tmax.x + e.x)) > 0.0
        || max_f(tmin.y - e.y, -(tmax.y + e.y)) > 0.0
        || max_f(tmin.z - e.z, -(tmax.z + e.z)) > 0.0
    {
        return false;
    }

    let e1 = b - a;
    let e2 = d - b;
    let e3 = a - d;
    let n = e1.cross(e2);
    if n.dot(a).abs() - n.abs().dot(e) > 0.0 {
        return false;
    }

    let s1 = e1.cross(a + d).abs() - e1.cross(e3).abs() - Vec3::modified_cross(e1.abs(), e).scale(2.0);
    if s1.x > 0.0 || s1.y > 0.0 || s1.z > 0.0 {
        return false;
    }
    let s2 = e2.cross(a + b).abs() - e2.cross(e1).abs() - Vec3::modified_cross(e2.abs(), e).scale(2.0);
    if s2.x > 0.0 || s2.y > 0.0 || s2.z > 0.0 {
        return false;
    }
    let s3 = e3.cross(b + d).abs() - e3.cross(e2).abs() - Vec3::modified_cross(e3.abs(), e).scale(2.0);
    if s3.x > 0.0 || s3.y > 0.0 || s3.z > 0.0 {
        return false;
    }
    true
}

fn brute_ray_mesh(mesh: &Mesh, origin: Vec3, delta: Vec3, max_fraction: f32) -> MeshRayHit {
    let mut best = MeshRayHit {
        hit: false,
        fraction: max_fraction,
        point: Vec3::ZERO,
        normal: Vec3::ZERO,
        triangle_index: -1,
        material_index: 0,
    };
    let n = mesh.data.triangles.len() as u32;
    for id in 0..n {
        let tri = mesh.triangle_by_id(id).expect("valid id");
        let alpha = brute_ray_triangle(origin, delta, tri.vertices[0], tri.vertices[1], tri.vertices[2]);
        let better = alpha < best.fraction
            || (best.hit && alpha == best.fraction && (id as i32) < best.triangle_index);
        if better {
            best.hit = true;
            best.fraction = alpha;
            best.point = origin + delta.scale(alpha);
            best.normal = (tri.vertices[1] - tri.vertices[0])
                .cross(tri.vertices[2] - tri.vertices[0])
                .normalize();
            best.triangle_index = id as i32;
            best.material_index = tri.material;
        }
    }
    best
}

fn range_f32(rng: &mut Rng, lo: f32, hi: f32) -> f32 {
    lo + (hi - lo) * rng.f32()
}

/// Acceptance 1a: BVH bytes of three meshes (2-triangle quad, 10,000-triangle terrain, closed
/// 5,000-triangle model) are deterministic and locked to cross-architecture goldens.
#[test]
fn mesh_bvh_bytes_golden() {
    let quad = MeshData::create_grid(1, 1, 2.0, 0, true).expect("2-tri quad");
    assert_eq!(quad.triangles.len(), 2);

    let terrain = MeshData::create_wave(50, 100, 1.0, 2.5, 0.08, 0.06).expect("10k-tri terrain");
    assert_eq!(terrain.triangles.len(), 10_000);

    let torus = MeshData::create_torus(50, 50, 4.0, 1.2).expect("5k-tri closed torus");
    assert_eq!(torus.triangles.len(), 5_000);

    let q_bytes = quad.to_bvh_bytes();
    let t_bytes = terrain.to_bvh_bytes();
    let m_bytes = torus.to_bvh_bytes();

    let got = [
        (q_bytes.len(), fnv1a(&q_bytes)),
        (t_bytes.len(), fnv1a(&t_bytes)),
        (m_bytes.len(), fnv1a(&m_bytes)),
    ];

    // Rebuilding from scratch must reproduce identical bytes.
    let quad2 = MeshData::create_grid(1, 1, 2.0, 0, true).expect("rebuild quad");
    assert_eq!(q_bytes, quad2.to_bvh_bytes());

    // Snapshot round-trip preserves exact BVH bytes and StateHash.
    let mesh = Mesh::from_data(Arc::new(quad));
    let bytes = state::snapshot(&mesh, 0).expect("snapshot mesh");
    let (_, back): (u64, Mesh) = state::restore(&bytes).expect("restore mesh");
    assert_eq!(back, mesh);
    assert_eq!(back.state_hash(), mesh.state_hash());

    // Locked BVH byte lengths and FNV-1a hashes (verified on x86_64 Linux and aarch64 qemu-user).
    const GOLDEN: [(usize, u64); 3] = [
        (0x106, 0x0a8b_2e28_1aec_04ea),
        (0x7d3f9, 0xc738_abe5_ec81_c8b2),
        (0x3fef8, 0xf53c_ac21_d2a6_6102),
    ];
    assert_eq!(got, GOLDEN, "mesh BVH byte golden mismatch");
}

/// Acceptance 1b: overlap and ray queries equal a brute-force loop over all triangles on 10,000
/// random queries, with ties going to the lower triangle id.
#[test]
fn mesh_overlap_and_ray_match_brute_force_10000() {
    let terrain = Mesh::from_data(Arc::new(
        MeshData::create_wave(12, 12, 1.0, 1.5, 0.15, 0.12).expect("wave"),
    ));
    let torus = Mesh::from_data(Arc::new(MeshData::create_torus(12, 12, 3.0, 0.9).expect("torus")));

    let mut rng = Rng::new(0x5eed_0001);

    // 10,000 random AABB overlap queries across terrain and torus.
    let mut visited = Vec::new();
    let mut visited_ids = Vec::new();
    let mut brute = Vec::new();
    for q in 0..10_000 {
        let mesh = if q < 5_000 { &terrain } else { &torus };
        let b = mesh.bounds();
        let pad = Vec3::new(1.0, 1.0, 1.0);
        let lo = b.lower - pad;
        let hi = b.upper + pad;
        let c = Vec3::new(
            range_f32(&mut rng, lo.x, hi.x),
            range_f32(&mut rng, lo.y, hi.y),
            range_f32(&mut rng, lo.z, hi.z),
        );
        let half = Vec3::new(
            range_f32(&mut rng, 0.05, 2.5),
            range_f32(&mut rng, 0.05, 2.5),
            range_f32(&mut rng, 0.05, 2.5),
        );
        let query = Aabb {
            lower: c - half,
            upper: c + half,
        };

        visited.clear();
        mesh.visit_overlaps(query, &mut |tri: SourceTriangle| {
            visited.push(tri.id);
            true
        });

        visited_ids.clear();
        mesh.visit_overlap_ids(query, &mut |id| {
            visited_ids.push(id);
            true
        });
        assert_eq!(
            visited, visited_ids,
            "query {q}: overlap ids must match visit_overlaps"
        );

        // Upstream BVH DFS order on DFS-sorted triangles is strictly ascending.
        for w in visited.windows(2) {
            assert!(w[0] < w[1], "query {q}: non-ascending visit order");
        }

        brute.clear();
        let n = mesh.data.triangles.len() as u32;
        for id in 0..n {
            let tri = mesh.triangle_by_id(id).expect("valid");
            if brute_aabb_triangle(query, tri.vertices[0], tri.vertices[1], tri.vertices[2]) {
                brute.push(id);
            }
        }
        assert_eq!(visited, brute, "query {q}: BVH overlap differs from brute force");
    }

    // 10,000 random ray queries (plus explicit edge-tie queries).
    for q in 0..10_000 {
        let mesh = if q < 5_000 { &terrain } else { &torus };
        let b = mesh.bounds();
        let pad = Vec3::new(2.0, 2.0, 2.0);
        let lo = b.lower - pad;
        let hi = b.upper + pad;
        let origin = Vec3::new(
            range_f32(&mut rng, lo.x, hi.x),
            range_f32(&mut rng, lo.y, hi.y),
            range_f32(&mut rng, lo.z, hi.z),
        );
        let target = Vec3::new(
            range_f32(&mut rng, b.lower.x, b.upper.x),
            range_f32(&mut rng, b.lower.y, b.upper.y),
            range_f32(&mut rng, b.lower.z, b.upper.z),
        );
        let delta = target - origin;
        let got = mesh.ray_cast(origin, delta, 1.0);
        let expected = brute_ray_mesh(mesh, origin, delta, 1.0);
        assert_eq!(got.hit, expected.hit, "ray {q}: hit mismatch");
        if got.hit {
            assert_eq!(
                got.triangle_index, expected.triangle_index,
                "ray {q}: triangle id mismatch"
            );
            assert_eq!(
                got.fraction.to_bits(),
                expected.fraction.to_bits(),
                "ray {q}: fraction mismatch"
            );
        }
    }

    // Explicit coplanar tie test: two identical overlapping triangles at y=0, ray straight down
    // from +Y and ray in negative-X-biased direction must both pick triangle 0 (lower id).
    let verts = [
        Vec3::new(-1.0, 0.0, -1.0),
        Vec3::new(-1.0, 0.0, 1.0),
        Vec3::new(1.0, 0.0, -1.0),
        Vec3::new(-1.0, 0.0, -1.0),
        Vec3::new(-1.0, 0.0, 1.0),
        Vec3::new(1.0, 0.0, -1.0),
    ];
    let idxs = [0u32, 1, 2, 3, 4, 5];
    let tie_mesh = Mesh::build(&MeshDef::new(&verts, &idxs)).expect("tie mesh");
    let hit = tie_mesh.ray_cast(Vec3::new(-0.2, 2.0, -0.2), Vec3::new(-0.1, -4.0, -0.1), 1.0);
    assert!(hit.hit);
    assert_eq!(hit.triangle_index, 0, "tie must go to lower triangle id");
}

/// Acceptance 2a: HeightGrid and HeightField visited triangles equal brute force in ascending order
/// across 10,000 random query boxes, skipping holes.
#[test]
fn height_grid_overlap_matches_brute_force_10000() {
    let mut rng = Rng::new(0x5eed_0002);
    let cols = 17usize;
    let rows = 15usize;
    let mut samples = Vec::with_capacity(cols * rows);
    for _ in 0..(cols * rows) {
        samples.push(range_f32(&mut rng, -3.0, 4.0));
    }

    let diagonals = [
        Diagonal::Rising,
        Diagonal::Falling,
        Diagonal::CheckerRising,
        Diagonal::CheckerFalling,
    ];

    let cell_count = (cols - 1) * (rows - 1);
    let mut materials = vec![0u8; cell_count];
    for (i, m) in materials.iter_mut().enumerate() {
        if i % 13 == 5 {
            *m = HEIGHT_FIELD_HOLE;
        } else {
            *m = (i % 4) as u8;
        }
    }

    let mut visited = Vec::new();
    let mut brute = Vec::new();
    for (d_idx, &diag) in diagonals.iter().enumerate() {
        let frame = GridFrame {
            origin: [-4.5, 2.25],
            spacing: 0.75,
            mirror_x: d_idx % 2 == 1,
            height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
            ..GridFrame::default()
        };
        let grid = HeightGrid::new(
            frame,
            HeightInterp::two_triangle(diag),
            cols,
            rows,
            samples.clone(),
        )
        .expect("grid");
        let hf = HeightField::with_materials(grid, materials.clone()).expect("hf");
        let bounds = hf.bounds();

        for q in 0..2_500 {
            let lo = bounds.lower - Vec3::new(1.5, 1.5, 1.5);
            let hi = bounds.upper + Vec3::new(1.5, 1.5, 1.5);
            let c = Vec3::new(
                range_f32(&mut rng, lo.x, hi.x),
                range_f32(&mut rng, lo.y, hi.y),
                range_f32(&mut rng, lo.z, hi.z),
            );
            let half = Vec3::new(
                range_f32(&mut rng, 0.05, 3.0),
                range_f32(&mut rng, 0.05, 3.0),
                range_f32(&mut rng, 0.05, 3.0),
            );
            let query = Aabb {
                lower: c - half,
                upper: c + half,
            };

            visited.clear();
            hf.visit_overlaps(query, &mut |tri| {
                visited.push(tri.id);
                true
            });

            for w in visited.windows(2) {
                assert!(w[0] < w[1], "diag {diag:?} q {q}: non-ascending ids");
            }

            brute.clear();
            let total = (2 * cell_count) as u32;
            for id in 0..total {
                if let Some(tri) = hf.triangle_by_id(id)
                    && brute_aabb_triangle(query, tri.vertices[0], tri.vertices[1], tri.vertices[2])
                {
                    brute.push(id);
                }
            }
            assert_eq!(
                visited, brute,
                "diag {diag:?} q {q}: height field overlap differs from brute force"
            );
        }
    }

    // Flat grid edge-flag sanity check: interior cell edges are flat; boundary edges are convex.
    let flat = HeightGrid::new(
        GridFrame::default(),
        HeightInterp::two_triangle(Diagonal::Rising),
        5,
        5,
        vec![0.0; 25],
    )
    .expect("flat grid");
    let flat = HeightField::from_grid(flat).expect("triangle grid");
    // Interior cell (1, 1) -> cell_index = 1 * 4 + 1 = 5, triangles 10 and 11.
    let t10 = flat.triangle_by_id(10).expect("interior tri");
    assert_eq!(
        t10.edge_flags, ALL_FLAT_EDGES,
        "interior flat triangle has all flat edges"
    );
    // Corner cell (0, 0), tri 0 (rising: top + right borders + diagonal): diagonal (edge 1) is flat,
    // top border (edge 0) is boundary (not concave).
    let t0 = flat.triangle_by_id(0).expect("corner tri");
    assert_ne!(
        t0.edge_flags & CONCAVE_EDGE_2,
        0,
        "diagonal edge must be flat/concave"
    );
    assert_eq!(t0.edge_flags & 0x01, 0, "top boundary edge must not be concave");
}

/// Acceptance 2b: for 10,000 random (x, z), the plane of the triangle found under the point gives
/// the same height as `HeightGrid::base_height`, bit for bit, for every diagonal rule, tie rule,
/// evaluation form, and mirror setting.
#[test]
fn height_grid_triangle_matches_base_height_bit_for_bit() {
    let mut rng = Rng::new(0x5eed_0003);
    let cols = 19usize;
    let rows = 17usize;
    let mut samples = Vec::with_capacity(cols * rows);
    for _ in 0..(cols * rows) {
        samples.push(range_f32(&mut rng, -20.0, 35.0));
    }

    let diagonals = [
        Diagonal::Rising,
        Diagonal::Falling,
        Diagonal::CheckerRising,
        Diagonal::CheckerFalling,
    ];
    let ties = [DiagonalTie::First, DiagonalTie::Second];
    let forms = [TriangleForm::Barycentric, TriangleForm::Corner];

    for &diag in &diagonals {
        for &tie in &ties {
            for &form in &forms {
                for mirror_x in [false, true] {
                    let frame = GridFrame {
                        origin: [-12.5, 7.25],
                        spacing: 1.5,
                        mirror_x,
                        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
                        ..GridFrame::default()
                    };
                    let interp = HeightInterp::TwoTriangle {
                        diagonal: diag,
                        tie,
                        form,
                    };
                    let grid = HeightGrid::new(frame, interp, cols, rows, samples.clone()).expect("grid");
                    let ext = grid.extent();

                    // Test 10,000 points for each diagonal rule across the combinations
                    // (625 per (tie, form, mirror) = 5,000, or 10,000 per diagonal!).
                    for k in 0..1_250 {
                        let x = range_f32(&mut rng, frame.origin[0] - 2.0, frame.origin[0] + ext[0] + 2.0);
                        let z = range_f32(&mut rng, frame.origin[1] - 2.0, frame.origin[1] + ext[1] + 2.0);
                        let h_grid = grid.base_height(x, z);
                        let (tri, h_tri) = height_triangle_under(&grid, &[], x, z).expect("no holes");
                        assert_eq!(
                            h_tri.to_bits(),
                            h_grid.to_bits(),
                            "diag={diag:?} tie={tie:?} form={form:?} mirror={mirror_x} k={k}: \
                             tri_id={} h_tri={h_tri} != h_grid={h_grid}",
                            tri.id
                        );
                        // For points inside the grid, verify the geometric 3D plane equation of
                        // `tri.vertices` also agrees closely with `h_grid`.
                        if x >= frame.origin[0]
                            && x <= frame.origin[0] + ext[0]
                            && z >= frame.origin[1]
                            && z <= frame.origin[1] + ext[1]
                        {
                            let [v0, v1, v2] = tri.vertices;
                            let n = (v1 - v0).cross(v2 - v0);
                            assert!(n.y > 0.0, "upward normal required");
                            let y_plane = v0.y - (n.x * (x - v0.x) + n.z * (z - v0.z)) / n.y;
                            assert!(
                                (y_plane - h_grid).abs() < 1e-4,
                                "geometric plane mismatch: {y_plane} vs {h_grid}"
                            );
                        }
                    }
                }
            }
        }
    }
}
