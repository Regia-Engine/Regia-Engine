// SPDX-License-Identifier: MPL-2.0

//! The floor query: the span of the column a point is in ([`crate::compat::surface`]), the ceiling
//! paired with it, and the floor sample a placed or spawned body reads.

use regia_phys_core::query::floor::{
    FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample as PhysFloorSample, GroundRule,
};

use crate::compat::mesh::*;
use crate::compat::sampler::{FloorSample, FloorSurface, TerrainSampler};
use crate::compat::surface::{Column, Span};

/// Optional tunnel arm inputs for [`sample_floor_with_tunnels`].
///
/// Existing callers keep using [`crate::compat::sampler::sample_floor`], which
/// passes this default (flag off, no mesh).
#[derive(Debug, Clone, Copy, Default)]
pub struct SampleFloorTunnels<'a> {
    /// The tunnel collision mesh, when the map has one.
    pub mesh: Option<&'a TunnelCollisionMesh>,
    /// Config flag `tunnels`; default false — heightfield only.
    pub enabled: bool,
}

/// T3: the answer of the one "what is under me / over me" query
/// ([`crate::compat::surface`]): the floor of the span a point is in and the ceiling
/// over it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroundSupport {
    /// The surface under the point.
    pub floor: FloorSample,
    /// The lowest lid over [`GroundSupport::floor`]. `None` under the sky.
    pub ceiling: Option<f32>,
}

/// A tunnel floor with less clearance under its lid than this never carries
/// a placed or spawned body; the outdoor ground does instead. Matches
/// the host's unit collision radius (2.5 m).
pub const HULL_FIT_M: f32 = 2.5;

/// T3 acceptance: the largest discontinuity of the surface under a body
/// between two ticks, in millimetres. 50 mm is the gate the T3 lane proves
/// on the host step for every hull class and a body on foot; the plan's first
/// figure was 200.
pub const STEP_BOUND_MM: i32 = 50;

/// True when a reported step between ticks stays under the T3 acceptance
/// bound (a 0.30 m sill hop fails, 0.04 m passes).
pub fn step_ok(prev_mm: i32, next_mm: i32) -> bool {
    (next_mm - prev_mm).abs() <= STEP_BOUND_MM
}

/// A terrain hole disc in integer millimetres (T2). The removed
/// `ground_query` column design carried this; folded in as the deterministic
/// integer form of the cut-mask test the wired [`TerrainSampler::hole_at`]
/// checks in metres. Integer circle test in `i128`, so i32 deltas up to 2^32
/// cannot wrap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoleDisc {
    /// Disc centre x, millimetres.
    pub x_mm: i32,
    /// Disc centre z, millimetres.
    pub z_mm: i32,
    /// Disc radius, millimetres.
    pub r_mm: u32,
}

/// A set of cut discs where the heightfield is gone for a column.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HoleMask {
    /// The cut discs, in any order.
    pub discs: Vec<HoleDisc>,
}

impl HoleMask {
    /// True when `(x_mm, z_mm)` is cut out of the terrain. Integer circle
    /// test (`dx*dx + dz*dz <= r*r` in `i128`), so huge coordinates and
    /// small radii never overflow and the answer is bit-identical on every
    /// peer.
    pub fn cut_at(&self, x_mm: i32, z_mm: i32) -> bool {
        self.discs.iter().any(|d| {
            let dx = x_mm as i128 - d.x_mm as i128;
            let dz = z_mm as i128 - d.z_mm as i128;
            let r = d.r_mm as i128;
            dx * dx + dz * dz <= r * r
        })
    }
}

/// [`FloorQuery`] implementation backed by the Stage A terrain heightfield and optional tunnel
/// collision mesh column (`compat::surface::column`).
///
/// Routes Stage A ground queries through `regia_phys_core`'s unified [`FloorQuery`] trait while
/// keeping every existing Stage A bit unchanged.
#[derive(Debug, Clone, Copy)]
pub struct CompatFloorQuery<'a> {
    /// Optional terrain heightfield sampler.
    pub terrain: Option<&'a TerrainSampler>,
    /// Optional armed tunnel collision mesh.
    pub mesh: Option<&'a TunnelCollisionMesh>,
}

impl<'a> CompatFloorQuery<'a> {
    /// Build a Stage A [`FloorQuery`] over `terrain` and optional armed `mesh`.
    #[inline]
    #[must_use]
    pub const fn new(terrain: Option<&'a TerrainSampler>, mesh: Option<&'a TunnelCollisionMesh>) -> Self {
        Self { terrain, mesh }
    }

    #[inline]
    fn column(&self, x: f32, z: f32) -> Column {
        crate::compat::surface::column(self.terrain, self.mesh, x, z)
    }

    /// Convert a Stage A [`Span`] within `col` to the unified [`PhysFloorSample`].
    #[inline]
    fn span_to_phys(&self, col: &Column, span: Span, rule_override: Option<FloorRule>) -> PhysFloorSample {
        span_to_phys(self.mesh.is_some(), col, span, rule_override)
    }
}

/// A [`Span`] within `col` as the unified [`PhysFloorSample`]: the terrain is `Terrain` (rule
/// `TerrainOnly` without a mesh, `TerrainInReach` with one), a mesh floor is `Surface` with
/// `Triangle(0)` (the column keeps no triangle id) and `SurfaceInReach`; `rule_override` replaces the
/// rule. The layer is the number of lids over the floor.
#[inline]
pub(crate) fn span_to_phys(
    mesh_present: bool,
    col: &Column,
    span: Span,
    rule_override: Option<FloorRule>,
) -> PhysFloorSample {
    let (kind, hit_id, default_rule) = match span.floor.surface {
        FloorSurface::Heightfield => (
            FloorKind::Terrain,
            FloorHitId::Terrain,
            if mesh_present {
                FloorRule::TerrainInReach
            } else {
                FloorRule::TerrainOnly
            },
        ),
        FloorSurface::TunnelFloor => (
            FloorKind::Surface,
            FloorHitId::Triangle(0),
            FloorRule::SurfaceInReach,
        ),
    };
    let layer = count_roofs_above(col, span.floor.point[1], span.ceiling);
    PhysFloorSample {
        y: span.floor.point[1],
        normal: span.floor.normal,
        kind,
        layer,
        hit_id,
        rule: rule_override.unwrap_or(default_rule),
    }
}

/// The number of lids over height `y` in `col`, counting `current_ceiling` (the lid of the span
/// `y` is in) once.
#[inline]
pub(crate) fn count_roofs_above(col: &Column, y: f32, current_ceiling: Option<f32>) -> u32 {
    let mut roofs = 0u32;
    let mut counted_current = false;
    for s in col.spans() {
        if let Some(lid) = s.ceiling
            && lid > y
        {
            roofs = roofs.saturating_add(1);
            if current_ceiling == Some(lid) {
                counted_current = true;
            }
        }
    }
    if current_ceiling.is_some_and(|lid| lid > y) && !counted_current {
        roofs = roofs.saturating_add(1);
    }
    roofs
}

/// Convert a unified [`PhysFloorSample`] back to the Stage A [`FloorSample`] at `(x, z)`.
#[inline]
pub(crate) fn phys_to_compat_floor(x: f32, z: f32, sample: PhysFloorSample) -> FloorSample {
    let surface = match sample.kind {
        FloorKind::Terrain | FloorKind::Recovered => FloorSurface::Heightfield,
        FloorKind::Surface | FloorKind::Support | FloorKind::Body => FloorSurface::TunnelFloor,
    };
    FloorSample {
        point: [x, sample.y, z],
        normal: sample.normal,
        surface,
    }
}

impl FloorQuery for CompatFloorQuery<'_> {
    fn floor_under(&self, xz: [f32; 2], y: f32) -> Option<PhysFloorSample> {
        let col = self.column(xz[0], xz[1]);
        let span = col.span_at(y);
        Some(self.span_to_phys(&col, span, None))
    }

    fn raw_ground(&self, xz: [f32; 2]) -> Option<PhysFloorSample> {
        let outdoor = outdoor_sample(self.terrain, xz[0], xz[1]);
        Some(PhysFloorSample {
            y: outdoor.point[1],
            normal: outdoor.normal,
            kind: FloorKind::Terrain,
            layer: 0,
            hit_id: FloorHitId::Terrain,
            rule: FloorRule::RawGrid,
        })
    }

    fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<PhysFloorSample> {
        let col = self.column(xz[0], xz[1]);
        let spans = col.spans();
        let mut best = spans[0];
        let mut best_dist = (best.floor.point[1] - y).abs();
        for &span in spans {
            let d = (span.floor.point[1] - y).abs();
            if d < best_dist {
                best = span;
                best_dist = d;
            }
        }
        Some(self.span_to_phys(&col, best, Some(FloorRule::NearestBand)))
    }

    fn rest_floor(&self, xz: [f32; 2], _y: f32, hull_clearance: f32) -> Option<PhysFloorSample> {
        let Some(mesh) = self.mesh else {
            return self.raw_ground(xz).map(|mut s| {
                s.rule = FloorRule::TerrainOnly;
                s
            });
        };
        let col = crate::compat::surface::column(self.terrain, Some(mesh), xz[0], xz[1]);
        match col.highest_mesh_span(hull_clearance) {
            Some(span) => Some(self.span_to_phys(&col, span, Some(FloorRule::HeadroomFit))),
            None => self.raw_ground(xz).map(|mut s| {
                s.rule = FloorRule::TerrainInReach;
                s
            }),
        }
    }

    fn ceiling_over(&self, xz: [f32; 2], y: f32) -> Option<f32> {
        self.column(xz[0], xz[1]).span_at(y).ceiling
    }

    fn layer_of_point(&self, pos: [f32; 3]) -> u32 {
        let col = self.column(pos[0], pos[2]);
        let span = col.span_at(pos[1]);
        count_roofs_above(&col, pos[1], span.ceiling)
    }
}

/// The T3 query at a point: the span of the column at `(x, z)` that `y` is
/// in ([`crate::compat::surface::Column::span_at`]). Routed through [`CompatFloorQuery`]
/// ([`FloorQuery`]) with every bit unchanged. A body asks at its waist
/// ([`crate::compat::surface::BODY_REACH_M`] over its origin); a shell or a camera
/// asks at its own height. Pure function of its arguments: no history, no
/// step-height band.
pub fn query_ground(
    terrain: Option<&TerrainSampler>,
    mesh: Option<&TunnelCollisionMesh>,
    x: f32,
    z: f32,
    y: f32,
) -> GroundSupport {
    let q = CompatFloorQuery::new(terrain, mesh);
    let col = q.column(x, z);
    let span = col.span_at(y);
    let phys = q.span_to_phys(&col, span, None);
    GroundSupport {
        floor: phys_to_compat_floor(x, z, phys),
        ceiling: span.ceiling,
    }
}

/// Sample the floor for a placed or spawned body with the optional tunnel arm.
///
/// Routed through [`CompatFloorQuery`] ([`FloorQuery::floor_with_rule`]) plus the [`HULL_FIT_M`]
/// clearance gate. When `tunnels.enabled` is false or no mesh is present, dispatches
/// [`GroundRule::RawGrid`] to the heightfield. A tunnel floor with less than [`HULL_FIT_M`]
/// clearance under its lid is rejected in favor of the outdoor ground.
pub fn sample_floor_with_tunnels(
    terrain: Option<&TerrainSampler>,
    x: f32,
    z: f32,
    hint_y: f32,
    tunnels: SampleFloorTunnels<'_>,
) -> FloorSample {
    let mesh = tunnels.mesh.filter(|m| tunnels.enabled && !m.is_empty());
    let q = CompatFloorQuery::new(terrain, mesh);
    let rule = if mesh.is_some() {
        GroundRule::Layered
    } else {
        GroundRule::RawGrid
    };
    let Some(sample) = q.floor_with_rule([x, z], hint_y, rule) else {
        return outdoor_sample(terrain, x, z);
    };
    if sample.kind != FloorKind::Surface {
        return phys_to_compat_floor(x, z, sample);
    }
    let fits = match q.ceiling_over([x, z], hint_y) {
        Some(lid) => lid - sample.y >= HULL_FIT_M,
        None => true,
    };
    if fits {
        phys_to_compat_floor(x, z, sample)
    } else {
        outdoor_sample(terrain, x, z)
    }
}

/// The outdoor heightfield floor at `(x, z)`; a flat floor at y = 0 without a terrain.
pub(crate) fn outdoor_sample(terrain: Option<&TerrainSampler>, x: f32, z: f32) -> FloorSample {
    match terrain {
        Some(terrain) => {
            let y = terrain.height_at_world(x, z);
            FloorSample {
                point: [x, y, z],
                normal: [0.0, 1.0, 0.0],
                surface: FloorSurface::Heightfield,
            }
        }
        None => FloorSample {
            point: [x, 0.0, z],
            normal: [0.0, 1.0, 0.0],
            surface: FloorSurface::Heightfield,
        },
    }
}
