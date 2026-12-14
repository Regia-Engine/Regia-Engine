// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// test/test_world.c and test/test_step.c, MIT licence.
//! Box3D's world battery, as far as the port's world API reaches. `b3World_IsValid` maps to
//! [`World::validate`]; the subtests that need features the world does not have yet are ignored with
//! those features.

use regia_phys_core::{World, WorldDef};

/// `EmptyWorld`: an empty world steps 60 times at 60 Hz with one substep and stays valid.
#[test]
fn empty_world() {
    let mut world = World::new(WorldDef {
        substeps: 1,
        ..WorldDef::default()
    });
    assert_eq!(world.validate(), Ok(()));
    for _ in 0..60 {
        world.step(1.0 / 60.0);
    }
    assert_eq!(world.validate(), Ok(()));
    assert_eq!(world.step_count(), 60);
    assert_eq!(world.body_count(), 0);
}

/// `HelloWorld`: a unit cube dropped on a box ground settles at y = 1 within 0.01, upright.
#[test]
#[ignore = "needs hull shapes in the world (S2 hulls, then integration)"]
fn hello_world() {
    panic!("hull shapes are not in the world yet");
}

/// `DestroyAllBodiesWorld`: ten cube bodies created one per step, then destroyed one per step,
/// leave a body count of zero.
#[test]
#[ignore = "needs body destroy and hull shapes"]
fn destroy_all_bodies_world() {
    panic!("bodies cannot be destroyed yet");
}

/// The remaining `WorldTest` subtests: `TestIsValid`, `TestWorldRecycle`, `TestWorldCoverage`,
/// `TestExplosion`, `TestSensor`, `TestContinuousMoveEvent`, `TestContactEvents`, `TestHitEvents`,
/// `TestCompoundHitEvents`, `TestCompoundContactMaterials`, `TestOverflowColorPile`,
/// `TestOverflowColorLarge`, `SetBulletDriftTest`, `EnableSleepFlagSyncTest`,
/// `EnableSleepNoopUnlockTest`, `EnableContactRecyclingTest`, `RecycledSphereApproachTest`,
/// `PreSolveRejectRecycleTest`, `SpeculativeOffRecycleTest`, `TestSetWorkerCount`,
/// `TestHullDatabase`, `TestEnlargedProxyDestroyed` and `TestCompoundShapeCount`.
#[test]
#[ignore = "needs world ids and recycling, sensors, contact and hit events, compounds, explosions, continuous, the dynamic tree, worker counts and hulls"]
fn world_feature_tests() {
    panic!("the world API does not reach these subtests yet");
}

/// `StepTest`: `SerialPullTest`, `ReverseOrderTest`, `DeferredJoinTest`, `PooledPullTest`,
/// `EnqueueOnlyTest`, `AlternateTest`, `EmptyWorldTest`, `JoinPlacementTest`, `SplitBatchTest`,
/// `MixedSceneTest` and `PhasedRecordingTest` drive the step through a host task system in phases.
#[test]
#[ignore = "needs a phased step with host-scheduled task batches; the port's World::step is one call"]
fn phased_step_tests() {
    panic!("the step has no phased host interface yet");
}
