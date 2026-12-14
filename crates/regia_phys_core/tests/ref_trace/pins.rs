// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// test/test_determinism.c (float-build pins) and shared/determinism.h (ragdoll grid constants),
// MIT licence.
//! Box3D's float-build determinism pins for its `shared/` scenes.
//!
//! `sleep_step` is upstream's 0-based loop index of the step on which the scene's completion check
//! first returns true, so the reference trace's last record (written after that step) carries
//! `sleep_step + 1`.

#![allow(dead_code)]

/// A completion pin: the step on which every body sleeps and the hash of the final transforms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pin {
    /// Upstream's `sleepStep`.
    pub sleep_step: u32,
    /// `b3Hash` from `B3_HASH_INIT` over the scene's final transforms.
    pub hash: u32,
}

/// `RAGDOLL_SLEEP_STEP` / `RAGDOLL_HASH`.
pub const RAGDOLL: Pin = Pin {
    sleep_step: 306,
    hash: 0xACFD_7F3B,
};

/// `WAVE_PILE_SLEEP_STEP` / `WAVE_PILE_HASH`.
pub const WAVE_PILE: Pin = Pin {
    sleep_step: 300,
    hash: 0x3155_DA54,
};

/// `QUERY_SPAWN_SLEEP_STEP` / `QUERY_SPAWN_HASH`.
pub const QUERY_SPAWN: Pin = Pin {
    sleep_step: 242,
    hash: 0xF3AD_9BA6,
};

/// `QUERY_SPAWN_HIT_COUNT`.
pub const QUERY_SPAWN_HIT_COUNT: u32 = 59;

/// `QUERY_SPAWN_QUERY_HASH`.
pub const QUERY_SPAWN_QUERY_HASH: u32 = 0xE327_1F3D;

/// `MESH_DROP_SLEEP_STEP` / `MESH_DROP_HASH`.
pub const MESH_DROP: Pin = Pin {
    sleep_step: 221,
    hash: 0xD142_1FCF,
};

/// `CreateFallingHinges` as Box3D's default build completes it in the reference trace. Upstream has
/// no constant for this scene (it is a benchmark scene); the value is the trace's.
pub const FALLING_HINGES: Pin = Pin {
    sleep_step: 248,
    hash: 0xF4CA_B37C,
};

/// `RAGDOLL_GRID_COUNT`: the ragdoll scene is a `RAGDOLL_GRID_COUNT` squared grid of cells.
pub const RAGDOLL_GRID_COUNT: u32 = 2;

/// `RAGDOLL_GROUP_SIZE`: humans per cell.
pub const RAGDOLL_GROUP_SIZE: u32 = 2;

/// `bone_count` in `shared/human.h`.
pub const HUMAN_BONE_COUNT: u32 = 12;

/// Bodies per ragdoll cell: `CreateFallingRagdolls` creates the cell's static mesh body, then the
/// cell's humans bone by bone.
pub const RAGDOLL_CELL_BODIES: u32 = 1 + RAGDOLL_GROUP_SIZE * HUMAN_BONE_COUNT;
