// SPDX-License-Identifier: MPL-2.0
//! Compat contract for `regia_detsim` (ADR-14832): tests that pin the bits a partner game's
//! lockstep sim depends on. The full C1-C15 list is in the doc comment of
//! `regia_phys_core`'s `tests/compat_contract/main.rs`.
//!
//! - C2 `hover_vector`: the 1000-tick hover vector on the partner hull.
//! - C3 `hover_step`: the hover step's bit-identity and exact-equality properties.
//! - C4 `system_hash_ring`: the per-system desync vector, ring, divergence join and log lines against
//!   the oracle copy in `tests/oracle/system_ring.rs`.
//! - `hover_disc_parity`: `HoverFleet`'s disc-parity contact mode against `DiscPushSolver<LibmBare>`
//!   across interleaved roles, anchors, tunnel floors, airborne foot clearance, crushes and ram
//!   damage, plus a cross-architecture trace golden (ADR-15576).
//!
//! A failure in any set is a Regia bug, not a test to update. Re-baselining a contract value is a
//! product decision under ADR-14832 and needs a version bump.

mod hover_disc_parity;
mod hover_step;
mod hover_vector;
mod system_hash_ring;
