// SPDX-License-Identifier: MPL-2.0
//! The deterministic AI's line of sight over this crate's geometry (plan row S-10, ADR-8395).
//!
//! `regia_detsim::ai::LineOfSight` (re-exported as `regia_ai::det::LineOfSight`) is the seam the sighting board
//! and the influence queries ask. This module implements it for the Stage A queries:
//!
//! - [`TerrainSampler`]: the heightfield rule (`regia_detsim::ai::heightfield_los_clear` over
//!   [`TerrainSampler::height_at_world`]): the fixture step and clearance of `SampledLos::compat_fixture`, bit for bit.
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
//! - [`GroundLos`] (ADR-14919): the sampled rule ([`SampledLos`], the host's step and clearance) over any
//!   [`FloorQuery`] by [`GroundRule`]. `RawGrid` reads the outdoor ground under each sample (the heightfield
//!   rule's bits when the floor is the terrain sampler); `Layered` reads the floor under the sight line at
//!   each sample, so a line along a passage sees its floor, not the hill over it.
//!
//! A host that still needs both Stage A rules composes them with `regia_detsim::ai::LosFn`. `segment_blocker`
//! gathers its candidate triangles into a `Vec` (Stage A code as copied), so the mesh rule allocates per call.

use regia_detsim::ai::{LineOfSight, SampledLos, heightfield_los_clear};
use regia_phys_core::query::floor::{FloorQuery, GroundRule};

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

/// The sampled line of sight over a floor query, by ground rule (ADR-14919).
///
/// Each inner sample asks `floor.floor_with_rule([x, z], line_y, rule)` with the sight line's height there;
/// a missing floor never blocks. With [`GroundRule::RawGrid`], [`SampledLos::compat_fixture`] and a
/// [`CompatFloorQuery`](crate::compat::ground::CompatFloorQuery) over a terrain sampler this is the
/// heightfield rule bit for bit.
#[derive(Clone, Copy, Debug)]
pub struct GroundLos<'a, Q: FloorQuery + ?Sized> {
    /// The floor the line is tested against.
    pub floor: &'a Q,
    /// Which floor a sample reads.
    pub rule: GroundRule,
    /// Step and clearance.
    pub params: SampledLos,
}

impl<Q: FloorQuery + ?Sized> LineOfSight for GroundLos<'_, Q> {
    fn clear(&self, from: [f32; 3], to: [f32; 3]) -> bool {
        self.params.clear_over(
            |x, z, line_y| {
                self.floor
                    .floor_with_rule([x, z], line_y, self.rule)
                    .map(|sample| sample.y)
            },
            from,
            to,
        )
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
