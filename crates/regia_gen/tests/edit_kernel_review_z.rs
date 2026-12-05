// SPDX-License-Identifier: MPL-2.0
//! Edge cases of the procedural-model edit kernel (spec 127 § 5, ADR-10749).
//!
//! `review_z_*` pin edge cases of the kernel against ADR-10749. `covers_*` lock behavior that
//! `edit_kernel.rs` documents but does not exercise: the side a loop cut's `t` is measured from, the spacing
//! of
//! several cuts, the projective row of a transform, and the bevel error paths of spec 127 § 13.1
//! ("every error path"). Geometry is checked analytically: no golden images, no wall-clock asserts.

use std::collections::BTreeSet;

use regia_gen::edit::{
    DeleteSelection, EditMesh, LoopCutReport, bevel_edges, delete, extrude_edges, extrude_faces, loop_cut,
    transform_selection,
};
use regia_gen::{GenError, MeshStats, mesh_stats};

/// A cube `[0, h]³` with 8 shared vertices (index = x | y << 1 | z << 2) and 12 triangles; faces
/// -X, +X, -Y, +Y, -Z, +Z in that order, each `(q0 q1 q2) (q0 q2 q3)` (as in `edit_kernel.rs`).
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

/// The cube without its top face: one boundary loop 4 -> 5 -> 7 -> 6.
fn open_box() -> EditMesh {
    delete(&cube(1.0), &DeleteSelection::Faces(vec![10, 11])).expect("delete top")
}

fn stats(m: &EditMesh) -> MeshStats {
    mesh_stats(&m.to_cpu_mesh())
}

fn invalid(r: Result<EditMesh, GenError>, needle: &str) {
    match r {
        Err(GenError::InvalidInput(msg)) => {
            assert!(msg.contains(needle), "message {msg:?} lacks {needle:?}");
        }
        other => panic!("expected invalid_input containing {needle:?}, got {other:?}"),
    }
}

fn translation(d: [f32; 3]) -> [f32; 16] {
    [
        1.0, 0.0, 0.0, d[0], 0.0, 1.0, 0.0, d[1], 0.0, 0.0, 1.0, d[2], 0.0, 0.0, 0.0, 1.0,
    ]
}

/// The triangles whose twice-area vector is at most `1e-12` long: the measure of
/// `bevel_outputs_have_no_slivers` in `edit_kernel.rs`.
fn zero_area_triangles(m: &EditMesh) -> Vec<usize> {
    m.triangles
        .iter()
        .enumerate()
        .filter_map(|(t, tri)| {
            let [a, b, c] = tri.map(|i| m.positions[i as usize]);
            let u = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let n = [
                u[1] * v[2] - u[2] * v[1],
                u[2] * v[0] - u[0] * v[2],
                u[0] * v[1] - u[1] * v[0],
            ];
            ((n[0] * n[0] + n[1] * n[1] + n[2] * n[2]) <= 1e-12).then_some(t)
        })
        .collect()
}

// --- findings (review-z) ----------------------------------------------------------------------

/// ADR-11278: position-welded topology cannot represent manifold walls at a pinch.
/// v09-pmodel-sheet-topology must restore the original success assertions.
#[test]
fn review_z_extrude_faces_regions_touching_at_one_vertex_stay_watertight_refused() {
    let mut m = cube(2.0);
    m.uvs = vec![[-0.0, 0.25]; m.positions.len()];
    let before = mesh_bits(&m);
    for offset in [[1.0, 1.0, 1.0], [0.2, 0.1, 0.3], [0.0, 0.0, -3.0]] {
        invalid(extrude_faces(&m, &[0, 8], offset, None), "pinched");
        assert_eq!(mesh_bits(&m), before, "offset {offset:?}");
    }
}

/// ADR-11278: boundary runs meeting only at one position must be refused without mutation.
/// v09-pmodel-sheet-topology must restore the original success assertions.
#[test]
fn review_z_extrude_edges_runs_through_a_pinch_vertex_stay_manifold_refused() {
    let mut open = delete(&pyramid(), &DeleteSelection::Faces(vec![2, 4])).expect("delete two lateral faces");
    open.uvs = vec![[-0.0, 0.25]; open.positions.len()];
    let s = stats(&open);
    assert_eq!((s.boundary_edges, s.non_manifold_edges), (6, 0));
    let before = mesh_bits(&open);
    let offset = [0.3, -0.2, 0.5];
    invalid(extrude_edges(&open, &[(4, 1), (4, 3)], offset, None), "pinched");
    assert_eq!(mesh_bits(&open), before);
    // The chained run `2 -> 4 -> 1` stays on one sheet and is still legal.
    let chained = extrude_edges(&open, &[(2, 4), (4, 1)], offset, None).expect("extrude a chained run");
    let c = stats(&chained);
    assert_eq!(c.non_manifold_edges, 0, "{c:?}");
    assert_eq!(chained.positions.len(), 8);
    assert_eq!(c.boundary_edges, 8);
    assert_eq!(mesh_bits(&open), before);
}

/// ADR-11278 uses welded positions, including seams with separate vertex indices.
#[test]
fn pinched_extrusion_refusal_uses_positions_and_boundary_fans() {
    let mut m = cube(2.0);
    // Give the second selected region a separate index at the same corner.
    m.positions.push(m.positions[0]);
    m.triangles[8][0] = 8;
    let before = mesh_bits(&m);
    for faces in [&[0, 8][..], &[8, 0, 8][..]] {
        invalid(extrude_faces(&m, faces, [0.3, 0.2, 0.5], Some(7)), "pinched");
        assert_eq!(mesh_bits(&m), before);
    }
    let open = delete(&pyramid(), &DeleteSelection::Faces(vec![2, 4])).expect("open pyramid");
    let before = mesh_bits(&open);
    // Same-direction runs, and a nominal chain that jumps between incident sheets.
    for edges in [vec![(4, 1), (4, 3)], vec![(1, 4), (3, 4)], vec![(2, 4), (4, 3)]] {
        invalid(extrude_edges(&open, &edges, [0.3, -0.2, 0.5], Some(7)), "pinched");
        assert_eq!(mesh_bits(&open), before);
    }
}

/// The refusal leaves genuinely disjoint regions supported (ADR-11278).
#[test]
fn disjoint_face_extrusions_still_succeed() {
    let m = cube(2.0);
    let out = extrude_faces(&m, &[0, 3], [0.3, 0.2, 0.5], None).expect("disjoint regions");
    assert!(stats(&out).watertight);
    assert_eq!(out.positions.len(), 14);
    assert_eq!(out.triangles.len(), 24);
}

/// All stored fields by bits, including signed zero in positions and UVs.
fn mesh_bits(mesh: &EditMesh) -> Vec<u32> {
    let mut bits = Vec::new();
    for values in [mesh.positions.as_flattened(), mesh.uvs.as_flattened()] {
        bits.push(values.len() as u32);
        bits.extend(values.iter().map(|v| v.to_bits()));
    }
    bits.push(mesh.triangles.len() as u32);
    bits.extend_from_slice(mesh.triangles.as_flattened());
    bits.push(mesh.materials.len() as u32);
    bits.extend_from_slice(&mesh.materials);
    bits
}

/// A square pyramid: a 2 m base at `z = 0` and the apex 1.5 m up; faces `(0 3 2) (0 2 1)` (base)
/// and `(0 1 4) (1 2 4) (2 3 4) (3 0 4)` (sides).
fn pyramid() -> EditMesh {
    EditMesh {
        positions: vec![
            [0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0],
            [2.0, 2.0, 0.0],
            [0.0, 2.0, 0.0],
            [1.0, 1.0, 1.5],
        ],
        uvs: Vec::new(),
        triangles: vec![[0, 3, 2], [0, 2, 1], [0, 1, 4], [1, 2, 4], [2, 3, 4], [3, 0, 4]],
        materials: vec![0; 6],
    }
}

/// Spec 127 § 5.3 and the work item's `bevel_outputs_have_no_slivers`: a bevel result carries no
/// zero-area triangle.
///
/// Beveling one lateral edge (the apex to base corner 0) ends at the apex with four faces around
/// it. Two of them lie between the edge's two side faces, so the bevel keeps the apex and inserts
/// each slide point into the face beside it, where it is collinear with the apex and that face's
/// next corner. The ear clipper then takes the whole face as its first ear (the slide point sits a
/// rounding step outside it) and is left with the collinear remainder `(apex, corner, slide)`: a
/// zero-area triangle in a closed document. The cube cases of `edit_kernel.rs` stay clean only
/// because their slide points are exactly collinear there.
#[test]
fn review_z_bevel_fan_path_leaves_no_zero_area_triangle_on_a_pyramid() {
    let m = pyramid();
    for width in [0.1, 0.24, 0.3, 0.5] {
        let out = bevel_edges(&m, &[(4, 0)], width, 1, None).expect("one lateral edge, a chamfer");
        let s = stats(&out);
        assert!(s.watertight, "width {width}: {s:?}");
        let zero = zero_area_triangles(&out);
        assert!(
            zero.is_empty(),
            "width {width}: zero-area triangles {zero:?} in a closed bevel result"
        );
    }
}

/// ADR-10749 point 8 must describe what `bevel_edges` does with a slide point's UV. Since the
/// review-g fix (d16dfa0176) a slide point interpolates the UVs of the edge it slides along (spec
/// 127 § 7, `bevel_slide_point_uvs_are_edge_lerps`), but the ADR still says every new in-face
/// point, slides included, takes barycentric coordinates in its source triangle.
#[test]
fn review_z_adr_10749_point_8_describes_slide_uvs_as_the_edge_lerp() {
    let decisions = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/decisions.md"))
        .expect("docs/decisions.md");
    let adr = decisions
        .split("## ADR-10749:")
        .nth(1)
        .expect("ADR-10749 is in docs/decisions.md");
    let adr = adr.split("\n## ADR-").next().unwrap_or_default();
    let flat: String = adr.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains("8. **UVs.**"),
        "ADR-10749 point 8 (UVs) moved; update this test's anchor"
    );
    assert!(
        !flat.contains("(miter, slide) take UVs by barycentric coordinates in their source triangle"),
        "ADR-10749 point 8 still says slide points take barycentric UVs; since d16dfa0176 they \
         interpolate the endpoint UVs of the edge they slide along (spec 127 § 7)"
    );
}

// --- coverage ---------------------------------------------------------------------------------

/// Spec 127 § 5.4: with `cuts = 1` the loop sits at `t` along each ring edge, "measured from the
/// side of the hint's first vertex". The committed tests place `t` but never read where.
#[test]
fn covers_loop_cut_t_is_measured_from_the_hint_first_vertex() {
    let m = cube(2.0);
    // Vertex 0 is the bottom of the hint edge: every ring edge is cut a quarter way up.
    let (low, report) = loop_cut(&m, (0, 4), Some(0.25), 1).expect("cut from vertex 0");
    assert_eq!(
        report,
        LoopCutReport {
            cut_edges: 4,
            stopped: false
        }
    );
    assert_eq!(low.positions.len(), 12);
    assert!(
        low.positions[8..].iter().all(|p| p[2] == 0.5),
        "{:?}",
        &low.positions[8..]
    );
    // The hint the other way round: the same loop is measured from the top.
    let (high, _) = loop_cut(&m, (4, 0), Some(0.25), 1).expect("cut from vertex 4");
    assert_eq!(high.positions.len(), 12);
    assert!(
        high.positions[8..].iter().all(|p| p[2] == 1.5),
        "{:?}",
        &high.positions[8..]
    );
    assert!(stats(&low).watertight);
    assert!(stats(&high).watertight);
}

/// Spec 127 § 5.4: with `cuts > 1` the loops are evenly spaced along each crossed edge.
#[test]
fn covers_loop_cut_spaces_several_cuts_evenly() {
    let (out, report) = loop_cut(&cube(2.0), (0, 4), None, 3).expect("three cuts");
    assert_eq!(
        report,
        LoopCutReport {
            cut_edges: 4,
            stopped: false
        }
    );
    assert_eq!(out.positions.len(), 8 + 4 * 3);
    // Three loops, a quarter, a half and three quarters up each of the four ring edges.
    for (height, cuts) in [(0.5f32, 4), (1.0, 4), (1.5, 4)] {
        let at_height = out.positions[8..].iter().filter(|p| p[2] == height).count();
        assert_eq!(at_height, cuts, "height {height}");
    }
    let heights: BTreeSet<u32> = out.positions[8..].iter().map(|p| p[2].to_bits()).collect();
    assert_eq!(heights.len(), 3);
    assert!(stats(&out).watertight);
}

/// Spec 127 § 5.6 and the rustdoc: a projective bottom row divides by `w`. The committed tests
/// only reach the `w = 0` refusal.
#[test]
fn covers_transform_divides_by_w() {
    let m = cube(1.0);
    // Bottom row `0 0 1 1`: w = z + 1.
    let mut perspective = translation([0.0; 3]);
    perspective[14] = 1.0;
    let out = transform_selection(&m, &[7], perspective).expect("projective transform");
    assert_eq!(out.positions[7], [0.5, 0.5, 0.5]);
    assert_eq!(out.positions[..7], m.positions[..7]);
    assert_eq!(out.triangles, m.triangles);
    // Bottom row `0 0 1 0`: w = z, which is zero at the bottom corner.
    let mut w_is_z = translation([0.0; 3]);
    w_is_z[14] = 1.0;
    w_is_z[15] = 0.0;
    invalid(transform_selection(&m, &[0], w_is_z), "w is zero");
}

/// Spec 127 § 5.3: an empty, out-of-range or zero-length edge selection is `invalid_input`, before
/// any corner is looked at.
#[test]
fn covers_bevel_selection_errors() {
    let m = cube(2.0);
    invalid(bevel_edges(&m, &[], 0.25, 1, None), "empty edge selection");
    invalid(
        bevel_edges(&m, &[(4, 99)], 0.25, 1, None),
        "edge (4, 99) is out of range",
    );
    // A second vertex index at the position of vertex 4: the edge (8, 4) welds to zero length.
    let mut twin = m.clone();
    let copy = twin.positions[4];
    twin.positions.push(copy);
    invalid(
        bevel_edges(&twin, &[(8, 4)], 0.25, 1, None),
        "edge (8, 4) has zero length",
    );
    // The same edge through the other index of one end is the cube edge (4, 5).
    assert!(bevel_edges(&twin, &[(8, 5)], 0.25, 1, None).is_ok());
}

/// Spec 127 § 13.1 ("every error path") and ADR-10749 point 4: the corner refusals of the bevel.
#[test]
fn covers_bevel_corner_refusals() {
    // An interior edge that ends on the boundary of the document: the fan at vertex 4 is open.
    invalid(
        bevel_edges(&open_box(), &[(0, 4)], 0.25, 1, None),
        "vertex 4 has an open fan",
    );
    // A two-triangle pillow (every edge interior): at each end of the selected edge the two faces
    // beside it are the whole fan.
    let pillow = EditMesh {
        positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        uvs: Vec::new(),
        triangles: vec![[0, 1, 2], [2, 1, 0]],
        materials: vec![0, 0],
    };
    invalid(
        bevel_edges(&pillow, &[(0, 1)], 0.1, 1, None),
        "unsupported corner at vertex 0 (1 selected edges)",
    );
    // The first triangle of the edge (0, 1) has three collinear corners.
    let collinear = EditMesh {
        positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 1.0, 1.0]],
        uvs: Vec::new(),
        triangles: vec![[0, 1, 2], [1, 0, 3]],
        materials: vec![0, 0],
    };
    invalid(
        bevel_edges(&collinear, &[(0, 1)], 0.1, 1, None),
        "edge (0, 1) borders a zero-area triangle",
    );
}

/// ADR-10749 point 4: "A slide that reaches the far end of its edge (both ends summed)" is
/// `BevelTooWide`. The committed tests only slide past an edge from one end.
#[test]
fn covers_bevel_slides_from_both_ends_of_one_edge() {
    let m = cube(2.0);
    // The top and bottom edges of the -X and -Y faces: at vertices 0 and 4 the two side faces are a
    // two-group sector, so both slide along the vertical edge 0-4 toward each other.
    let around = [(4, 6), (4, 5), (0, 2), (0, 1)];
    // Each slide alone fits (1.0 < 2.0, the length of edge 0-4); together they meet.
    assert!(matches!(
        bevel_edges(&m, &around, 1.0, 1, None),
        Err(GenError::BevelTooWide {
            width,
            ring: 0,
            ..
        }) if width == 1.0
    ));
    // A width that leaves half of the edge between the two slides gives a closed document.
    let out = bevel_edges(&m, &around, 0.5, 1, None).expect("bevel around two faces");
    let s = stats(&out);
    assert!(s.watertight, "{s:?}");
    assert_eq!(out.positions.len(), 14);
    assert_eq!(out.triangles.len(), 24);
}
