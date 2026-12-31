// SPDX-License-Identifier: MPL-2.0
//! Planar acceptance test 8 (`planar_decompose_*`): deterministic exact integer-grid concave
//! polygon decomposition into convex pieces (ADR-15433).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::constants::PI;
use regia_phys_core::narrow::Hull;
use regia_phys_core::{
    DEFAULT_PLANAR_SLAB, DetMath, MAX_PLANAR_POLYGON_VERTICES, PinnedLibm, PlanarPolygonError, Shape,
    decompose_planar_polygon, decompose_planar_polygon_2d, decompose_planar_polygon_with_limit,
    planar_polygon_area, planar_polygon_mass, planar_shape_mass,
};

fn validate_decomposition(poly: &[[f32; 2]], max_verts: usize) -> Vec<Vec<[f32; 2]>> {
    let pieces = decompose_planar_polygon_2d(poly, max_verts).expect("valid simple CCW polygon");
    assert!(!pieces.is_empty());

    let orig_area = planar_polygon_area(poly);
    let mut sum_area = 0.0f32;
    for (idx, piece) in pieces.iter().enumerate() {
        assert!(piece.len() >= 3, "piece {idx} has < 3 vertices");
        assert!(
            piece.len() <= max_verts,
            "piece {idx} has {} > {max_verts} vertices",
            piece.len()
        );
        // Every piece must build a valid strictly-convex CCW planar prism!
        let hull = Hull::from_planar_polygon(piece, DEFAULT_PLANAR_SLAB)
            .unwrap_or_else(|e| panic!("piece {idx} failed convex prism validation: {e}"));
        assert!(hull.is_planar_prism());
        let a = planar_polygon_area(piece);
        assert!(a > 0.0, "piece {idx} area must be positive");
        sum_area += a;
    }

    assert!(
        (sum_area - orig_area).abs() <= 1e-3 * orig_area + 1e-5,
        "piece area sum {sum_area} disagrees with polygon area {orig_area}"
    );
    pieces
}

#[test]
fn planar_decompose_repeatability_and_rotation_invariance() {
    // Concave L-shape, U-shape, and 5-pointed star.
    let shapes: [Vec<[f32; 2]>; 3] = [
        vec![
            [0.0, 0.0],
            [3.0, 0.0],
            [3.0, 1.0],
            [1.0, 1.0],
            [1.0, 3.0],
            [0.0, 3.0],
        ],
        vec![
            [0.0, 0.0],
            [4.0, 0.0],
            [4.0, 3.0],
            [3.0, 3.0],
            [3.0, 1.0],
            [1.0, 1.0],
            [1.0, 3.0],
            [0.0, 3.0],
        ],
        // 10-vertex non-convex star (exact binary fractions via quantization).
        (0usize..10)
            .map(|i| {
                let r = if i.is_multiple_of(2) { 2.0 } else { 0.75 };
                let a = 2.0 * PI * (i as f32) / 10.0;
                [r * PinnedLibm.cos(a), r * PinnedLibm.sin(a)]
            })
            .collect(),
    ];

    for (s_idx, poly) in shapes.iter().enumerate() {
        let base = validate_decomposition(poly, MAX_PLANAR_POLYGON_VERTICES);
        // Repeatability across repeated runs.
        let again = validate_decomposition(poly, MAX_PLANAR_POLYGON_VERTICES);
        assert_eq!(base, again, "shape {s_idx} not repeatable");

        // Cyclic start-index rotation invariance across EVERY shift.
        for shift in 1..poly.len() {
            let mut rotated = poly.clone();
            rotated.rotate_left(shift);
            let rot_pieces = validate_decomposition(&rotated, MAX_PLANAR_POLYGON_VERTICES);
            assert_eq!(
                base, rot_pieces,
                "shape {s_idx} rotation shift={shift} produced different pieces"
            );
        }

        // Compound wrapper & areal mass conservation.
        let compound = decompose_planar_polygon(poly, DEFAULT_PLANAR_SLAB).unwrap();
        assert_eq!(compound.children().len(), base.len());
        let md_poly = planar_polygon_mass(poly, 2.0).unwrap();
        let md_comp = planar_shape_mass(&Shape::Compound(compound), 2.0);
        assert!(
            (md_comp.mass - md_poly.mass).abs() <= 1e-3 * md_poly.mass + 1e-4,
            "shape {s_idx} compound mass {} != polygon mass {}",
            md_comp.mass,
            md_poly.mass
        );
        assert!((md_comp.center.x - md_poly.center.x).abs() < 1e-3);
        assert!((md_comp.center.y - md_poly.center.y).abs() < 1e-3);
        assert_eq!(md_comp.center.z.to_bits(), 0);
        assert!(
            (md_comp.inertia.cz.z - md_poly.inertia.cz.z).abs() <= 1e-2 * md_poly.inertia.cz.z + 1e-3,
            "shape {s_idx} compound Izz {} != polygon Izz {}",
            md_comp.inertia.cz.z,
            md_poly.inertia.cz.z
        );
    }
}

#[test]
fn planar_decompose_splits_large_convex_polygon_within_vertex_limit() {
    // A 64-gon exceeds MAX_PLANAR_POLYGON_VERTICES (42), so decomposition must split it into
    // strictly convex pieces each with <= 42 vertices.
    let poly: Vec<[f32; 2]> = (0..64)
        .map(|i| {
            let a = 2.0 * PI * (i as f32) / 64.0;
            [5.0 * PinnedLibm.cos(a), 5.0 * PinnedLibm.sin(a)]
        })
        .collect();
    let pieces = validate_decomposition(&poly, MAX_PLANAR_POLYGON_VERTICES);
    assert!(pieces.len() >= 2, "64-gon must split into at least 2 pieces");

    // Also verify custom small vertex limit (e.g. triangles only, max_vertices = 3).
    let tris = validate_decomposition(&poly, 3);
    assert_eq!(tris.len(), 62);
    let comp = decompose_planar_polygon_with_limit(&poly, DEFAULT_PLANAR_SLAB, 8).unwrap();
    assert!(!comp.children().is_empty());
}

#[test]
fn planar_decompose_typed_refusals() {
    // Self-intersecting bowtie / figure-8.
    let bowtie = [[0.0, 0.0], [2.0, 2.0], [2.0, 0.0], [0.0, 2.0]];
    assert_eq!(
        decompose_planar_polygon_2d(&bowtie, MAX_PLANAR_POLYGON_VERTICES),
        Err(PlanarPolygonError::SelfIntersecting)
    );

    // Zero-area collinear ring.
    let collinear = [[0.0, 0.0], [1.0, 0.0], [2.0, 0.0], [3.0, 0.0]];
    assert_eq!(
        decompose_planar_polygon_2d(&collinear, MAX_PLANAR_POLYGON_VERTICES),
        Err(PlanarPolygonError::ZeroArea)
    );

    // Clockwise L-shape.
    let cw_l = [
        [0.0, 0.0],
        [0.0, 3.0],
        [1.0, 3.0],
        [1.0, 1.0],
        [3.0, 1.0],
        [3.0, 0.0],
    ];
    assert_eq!(
        decompose_planar_polygon_2d(&cw_l, MAX_PLANAR_POLYGON_VERTICES),
        Err(PlanarPolygonError::Clockwise)
    );

    // Repeated vertices.
    let repeated = [[0.0, 0.0], [2.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0]];
    assert_eq!(
        decompose_planar_polygon_2d(&repeated, MAX_PLANAR_POLYGON_VERTICES),
        Err(PlanarPolygonError::RepeatedVertex)
    );

    // Fewer than 3 vertices.
    assert_eq!(
        decompose_planar_polygon_2d(&[[0.0, 0.0], [1.0, 0.0]], MAX_PLANAR_POLYGON_VERTICES),
        Err(PlanarPolygonError::TooFewVertices)
    );

    // Non-finite coordinates.
    assert_eq!(
        decompose_planar_polygon_2d(&[[0.0, 0.0], [1.0, f32::INFINITY], [0.0, 1.0]], 8),
        Err(PlanarPolygonError::NonFinite)
    );

    // Invalid vertex limit (< 3 or > 42).
    let sq = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    assert_eq!(
        decompose_planar_polygon_2d(&sq, 2),
        Err(PlanarPolygonError::TooManyVertices)
    );
    assert_eq!(
        decompose_planar_polygon_2d(&sq, MAX_PLANAR_POLYGON_VERTICES + 1),
        Err(PlanarPolygonError::TooManyVertices)
    );

    // Invalid slab.
    assert_eq!(
        decompose_planar_polygon(&sq, 0.0),
        Err(PlanarPolygonError::InvalidSlab)
    );
}
