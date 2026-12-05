// SPDX-License-Identifier: MPL-2.0
//! Spec 127 § 13.1 (kernel unit tests) and § 13.2 (connectivity tests) for `regia_gen::edit`
//! (ADR-10749). Geometry acceptance is analytic: counts, closedness, volumes, bounds and pinned
//! hashes; no golden images and no wall-clock asserts.

use regia_core::math::det;
use regia_gen::edit::{
    Connectivity, DeleteSelection, EditMesh, LoopCutReport, MAX_BEVEL_SEGMENTS, MAX_LOOP_CUTS,
    MAX_RING_FACES, NO_EDGE, UvProjection, bevel_edges, connectivity, convex_intersect, delete,
    extrude_edges, extrude_faces, loop_cut, plane_cut, transform_selection, uv_project,
};
use regia_gen::{
    Axis, Frame, GenError, MeshStats, Plane, clip, intersect_convex, mesh_stats, rounded_box, uv_box,
    uv_planar,
};

/// A cube `[0, h]³` with 8 shared vertices (index = x | y << 1 | z << 2) and 12 triangles; faces
/// −X, +X, −Y, +Y, −Z, +Z in that order, each `(q0 q1 q2) (q0 q2 q3)`. The top (+Z) face is
/// triangles 10 and 11, its vertices are 4..8.
fn cube(h: f32) -> EditMesh {
    let positions = (0..8u32)
        .map(|i| {
            [
                (i & 1) as f32 * h,
                ((i >> 1) & 1) as f32 * h,
                ((i >> 2) & 1) as f32 * h,
            ]
        })
        .collect();
    let quads: [[u32; 4]; 6] = [
        [0, 4, 6, 2],
        [1, 3, 7, 5],
        [0, 1, 5, 4],
        [2, 6, 7, 3],
        [0, 2, 3, 1],
        [4, 5, 7, 6],
    ];
    let triangles: Vec<[u32; 3]> = quads
        .iter()
        .flat_map(|q| [[q[0], q[1], q[2]], [q[0], q[2], q[3]]])
        .collect();
    EditMesh {
        positions,
        uvs: Vec::new(),
        materials: vec![0; triangles.len()],
        triangles,
    }
}

fn tetra() -> EditMesh {
    EditMesh {
        positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        uvs: Vec::new(),
        triangles: vec![[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]],
        materials: vec![0; 4],
    }
}

fn stats(m: &EditMesh) -> MeshStats {
    mesh_stats(&m.to_cpu_mesh())
}

fn invalid(r: Result<EditMesh, GenError>, needle: &str) {
    match r {
        Err(GenError::InvalidInput(msg)) => assert!(msg.contains(needle), "message {msg:?} lacks {needle:?}"),
        other => panic!("expected invalid_input containing {needle:?}, got {other:?}"),
    }
}

fn bits(p: [f32; 3]) -> [u32; 3] {
    p.map(f32::to_bits)
}

// --- document ---------------------------------------------------------------------------------

#[test]
fn edit_mesh_validate_rules() {
    let good = cube(1.0);
    assert_eq!(good.validate(), Ok(()));
    let mut m = good.clone();
    m.materials.pop();
    invalid(m.validate().map(|_| good.clone()), "materials");
    let mut m = good.clone();
    m.triangles[3][1] = 8;
    invalid(m.validate().map(|_| good.clone()), "out of range");
    let mut m = good.clone();
    m.materials[0] = 256;
    invalid(m.validate().map(|_| good.clone()), "above 255");
    let mut m = good.clone();
    m.positions[2][1] = f32::NAN;
    invalid(m.validate().map(|_| good.clone()), "finite");
    let mut m = good.clone();
    m.uvs = vec![[0.0; 2]; 3];
    invalid(m.validate().map(|_| good.clone()), "uvs");
    // Round trip through the engine mesh.
    let back = EditMesh::from_cpu_mesh(&good.to_cpu_mesh(), 0).expect("from cpu mesh");
    assert_eq!(back, good);
    assert_eq!(back.hash(), good.hash());
}

// --- § 13.2 connectivity ----------------------------------------------------------------------

fn check_links(m: &EditMesh, c: &Connectivity) {
    for h in 0..(3 * m.triangles.len()) as u32 {
        assert_eq!(Connectivity::next(Connectivity::next(Connectivity::next(h))), h);
        assert_eq!(Connectivity::prev(Connectivity::next(h)), h);
        let o = c.opposite[h as usize];
        if o != NO_EDGE {
            assert_eq!(c.opposite[o as usize], h);
            assert_eq!(c.origin(o), c.target(h));
            assert_eq!(c.target(o), c.origin(h));
        }
    }
}

/// The swing cycle sizes around every welded vertex of a closed mesh.
fn fan_sizes(c: &Connectivity) -> Vec<usize> {
    c.fan_start
        .iter()
        .map(|&start| {
            let mut h = start;
            let mut n = 0;
            loop {
                n += 1;
                h = c.swing(h);
                if h == start || h == NO_EDGE || n > 64 {
                    break;
                }
            }
            n
        })
        .collect()
}

#[test]
fn connectivity_tetrahedron_closed_form() {
    let m = tetra();
    let c = connectivity(&m).expect("connectivity");
    check_links(&m, &c);
    assert_eq!(c.welded_count, 4);
    assert_eq!(c.opposite.len(), 12);
    assert!(c.opposite.iter().all(|&o| o != NO_EDGE));
    assert!(c.boundary_loops.is_empty());
    assert_eq!(c.non_manifold_edges, 0);
    assert_eq!(c.degenerate_triangles, 0);
    assert_eq!(c.faces.len(), 4, "no two tetrahedron faces are coplanar");
    assert_eq!(fan_sizes(&c), vec![3; 4]);
}

#[test]
fn connectivity_cube_closed_form() {
    let m = cube(2.0);
    let c = connectivity(&m).expect("connectivity");
    check_links(&m, &c);
    assert_eq!(c.welded_count, 8);
    assert_eq!(c.opposite.len(), 36);
    assert!(c.opposite.iter().all(|&o| o != NO_EDGE));
    assert!(c.boundary_loops.is_empty());
    assert_eq!(c.faces.len(), 6, "each square face pairs into one quad");
    assert!(c.faces.iter().all(|f| f.len() == 4));
    for (f, lp) in c.faces.iter().enumerate() {
        for &h in lp {
            assert_eq!(c.face_of[(h / 3) as usize], f as u32);
        }
        // The loop chains head to tail.
        for k in 0..4 {
            assert_eq!(c.target(lp[k]), c.origin(lp[(k + 1) % 4]));
        }
    }
    let fans = fan_sizes(&c);
    assert_eq!(
        fans.iter().sum::<usize>(),
        36,
        "every half-edge leaves exactly one vertex"
    );
    // Each swing cycle visits exactly the triangles at that vertex.
    let mut at_vertex = vec![0usize; c.welded_count];
    for t in &m.triangles {
        for &i in t {
            at_vertex[c.welded[i as usize] as usize] += 1;
        }
    }
    assert_eq!(fans, at_vertex);
    // Corners 0 and 7 lie on both diagonals of their three faces: 6 triangles; the rest 4.
    assert_eq!(at_vertex.iter().filter(|&&n| n == 6).count(), 2);
    // find_edge sees welded directed edges.
    assert!(c.find_edge(c.welded[4], c.welded[5]).is_some());
    assert!(c.find_edge(c.welded[0], c.welded[7]).is_none());
}

#[test]
fn connectivity_welds_split_vertices() {
    // rounded_box with radius 0 gives every face its own vertices.
    let boxed = rounded_box(&Frame::xyz(), [1.0, 1.0, 1.0], 0.0, 1, 1.0).expect("box");
    let m = EditMesh::from_cpu_mesh(&boxed, 0).expect("edit mesh");
    assert!(m.positions.len() > 8);
    let c = connectivity(&m).expect("connectivity");
    check_links(&m, &c);
    assert_eq!(c.welded_count, 8);
    assert!(c.opposite.iter().all(|&o| o != NO_EDGE));
    assert_eq!(c.faces.len(), 6);
}

#[test]
fn connectivity_boundary_loops_of_a_plane_cut_box_equal_the_cap() {
    let m = cube(2.0);
    let plane = Plane {
        normal: [1.0, 0.0, 0.0],
        offset: 1.0,
    };
    let open = clip(&m.to_cpu_mesh(), plane, false).expect("clip");
    let capped = clip(&m.to_cpu_mesh(), plane, true).expect("clip with cap");
    let open_doc = EditMesh::from_cpu_mesh(&open, 0).expect("doc");
    let c = connectivity(&open_doc).expect("connectivity");
    assert_eq!(c.boundary_loops.len(), 1);
    let lp = &c.boundary_loops[0];
    for k in 0..lp.len() {
        assert_eq!(c.target(lp[k]), c.origin(lp[(k + 1) % lp.len()]), "loop chains");
    }
    let loop_points: std::collections::BTreeSet<[u32; 3]> = lp
        .iter()
        .map(|&h| {
            let t = open_doc.triangles[(h / 3) as usize];
            bits(open_doc.positions[t[(h % 3) as usize] as usize])
        })
        .collect();
    let cap_points: std::collections::BTreeSet<[u32; 3]> = capped.indices[open.indices.len()..]
        .iter()
        .map(|&i| bits(capped.positions[i as usize]))
        .collect();
    assert_eq!(loop_points, cap_points);
    assert_eq!(lp.len(), cap_points.len());
}

// --- § 5.1 extrude faces ----------------------------------------------------------------------

#[test]
fn extrude_one_cube_face_closed_form() {
    let m = cube(1.0);
    let out = extrude_faces(&m, &[10, 11], [0.0, 0.0, 1.0], None).expect("extrude");
    assert_eq!(out.positions.len(), 12);
    assert_eq!(out.triangles.len(), 20);
    let s = stats(&out);
    assert!(s.watertight, "{s:?}");
    assert_eq!(s.bounds, Some(([0.0; 3], [1.0, 1.0, 2.0])));
    assert!((s.volume - 2.0).abs() < 1e-9, "a 2 h tall box: {}", s.volume);
    // The moved region's bounds are the source region's, translated, bit for bit.
    let region = |doc: &EditMesh| {
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        for t in [10, 11] {
            for &i in &doc.triangles[t] {
                let p = doc.positions[i as usize];
                lo = std::array::from_fn(|k| lo[k].min(p[k]));
                hi = std::array::from_fn(|k| hi[k].max(p[k]));
            }
        }
        (lo, hi)
    };
    let (lo0, hi0) = region(&m);
    let (lo1, hi1) = region(&out);
    assert_eq!(bits(lo1), bits([lo0[0], lo0[1], lo0[2] + 1.0]));
    assert_eq!(bits(hi1), bits([hi0[0], hi0[1], hi0[2] + 1.0]));
    assert_eq!(s.hash, PIN_EXTRUDED_CUBE);
}

#[test]
fn extrude_disjoint_regions_and_materials() {
    let m = cube(1.0);
    // Top (+Z: 10, 11) and bottom (−Z: 8, 9) are disjoint regions; L = 4 + 4.
    let out = extrude_faces(&m, &[8, 9, 10, 11], [0.0, 0.0, 0.5], Some(3)).expect("extrude");
    assert_eq!(out.positions.len(), 8 + 8);
    assert_eq!(out.triangles.len(), 12 + 16);
    assert!(stats(&out).watertight);
    assert_eq!(
        out.materials.iter().filter(|&&s| s == 3).count(),
        16,
        "side quads take the slot"
    );
    // Default slot: the source triangle's.
    let mut painted = m.clone();
    painted.materials[10] = 5;
    painted.materials[11] = 5;
    let out = extrude_faces(&painted, &[10, 11], [0.0, 0.0, 1.0], None).expect("extrude");
    assert_eq!(out.materials.iter().filter(|&&s| s == 5).count(), 2 + 8);
}

#[test]
fn extrude_faces_errors() {
    let m = cube(1.0);
    invalid(
        extrude_faces(&m, &[], [0.0, 0.0, 1.0], None),
        "empty face selection",
    );
    invalid(
        extrude_faces(&m, &[12], [0.0, 0.0, 1.0], None),
        "face 12 is out of range",
    );
    invalid(extrude_faces(&m, &[10], [f32::NAN, 0.0, 1.0], None), "finite");
    invalid(extrude_faces(&m, &[10], [0.0; 3], None), "offset is zero");
    invalid(extrude_faces(&m, &[10], [0.0, 0.0, 1.0], Some(256)), "above 255");
}

// --- § 5.2 extrude edges ----------------------------------------------------------------------

/// The cube without its top face: one boundary loop 4 → 5 → 7 → 6 (seen from inside out).
fn open_box() -> EditMesh {
    delete(&cube(1.0), &DeleteSelection::Faces(vec![10, 11])).expect("delete top")
}

#[test]
fn extrude_boundary_edges_counts() {
    let m = open_box();
    assert_eq!(stats(&m).boundary_edges, 4);
    let top = [(4, 5), (5, 7), (7, 6), (6, 4)];
    // A whole closed loop: no new side edges; the boundary moves up.
    let out = extrude_edges(&m, &top, [0.0, 0.0, 1.0], None).expect("extrude loop");
    assert_eq!(out.triangles.len(), m.triangles.len() + 8);
    assert_eq!(out.positions.len(), m.positions.len() + 4);
    let s = stats(&out);
    assert_eq!(s.boundary_edges, 4);
    assert_eq!(s.non_manifold_edges, 0);
    assert_eq!(s.bounds.map(|b| b.1[2]), Some(2.0));
    // One edge: it becomes interior; its run adds two side edges and the swept edge.
    let one = extrude_edges(&m, &[(5, 4)], [0.0, -1.0, 0.0], Some(9)).expect("extrude one");
    assert_eq!(one.triangles.len(), m.triangles.len() + 2);
    assert_eq!(stats(&one).boundary_edges, 4 - 1 + 3);
    assert_eq!(one.materials.iter().filter(|&&s| s == 9).count(), 2);
    // Two edges sharing no vertex: 2 × 2 new side edges.
    let two = extrude_edges(&m, &[(4, 5), (7, 6)], [0.0, 0.0, 1.0], None).expect("extrude two");
    assert_eq!(two.triangles.len(), m.triangles.len() + 4);
    assert_eq!(stats(&two).boundary_edges, 4 - 2 + 2 * 3);
    // A chain of two edges: one run, two side edges at its ends.
    let chain = extrude_edges(&m, &[(4, 5), (5, 7)], [0.0, 0.0, 1.0], None).expect("extrude chain");
    assert_eq!(chain.triangles.len(), m.triangles.len() + 4);
    assert_eq!(stats(&chain).boundary_edges, 4 - 2 + 2 + 2);
}

#[test]
fn extrude_edges_errors() {
    invalid(
        extrude_edges(&cube(1.0), &[(4, 5)], [0.0, 0.0, 1.0], None),
        "closed mesh",
    );
    let m = open_box();
    invalid(
        extrude_edges(&m, &[(0, 4)], [0.0, 0.0, 1.0], None),
        "edge (0, 4) is interior",
    );
    invalid(
        extrude_edges(&m, &[(4, 7)], [0.0, 0.0, 1.0], None),
        "not in the mesh",
    );
    invalid(
        extrude_edges(&m, &[], [0.0, 0.0, 1.0], None),
        "empty edge selection",
    );
    invalid(
        extrude_edges(&m, &[(4, 99)], [0.0, 0.0, 1.0], None),
        "out of range",
    );
    invalid(
        extrude_edges(&m, &[(4, 5)], [0.0, 0.0, f32::INFINITY], None),
        "finite",
    );
}

// --- § 5.3 bevel ------------------------------------------------------------------------------

#[test]
fn bevel_single_edge_closed_form() {
    let m = cube(2.0);
    let before = stats(&m).volume;
    let chamfer = bevel_edges(&m, &[(4, 5)], 0.25, 1, None).expect("chamfer");
    assert_eq!(chamfer.positions.len(), 8 + 2);
    assert_eq!(chamfer.triangles.len(), 12 + 4);
    let s1 = stats(&chamfer);
    assert!(s1.watertight, "{s1:?}");
    // A 45° chamfer of width w along a 2 m edge removes w² / 2 × 2.
    assert!((s1.volume - (before - 0.0625)).abs() < 1e-5, "{}", s1.volume);
    for segments in [2u32, 4, 7] {
        let round = bevel_edges(&m, &[(4, 5)], 0.25, segments, None).expect("round");
        let s = stats(&round);
        assert_eq!(
            round.positions.len(),
            8 + 2 * segments as usize,
            "segments {segments}"
        );
        assert_eq!(
            round.triangles.len(),
            12 + 4 * segments as usize,
            "segments {segments}"
        );
        assert!(s.watertight, "segments {segments}: {s:?}");
        assert!(
            s.volume < before && s.volume > s1.volume,
            "segments {segments}: {}",
            s.volume
        );
    }
}

#[test]
fn bevel_coplanar_chain_closed_form() {
    let m = cube(2.0);
    let top = [(4, 5), (5, 7), (7, 6), (6, 4)];
    for segments in [1u32, 2, 3] {
        let out = bevel_edges(&m, &top, 0.25, segments, None).expect("bevel loop");
        let s = stats(&out);
        // Each corner: k = 2 selected edges → a ring of 2 × segments vertices replacing it.
        assert_eq!(
            out.positions.len(),
            4 + 8 * segments as usize,
            "segments {segments}"
        );
        assert_eq!(
            out.triangles.len(),
            4 + 16 * segments as usize,
            "segments {segments}"
        );
        assert!(s.watertight, "segments {segments}: {s:?}");
        assert!(s.volume < 8.0);
    }
    // Two edges meeting at one corner (k = 2 there, end vertices elsewhere).
    let out = bevel_edges(&m, &[(4, 5), (5, 7)], 0.25, 2, Some(4)).expect("bevel corner");
    let s = stats(&out);
    assert!(s.watertight, "{s:?}");
    assert!(out.materials.contains(&4));
}

#[test]
fn bevel_errors() {
    let m = cube(2.0);
    invalid(bevel_edges(&m, &[(4, 5)], 0.0, 1, None), "width");
    invalid(bevel_edges(&m, &[(4, 5)], f32::NAN, 1, None), "finite");
    assert!(matches!(
        bevel_edges(&m, &[(4, 5)], 0.25, 0, None),
        Err(GenError::TooLarge {
            what: "bevel segments",
            value: 0,
            limit: 64
        })
    ));
    assert!(matches!(
        bevel_edges(&m, &[(4, 5)], 0.25, MAX_BEVEL_SEGMENTS + 1, None),
        Err(GenError::TooLarge {
            what: "bevel segments",
            value: 65,
            limit: 64
        })
    ));
    assert!(bevel_edges(&m, &[(4, 5)], 0.25, MAX_BEVEL_SEGMENTS, None).is_ok());
    assert!(matches!(
        bevel_edges(&m, &[(4, 5)], 2.5, 1, None),
        Err(GenError::BevelTooWide { ring: 0, edge: 0, .. })
    ));
    invalid(bevel_edges(&m, &[(4, 7)], 0.25, 1, None), "flat");
    invalid(bevel_edges(&open_box(), &[(4, 5)], 0.25, 1, None), "boundary");
    invalid(bevel_edges(&m, &[(0, 7)], 0.25, 1, None), "not in the mesh");
}

// --- § 5.4 loop cut ---------------------------------------------------------------------------

#[test]
fn loop_cut_cube_ring_closed_form() {
    let m = cube(2.0);
    let (out, report) = loop_cut(&m, (0, 4), None, 1).expect("loop cut");
    assert_eq!(
        report,
        LoopCutReport {
            cut_edges: 4,
            stopped: false
        }
    );
    assert_eq!(out.positions.len(), 12);
    assert_eq!(out.triangles.len(), 20);
    let s = stats(&out);
    assert!(s.watertight, "{s:?}");
    assert!((s.volume - 8.0).abs() < 1e-9);
    // The new loop is at the exact f32 midpoint of each vertical edge.
    for p in &out.positions[8..] {
        assert_eq!(p[2].to_bits(), ((0.0f32 + 2.0) * 0.5).to_bits());
    }
    // The new loop's edges bound the two ring bands: both bands are quads again.
    let c = connectivity(&out).expect("connectivity");
    assert_eq!(c.faces.iter().filter(|f| f.len() == 4).count(), 10);
    // A second, perpendicular ring still walks (faces are quads).
    let (again, r2) = loop_cut(&out, (0, 1), Some(0.25), 1).expect("second cut");
    assert!(!r2.stopped);
    assert!(stats(&again).watertight);
}

#[test]
fn loop_cut_multiple_and_open_rings() {
    let m = cube(2.0);
    let (out, report) = loop_cut(&m, (4, 0), None, 3).expect("three cuts");
    assert_eq!(report.cut_edges, 4);
    assert_eq!(out.positions.len(), 8 + 4 * 3);
    assert_eq!(out.triangles.len(), 12 + 4 * 2 * 3);
    assert!(stats(&out).watertight);
    // Open box: a ring from the top front boundary edge runs down, across the bottom, up the back.
    let open = open_box();
    let (cut, report) = loop_cut(&open, (4, 5), None, 1).expect("open ring");
    assert_eq!(
        report,
        LoopCutReport {
            cut_edges: 4,
            stopped: true
        }
    );
    assert_eq!(cut.positions.len(), open.positions.len() + 4);
    assert_eq!(cut.triangles.len(), open.triangles.len() + 6);
    let s = stats(&cut);
    assert_eq!(s.non_manifold_edges, 0);
    assert_eq!(s.boundary_edges, stats(&open).boundary_edges + 2);
    // Triangle faces stop the walk and split as fans: the result stays watertight.
    let (t, report) = loop_cut(&tetra(), (0, 1), Some(0.3), 1).expect("tetra cut");
    assert_eq!(
        report,
        LoopCutReport {
            cut_edges: 1,
            stopped: true
        }
    );
    assert_eq!(t.triangles.len(), 6);
    assert!(stats(&t).watertight);
}

#[test]
fn loop_cut_errors() {
    let m = cube(2.0);
    invalid(loop_cut(&m, (0, 4), None, 0).map(|r| r.0), "cuts");
    assert!(matches!(
        loop_cut(&m, (0, 4), None, MAX_LOOP_CUTS + 1),
        Err(GenError::TooLarge {
            what: "loop cuts",
            ..
        })
    ));
    invalid(
        loop_cut(&m, (0, 4), Some(0.5), 2).map(|r| r.0),
        "t is only allowed",
    );
    for t in [0.0, 1.0, -0.5, 1.5, f32::NAN] {
        invalid(
            loop_cut(&m, (0, 4), Some(t), 1).map(|r| r.0),
            "t must be in (0, 1)",
        );
    }
    invalid(loop_cut(&m, (0, 7), None, 1).map(|r| r.0), "not in the mesh");
    invalid(loop_cut(&m, (4, 7), None, 1).map(|r| r.0), "inside a face");
}

#[test]
fn loop_cut_ring_walk_bound() {
    // A straight strip of unit quads one longer than the walk bound.
    let n = MAX_RING_FACES + 1;
    let mut m = EditMesh::default();
    for i in 0..=n {
        m.positions.push([i as f32, 0.0, 0.0]);
        m.positions.push([i as f32, 1.0, 0.0]);
    }
    for i in 0..n as u32 {
        let (a, b, c, d) = (2 * i, 2 * i + 2, 2 * i + 3, 2 * i + 1);
        m.triangles.push([a, b, c]);
        m.triangles.push([a, c, d]);
    }
    m.materials = vec![0; m.triangles.len()];
    assert!(matches!(
        loop_cut(&m, (0, 1), None, 1),
        Err(GenError::TooLarge {
            what: "loop cut ring faces",
            ..
        })
    ));
}

// --- § 5.5 delete -----------------------------------------------------------------------------

#[test]
fn delete_faces_and_vertices() {
    let m = cube(1.0);
    let open = delete(&m, &DeleteSelection::Faces(vec![10, 11])).expect("delete faces");
    assert_eq!(open.positions.len(), 8, "every vertex is still referenced");
    assert_eq!(open.triangles.len(), 10);
    assert_eq!(open.materials.len(), 10);
    assert_eq!(open.validate(), Ok(()));
    let corner = delete(&m, &DeleteSelection::Vertices(vec![7])).expect("delete vertex");
    assert_eq!(corner.positions.len(), 7);
    assert!(
        corner
            .triangles
            .iter()
            .all(|t| t.iter().all(|&i| (i as usize) < 7))
    );
    assert!(corner.triangles.len() < 12);
    invalid(
        delete(&m, &DeleteSelection::Faces((0..12).collect())),
        "empty document",
    );
    invalid(delete(&m, &DeleteSelection::Faces(vec![12])), "out of range");
    invalid(
        delete(&m, &DeleteSelection::Vertices(vec![])),
        "empty vertex selection",
    );
    invalid(delete(&m, &DeleteSelection::Vertices(vec![8])), "out of range");
}

// --- § 5.6 transform --------------------------------------------------------------------------

fn translation(d: [f32; 3]) -> [f32; 16] {
    [
        1.0, 0.0, 0.0, d[0], 0.0, 1.0, 0.0, d[1], 0.0, 0.0, 1.0, d[2], 0.0, 0.0, 0.0, 1.0,
    ]
}

#[test]
fn transform_leaves_unselected_vertices_bit_identical() {
    let m = cube(1.0);
    let (s, c) = det::sin_cos(0.3);
    let rot_z = [
        c, -s, 0.0, 0.0, s, c, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    for matrix in [translation([0.0, 0.0, 1.5]), rot_z] {
        let out = transform_selection(&m, &[4, 5, 6, 7], matrix).expect("transform");
        assert_eq!(
            out.positions[..4].iter().map(|p| bits(*p)).collect::<Vec<_>>(),
            m.positions[..4].iter().map(|p| bits(*p)).collect::<Vec<_>>()
        );
        let prefix = |d: &EditMesh| {
            let mut x = d.clone();
            x.positions.truncate(4);
            x.triangles.clear();
            x.materials.clear();
            x.hash()
        };
        assert_eq!(prefix(&out), prefix(&m), "untouched prefix hash");
        assert_ne!(out.positions[4..], m.positions[4..]);
        assert_eq!(out.triangles, m.triangles);
    }
    let up = transform_selection(&m, &[4, 5, 6, 7], translation([0.0, 0.0, 1.5])).expect("up");
    assert!((stats(&up).volume - 2.5).abs() < 1e-9);
    // A selected vertex moves every vertex at its position (no torn seam).
    let boxed = EditMesh::from_cpu_mesh(
        &rounded_box(&Frame::xyz(), [1.0; 3], 0.0, 1, 1.0).expect("box"),
        0,
    )
    .expect("doc");
    let target = boxed.positions[0];
    let moved = transform_selection(&boxed, &[0], translation([0.0, 0.0, 0.25])).expect("move");
    assert!(stats(&moved).watertight);
    assert!(!moved.positions.contains(&target));
}

#[test]
fn transform_errors() {
    let m = cube(1.0);
    let mut nan = translation([0.0; 3]);
    nan[5] = f32::NAN;
    invalid(transform_selection(&m, &[0], nan), "finite");
    invalid(
        transform_selection(&m, &[], translation([1.0; 3])),
        "empty vertex selection",
    );
    invalid(
        transform_selection(&m, &[8], translation([1.0; 3])),
        "out of range",
    );
    let huge = [
        3e38, 0.0, 0.0, 0.0, 0.0, 3e38, 0.0, 0.0, 0.0, 0.0, 3e38, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    let big = transform_selection(&m, &[7], huge).expect("finite result");
    invalid(transform_selection(&big, &[7], huge), "not finite");
    let mut zero_w = translation([0.0; 3]);
    zero_w[15] = 0.0;
    invalid(transform_selection(&m, &[0], zero_w), "w is zero");
}

// --- § 5.7 / § 5.8 plane cut, convex intersection ---------------------------------------------

#[test]
fn plane_cut_halves_have_equal_volume() {
    let m = cube(2.0);
    let left = plane_cut(
        &m,
        Plane {
            normal: [1.0, 0.0, 0.0],
            offset: 1.0,
        },
        7,
    )
    .expect("left");
    let right = plane_cut(
        &m,
        Plane {
            normal: [-1.0, 0.0, 0.0],
            offset: -1.0,
        },
        7,
    )
    .expect("right");
    let (sl, sr) = (stats(&left), stats(&right));
    assert!(sl.watertight && sr.watertight);
    assert!(
        (sl.volume - sr.volume).abs() < 1e-8,
        "{} vs {}",
        sl.volume,
        sr.volume
    );
    assert!((sl.volume - 4.0).abs() < 1e-6);
    // Cap triangles carry the cutter's slot and lie in the plane; the rest keep slot 0.
    let caps: Vec<usize> = (0..left.triangles.len())
        .filter(|&t| left.materials[t] == 7)
        .collect();
    assert!(!caps.is_empty());
    for &t in &caps {
        assert!(
            left.triangles[t]
                .iter()
                .all(|&i| left.positions[i as usize][0] == 1.0)
        );
    }
    assert!(left.uvs.is_empty(), "no UVs in, no UVs out");
    assert_eq!(sl.hash, PIN_CUT_CUBE);
    // Exactly clip(…, cap = true), re-indexed.
    let direct = clip(
        &m.to_cpu_mesh(),
        Plane {
            normal: [1.0, 0.0, 0.0],
            offset: 1.0,
        },
        true,
    )
    .expect("clip");
    assert_eq!(left.positions, direct.positions);
    assert_eq!(left.triangles.as_flattened(), &direct.indices[..]);
}

#[test]
fn plane_cut_errors() {
    let m = cube(2.0);
    invalid(
        plane_cut(
            &m,
            Plane {
                normal: [0.0; 3],
                offset: 0.0,
            },
            0,
        ),
        "zero",
    );
    invalid(
        plane_cut(
            &m,
            Plane {
                normal: [1.0, 0.0, 0.0],
                offset: -1.0,
            },
            0,
        ),
        "empty document",
    );
    invalid(
        plane_cut(
            &m,
            Plane {
                normal: [1.0, 0.0, 0.0],
                offset: 1.0,
            },
            300,
        ),
        "above 255",
    );
    assert!(matches!(
        plane_cut(
            &open_box(),
            Plane {
                normal: [1.0, 0.0, 0.0],
                offset: 0.5
            },
            0
        ),
        Err(GenError::CapNotClosed { .. })
    ));
}

#[test]
fn convex_intersect_wraps_intersect_convex() {
    let mut m = cube(2.0);
    m.materials[0] = 2;
    let planes = [
        Plane {
            normal: [1.0, 1.0, 0.0],
            offset: 2.0,
        },
        Plane {
            normal: [0.0, 0.0, 1.0],
            offset: 1.5,
        },
    ];
    let out = convex_intersect(&m, &planes, 9).expect("intersect");
    let direct = intersect_convex(&m.to_cpu_mesh(), &planes).expect("direct");
    assert_eq!(out.positions, direct.positions);
    assert_eq!(out.triangles.as_flattened(), &direct.indices[..]);
    assert!(stats(&out).watertight);
    assert!(out.materials.contains(&9));
    assert!(out.materials.contains(&2), "source slots survive");
    assert!(out.materials.iter().all(|&s| s == 0 || s == 2 || s == 9));
}

// --- § 7 UVs ----------------------------------------------------------------------------------

#[test]
fn uv_project_whole_mesh_is_uv_planar_and_uv_box() {
    let m = cube(1.0);
    let planar = uv_project(&m, None, UvProjection::Planar(Axis::Z), 2.0, [0.5, 0.0]).expect("planar");
    let direct = uv_planar(&m.to_cpu_mesh(), Axis::Z, 2.0, [0.5, 0.0]).expect("uv_planar");
    assert_eq!(planar.uvs, direct.uvs);
    assert_eq!(planar.positions, m.positions);
    let boxed = uv_project(&m, None, UvProjection::Box, 1.0, [0.0; 2]).expect("box");
    let direct = uv_box(&m.to_cpu_mesh(), 1.0, [0.0; 2]).expect("uv_box");
    assert_eq!(boxed.positions, direct.positions);
    assert_eq!(boxed.uvs, direct.uvs);
    assert_eq!(boxed.triangles.as_flattened(), &direct.indices[..]);
    assert!(stats(&boxed).watertight);
}

#[test]
fn uv_project_selection_splits_shared_vertices() {
    let base = uv_project(&cube(1.0), None, UvProjection::Planar(Axis::X), 1.0, [0.0; 2]).expect("base uvs");
    let out = uv_project(
        &base,
        Some(&[10, 11]),
        UvProjection::Planar(Axis::Z),
        3.0,
        [0.25, 0.25],
    )
    .expect("top");
    // All four top vertices are shared with side faces: each splits once.
    assert_eq!(out.positions.len(), 12);
    assert!(stats(&out).watertight);
    for t in 0..10 {
        let uv_before: Vec<[f32; 2]> = base.triangles[t].iter().map(|&i| base.uvs[i as usize]).collect();
        let uv_after: Vec<[f32; 2]> = out.triangles[t].iter().map(|&i| out.uvs[i as usize]).collect();
        assert_eq!(uv_before, uv_after, "unselected triangle {t} keeps its UVs");
    }
    for t in [10, 11] {
        for &i in &out.triangles[t] {
            let p = out.positions[i as usize];
            assert_eq!(out.uvs[i as usize], [p[0] * 3.0 + 0.25, p[1] * 3.0 + 0.25]);
        }
    }
    // A document without UVs gets them (zero for unselected corners).
    let fresh = uv_project(&cube(1.0), Some(&[0]), UvProjection::Box, 1.0, [0.0; 2]).expect("fresh");
    assert_eq!(fresh.uvs.len(), fresh.positions.len());
    invalid(uv_project(&base, None, UvProjection::Box, 0.0, [0.0; 2]), "scale");
    invalid(
        uv_project(&base, Some(&[]), UvProjection::Box, 1.0, [0.0; 2]),
        "empty face selection",
    );
}

#[test]
fn ops_keep_and_interpolate_uvs() {
    let base = uv_project(&cube(2.0), None, UvProjection::Planar(Axis::Y), 1.0, [0.0; 2]).expect("uvs");
    let (cut, _) = loop_cut(&base, (0, 4), None, 1).expect("cut");
    assert_eq!(cut.uvs.len(), cut.positions.len());
    for i in 8..12 {
        let p = cut.positions[i];
        assert_eq!(cut.uvs[i], [p[0], p[2]], "planar-Y UVs interpolate linearly");
    }
    let bev = bevel_edges(&base, &[(4, 5)], 0.25, 3, None).expect("bevel");
    assert_eq!(bev.uvs.len(), bev.positions.len());
    let ext = extrude_faces(&base, &[10, 11], [0.0, 0.0, 1.0], None).expect("extrude");
    assert_eq!(ext.uvs.len(), ext.positions.len());
}

/// Every triangle has a non-zero area (no slivers from collinear points).
fn assert_no_zero_area(m: &EditMesh) {
    for (t, tri) in m.triangles.iter().enumerate() {
        let [a, b, c] = tri.map(|i| m.positions[i as usize]);
        let u = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
        let n = [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ];
        assert!(
            n[0] * n[0] + n[1] * n[1] + n[2] * n[2] > 1e-12,
            "triangle {t} has zero area"
        );
    }
}

#[test]
fn bevel_every_cube_edge_closed_form() {
    let m = cube(2.0);
    let all: Vec<(u32, u32)> = vec![
        (0, 1),
        (2, 3),
        (4, 5),
        (6, 7),
        (0, 2),
        (1, 3),
        (4, 6),
        (5, 7),
        (0, 4),
        (1, 5),
        (2, 6),
        (3, 7),
    ];
    for segments in [1u32, 2, 3] {
        let out = bevel_edges(&m, &all, 0.25, segments, None).expect("bevel all");
        let s = stats(&out);
        // k = 3 at every corner: a ring of 3 × segments vertices, 3 × segments − 2 patch triangles.
        assert_eq!(out.positions.len(), 24 * segments as usize, "segments {segments}");
        assert_eq!(
            out.triangles.len(),
            48 * segments as usize - 4,
            "segments {segments}"
        );
        assert!(s.watertight, "segments {segments}: {s:?}");
        assert!(s.volume < 8.0 && s.volume > 7.0, "{}", s.volume);
        assert_no_zero_area(&out);
    }
}

#[test]
fn bevel_outputs_have_no_slivers() {
    let m = cube(2.0);
    for edges in [
        vec![(4, 5)],
        vec![(4, 5), (5, 7)],
        vec![(4, 5), (5, 7), (7, 6), (6, 4)],
    ] {
        for segments in [1u32, 2, 5] {
            assert_no_zero_area(&bevel_edges(&m, &edges, 0.3, segments, None).expect("bevel"));
        }
    }
}

#[test]
fn ops_on_a_split_vertex_box_with_uvs() {
    let boxed = rounded_box(&Frame::xyz(), [1.0, 1.0, 1.0], 0.0, 1, 1.0).expect("box");
    let m = EditMesh::from_cpu_mesh(&boxed, 0).expect("doc");
    assert_eq!(m.uvs.len(), m.positions.len());
    let c = connectivity(&m).expect("connectivity");
    // A box edge (its two faces differ), named through another vertex index at one end.
    let h = (0..(3 * m.triangles.len()) as u32)
        .find(|&h| {
            let o = c.opposite[h as usize];
            o != NO_EDGE && c.face_of[(h / 3) as usize] != c.face_of[(o / 3) as usize]
        })
        .expect("a box edge");
    let tri = m.triangles[(h / 3) as usize];
    let (a, b) = (tri[(h % 3) as usize], tri[((h + 1) % 3) as usize]);
    let other_a = (0..m.positions.len() as u32)
        .find(|&i| i != a && m.positions[i as usize] == m.positions[a as usize])
        .expect("split copy");
    assert_eq!(c.welded[other_a as usize], c.welded[a as usize]);
    let edge = (other_a, b);
    let bev = bevel_edges(&m, &[edge], 0.2, 3, None).expect("bevel split box");
    assert!(stats(&bev).watertight);
    assert_eq!(bev.uvs.len(), bev.positions.len());
    assert_no_zero_area(&bev);
    let (cut, report) = loop_cut(&m, edge, Some(0.25), 1).expect("loop cut split box");
    assert!(!report.stopped);
    assert_eq!(report.cut_edges, 4);
    assert!(stats(&cut).watertight);
    assert_eq!(cut.uvs.len(), cut.positions.len());
    let ext = extrude_faces(&m, &[0, 1], [0.0, 0.0, 0.5], None).expect("extrude split box");
    assert!(stats(&ext).watertight);
    let (rings, _) = loop_cut(&m, (m.triangles[2][0], m.triangles[2][1]), None, 2).expect("two loops");
    assert!(stats(&rings).watertight);
    assert_no_zero_area(&rings);
}

#[test]
fn bevel_a_loop_cut_vertical_edge_chain() {
    // Cut the cube's side ring at mid-height, then bevel both halves of the vertical edge 0-4:
    // the cut vertex has two flat sectors (miter points), the ends are cube corners.
    let (cut, _) = loop_cut(&cube(2.0), (0, 4), None, 1).expect("cut");
    let mid = (8..cut.positions.len() as u32)
        .find(|&i| cut.positions[i as usize] == [0.0, 0.0, 1.0])
        .expect("cut vertex on edge 0-4");
    for segments in [1u32, 3] {
        let out = bevel_edges(&cut, &[(0, mid), (mid, 4)], 0.25, segments, None).expect("bevel chain");
        let s = stats(&out);
        assert!(s.watertight, "segments {segments}: {s:?}");
        assert!(s.volume < 8.0);
        assert_no_zero_area(&out);
    }
}

/// A closed document from a seeded random op sequence (extrude, plane cut, …) whose plane-cut cap
/// has a zero-area triangle (collinear ear) at an end vertex of the beveled edge. Its meaningless
/// normal used to split the vertex's planar group and the bevel returned an open document.
const SLIVER_CASE: &str = r#"[{"positions":[[0.0,0.0,0.0],[0.0,0.0,1.3341944],[0.0,0.73864985,0.73864985],[0.0,1.345342,0.24949765],[0.0,1.6312073,0.019015508],[0.0,1.6112785,0.0],[2.0,0.0,0.0],[2.0,1.0433997,0.0],[2.0,2.0,0.9127581],[2.0,2.0,1.8102711],[2.0,1.8949603,1.8949603],[2.0,1.7646805,2.0],[2.0,0.0,2.0],[0.63756204,0.0,2.0],[0.8394829,2.0,0.59834373],[1.2549491,1.2549491,0.0],[0.0,1.6112785,0.0],[0.0,1.6312073,0.019015508],[0.061360396,1.6581635,0.061360396],[0.8394829,2.0,0.59834373],[2.0,2.0,0.9127581],[2.0,1.0433997,0.0],[1.2549491,1.2549491,0.0],[0.0,0.0,1.3341944],[0.63756204,0.0,2.0],[2.0,1.7646805,2.0],[2.0,1.8949603,1.8949603],[2.0,2.0,1.8102711],[0.8394829,2.0,0.59834373],[0.061360396,1.6581635,0.061360396],[0.0,1.6312073,0.019015508],[0.0,1.345342,0.24949765],[0.0,0.73864985,0.73864985]],"uvs":[],"triangles":[[0,1,2],[0,2,3],[0,3,4],[0,4,5],[6,7,8],[6,8,9],[6,9,10],[6,10,11],[6,11,12],[0,6,12],[0,12,13],[0,13,1],[9,8,14],[0,5,15],[0,15,7],[0,7,6],[13,12,11],[16,17,18],[16,18,19],[16,19,20],[20,21,22],[20,22,16],[32,23,24],[32,24,25],[32,25,26],[32,26,27],[32,27,28],[32,28,29],[32,29,30],[32,30,31]],"materials":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,1,1,1,1,1,1,1,1,1,1,1,1,1]},[1,2],0.07780152,3]"#;

#[test]
fn bevel_next_to_a_zero_area_cap_triangle_stays_closed() {
    let (doc, edge, width, segments): (EditMesh, (u32, u32), f32, u32) =
        serde_json::from_str(SLIVER_CASE).expect("fixture parses");
    assert!(stats(&doc).watertight);
    assert!(stats(&doc).degenerate_triangles == 0);
    match bevel_edges(&doc, &[edge], width, segments, None) {
        Ok(out) => assert!(stats(&out).watertight, "{:?}", stats(&out)),
        Err(GenError::InvalidInput(msg)) => assert!(msg.contains("unsupported corner"), "{msg}"),
        Err(other) => panic!("unexpected {other:?}"),
    }
}

#[test]
fn bevel_end_vertex_with_two_middle_faces() {
    // Painting one triangle of the −X face splits it into two faces, so vertex 6's third side
    // (between +Y and +Z) is two faces: they keep the vertex and a fan closes the hole.
    let mut m = cube(2.0);
    m.materials[0] = 1;
    for segments in [1u32, 2, 4] {
        let out = bevel_edges(&m, &[(6, 7)], 0.25, segments, None).expect("bevel");
        let s = stats(&out);
        // Vertex 6 keeps itself and gains two slides and the arc's interior; vertex 7 (three
        // single faces) is replaced by its arc.
        assert_eq!(
            out.positions.len(),
            9 + 2 * segments as usize,
            "segments {segments}"
        );
        assert!(s.watertight, "segments {segments}: {s:?}");
        assert!(s.volume < 8.0);
        assert_no_zero_area(&out);
        assert_eq!(
            out.materials.iter().filter(|&&x| x == 1).count(),
            2,
            "the painted face stays painted"
        );
    }
}

#[test]
fn bevel_cylinder_side_edge() {
    let options = regia_gen::CylinderOptions {
        sides: 8,
        bottom_cap: true,
        ..regia_gen::CylinderOptions::default()
    };
    let doc = EditMesh::from_cpu_mesh(
        &regia_gen::cylinder(&Frame::xyz(), &options).expect("cylinder"),
        0,
    )
    .expect("doc");
    assert!(stats(&doc).watertight);
    let c = connectivity(&doc).expect("connectivity");
    // A side edge: both faces are side facets (normals without a Z part).
    let side = |t: usize| {
        let [a, b, cc] = doc.triangles[t].map(|i| doc.positions[i as usize]);
        let n = (b[0] - a[0]) * (cc[1] - a[1]) - (b[1] - a[1]) * (cc[0] - a[0]);
        n.abs() < 1e-6
    };
    let h = (0..(3 * doc.triangles.len()) as u32)
        .find(|&h| {
            let o = c.opposite[h as usize];
            o != NO_EDGE
                && c.face_of[(h / 3) as usize] != c.face_of[(o / 3) as usize]
                && side((h / 3) as usize)
                && side((o / 3) as usize)
        })
        .expect("a side edge");
    let tri = doc.triangles[(h / 3) as usize];
    let edge = (tri[(h % 3) as usize], tri[((h + 1) % 3) as usize]);
    for segments in [1u32, 3] {
        let out = bevel_edges(&doc, &[edge], 0.05, segments, None).expect("bevel cylinder edge");
        let s = stats(&out);
        assert!(s.watertight, "segments {segments}: {s:?}");
        assert!(s.volume < stats(&doc).volume);
        assert_no_zero_area(&out);
    }
}

#[test]
fn bevel_half_of_a_loop_cut_edge() {
    // Only the upper half of the cut cube's vertical edge 0-4: at the cut vertex the edge runs
    // straight on into the unbeveled lower half, so the strip ends in a fan there.
    let (cut, _) = loop_cut(&cube(2.0), (0, 4), None, 1).expect("cut");
    let mid = (8..cut.positions.len() as u32)
        .find(|&i| cut.positions[i as usize] == [0.0, 0.0, 1.0])
        .expect("cut vertex on edge 0-4");
    for segments in [1u32, 2, 4] {
        let out = bevel_edges(&cut, &[(mid, 4)], 0.25, segments, None).expect("bevel upper half");
        let s = stats(&out);
        assert!(s.watertight, "segments {segments}: {s:?}");
        assert!(s.volume < 8.0);
        assert_no_zero_area(&out);
        // The cut vertex stays (the lower half still ends there).
        assert!(out.positions.contains(&[0.0, 0.0, 1.0]));
    }
}

// --- canonical documents and the property test ------------------------------------------------

const PIN_CUBE: &str = "01a18408b8a3330ffb249653ea47d42af59030a22844a01be124d62ff3ebd079";
const PIN_EXTRUDED_CUBE: &str = "4769d0a761d16ae4cc82bcc45d5db788c2e3176c03cb72960d83f43ab8766f7c";
const PIN_CUT_CUBE: &str = "db02fcc020b98a43e15cc339b9b5c58afb5c9b05934c578d9f7cf03a4dc77ab6";
const PIN_BEVELED_CUBE: &str = "8a8663f8bc2a1e3ca187015be420759e5cb8e9350199ca91df93d85001f13359";

#[test]
fn canonical_document_hashes() {
    let m = cube(2.0);
    assert_eq!(stats(&m).hash, PIN_CUBE);
    let beveled = bevel_edges(&m, &[(4, 5)], 0.25, 4, None).expect("bevel");
    assert_eq!(stats(&beveled).hash, PIN_BEVELED_CUBE);
    // Fixed op sequences reproduce to the bit.
    assert_eq!(bevel_edges(&m, &[(4, 5)], 0.25, 4, None).expect("again"), beveled);
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
}

fn random_edge(rng: &mut Rng, m: &EditMesh) -> (u32, u32) {
    let t = m.triangles[rng.below(m.triangles.len())];
    let k = rng.below(3);
    (t[k], t[(k + 1) % 3])
}

#[test]
fn property_random_op_sequences_keep_documents_valid() {
    let mut rng = Rng(0x5eed_1270_0000_0001);
    let mut applied = [0usize; 10];
    let mut refused = [0usize; 10];
    for _ in 0..1000 {
        let mut doc = cube(2.0);
        for _ in 0..4 {
            let n_tris = doc.triangles.len();
            let kind = rng.below(10);
            let closed_before = stats(&doc).watertight;
            let result: Result<EditMesh, GenError> = match kind {
                0 => {
                    let f = rng.below(n_tris) as u32;
                    let o = [rng.unit() - 0.5, rng.unit() - 0.5, rng.unit() + 0.1];
                    extrude_faces(&doc, &[f], o, None)
                }
                1 => {
                    let e = random_edge(&mut rng, &doc);
                    extrude_edges(&doc, &[e], [0.0, 0.0, 0.5], None)
                }
                2 => {
                    let e = random_edge(&mut rng, &doc);
                    bevel_edges(&doc, &[e], 0.05 + 0.1 * rng.unit(), 1 + rng.below(3) as u32, None)
                }
                3 => {
                    let e = random_edge(&mut rng, &doc);
                    loop_cut(&doc, e, None, 1 + rng.below(2) as u32).map(|r| r.0)
                }
                4 => delete(&doc, &DeleteSelection::Faces(vec![rng.below(n_tris) as u32])),
                5 => {
                    let v = rng.below(doc.positions.len()) as u32;
                    transform_selection(
                        &doc,
                        &[v],
                        translation([rng.unit() - 0.5, rng.unit() - 0.5, rng.unit() - 0.5]),
                    )
                }
                6 => {
                    let plane = Plane {
                        normal: [rng.unit() - 0.5, rng.unit() - 0.5, rng.unit() - 0.5],
                        offset: 0.5 + rng.unit(),
                    };
                    plane_cut(&doc, plane, 1)
                }
                7 => {
                    let planes = [Plane {
                        normal: [0.0, 0.0, 1.0],
                        offset: 0.5 + 1.5 * rng.unit(),
                    }];
                    convex_intersect(&doc, &planes, 2)
                }
                8 => {
                    let f = rng.below(n_tris) as u32;
                    uv_project(&doc, Some(&[f]), UvProjection::Box, 1.0, [0.0; 2])
                }
                _ => {
                    let v = rng.below(doc.positions.len()) as u32;
                    delete(&doc, &DeleteSelection::Vertices(vec![v]))
                }
            };
            match result {
                Ok(next) => {
                    assert_eq!(next.validate(), Ok(()), "op {kind}");
                    connectivity(&next).expect("connectivity builds");
                    // Every op except delete and boundary-edge extrude keeps a closed document
                    // closed (a transform could weld two vertices by chance; this seed does not).
                    if closed_before && ![1, 4, 9].contains(&kind) {
                        let s = stats(&next);
                        assert!(s.watertight, "op {kind} opened a closed document: {s:?}");
                    }
                    doc = next;
                    applied[kind] += 1;
                }
                Err(_) => refused[kind] += 1,
            }
        }
    }
    // The seed keeps this reproducible; every op kind applies at least once.
    eprintln!("applied per op {applied:?}, refused per op {refused:?}");
    assert!(
        applied.iter().all(|&n| n > 0),
        "applied {applied:?}, refused {refused:?}"
    );
    assert!(applied.iter().sum::<usize>() > refused.iter().sum::<usize>());
}

#[test]
fn every_gen_error_variant_is_reachable() {
    let m = cube(2.0);
    let codes = [
        extrude_faces(&m, &[], [0.0, 0.0, 1.0], None).map(|_| ()),
        bevel_edges(&m, &[(4, 5)], 0.25, 65, None).map(|_| ()),
        bevel_edges(&m, &[(4, 5)], 3.0, 1, None).map(|_| ()),
        plane_cut(
            &open_box(),
            Plane {
                normal: [1.0, 0.0, 0.0],
                offset: 0.5,
            },
            0,
        )
        .map(|_| ()),
    ]
    .map(|r| r.err().map(|e| e.code()));
    assert_eq!(
        codes,
        [
            Some("gen_invalid_input"),
            Some("gen_too_large"),
            Some("gen_bevel_too_wide"),
            Some("gen_cap_not_closed")
        ]
    );
}

// --- edge cases ---------------------------------------------------------------------------------

/// A point of segment `a → b` strictly between the ends, as the fraction from `a`.
fn segment_t(p: [f32; 3], a: [f32; 3], b: [f32; 3]) -> Option<f32> {
    let d = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let v = [p[0] - a[0], p[1] - a[1], p[2] - a[2]];
    let len2 = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
    if len2 == 0.0 {
        return None;
    }
    let t = (v[0] * d[0] + v[1] * d[1] + v[2] * d[2]) / len2;
    if t <= 0.0 || t >= 1.0 {
        return None;
    }
    let closest = [a[0] + d[0] * t, a[1] + d[1] * t, a[2] + d[2] * t];
    let err = (p[0] - closest[0]).powi(2) + (p[1] - closest[1]).powi(2) + (p[2] - closest[2]).powi(2);
    (err <= 1e-20).then_some(t)
}

/// Spec 127 § 7: cut and weld points interpolate the UVs of the edge they lie on.
///
/// `bevel_edges` slides each end of a beveled edge along the next sharp edge and stores that
/// point's UV from barycentric coordinates in the sector's first triangle. That triangle often
/// does not contain the slide edge (one slide leaves its plane), so the UV is not the lerp of
/// the edge's endpoints. Chamfer positions are still the points at distance `width` along those
/// edges (the cube volume pin).
#[test]
fn bevel_slide_point_uvs_are_edge_lerps() {
    let mut m = cube(2.0);
    // Distinct per-vertex UVs. Vertex 6 is not the affine extension of triangle 4-5-7, and
    // vertex 0 is off the top face, so a barycentric lookup in the wrong triangle cannot match
    // the edge lerp by accident.
    m.uvs = vec![
        [0.0, 1.0],
        [3.0, 0.5],
        [0.25, 0.75],
        [2.0, 2.0],
        [0.0, 0.0],
        [1.0, 0.0],
        [0.0, 5.0],
        [4.0, 0.5],
    ];
    let out = bevel_edges(&m, &[(4, 5)], 0.25, 1, None).expect("bevel");
    assert_eq!(out.uvs.len(), out.positions.len());
    for (i, p) in m.positions.iter().enumerate() {
        if let Some(j) = out.positions.iter().position(|q| q == p) {
            assert_eq!(out.uvs[j], m.uvs[i], "untouched vertex {i} keeps its UV");
        }
    }
    let mut edges = Vec::new();
    for tri in &m.triangles {
        for k in 0..3 {
            let (a, b) = (tri[k] as usize, tri[(k + 1) % 3] as usize);
            if a < b {
                edges.push((a, b));
            }
        }
    }
    let mut checked = 0;
    for (i, p) in out.positions.iter().enumerate() {
        if m.positions.iter().any(|q| q == p) {
            continue;
        }
        let Some((a, b, t)) = edges
            .iter()
            .find_map(|&(a, b)| segment_t(*p, m.positions[a], m.positions[b]).map(|t| (a, b, t)))
        else {
            panic!(
                "new vertex {p:?} is not on an original edge; positions {:?}",
                out.positions
            );
        };
        let (ua, ub) = (m.uvs[a], m.uvs[b]);
        let expect = [ua[0] + (ub[0] - ua[0]) * t, ua[1] + (ub[1] - ua[1]) * t];
        assert_eq!(
            out.uvs[i], expect,
            "slide at {p:?} on edge {a}-{b} (t = {t}) has UV {:?}, want the endpoint lerp {expect:?}",
            out.uvs[i]
        );
        checked += 1;
    }
    // One cube edge, segments = 1: two ends, two slides each, both original ends removed.
    assert_eq!(checked, 4, "every new chamfer vertex lies on a slide edge");
}

/// Spec 127 § 5.3: `segments` outside `1..=64` is `GenError::TooLarge`, including 0.
#[test]
fn bevel_segments_zero_is_too_large() {
    assert!(
        matches!(
            bevel_edges(&cube(2.0), &[(4, 5)], 0.25, 0, None),
            Err(GenError::TooLarge {
                value: 0,
                limit: 64,
                ..
            })
        ),
        "spec 127 § 5.3: segments 0 is TooLarge, got {:?}",
        bevel_edges(&cube(2.0), &[(4, 5)], 0.25, 0, None)
    );
}

/// Segmented strips interpolate between the two independently interpolated slide UVs.
#[test]
fn bevel_arc_uvs_interpolate_correct_slide_endpoints() {
    let mut m = cube(2.0);
    m.uvs = vec![
        [0.0, 1.0],
        [3.0, 0.5],
        [0.25, 0.75],
        [2.0, 2.0],
        [0.0, 0.0],
        [1.0, 0.0],
        [0.0, 5.0],
        [4.0, 0.5],
    ];
    let lerp = |a: [f32; 2], b: [f32; 2], t: f32| [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
    for segments in [2, 3, 4, 7, MAX_BEVEL_SEGMENTS] {
        for width in [0.125, 0.25] {
            for edge in [(4, 5), (5, 4)] {
                let out = bevel_edges(&m, &[edge], width, segments, None).expect("segmented bevel");
                let mut checked = 0;
                for (x, origin, y_end, z_end) in [(0.0, 4, 6, 0), (2.0, 5, 7, 1)] {
                    let from_uv = lerp(m.uvs[origin], m.uvs[y_end], width / 2.0);
                    let to_uv = lerp(m.uvs[origin], m.uvs[z_end], width / 2.0);
                    for j in 0..=segments {
                        let t = j as f32 / segments as f32;
                        let (sin, cos) = det::sin_cos(std::f32::consts::FRAC_PI_2 * t);
                        let expected_p = [x, width * (1.0 - sin), 2.0 - width * (1.0 - cos)];
                        let i = out
                            .positions
                            .iter()
                            .position(|p| p.iter().zip(expected_p).all(|(a, b)| (a - b).abs() < 1e-6))
                            .expect("each arc sample exists");
                        let expected_uv = lerp(from_uv, to_uv, t);
                        for (actual, expected) in out.uvs[i].iter().zip(expected_uv) {
                            assert!(
                                (actual - expected).abs() < 1e-6,
                                "segments {segments}, width {width}, edge {edge:?}, sample {j}, position {:?}: UV {:?}, expected {expected_uv:?}",
                                out.positions[i],
                                out.uvs[i]
                            );
                        }
                        checked += 1;
                    }
                }
                assert_eq!(checked, 2 * (segments + 1));
                assert_eq!(out.positions.len(), 8 + 2 * segments as usize);
                for (p, uv) in out.positions.iter().zip(&out.uvs) {
                    if let Some(i) = m.positions.iter().position(|old| old == p) {
                        assert_eq!(*uv, m.uvs[i], "untouched UV");
                    }
                }
                assert_eq!(
                    out,
                    bevel_edges(&m, &[edge], width, segments, None).expect("repeat")
                );
            }
        }
    }
}

/// Welded connectivity must not mix UV endpoints from different triangle copies.
#[test]
fn bevel_slide_uvs_use_one_incident_half_edge_across_seams() {
    let base = cube(2.0);
    let mut m = EditMesh::default();
    for (face, tri) in base.triangles.iter().enumerate() {
        let start = m.positions.len() as u32;
        for &v in tri {
            m.positions.push(base.positions[v as usize]);
            // Distinct triangle charts, with non-affine values across the cube's quads.
            m.uvs
                .push([face as f32 * 100.0 + (v * v) as f32, face as f32 + v as f32]);
        }
        m.triangles.push([start, start + 1, start + 2]);
        m.materials.push(0);
    }
    let a = m
        .positions
        .iter()
        .position(|p| *p == base.positions[4])
        .expect("edge origin");
    let b = m
        .positions
        .iter()
        .position(|p| *p == base.positions[5])
        .expect("edge target");
    let out = bevel_edges(&m, &[(a as u32, b as u32)], 0.25, 1, None).expect("split bevel");
    let mut checked = 0;
    for (p, uv) in out.positions.iter().zip(&out.uvs) {
        if base.positions.contains(p) {
            continue;
        }
        let mut candidates = Vec::new();
        for tri in &m.triangles {
            for k in 0..3 {
                let (a, b) = (tri[k] as usize, tri[(k + 1) % 3] as usize);
                if let Some(t) = segment_t(*p, m.positions[a], m.positions[b]) {
                    candidates.push([
                        m.uvs[a][0] + (m.uvs[b][0] - m.uvs[a][0]) * t,
                        m.uvs[a][1] + (m.uvs[b][1] - m.uvs[a][1]) * t,
                    ]);
                }
            }
        }
        assert!(
            candidates.contains(uv),
            "slide {p:?}: UV {uv:?} is not an incident edge lerp {candidates:?}"
        );
        checked += 1;
    }
    assert_eq!(checked, 4);
    assert!(stats(&out).watertight);
}
