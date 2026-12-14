// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// test/test_determinism.c, MIT licence.
//! Box3D's determinism battery: upstream's float-build pins (`sleepStep` and `b3Hash` of the final
//! transforms) for its `shared/` scenes, and the repeatability checks across worker counts.
//!
//! Every scene needs world features the port does not have yet, so each test is ignored with the
//! features it waits for. The hash itself is checked against Box3D's dump in `ref_trace.rs`
//! (`hash_port_matches_box3d_on_the_ragdoll_transforms`) and the pins against the traces' last
//! records, so these tests only need the scenes. The pins live in `ref_trace/pins.rs`.

#[path = "ref_trace/pins.rs"]
mod pins;

use pins::{
    FALLING_HINGES, MESH_DROP, QUERY_SPAWN, QUERY_SPAWN_HIT_COUNT, QUERY_SPAWN_QUERY_HASH, RAGDOLL, WAVE_PILE,
};

/// `MultithreadingTest` and `CrossPlatformTest`: `CreateFallingRagdolls` reaches [`RAGDOLL`] with
/// 1 to 8 workers.
#[test]
#[ignore = "needs capsule ragdolls with revolute, spherical, parallel and filter joints and motors (S5a), bullet bodies and the S4 solver"]
fn falling_ragdolls() {
    panic!("joints are not in the world yet; pin {RAGDOLL:?}");
}

/// `WavePileTest`: `CreateWavePile` reaches [`WAVE_PILE`] with 1 to 8 workers.
#[test]
#[ignore = "needs hull shapes (S2), the height field and triangle mesh shapes, and the S4 solver"]
fn wave_pile() {
    panic!("hulls, height fields and meshes are not in the world yet; pin {WAVE_PILE:?}");
}

/// `QuerySpawnTest`: `CreateQuerySpawn` reaches [`QUERY_SPAWN`], with [`QUERY_SPAWN_HIT_COUNT`]
/// query hits hashing to [`QUERY_SPAWN_QUERY_HASH`].
#[test]
#[ignore = "needs ray and shape casts, AABB overlap queries, hull shapes (S2) and the S4 solver"]
fn query_spawn() {
    panic!(
        "world queries are not in the world yet; pin {QUERY_SPAWN:?}, {QUERY_SPAWN_HIT_COUNT} hits, query hash {QUERY_SPAWN_QUERY_HASH:#010x}"
    );
}

/// `MeshDropTest`: `CreateMeshDrop` reaches [`MESH_DROP`] with 1 to 8 workers.
#[test]
#[ignore = "needs triangle mesh and hull shapes (S2) and the S4 solver"]
fn mesh_drop() {
    panic!("meshes are not in the world yet; pin {MESH_DROP:?}");
}

/// The falling-hinges scene, `CreateFallingHinges`, reaches [`FALLING_HINGES`].
#[test]
#[ignore = "needs revolute joints (S5a), hull shapes (S2) and the S4 solver"]
fn falling_hinges() {
    panic!("joints are not in the world yet; pin {FALLING_HINGES:?}");
}

/// `SIMDWidthTest`: every scene gives the same `sleepStep` and hash at SIMD width 4 and width 8.
#[test]
#[ignore = "needs the S4 wide contact solver with a selectable width, and the scenes above"]
fn simd_width_parity() {
    panic!("the wide solver is not in the world yet");
}

/// `RollingMix` and `MeshMix` helpers inside `SIMDWidthTest`: rolling resistance mixed per contact
/// over one, two and four point manifolds, hashed over the stored contact impulses bitwise.
#[test]
#[ignore = "needs box hulls and triangle meshes (S2), rolling resistance in the S4 solver and contact impulse readers"]
fn rolling_and_mesh_mix() {
    panic!("hulls, meshes and the wide solver are not in the world yet");
}
