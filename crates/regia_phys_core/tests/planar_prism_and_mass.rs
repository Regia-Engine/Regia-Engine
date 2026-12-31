// SPDX-License-Identifier: MPL-2.0
//! Planar acceptance tests 1 (`planar_prism_topology`) and 2 (`planar_mass_is_areal`) (ADR-15433).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::constants::PI;
use regia_phys_core::geom::{ConvexPart, HullParams};
use regia_phys_core::linalg::sqrt;
use regia_phys_core::narrow::Hull;
use regia_phys_core::{
    BodyDef, BodyError, BodyType, DEFAULT_PLANAR_SLAB, DetMath, MAX_PLANAR_POLYGON_VERTICES, PinnedLibm,
    PlanarDef, PlanarPolygonError, Quaternion, Shape, ShapeDef, Vec3, World, WorldDef, planar_capsule_mass,
    planar_circle_mass, planar_polygon_mass, planar_shape_mass,
};

fn regular_ngon(n: usize, radius: f32) -> Vec<[f32; 2]> {
    (0..n)
        .map(|i| {
            let angle = 2.0 * PI * (i as f32) / (n as f32);
            [radius * PinnedLibm.cos(angle), radius * PinnedLibm.sin(angle)]
        })
        .collect()
}

fn assert_prism_invariants(hull: &Hull, n: usize, slab: f32) {
    assert!(hull.is_planar_prism(), "n={n}: expected is_planar_prism()");
    assert_eq!(hull.planar_vertex_count(), Some(n));
    assert_eq!(hull.planar_slab(), Some(slab));

    // Exact canonical topology counts.
    assert_eq!(hull.points.len(), 2 * n);
    assert_eq!(hull.vertices.len(), 2 * n);
    assert_eq!(hull.faces.len(), n + 2);
    assert_eq!(hull.planes.len(), n + 2);
    assert_eq!(hull.edges.len(), 6 * n);
    assert_eq!(hull.edge_cosines.len(), 3 * n);
    assert_eq!(hull.center.z.to_bits(), 0, "prism center.z must be +0.0");

    // Exact side normals with z == 0.0 and cap normals (0, 0, +-1).
    for (i, pl) in hull.planes[..n].iter().enumerate() {
        assert_eq!(pl.normal.z.to_bits(), 0, "n={n} side {i} normal.z must be +0.0");
        let len = sqrt(pl.normal.x * pl.normal.x + pl.normal.y * pl.normal.y);
        assert!((len - 1.0).abs() < 1e-6, "n={n} side {i} normal not unit: {len}");
    }
    assert_eq!(hull.planes[n].normal, Vec3::Z);
    assert_eq!(hull.planes[n].offset, 0.5 * slab);
    assert_eq!(hull.planes[n + 1].normal, -Vec3::Z);
    assert_eq!(hull.planes[n + 1].offset, 0.5 * slab);

    // Full half-edge connectivity invariants.
    for (e_idx, e) in hull.edges.iter().enumerate() {
        let twin_idx = e.twin as usize;
        assert_ne!(twin_idx, e_idx, "half-edge {e_idx} is its own twin");
        let twin = hull.edges[twin_idx];
        assert_eq!(twin.twin as usize, e_idx, "twin involution broken at {e_idx}");
        let next = hull.edges[e.next as usize];
        assert_eq!(next.face, e.face, "next edge leaves face at {e_idx}");
        assert_eq!(
            next.origin, twin.origin,
            "destination of edge {e_idx} disagrees with twin origin"
        );
    }

    // Face cycle lengths: 4 for every side quad, `n` for each cap.
    for (f_idx, face) in hull.faces.iter().enumerate() {
        let start = face.edge as usize;
        let mut cur = start;
        let mut count = 0usize;
        loop {
            assert_eq!(hull.edges[cur].face as usize, f_idx);
            cur = hull.edges[cur].next as usize;
            count += 1;
            assert!(count <= 2 * n, "face {f_idx} cycle did not terminate");
            if cur == start {
                break;
            }
        }
        let expected = if f_idx < n { 4 } else { n };
        assert_eq!(count, expected, "n={n} face {f_idx} cycle length mismatch");
    }
}

/// Test 1: analytical convex prism topology for n = 3, 4, 8, 42; exact side normals `z == 0.0`;
/// typed refusals; planar world rejects non-prism hulls and off-plane poses.
#[test]
fn planar_prism_topology() {
    for n in [3usize, 4, 8, MAX_PLANAR_POLYGON_VERTICES] {
        let poly = regular_ngon(n, 1.5);
        let hull = Hull::from_planar_polygon(&poly, DEFAULT_PLANAR_SLAB).expect("valid prism");
        assert_prism_invariants(&hull, n, DEFAULT_PLANAR_SLAB);
    }

    let box_hull = Hull::make_planar_box(1.25, 0.75, 2.5).expect("valid planar box");
    assert_prism_invariants(&box_hull, 4, 2.5);

    // Typed refusals.
    assert_eq!(
        Hull::from_planar_polygon(&regular_ngon(43, 1.0), 1.0),
        Err(PlanarPolygonError::TooManyVertices)
    );
    assert_eq!(
        Hull::from_planar_polygon(&[[0.0, 0.0], [1.0, 0.0]], 1.0),
        Err(PlanarPolygonError::TooFewVertices)
    );
    // Concave L-shape.
    let concave_l = [
        [0.0, 0.0],
        [2.0, 0.0],
        [2.0, 1.0],
        [1.0, 1.0],
        [1.0, 2.0],
        [0.0, 2.0],
    ];
    assert_eq!(
        Hull::from_planar_polygon(&concave_l, 1.0),
        Err(PlanarPolygonError::NonConvex)
    );
    // Collinear midpoint on a box edge.
    let collinear = [[0.0, 0.0], [1.0, 0.0], [2.0, 0.0], [2.0, 1.0], [0.0, 1.0]];
    assert_eq!(
        Hull::from_planar_polygon(&collinear, 1.0),
        Err(PlanarPolygonError::NonConvex)
    );
    // Clockwise square.
    let cw = [[0.0, 0.0], [0.0, 1.0], [1.0, 1.0], [1.0, 0.0]];
    assert_eq!(
        Hull::from_planar_polygon(&cw, 1.0),
        Err(PlanarPolygonError::Clockwise)
    );
    // Zero-area collinear triangle.
    let zero_area = [[0.0, 0.0], [1.0, 0.0], [2.0, 0.0]];
    assert_eq!(
        Hull::from_planar_polygon(&zero_area, 1.0),
        Err(PlanarPolygonError::ZeroArea)
    );
    // Repeated vertex.
    let repeated = [[0.0, 0.0], [1.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
    assert_eq!(
        Hull::from_planar_polygon(&repeated, 1.0),
        Err(PlanarPolygonError::RepeatedVertex)
    );
    // Non-finite coordinates and invalid slab.
    let nan_tri = [[0.0, 0.0], [f32::NAN, 0.0], [0.0, 1.0]];
    assert_eq!(
        Hull::from_planar_polygon(&nan_tri, 1.0),
        Err(PlanarPolygonError::NonFinite)
    );
    for bad_slab in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        assert_eq!(
            Hull::make_planar_box(0.5, 0.5, bad_slab),
            Err(PlanarPolygonError::InvalidSlab)
        );
    }

    // Standard 3D Hull::make_box and ConvexPart/greedy_hull must NOT pass `is_planar_prism`, and
    // a planar World must reject them with `BodyError::NonPlanarShape`.
    let raw_3d_box = Hull::make_box(0.5, 0.5, 0.5);
    assert!(!raw_3d_box.is_planar_prism());
    let part = ConvexPart::from_points(
        "box",
        &[
            [-1.0, -1.0, -0.5],
            [1.0, -1.0, -0.5],
            [1.0, 1.0, -0.5],
            [-1.0, 1.0, -0.5],
            [-1.0, -1.0, 0.5],
            [1.0, -1.0, 0.5],
            [1.0, 1.0, 0.5],
            [-1.0, 1.0, 0.5],
        ],
        &HullParams::default(),
    )
    .expect("3D ConvexPart");
    let greedy = Hull::from_convex_part(&part).expect("3D greedy hull");
    assert!(!greedy.is_planar_prism());

    let mut world = World::new(WorldDef {
        planar: Some(PlanarDef::default()),
        ..WorldDef::default()
    });
    assert_eq!(
        world.create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::Hull(raw_3d_box)),
        )),
        Err(BodyError::NonPlanarShape)
    );
    assert_eq!(
        world.create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::Hull(greedy)),
        )),
        Err(BodyError::NonPlanarShape)
    );
    // Off-plane pose rejected with `BodyError::NonPlanarPose`.
    let valid_shape = Shape::planar_box(0.5, 0.5, DEFAULT_PLANAR_SLAB).unwrap();
    assert_eq!(
        world.create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.0, 0.25),
            ShapeDef::new(valid_shape.clone()),
        )),
        Err(BodyError::NonPlanarPose)
    );
    let mut bad_rot = BodyDef::new(BodyType::Dynamic, Vec3::ZERO, ShapeDef::new(valid_shape));
    bad_rot.rotation = Quaternion::from_axis_angle(Vec3::X, 0.3, &PinnedLibm);
    assert_eq!(world.create_body(&bad_rot), Err(BodyError::NonPlanarPose));
}

/// Test 2: areal mass properties for box, right triangle, off-centre polygon, circle, and capsule
/// match closed-form formulas and are bit-independent of `slab`.
#[test]
fn planar_mass_is_areal() {
    let density = 2.5f32;

    // 1. Centered box (w = 4, h = 2).
    let w = 4.0f32;
    let h = 2.0f32;
    let box_verts = [[-2.0, -1.0], [2.0, -1.0], [2.0, 1.0], [-2.0, 1.0]];
    let md_box = planar_polygon_mass(&box_verts, density).unwrap();
    let expected_m = density * w * h;
    let expected_izz = expected_m * (w * w + h * h) / 12.0;
    assert!((md_box.mass - expected_m).abs() < 1e-5);
    assert_eq!(md_box.center.z.to_bits(), 0);
    assert!(md_box.center.x.abs() < 1e-6 && md_box.center.y.abs() < 1e-6);
    assert!((md_box.inertia.cz.z - expected_izz).abs() < 1e-4);
    assert!(md_box.inertia.determinant() > 0.0);

    // 2. Right triangle (0,0)-(3,0)-(0,6): area = 9, centroid = (1, 2), Izz = m*(b^2+h^2)/18.
    let b = 3.0f32;
    let ht = 6.0f32;
    let tri_verts = [[0.0, 0.0], [b, 0.0], [0.0, ht]];
    let md_tri = planar_polygon_mass(&tri_verts, density).unwrap();
    let tri_m = density * 0.5 * b * ht;
    let tri_izz = tri_m * (b * b + ht * ht) / 18.0;
    assert!((md_tri.mass - tri_m).abs() < 1e-5);
    assert!((md_tri.center.x - b / 3.0).abs() < 1e-5);
    assert!((md_tri.center.y - ht / 3.0).abs() < 1e-5);
    assert_eq!(md_tri.center.z.to_bits(), 0);
    assert!((md_tri.inertia.cz.z - tri_izz).abs() < 1e-3);

    // 3. Off-centre rectangle [3, 7] x [2, 4] (w = 4, h = 2, centroid = (5, 3)).
    let off_verts = [[3.0, 2.0], [7.0, 2.0], [7.0, 4.0], [3.0, 4.0]];
    let md_off = planar_polygon_mass(&off_verts, density).unwrap();
    assert!((md_off.mass - expected_m).abs() < 1e-5);
    assert!((md_off.center.x - 5.0).abs() < 1e-5);
    assert!((md_off.center.y - 3.0).abs() < 1e-5);
    assert_eq!(md_off.center.z.to_bits(), 0);
    assert!((md_off.inertia.cz.z - expected_izz).abs() < 1e-4);

    // 4. Circle (r = 0.75 at (1.5, -2.0)).
    let r = 0.75f32;
    let md_circle = planar_circle_mass([1.5, -2.0], r, density).unwrap();
    let circle_m = density * PI * r * r;
    let circle_izz = 0.5 * circle_m * r * r;
    assert!((md_circle.mass - circle_m).abs() < 1e-5);
    assert!((md_circle.center.x - 1.5).abs() < 1e-6);
    assert!((md_circle.center.y + 2.0).abs() < 1e-6);
    assert_eq!(md_circle.center.z.to_bits(), 0);
    assert!((md_circle.inertia.cz.z - circle_izz).abs() < 1e-5);

    // 5. Capsule ((-1, 0) to (1, 0), r = 0.5): L = 2, area = 2*(2*0.5) + pi*0.25.
    let md_cap = planar_capsule_mass([-1.0, 0.0], [1.0, 0.0], 0.5, density).unwrap();
    let rect_a = 2.0 * 1.0;
    let disk_a = PI * 0.25;
    let expected_cap_m = density * (rect_a + disk_a);
    assert!((md_cap.mass - expected_cap_m).abs() < 1e-4);
    assert_eq!(md_cap.center.z.to_bits(), 0);
    assert!(md_cap.inertia.cz.z > 0.0 && md_cap.inertia.determinant() > 0.0);

    // 6. Slab independence: prisms and planar World bodies give bit-identical MassData for
    // slab = 0.1, 1.0, and 100.0!
    let mut ref_mass = None;
    for slab in [0.1f32, 1.0, 100.0] {
        let shape = Shape::planar_polygon(&off_verts, slab).unwrap();
        let md_shape = planar_shape_mass(&shape, density);

        let mut world = World::new(WorldDef {
            planar: Some(PlanarDef::new(slab)),
            ..WorldDef::default()
        });
        let mut sdef = ShapeDef::new(shape);
        sdef.density = density;
        let id = world
            .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::ZERO, sdef))
            .unwrap();
        let md_world = world.body_mass_data(id);
        assert_eq!(md_world.mass.to_bits(), md_shape.mass.to_bits());
        assert_eq!(md_world.center.x.to_bits(), md_shape.center.x.to_bits());
        assert_eq!(md_world.center.y.to_bits(), md_shape.center.y.to_bits());
        assert_eq!(md_world.center.z.to_bits(), 0);
        assert_eq!(md_world.inertia.cz.z.to_bits(), md_shape.inertia.cz.z.to_bits());

        if let Some(prev) = ref_mass {
            let prev: regia_phys_core::MassData = prev;
            assert_eq!(
                md_world.mass.to_bits(),
                prev.mass.to_bits(),
                "mass must not depend on slab={slab}"
            );
            assert_eq!(
                md_world.inertia.cz.z.to_bits(),
                prev.inertia.cz.z.to_bits(),
                "Izz must not depend on slab={slab}"
            );
        } else {
            ref_mass = Some(md_world);
        }
    }
}
