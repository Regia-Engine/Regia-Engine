// SPDX-License-Identifier: MPL-2.0
//! Stage A: the passage (tunnel) layer of a lockstep host, with its arithmetic kept bit for bit
//! (spec 121 § 4, ADR-8012 A-1, ADR-8050).
//!
//! The item names are the host's switch contract: the host swaps its own modules for these and runs
//! its pins. `layout`, `pack` and the fixtures are the spline layout and its file; `mesh`, `ground`,
//! `sampler`, `surface`, `state`, `hover_ground` and `sense` the queries a body asks; `onfoot` the
//! on-foot grid; `wall_push` the disc wall push mover. Stage B (the native core) replaces these after
//! the host's one sim-version bump (spec 121 § 14).

pub mod ground;
pub mod layout;
pub mod mesh;
pub mod pack;
pub mod sampler;
pub mod terrain_patch;

pub mod hover_ground;
pub mod onfoot;
pub mod sense;
pub(crate) mod source_math;
pub mod state;
pub mod surface;
pub mod wall_push;

#[cfg(any(test, feature = "fixtures"))]
pub mod fixtures;

#[cfg(test)]
mod tunnels_tests;
