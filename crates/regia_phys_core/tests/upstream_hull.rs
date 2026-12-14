// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// test/test_hull.c, MIT licence.
//! Box3D's hull battery. The runtime port has the baked box hull; the quickhull builder
//! (`b3CreateHull`) and the 2D hull (`b3Hull2D`, `b3SimplifyHull2D`) stay in the cook-time builder,
//! so the tests that call them are ignored with that reason.

use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::narrow::vec_math::{Quaternion, Transform, Vec3, dot, rotate_vector, transform_point};

/// `ENSURE_SMALL(a, tol)`: `|a| <= tol`.
#[track_caller]
fn ensure_small(a: f32, tol: f32) {
    assert!(a.abs() <= tol, "|{a}| > {tol}");
}

/// `ExactQuat`: the rotation from libm's `sinf`/`cosf`, so the analytic corner and plane positions
/// are exact (Box3D's `b3ComputeCosSin` is a coarse approximation).
fn exact_quat(axis: Vec3, radians: f32) -> Quaternion {
    let half = 0.5 * radians;
    let s = libm::sinf(half);
    Quaternion {
        v: Vec3::new(s * axis.x, s * axis.y, s * axis.z),
        s: libm::cosf(half),
    }
}

/// The corner sign pattern `b3MakeTransformedBoxHull` bakes, in order.
const BOX_CORNER_SIGNS: [Vec3; 8] = [
    Vec3::new(1.0, 1.0, 1.0),
    Vec3::new(-1.0, 1.0, 1.0),
    Vec3::new(-1.0, -1.0, 1.0),
    Vec3::new(1.0, -1.0, 1.0),
    Vec3::new(1.0, 1.0, -1.0),
    Vec3::new(-1.0, 1.0, -1.0),
    Vec3::new(-1.0, -1.0, -1.0),
    Vec3::new(1.0, -1.0, -1.0),
];

/// `CheckTransformedBox`: every corner is the transform of the signed half extent, every face plane
/// is the rotated axis with its offset carried through the translation, and the stored AABB bounds
/// every corner. Upstream also checks its SoA vertex and normal mirrors; the port's `Hull` has no
/// SoA mirrors, so there is nothing for those lines to check.
fn check_transformed_box(h: Vec3, xf: Transform) {
    let hull = Hull::make_transformed_box(h.x, h.y, h.z, xf);
    let tol = 1.0e-5;

    assert_eq!(hull.points.len(), 8);
    for (i, sign) in BOX_CORNER_SIGNS.iter().enumerate() {
        let local = Vec3::new(sign.x * h.x, sign.y * h.y, sign.z * h.z);
        let expected = transform_point(xf, local);
        ensure_small(hull.points[i].x - expected.x, tol);
        ensure_small(hull.points[i].y - expected.y, tol);
        ensure_small(hull.points[i].z - expected.z, tol);
    }

    let local_normals = [-Vec3::X, Vec3::X, -Vec3::Y, Vec3::Y, -Vec3::Z, Vec3::Z];
    let local_offsets = [h.x, h.x, h.y, h.y, h.z, h.z];
    assert_eq!(hull.planes.len(), 6);
    for i in 0..6 {
        let n = rotate_vector(xf.q, local_normals[i]);
        let offset = local_offsets[i] + dot(n, xf.p);
        ensure_small(hull.planes[i].normal.x - n.x, tol);
        ensure_small(hull.planes[i].normal.y - n.y, tol);
        ensure_small(hull.planes[i].normal.z - n.z, tol);
        ensure_small(hull.planes[i].offset - offset, tol);
    }

    // `b3AABB_Contains(box.base.aabb, b3MakeAABB(box.boxPoints, 8, 0))`.
    let lower = hull.aabb.lower;
    let upper = hull.aabb.upper;
    for p in &hull.points {
        assert!(
            lower.x <= p.x && lower.y <= p.y && lower.z <= p.z,
            "{p:?} below {lower:?}"
        );
        assert!(
            p.x <= upper.x && p.y <= upper.y && p.z <= upper.z,
            "{p:?} above {upper:?}"
        );
    }
}

#[test]
fn transformed_box_hull_test() {
    let h = Vec3::new(0.25, 0.5, 0.3);
    let pi = std::f32::consts::PI;

    check_transformed_box(h, Transform::IDENTITY);
    check_transformed_box(
        h,
        Transform {
            p: Vec3::new(0.4, -0.7, 0.1),
            q: Quaternion::IDENTITY,
        },
    );
    // A quarter turn about y swaps the world x and z extents.
    check_transformed_box(
        h,
        Transform {
            p: Vec3::ZERO,
            q: exact_quat(Vec3::Y, 0.25 * pi),
        },
    );
    check_transformed_box(
        h,
        Transform {
            p: Vec3::new(3.0, -2.0, 1.5),
            q: exact_quat(Vec3::Z, 0.25 * pi),
        },
    );
}

/// The quickhull subtests: `CreateHullCubeTest`, `CreateHullTetrahedronTest`,
/// `CreateHullDeterminismTest`, `CreateHullMaxVertexTest`, `CreateHullRedundantInputTest`,
/// `CreateHullCloneTest`, `CreateHullCylinderTest`, `CreateHullSphereReductionTest`,
/// `CreateHullSphereStressTest`, `CreateHullMergeChurnStressTest`, `CreateHullDegenerateTest` and
/// `CreateHullThinSlabTest`.
#[test]
#[ignore = "needs b3CreateHull (quickhull), which stays in the cook-time builder, not the runtime narrowphase"]
fn create_hull_tests() {
    panic!("b3CreateHull has no runtime port");
}

/// The 2D hull subtests: `Hull2DSquareTest`, `Hull2DCollinearTest`, `Hull2DWeldTest`,
/// `SimplifyHull2DTargetTest`, `SimplifyHull2DNoopTest`, `Hull2DOrderTest`,
/// `Hull2DNearCollinearTest`, `Hull2DKeepCollinearTest`, `Hull2DExactMergeTest` and
/// `Hull2DIndexOrderTest`.
#[test]
#[ignore = "needs b3Hull2D and b3SimplifyHull2D, which have no port yet"]
fn hull_2d_tests() {
    panic!("b3Hull2D has no port");
}
