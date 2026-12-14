// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025-2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// test/test_joint.c, test/test_mover.c, test/test_vehicle.c, shared/stability.c,
// shared/overflow_color.c, shared/ghost_collisions.c and shared/benchmarks.c, MIT licence.
//! Box3D batteries and shared scenes whose features the port does not have yet. Each test names
//! upstream's subtests or scene builders and is ignored with the feature it waits for, so the list
//! of what remains to port is in the test output.

/// `JointTest`: `TestMotionLockJoint`, `TestMotionLockJointLinear`, `TestMotionLockJointCoupled`,
/// `TestMotionLockJointRotation`, `TestMotionLockJointPlatform`, `TestMotionLockJointRedundant`,
/// `TestMotionLockJointFar`, `TestParallelJoint`, `TestDistanceJoint`, `TestFilterJoint`,
/// `TestMotorJoint`, `TestMoverJoint`, `TestPogoJoint`, `TestPrismaticJoint`, `TestRevoluteJoint`,
/// `TestSphericalJoint`, `TestSphericalMotorFrame`, `TestWeldJoint`, `TestWheelJoint`,
/// `TestRevoluteSpringShortWay`, `TestWheelSteeringShortWay`, `TestConstraintForceAndTorque`,
/// `TestCreateJointClearsContacts`, `TestNonDynamicJointDisable`, `TestJointReleasesLoad` and
/// `TestKinematicJointFan`.
#[test]
#[ignore = "needs joints (S5a)"]
fn joint_tests() {
    panic!("joints are not in the world yet");
}

/// `MoverTest`: `GamePlanes`, `ParallelPlanes`, the `MoverSphere*`, `MoverCapsule*` and
/// `MoverHull*` separated, touching and deep-overlap cases, `MoverCapsuleParallelOverlap`, and the
/// world mesh, compound, material, backside, mirrored-scale and height-field mover cases.
#[test]
#[ignore = "needs the character mover (42037b)"]
fn mover_tests() {
    panic!("the mover is not ported yet");
}

/// `VehicleTest`: `TireJointApi`, `SettleFlat`, `SlopeSleep`, `TreeGlance`, `TreeSideSwipe`,
/// `TreeHeadOn`, `TreeCrash`, `HillClimb`, `LedgeDrop` and `MultithreadedDeterminism`.
#[test]
#[ignore = "needs the vehicle and tire joint (S7a)"]
fn vehicle_tests() {
    panic!("vehicles are not ported yet");
}

/// `shared/stability.c` (`CreateMeshDrop`, `UpdateMeshDrop`): thin fast boxes dropped on a wave
/// mesh, for continuous collision and mesh contact stability. Its determinism pin is
/// `upstream_determinism::mesh_drop`.
#[test]
#[ignore = "needs triangle meshes, hull shapes and continuous collision in the world"]
fn stability_mesh_drop() {
    panic!("meshes and hull shapes are not in the world yet");
}

/// `CreateOverflowColorPile`: a heavy hub with more dynamic neighbours than there are dynamic graph
/// colors, so the excess contacts land in the overflow color.
#[test]
#[ignore = "needs hull shapes in the world and the S4 graph-colored solver"]
fn overflow_color_pile() {
    panic!("hull shapes and the wide solver are not in the world yet");
}

/// `CreateGhostCollisions` with `UpdateGhostCollisions`: bodies sliding across mesh and height-field
/// seams report no ghost contacts against internal edges.
#[test]
#[ignore = "needs triangle meshes, height fields and internal-edge handling (42037c)"]
fn ghost_collisions() {
    panic!("meshes and ghost-collision handling are not ported yet");
}

/// The benchmark scenes in `shared/benchmarks.c`: `CreateLargePyramid`, `CreateWidePyramid`,
/// `CreateManyPyramids`, `CreateJointGrid`, `CreateRain`, `CreateJunkyard`, `CreateLargeWorld`,
/// `CreateWasher`, `CreateConvexPile`, `CreateSpinner`, `CreateSleep`, `CreateVillage`, the
/// `CreateTrees*` scenes and `CreateMeshDropBenchmark`.
#[test]
#[ignore = "needs hull shapes, joints, meshes and height fields in the world; benchmarks run once the scenes build"]
fn benchmark_scenes() {
    panic!("the benchmark scenes need features that are not in the world yet");
}
