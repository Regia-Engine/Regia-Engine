// SPDX-License-Identifier: MPL-2.0
//! The deterministic AI's line of sight over this crate's geometry (plan row S-10, ADR-8395).
//!
//! `regia_detsim::ai::LineOfSight` (re-exported as `regia_ai::det::LineOfSight`) is the seam the sighting board
//! and the influence queries ask. This module implements it for the Stage A queries:
//!
//! - [`TerrainSampler`]: the heightfield rule (`regia_detsim::ai::heightfield_los_clear` over
//!   [`TerrainSampler::height_at_world`]): Direct Order 27's `los_clear` bits, so its sim keeps its checksums.
//!   A heightfield cannot see into a tunnel: the ground over a covered gallery blocks.
//! - [`TunnelCollisionMesh`]: rock between the two points: clear unless the segment crosses a wall or lid
//!   triangle ([`TunnelCollisionMesh::segment_blocker`]; floors are not tested, both faces count). A line
//!   through an open mouth, down a ramp or along a tube is clear; a line through a tube wall is not.
//!
//! - [`NativeLos`] (feature `stage_b`, KI-GP-016, ADR-10140): the native query of plan row W-11 (one ground,
//!   mouths, blockers and segments with no allocation): clear unless any solid surface crosses the segment
//!   ([`WorldGeom::line_of_sight`](crate::WorldGeom::line_of_sight)). It sees tunnels and the ground in one
//!   call, so a host that moves to the cooked world needs neither rule above. Switching a running lockstep game
//!   from the heightfield rule to it changes which lines are clear, so it is a sim-version change for that game.
//!
//! A host that still needs both Stage A rules composes them with `regia_detsim::ai::LosFn`. `segment_blocker`
//! gathers its candidate triangles into a `Vec` (Stage A code as copied), so the mesh rule allocates per call.

use regia_detsim::ai::{LineOfSight, heightfield_los_clear};

use crate::compat::mesh::TunnelCollisionMesh;
use crate::compat::sampler::TerrainSampler;

impl LineOfSight for TerrainSampler {
    fn clear(&self, from: [f32; 3], to: [f32; 3]) -> bool {
        heightfield_los_clear(|x, z| self.height_at_world(x, z), from, to)
    }
}

impl LineOfSight for TunnelCollisionMesh {
    fn clear(&self, from: [f32; 3], to: [f32; 3]) -> bool {
        self.segment_blocker(from, to).is_none()
    }
}

/// The deterministic AI's line of sight over the native world query (KI-GP-016, ADR-10140): clear unless a
/// solid surface of `geom` under the edits of `state` crosses the segment. The same answer as
/// [`WorldGeom::line_of_sight`](crate::WorldGeom::line_of_sight); no allocation per call.
#[cfg(feature = "stage_b")]
#[derive(Clone, Copy, Debug)]
pub struct NativeLos<'a> {
    /// The cooked world.
    pub geom: &'a crate::WorldGeom,
    /// Its sim state (ground edits, blockers).
    pub state: &'a crate::GeomState,
}

#[cfg(feature = "stage_b")]
impl LineOfSight for NativeLos<'_> {
    fn clear(&self, from: [f32; 3], to: [f32; 3]) -> bool {
        self.geom.line_of_sight(self.state, from, to)
    }
}
