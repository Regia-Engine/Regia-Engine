// SPDX-License-Identifier: MPL-2.0
//! Take-off and landing hand-off links bridging the ground [`NavMesh`] and the volumetric
//! [`FlightTileCache`] (ADR-17305).

use regia_core::math::Vec3;

use super::{FlightQueryConstraints, FlightTileCache};
use crate::mesh::NavMesh;
use crate::query::find_nearest_on;

/// Maximum hand-off links kept on one flight crowd.
pub const MAX_FLIGHT_HANDOFF_LINKS: usize = 4096;

/// Direction allowed at a surface↔volume hand-off point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlightHandoffKind {
    /// Agents may both take off from the surface and land back onto it.
    #[default]
    Bidirectional,
    /// Ground agents may take off here, but flyers do not land here.
    TakeoffOnly,
    /// Flyers may land here, but ground agents do not take off here.
    LandingOnly,
}

impl FlightHandoffKind {
    /// Stable lowercase protocol name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bidirectional => "bidirectional",
            Self::TakeoffOnly => "takeoff_only",
            Self::LandingOnly => "landing_only",
        }
    }

    /// Whether take-off is permitted.
    #[inline]
    pub const fn allows_takeoff(self) -> bool {
        matches!(self, Self::Bidirectional | Self::TakeoffOnly)
    }

    /// Whether landing is permitted.
    #[inline]
    pub const fn allows_landing(self) -> bool {
        matches!(self, Self::Bidirectional | Self::LandingOnly)
    }
}

/// Authored or generated link joining a ground [`NavMesh`] point to a volumetric hover point in a
/// [`FlightTileCache`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlightHandoffLink {
    /// Surface point on the ground navmesh.
    pub surface_pos: Vec3,
    /// Volumetric hover point in free flight space above (or near) `surface_pos`.
    pub hover_pos: Vec3,
    /// Snap radius for matching `surface_pos` onto the navmesh (metres, default 2.0).
    pub radius: f32,
    /// Allowed direction(s).
    pub kind: FlightHandoffKind,
    /// Game-defined identifier (0 = unnamed).
    pub user_id: u64,
    /// Runtime enable switch.
    pub enabled: bool,
}

impl FlightHandoffLink {
    /// Creates a bidirectional enabled hand-off link with default 2 m snap radius.
    pub fn new(surface_pos: Vec3, hover_pos: Vec3) -> Self {
        Self {
            surface_pos,
            hover_pos,
            radius: 2.0,
            kind: FlightHandoffKind::Bidirectional,
            user_id: 0,
            enabled: true,
        }
    }

    /// Whether every coordinate and radius is finite and valid.
    pub fn is_valid(&self) -> bool {
        self.surface_pos.is_finite()
            && self.hover_pos.is_finite()
            && self.radius.is_finite()
            && self.radius > 0.0
    }
}

/// A validated hand-off link resolved against both a [`NavMesh`] and a [`FlightTileCache`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedHandoffLink {
    /// Index in the source link list.
    pub index: usize,
    /// Ground navmesh polygon index holding `surface_pos`.
    pub surface_poly: u32,
    /// Snapped surface point on `surface_poly`.
    pub surface_pos: Vec3,
    /// Free hover point inside the flight octree.
    pub hover_pos: Vec3,
    /// Allowed direction(s).
    pub kind: FlightHandoffKind,
    /// Game-defined identifier.
    pub user_id: u64,
}

/// Parameters for automatic take-off / landing pad generation from a [`NavMesh`] and
/// [`FlightTileCache`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlightHandoffGenParams {
    /// Height above the ground polygon for the hover point (metres, default 3.5).
    pub hover_clearance: f32,
    /// Vertical lift above `surface_pos` where the volumetric LOS corridor starts (metres,
    /// default 1.5; keeps the ground surface's own inflated voxel layer from blocking take-off).
    pub liftoff_offset: f32,
    /// Minimum XZ spacing between generated pads (metres, default 8.0).
    pub min_spacing: f32,
    /// Maximum pads generated (default 256, clamped to [`MAX_FLIGHT_HANDOFF_LINKS`]).
    pub max_links: usize,
    /// First `user_id` assigned to generated links.
    pub first_user_id: u64,
}

impl Default for FlightHandoffGenParams {
    fn default() -> Self {
        Self {
            hover_clearance: 3.5,
            liftoff_offset: 1.5,
            min_spacing: 8.0,
            max_links: 256,
            first_user_id: 1,
        }
    }
}

/// Scans walkable polygons of `mesh` in canonical index order and emits validated
/// [`FlightHandoffLink`] pads wherever the hover point and vertical take-off corridor are clear
/// in `cache`.
pub fn generate_flight_handoffs(
    mesh: &NavMesh,
    cache: &FlightTileCache,
    params: &FlightHandoffGenParams,
) -> Vec<FlightHandoffLink> {
    let _span = tracing::info_span!("nav_flight_generate_handoffs", polys = mesh.polys.len()).entered();

    if !params.hover_clearance.is_finite()
        || params.hover_clearance <= 0.0
        || !params.liftoff_offset.is_finite()
        || params.liftoff_offset < 0.0
        || !params.min_spacing.is_finite()
        || params.min_spacing < 0.0
    {
        return Vec::new();
    }

    let cap = params.max_links.min(MAX_FLIGHT_HANDOFF_LINKS);
    let spacing_sq = params.min_spacing * params.min_spacing;
    let constraints = FlightQueryConstraints::default();
    let mut out: Vec<FlightHandoffLink> = Vec::new();

    for poly in &mesh.polys {
        if out.len() >= cap {
            break;
        }
        // Polygon bounds include headroom and depth padding. Use the walkable plane for Y.
        let mut surface = poly.center_xz();
        surface.y = poly.height();
        if !surface.is_finite() {
            continue;
        }
        // Respect minimum XZ spacing from already-accepted pads.
        if out.iter().any(|existing| {
            let dx = existing.surface_pos.x - surface.x;
            let dz = existing.surface_pos.z - surface.z;
            dx * dx + dz * dz < spacing_sq
        }) {
            continue;
        }
        let hover = Vec3::new(surface.x, surface.y + params.hover_clearance, surface.z);
        if !cache.is_point_free(hover) {
            continue;
        }
        let liftoff = Vec3::new(
            surface.x,
            surface.y + params.liftoff_offset.min(params.hover_clearance),
            surface.z,
        );
        // Verify vertical clearance from liftoff height up to hover point.
        if !cache.is_point_free(liftoff) || !cache.has_line_of_sight(liftoff, hover, &constraints) {
            continue;
        }
        let mut link = FlightHandoffLink::new(surface, hover);
        link.user_id = params.first_user_id.saturating_add(out.len() as u64);
        out.push(link);
    }
    out
}

/// Resolves enabled hand-off links against `mesh` and `cache`, keeping only links whose surface
/// snaps to a polygon and whose hover point is free in `cache`.
pub fn resolve_handoff_links(
    links: &[FlightHandoffLink],
    mesh: &NavMesh,
    cache: &FlightTileCache,
) -> Vec<ResolvedHandoffLink> {
    let mut out = Vec::with_capacity(links.len());
    for (index, link) in links.iter().enumerate() {
        if !link.enabled || !link.is_valid() {
            continue;
        }
        if !cache.is_point_free(link.hover_pos) {
            continue;
        }
        let extents = Vec3::new(
            link.radius,
            link.radius.max(mesh.config.agent.max_climb),
            link.radius,
        );
        let Some((poly, snapped_surface)) = find_nearest_on(mesh, link.surface_pos, extents) else {
            continue;
        };
        out.push(ResolvedHandoffLink {
            index,
            surface_poly: poly,
            surface_pos: snapped_surface,
            hover_pos: link.hover_pos,
            kind: link.kind,
            user_id: link.user_id,
        });
    }
    out
}
