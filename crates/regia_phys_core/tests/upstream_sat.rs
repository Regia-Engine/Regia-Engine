// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// test/test_sat.c, MIT licence.
//! Box3D's separating-axis battery. Every subtest calls `b3ComputeSeparatingAxis` directly and
//! checks the face-A, face-B and edge axes it returns against a brute-force oracle. The port's
//! equivalent, `compute_separating_axis` in `narrow/convex.rs`, is private to the crate, so the
//! battery waits for it to be reachable from an integration test.

/// `FaceAxisASeparatedTest`, `FaceAxisBSeparatedTest`, `FaceFarSeparatedTest`,
/// `OffsetFaceAxisBTest`, `EdgePairSweepTest`, `SeparatingAxisOracleTest` and
/// `OffsetHullOracleTest`.
#[test]
#[ignore = "needs a public compute_separating_axis (b3ComputeSeparatingAxis); S2 keeps it private in narrow/convex.rs"]
fn separating_axis_tests() {
    panic!("compute_separating_axis is not public");
}
